use crate::http::read_response_bytes_limited;
use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant, SystemTime};

use fast_image_resize::{FilterType as FirFilterType, ResizeAlg};
use futures_util::stream::{self, StreamExt};
use image::{ImageReader, Limits, RgbaImage};
use moka::future::Cache;
use tracing::debug;
use unicode_segmentation::UnicodeSegmentation;

use crate::features::text::is_emoji_grapheme;
use crate::render::encode::resize_rgba;

use crate::observability::{Metrics, TwemojiOutcome};

static IMAGE_DECODE_SLOTS: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| {
    let slots = std::env::var("IMAGE_DECODE_SLOTS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 4);
    tokio::sync::Semaphore::new(slots)
});
const MAX_TWEMOJI_BYTES: usize = 1024 * 1024;
const MAX_DECODE_DIM: u32 = 4096;
const MAX_DECODE_ALLOC_BYTES: u64 = 64 * 1024 * 1024;
const AVATAR_DISK_TTL: Duration = Duration::from_secs(24 * 3600);
const AVATAR_NEGATIVE_DISK_TTL: Duration = Duration::from_secs(6 * 3600);
const RAM_IMAGE_CACHE_MAX_BYTES: u64 = 24 * 1024 * 1024;

pub const AVATAR_CACHE_MAX_EDGE: u32 = 168;
pub const CEMOJI_CACHE_MAX_EDGE: u32 = 96;

#[derive(Clone)]
pub enum CachedImageLookup {
    Hit(Arc<RgbaImage>),
    NegativeHit,
    Miss,
}

/// Снимок публичного профиля пользователя через raw `getChat`: публичное фото
/// (fallback, когда основная аватарка закрыта «только для контактов»/«никто»)
/// и активный Premium-статус. Кэшируется в `AssetCache` с коалесцингом;
/// временная ошибка fetch не кэшируется.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedUserChatProfile {
    pub photo_big_file_id: Option<String>,
    pub photo_small_file_id: Option<String>,
    pub emoji_status_id: Option<String>,
    pub emoji_status_expires_at: Option<i64>,
}

impl CachedUserChatProfile {
    /// Активный emoji-статус или `None`, когда он отсутствует/пустой либо
    /// expiration-время задано и уже прошло (`0 < exp <= now_unix`).
    pub fn active_emoji_status_id(&self, now_unix: i64) -> Option<&str> {
        let id = self.emoji_status_id.as_deref().filter(|s| !s.is_empty())?;
        if let Some(exp) = self.emoji_status_expires_at
            && exp > 0
            && exp <= now_unix
        {
            return None;
        }
        Some(id)
    }
}

/// Decode an untrusted image buffer with strict dimension and allocation limits
/// to prevent PNG/WebP decompression bombs from OOM-killing the container.
pub fn decode_rgba_bounded(bytes: &[u8]) -> Option<RgbaImage> {
    decode_rgba(bytes, false)
}

fn decode_rgba(bytes: &[u8], raster_only: bool) -> Option<RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if raster_only
        && !matches!(
            reader.format(),
            Some(
                image::ImageFormat::Jpeg
                    | image::ImageFormat::Png
                    | image::ImageFormat::WebP
                    | image::ImageFormat::Gif,
            )
        )
    {
        return None;
    }
    // Check declared header dimensions BEFORE decompressing to reject decompression bombs early.
    if let Ok((w, h)) = reader.into_dimensions() {
        let rgba_bytes = (w as u64).saturating_mul(h as u64).saturating_mul(4);
        if w == 0
            || h == 0
            || w > MAX_DECODE_DIM
            || h > MAX_DECODE_DIM
            || rgba_bytes > MAX_DECODE_ALLOC_BYTES
        {
            return None;
        }
    }
    reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_DIM);
    limits.max_image_height = Some(MAX_DECODE_DIM);
    limits.max_alloc = Some(MAX_DECODE_ALLOC_BYTES);
    reader.limits(limits);
    reader.decode().ok().map(|d| d.to_rgba8())
}

/// Offload bounded image decoding (and optional SIMD downscaling to `max_edge`) to Tokio's blocking pool.
pub async fn decode_rgba_bounded_async(bytes: Vec<u8>) -> Option<RgbaImage> {
    decode_and_cap_rgba_async(bytes, None).await
}

pub async fn decode_and_cap_rgba_async(bytes: Vec<u8>, max_edge: Option<u32>) -> Option<RgbaImage> {
    decode_and_cap(bytes, max_edge, false, None).await
}

pub async fn decode_and_cap_rgba_with_metrics(
    bytes: Vec<u8>,
    max_edge: Option<u32>,
    metrics: Option<&Metrics>,
) -> Option<RgbaImage> {
    decode_and_cap(bytes, max_edge, false, metrics).await
}

#[cfg_attr(not(feature = "quotes"), allow(dead_code))]
pub(crate) async fn decode_quote_attachment_with_metrics(
    bytes: Vec<u8>,
    max_edge: u32,
    metrics: Option<&Metrics>,
) -> Option<RgbaImage> {
    decode_and_cap(bytes, Some(max_edge), true, metrics).await
}

async fn decode_and_cap(
    bytes: Vec<u8>,
    max_edge: Option<u32>,
    raster_only: bool,
    metrics: Option<&Metrics>,
) -> Option<RgbaImage> {
    let wait_started = Instant::now();
    let permit = IMAGE_DECODE_SLOTS.acquire().await.ok()?;
    if let Some(m) = metrics {
        m.record_image_decode_wait_ms(wait_started.elapsed().as_millis() as u64);
    }
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let img = decode_rgba(&bytes, raster_only)?;
        let Some(cap) = max_edge else {
            return Some(img);
        };
        let (w, h) = (img.width(), img.height());
        let longest = w.max(h);
        if longest <= cap || longest == 0 {
            return Some(img);
        }
        let factor = cap as f32 / longest as f32;
        let nw = ((w as f32 * factor).round() as u32).clamp(1, cap);
        let nh = ((h as f32 * factor).round() as u32).clamp(1, cap);
        resize_rgba(
            &img,
            None,
            nw,
            nh,
            ResizeAlg::Convolution(FirFilterType::CatmullRom),
        )
        .ok()
    })
    .await
    .ok()
    .flatten()
}

fn safe_asset_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

#[derive(Clone)]
pub struct AssetCache {
    cache_dir: PathBuf,
    twemoji_base_url: String,
    http: reqwest::Client,
    ram_images: Cache<String, Option<Arc<RgbaImage>>>,
    user_chat_profiles: Cache<i64, Option<CachedUserChatProfile>>,
    cemoji_repaint: Cache<String, bool>,
    cemoji_fallbacks: Cache<String, Option<Arc<RgbaImage>>>,
    offline_twemoji: bool,
    metrics: Weak<Metrics>,
}

impl AssetCache {
    pub fn new(cache_dir: PathBuf, twemoji_base_url: String, http: reqwest::Client) -> Self {
        let offline_twemoji = std::env::var("TWEMOJI_OFFLINE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let ram_images = Cache::builder()
            .max_capacity(RAM_IMAGE_CACHE_MAX_BYTES)
            .weigher(|_k: &String, v: &Option<Arc<RgbaImage>>| -> u32 {
                match v {
                    Some(img) => (img.as_raw().len() as u32).saturating_add(128),
                    None => 128,
                }
            })
            .time_to_live(Duration::from_secs(3600))
            .build();
        let user_chat_profiles = Cache::builder()
            .max_capacity(8_192)
            .time_to_live(Duration::from_secs(1800))
            .build();
        let cemoji_repaint = Cache::builder()
            .max_capacity(4_096)
            .time_to_live(Duration::from_secs(3600))
            .build();
        let cemoji_fallbacks = Cache::builder()
            .max_capacity(2_048)
            .time_to_live(Duration::from_secs(1800))
            .build();
        Self {
            cache_dir,
            twemoji_base_url: twemoji_base_url.trim_end_matches('/').to_owned(),
            http,
            ram_images,
            user_chat_profiles,
            cemoji_repaint,
            cemoji_fallbacks,
            offline_twemoji,
            metrics: Weak::new(),
        }
    }

    pub fn with_metrics(mut self, metrics: &Arc<Metrics>) -> Self {
        self.metrics = Arc::downgrade(metrics);
        self
    }

    /// Тестовый билдер: явно переключает режим offline-twemoji вместо чтения
    /// переменной окружения `TWEMOJI_OFFLINE` в `new`. Нужен тестам, чтобы
    /// детерминированно ходить в локальный мок `/twemoji/...` независимо от
    /// значения `TWEMOJI_OFFLINE` в окружении CI.
    #[cfg(test)]
    pub fn with_offline_twemoji(mut self, offline: bool) -> Self {
        self.offline_twemoji = offline;
        self
    }

    pub fn ram_cache_entries(&self) -> usize {
        self.ram_images.entry_count() as usize
    }

    pub fn ram_cache_weighted_bytes(&self) -> u64 {
        self.ram_images.weighted_size()
    }

    fn record_twemoji_fetch(&self, outcome: TwemojiOutcome) {
        if let Some(metrics) = self.metrics.upgrade() {
            metrics.record_twemoji_fetch(outcome);
        }
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.cache_dir.join("twemoji"))?;
        std::fs::create_dir_all(self.cache_dir.join("avatars"))?;
        std::fs::create_dir_all(self.cache_dir.join("cemoji"))?;
        Ok(())
    }

    /// Remove stale cached files older than `max_age` across disk cache subdirectories
    /// so the mounted cache volume cannot grow without bound over months of uptime.
    pub async fn prune_stale_disk_files(&self, max_age: Duration) -> usize {
        let now = SystemTime::now();
        let mut removed = 0usize;
        for subdir in ["avatars", "cemoji", "twemoji"] {
            let dir = self.cache_dir.join(subdir);
            let Ok(mut entries) = tokio::fs::read_dir(&dir).await else {
                continue;
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let Ok(ft) = entry.file_type().await else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let Ok(meta) = entry.metadata().await else {
                    continue;
                };
                let Ok(mtime) = meta.modified() else {
                    continue;
                };
                if now.duration_since(mtime).is_ok_and(|age| age > max_age)
                    && tokio::fs::remove_file(entry.path()).await.is_ok()
                {
                    removed += 1;
                }
            }
        }
        if removed > 0 {
            debug!(removed, "pruned stale cached asset files from disk");
        }
        removed
    }

    /// Collect and concurrently prefetch Twemoji PNGs for all emoji graphemes appearing in `texts`.
    pub async fn prefetch_twemojis_for_texts<'a>(
        &self,
        texts: impl IntoIterator<Item = &'a str>,
    ) -> HashMap<String, Arc<RgbaImage>> {
        let mut keys = HashSet::new();
        for text in texts {
            if !text.bytes().any(|b| b >= 0xE2) {
                continue;
            }
            for g in text.graphemes(true) {
                if is_emoji_grapheme(g) {
                    keys.insert(g.to_owned());
                }
            }
        }
        if keys.is_empty() {
            return HashMap::new();
        }
        let fetched: Vec<(String, Option<Arc<RgbaImage>>)> = stream::iter(keys)
            .map(|g| async move {
                let img = self.get_twemoji(&g).await;
                (g, img)
            })
            .buffer_unordered(8)
            .collect()
            .await;

        let mut out = HashMap::with_capacity(fetched.len());
        for (g, img) in fetched {
            if let Some(img) = img {
                out.insert(g, img);
            }
        }
        out
    }

    pub async fn get_twemoji(&self, grapheme: &str) -> Option<Arc<RgbaImage>> {
        let hex_key = grapheme_to_twemoji_hex(grapheme);
        if hex_key.is_empty() {
            return None;
        }
        let cache_key = format!("twemoji:{hex_key}");
        if let Some(cached) = self.ram_images.get(&cache_key).await {
            self.record_twemoji_fetch(TwemojiOutcome::RamHit);
            return cached;
        }

        let path = self
            .cache_dir
            .join("twemoji")
            .join(format!("{hex_key}.png"));
        let metrics_ref = self.metrics.upgrade();
        if let Some(img) = load_image_from_disk(&path, None, None, metrics_ref.as_deref()).await {
            self.ram_images
                .insert(cache_key, Some(Arc::clone(&img)))
                .await;
            self.record_twemoji_fetch(TwemojiOutcome::DiskHit);
            return Some(img);
        }

        if self.offline_twemoji {
            self.record_twemoji_fetch(TwemojiOutcome::OfflineSkip);
            self.ram_images.insert(cache_key, None).await;
            return None;
        }

        let url = format!("{}/{hex_key}.png", self.twemoji_base_url);
        let (fetched, cache_negative, outcome) = match self
            .http
            .get(&url)
            .timeout(Duration::from_secs(5))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match read_response_bytes_limited(resp, MAX_TWEMOJI_BYTES).await {
                    Ok(bytes) => {
                        let metrics_ref = self.metrics.upgrade();
                        match decode_and_cap_rgba_with_metrics(
                            bytes.clone(),
                            None,
                            metrics_ref.as_deref(),
                        )
                        .await
                        {
                            Some(rgba) => {
                                write_cache_file(&path, &bytes).await;
                                (Some(Arc::new(rgba)), false, TwemojiOutcome::NetworkOk)
                            }
                            None => {
                                debug!(hex = %hex_key, "failed decoding twemoji png");
                                (None, true, TwemojiOutcome::Error)
                            }
                        }
                    }
                    Err(err) => {
                        debug!(hex = %hex_key, error = %err, "failed reading twemoji png body");
                        (None, false, TwemojiOutcome::Error)
                    }
                }
            }
            Ok(resp)
                if resp.status() == reqwest::StatusCode::NOT_FOUND
                    || resp.status() == reqwest::StatusCode::GONE =>
            {
                (None, true, TwemojiOutcome::NotFound)
            }
            Ok(resp) => {
                debug!(hex = %hex_key, status = %resp.status(), "transient twemoji HTTP status");
                (None, false, TwemojiOutcome::Error)
            }
            Err(err) => {
                debug!(hex = %hex_key, error = %err.without_url(), "transient twemoji fetch error");
                (None, false, TwemojiOutcome::Error)
            }
        };

        self.record_twemoji_fetch(outcome);
        if fetched.is_some() || cache_negative {
            self.ram_images.insert(cache_key, fetched.clone()).await;
        }
        fetched
    }

    pub async fn lookup_cached_image(
        &self,
        subdir: &str,
        id: &str,
        max_edge: Option<u32>,
    ) -> CachedImageLookup {
        let safe_id = safe_asset_id(id);
        if safe_id.is_empty() {
            return CachedImageLookup::Miss;
        }
        let key = format!("{subdir}:{safe_id}");
        if let Some(cached) = self.ram_images.get(&key).await {
            return match cached {
                Some(img) => CachedImageLookup::Hit(img),
                None => CachedImageLookup::NegativeHit,
            };
        }
        let max_age = if subdir == "avatars" {
            Some(AVATAR_DISK_TTL)
        } else {
            None
        };
        let dir = self.cache_dir.join(subdir);
        let raw_path = dir.join(format!("{safe_id}.img"));
        let metrics_ref = self.metrics.upgrade();
        let loaded = match load_image_from_disk(
            &raw_path,
            max_age,
            max_edge,
            metrics_ref.as_deref(),
        )
        .await
        {
            Some(img) => Some(img),
            None => {
                let legacy_path = dir.join(format!("{safe_id}.png"));
                load_image_from_disk(&legacy_path, max_age, max_edge, metrics_ref.as_deref()).await
            }
        };
        if let Some(img) = loaded {
            self.ram_images.insert(key, Some(Arc::clone(&img))).await;
            return CachedImageLookup::Hit(img);
        }

        if subdir == "avatars"
            && let Ok(metadata) = tokio::fs::metadata(dir.join(format!("{safe_id}.none"))).await
            && let Ok(mtime) = metadata.modified()
            && SystemTime::now()
                .duration_since(mtime)
                .is_ok_and(|age| age <= AVATAR_NEGATIVE_DISK_TTL)
        {
            self.ram_images.insert(key, None).await;
            return CachedImageLookup::NegativeHit;
        }

        CachedImageLookup::Miss
    }

    pub async fn put_negative_ram(&self, subdir: &str, id: &str) {
        let safe_id = safe_asset_id(id);
        if safe_id.is_empty() {
            return;
        }
        let key = format!("{subdir}:{safe_id}");
        self.ram_images.insert(key, None).await;

        if subdir == "avatars" {
            let dir = self.cache_dir.join(subdir);
            let _ = tokio::fs::create_dir_all(&dir).await;
            let path = dir.join(format!("{safe_id}.none"));
            let _ = tokio::fs::write(&path, []).await;
        }
    }

    /// Decode and optionally downscale raw Telegram bytes on the blocking pool,
    /// store the original compressed bytes on disk (zero PNG re-encode on Tokio workers),
    /// and cache the bounded `RgbaImage` in RAM.
    pub async fn put_cached_raw_image(
        &self,
        subdir: &str,
        id: &str,
        raw_bytes: Vec<u8>,
        max_edge: Option<u32>,
    ) -> Option<Arc<RgbaImage>> {
        let safe_id = safe_asset_id(id);
        let disk_bytes = if safe_id.is_empty() {
            None
        } else {
            Some(raw_bytes.clone())
        };
        let metrics_ref = self.metrics.upgrade();
        let img = Arc::new(
            decode_and_cap_rgba_with_metrics(raw_bytes, max_edge, metrics_ref.as_deref()).await?,
        );
        if let Some(bytes) = disk_bytes {
            let dir = self.cache_dir.join(subdir);
            let path = dir.join(format!("{safe_id}.img"));
            write_cache_file(&path, &bytes).await;
            if subdir == "avatars" {
                let _ = tokio::fs::remove_file(dir.join(format!("{safe_id}.none"))).await;
            }
            let key = format!("{subdir}:{safe_id}");
            self.ram_images.insert(key, Some(Arc::clone(&img))).await;
        }
        Some(img)
    }

    /// Коалесцирующий fetch публичного `getChat`-профиля пользователя.
    /// Внешний `Some(..)` это детерминированный ответ: найден профиль
    /// `Some(Some(profile))` или не найден `Some(None)`, и он кэшируется.
    /// `None` это временная ошибка, она НЕ кэшируется.
    pub async fn get_or_fetch_user_chat_profile<F, Fut>(
        &self,
        user_id: i64,
        fetch: F,
    ) -> Option<Option<CachedUserChatProfile>>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Option<Option<CachedUserChatProfile>>>,
    {
        self.user_chat_profiles
            .optionally_get_with(user_id, async move { fetch().await })
            .await
    }

    /// 3-state lookup: `Some(true)`/`Some(false)` из RAM-кэша или файла маркера
    /// `{cache_dir}/cemoji/{safe_id}.repaint` (`"1"`/`"0"`). `None` означает, что
    /// маркер отсутствует (старый кэш до фикса) или поврежден, и НЕ кэшируется.
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub async fn lookup_cemoji_needs_repainting(&self, id: &str) -> Option<bool> {
        let safe_id = safe_asset_id(id);
        if safe_id.is_empty() {
            return None;
        }
        if let Some(needs) = self.cemoji_repaint.get(&safe_id).await {
            return Some(needs);
        }
        let marker = self
            .cache_dir
            .join("cemoji")
            .join(format!("{safe_id}.repaint"));
        match tokio::fs::read_to_string(&marker).await {
            Ok(s) if s.trim() == "1" => {
                self.cemoji_repaint.insert(safe_id, true).await;
                Some(true)
            }
            Ok(s) if s.trim() == "0" => {
                self.cemoji_repaint.insert(safe_id, false).await;
                Some(false)
            }
            _ => None,
        }
    }

    /// Всегда записывает маркер (`"1"` или `"0"`) и обновляет RAM-кэш.
    /// Вызывать СТРОГО до `put_cached_raw_image`, чтобы исключить гонку (F2).
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub async fn put_cemoji_needs_repainting(&self, id: &str, needs_repainting: bool) {
        let safe_id = safe_asset_id(id);
        if safe_id.is_empty() {
            return;
        }
        let marker = self
            .cache_dir
            .join("cemoji")
            .join(format!("{safe_id}.repaint"));
        write_cache_file(&marker, if needs_repainting { b"1" } else { b"0" }).await;
        self.cemoji_repaint.insert(safe_id, needs_repainting).await;
    }

    /// F6: кэш fallback-решений для кастом-эмодзи.
    /// Внешнее `None` это «решения нет», `Some(None)` это «постоянно недоступен».
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub async fn lookup_cemoji_fallback(&self, id: &str) -> Option<Option<Arc<RgbaImage>>> {
        let safe_id = safe_asset_id(id);
        if safe_id.is_empty() {
            return None;
        }
        self.cemoji_fallbacks.get(&safe_id).await
    }

    /// F6: фиксирует fallback-решение для `id` (`None` это «постоянно недоступен»).
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub async fn put_cemoji_fallback(&self, id: &str, fallback: Option<Arc<RgbaImage>>) {
        let safe_id = safe_asset_id(id);
        if safe_id.is_empty() {
            return;
        }
        self.cemoji_fallbacks.insert(safe_id, fallback).await;
    }

    /// F6: декодирует байты кастом-эмодзи, кладет маркер `.repaint`, `.img` и RAM-ключ.
    /// Если байты битые, не пишет ни маркер, ни `.img` и возвращает `None`.
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub async fn put_cached_cemoji_image(
        &self,
        id: &str,
        raw_bytes: Vec<u8>,
        max_edge: Option<u32>,
        needs_repainting: bool,
    ) -> Option<Arc<RgbaImage>> {
        let safe_id = safe_asset_id(id);
        let disk_bytes = if safe_id.is_empty() {
            None
        } else {
            Some(raw_bytes.clone())
        };
        let metrics_ref = self.metrics.upgrade();
        let img = Arc::new(
            decode_and_cap_rgba_with_metrics(raw_bytes, max_edge, metrics_ref.as_deref()).await?,
        );
        if !safe_id.is_empty() {
            // F2: маркер СТРОГО до картинки, иначе параллельный читатель
            // увидит Hit без флага.
            self.put_cemoji_needs_repainting(&safe_id, needs_repainting)
                .await;
            if let Some(bytes) = disk_bytes {
                let path = self.cache_dir.join("cemoji").join(format!("{safe_id}.img"));
                write_cache_file(&path, &bytes).await;
            }
            let key = format!("cemoji:{safe_id}");
            self.ram_images.insert(key, Some(Arc::clone(&img))).await;
            // F6: свежая картинка сбрасывает старое fallback-решение.
            self.cemoji_fallbacks.invalidate(&safe_id).await;
        }
        Some(img)
    }

    /// True, когда Twemoji для графемы уже известно как постоянно недоступный.
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub async fn is_twemoji_permanently_unavailable(&self, grapheme: &str) -> bool {
        let hex_key = grapheme_to_twemoji_hex(grapheme);
        hex_key.is_empty()
            || matches!(
                self.ram_images.get(&format!("twemoji:{hex_key}")).await,
                Some(None)
            )
    }
}

async fn write_cache_file(path: &Path, bytes: &[u8]) {
    if let Err(err) = tokio::fs::write(path, bytes).await
        && err.kind() == std::io::ErrorKind::NotFound
        && let Some(parent) = path.parent()
    {
        let _ = tokio::fs::create_dir_all(parent).await;
        let _ = tokio::fs::write(path, bytes).await;
    }
}

async fn load_image_from_disk(
    path: &Path,
    max_age: Option<Duration>,
    max_edge: Option<u32>,
    metrics: Option<&Metrics>,
) -> Option<Arc<RgbaImage>> {
    if let Some(limit) = max_age {
        let meta = tokio::fs::metadata(path).await.ok()?;
        let mtime = meta.modified().ok()?;
        if SystemTime::now()
            .duration_since(mtime)
            .ok()
            .is_some_and(|age| age > limit)
        {
            return None;
        }
    }
    let bytes = tokio::fs::read(path).await.ok()?;
    decode_and_cap_rgba_with_metrics(bytes, max_edge, metrics)
        .await
        .map(Arc::new)
}

/// Convert a Unicode emoji grapheme cluster to Twemoji filename codepoint sequence.
/// Twemoji drops U+FE0F (variation selector 16) unless U+200D (ZWJ) is present.
pub fn grapheme_to_twemoji_hex(grapheme: &str) -> String {
    let has_zwj = grapheme.chars().any(|c| c == '\u{200D}');
    let parts: Vec<String> = grapheme
        .chars()
        .filter(|&c| has_zwj || c != '\u{FE0F}')
        .map(|c| format!("{:x}", c as u32))
        .collect();
    parts.join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_emojis_to_twemoji_codepoint_keys() {
        assert_eq!(grapheme_to_twemoji_hex("😊"), "1f60a");
        assert_eq!(grapheme_to_twemoji_hex("❤️"), "2764");
        assert_eq!(grapheme_to_twemoji_hex("👍🏽"), "1f44d-1f3fd");
        assert_eq!(grapheme_to_twemoji_hex("🔥"), "1f525");
    }

    #[tokio::test]
    async fn prunes_only_stale_regular_files() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "test_asset_prune_{}_{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let cache = AssetCache::new(
            dir.clone(),
            "https://example.invalid".to_owned(),
            reqwest::Client::new(),
        );
        cache.ensure_dirs().unwrap();
        let file = dir.join("avatars").join("123.png");
        tokio::fs::write(&file, b"stub").await.unwrap();

        // Fresh file survives a 1-hour threshold
        assert_eq!(
            cache
                .prune_stale_disk_files(Duration::from_secs(3600))
                .await,
            0
        );
        assert!(file.exists());

        // Zero-age threshold removes the file
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(cache.prune_stale_disk_files(Duration::ZERO).await, 1);
        assert!(!file.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cemoji_repaint_marker_is_three_state_and_persists() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!(
                "test_cemoji_repaint_{}_{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let cache = AssetCache::new(
            dir.clone(),
            "https://example.invalid".to_owned(),
            reqwest::Client::new(),
        );
        cache.ensure_dirs().unwrap();

        // Маркера нет -> None (старый кэш до фикса).
        assert_eq!(cache.lookup_cemoji_needs_repainting("5368324").await, None);

        // put(true) -> свежий AssetCache видит Some(true).
        cache.put_cemoji_needs_repainting("5368324", true).await;
        let fresh_true = AssetCache::new(
            dir.clone(),
            "https://example.invalid".to_owned(),
            reqwest::Client::new(),
        );
        assert_eq!(
            fresh_true.lookup_cemoji_needs_repainting("5368324").await,
            Some(true)
        );

        // put(false) -> свежий AssetCache видит Some(false).
        cache.put_cemoji_needs_repainting("5368324", false).await;
        let fresh_false = AssetCache::new(
            dir.clone(),
            "https://example.invalid".to_owned(),
            reqwest::Client::new(),
        );
        assert_eq!(
            fresh_false.lookup_cemoji_needs_repainting("5368324").await,
            Some(false)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
