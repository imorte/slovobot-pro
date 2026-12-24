use std::sync::Arc;
use std::time::Duration;

use image::RgbaImage;
use serde::Deserialize;
use teloxide::prelude::*;

use crate::bot::telegram::download_file_bytes;
use crate::bot::{AppBot, AppState};
use crate::observability::Metrics;
use crate::render::assets::{
    AVATAR_CACHE_MAX_EDGE, AssetCache, CachedImageLookup, CachedUserChatProfile,
};

/// Минимальная проекция `getChat`: публичное фото чата и Premium-статус.
#[derive(Deserialize)]
struct RawChatPhoto {
    #[serde(default)]
    small_file_id: Option<String>,
    #[serde(default)]
    big_file_id: Option<String>,
}

#[derive(Deserialize)]
struct RawUserChatProfile {
    #[serde(default)]
    photo: Option<RawChatPhoto>,
    #[serde(default)]
    emoji_status_custom_emoji_id: Option<String>,
    #[serde(default)]
    emoji_status_expiration_date: Option<i64>,
}

/// Raw `getChat` публичного профиля пользователя (фото + emoji-статус) с
/// коалесцингом и TTL-кэшем внутри `AssetCache`. `user_id <= 0` и постоянный
/// ответ «not found» кэшируются как `Some(None)`; временная ошибка дает `None`
/// без кэширования и пишется в метрики.
async fn fetch_user_chat_profile_with(
    bot: &AppBot,
    assets: &AssetCache,
    metrics: &Metrics,
    user_id: i64,
) -> Option<Option<CachedUserChatProfile>> {
    if user_id <= 0 {
        return Some(None);
    }
    assets
        .get_or_fetch_user_chat_profile(user_id, || async {
            let result = bot
                .inner()
                .raw()
                .call_unobserved::<_, RawUserChatProfile>(
                    "getChat",
                    &serde_json::json!({ "chat_id": user_id }),
                    Duration::from_secs(3),
                )
                .await;
            match result {
                Ok(profile) => {
                    let photo = profile.photo;
                    Some(Some(CachedUserChatProfile {
                        photo_big_file_id: photo
                            .as_ref()
                            .and_then(|p| p.big_file_id.clone())
                            .filter(|s| !s.is_empty()),
                        photo_small_file_id: photo
                            .as_ref()
                            .and_then(|p| p.small_file_id.clone())
                            .filter(|s| !s.is_empty()),
                        emoji_status_id: profile
                            .emoji_status_custom_emoji_id
                            .filter(|s| !s.is_empty()),
                        emoji_status_expires_at: profile.emoji_status_expiration_date,
                    }))
                }
                Err(err) => {
                    let lower = err.request_error.to_string().to_ascii_lowercase();
                    let not_found = matches!(
                        err.request_error,
                        teloxide::RequestError::Api(
                            teloxide::ApiError::ChatNotFound | teloxide::ApiError::UserNotFound
                        )
                    ) || lower.contains("chat not found")
                        || lower.contains("user not found")
                        || lower.contains("peer_id_invalid")
                        || lower.contains("chat_id_invalid")
                        || lower.contains("user_id_invalid");
                    if not_found {
                        Some(None)
                    } else {
                        metrics.record_telegram_error(&err.request_error);
                        None
                    }
                }
            }
        })
        .await
}

pub(crate) async fn fetch_user_avatar(
    bot: &AppBot,
    state: &AppState,
    user_id: i64,
) -> Option<Arc<RgbaImage>> {
    fetch_user_avatar_with(bot, &state.assets, &state.metrics, user_id).await
}

/// Тестируемое ядро `fetch_user_avatar` (без PostgreSQL): сначала основная
/// аватарка через `get_user_profile_photos`, затем fallback на публичное
/// `getChat`-фото для пользователей с закрытой основной аватаркой
/// («только для контактов»/«никто»).
pub(crate) async fn fetch_user_avatar_with(
    bot: &AppBot,
    assets: &AssetCache,
    metrics: &Metrics,
    user_id: i64,
) -> Option<Arc<RgbaImage>> {
    let key = user_id.to_string();
    match assets
        .lookup_cached_image("avatars", &key, Some(AVATAR_CACHE_MAX_EDGE))
        .await
    {
        CachedImageLookup::Hit(img) => return Some(img),
        CachedImageLookup::NegativeHit => return None,
        CachedImageLookup::Miss => {}
    }

    // 1. Основная аватарка через get_user_profile_photos.
    let uid = u64::try_from(user_id).ok()?;
    let mut photos_ok_empty = false;
    match bot.get_user_profile_photos(UserId(uid)).limit(1).await {
        Ok(photos) => {
            if let Some(sizes) = photos.photos.first().filter(|sizes| !sizes.is_empty()) {
                let chosen = sizes
                    .iter()
                    .find(|p| p.width >= 160)
                    .or_else(|| sizes.last());
                if let Some(chosen) = chosen
                    && let Some(bytes) = download_file_bytes(bot, metrics, &chosen.file.id.0).await
                    && let Some(img) = assets
                        .put_cached_raw_image("avatars", &key, bytes, Some(AVATAR_CACHE_MAX_EDGE))
                        .await
                {
                    return Some(img);
                }
            } else {
                // Список фото пуст: публичное getChat-фото еще может существовать.
                photos_ok_empty = true;
            }
        }
        Err(err) => {
            metrics.record_telegram_error(&err);
        }
    }

    // 2. Fallback: публичное getChat-фото (основная аватарка закрыта,
    //    публичное фото стоит).
    match fetch_user_chat_profile_with(bot, assets, metrics, user_id).await {
        Some(Some(profile)) => {
            let big = profile
                .photo_big_file_id
                .as_deref()
                .filter(|s| !s.is_empty());
            let small = profile
                .photo_small_file_id
                .as_deref()
                .filter(|s| !s.is_empty());
            let mut file_ids: Vec<&str> = Vec::new();
            if let Some(b) = big {
                file_ids.push(b);
            }
            if let Some(s) = small
                && file_ids.first().is_none_or(|b| *b != s)
            {
                file_ids.push(s);
            }

            if file_ids.is_empty() {
                if photos_ok_empty {
                    assets.put_negative_ram("avatars", &key).await;
                }
            } else {
                for fid in file_ids {
                    let Some(bytes) = download_file_bytes(bot, metrics, fid).await else {
                        continue;
                    };
                    if let Some(img) = assets
                        .put_cached_raw_image("avatars", &key, bytes, Some(AVATAR_CACHE_MAX_EDGE))
                        .await
                    {
                        return Some(img);
                    }
                }
                // file_id были, но скачать не удалось: негативный кэш не
                // ставим, возможен временный сбой сети.
            }
        }
        Some(None) if photos_ok_empty => {
            assets.put_negative_ram("avatars", &key).await;
        }
        // Детерминированное отсутствие профиля (при неудачном get_user_profile_photos)
        // или временная ошибка getChat: негативный кэш не ставим.
        Some(None) | None => {}
    }
    None
}

/// Активный Telegram Premium emoji-статус пользователя (через тот же
/// кэшируемый raw `getChat`-профиль) или `None`, когда его нет или он истек.
#[cfg_attr(not(feature = "quotes"), allow(dead_code))]
pub(crate) async fn fetch_user_active_emoji_status_id_with(
    bot: &AppBot,
    assets: &AssetCache,
    metrics: &Metrics,
    user_id: i64,
) -> Option<String> {
    if user_id <= 0 {
        return None;
    }
    let profile = match fetch_user_chat_profile_with(bot, assets, metrics, user_id).await {
        Some(Some(profile)) => profile,
        _ => return None,
    };
    profile
        .active_emoji_status_id(chrono::Utc::now().timestamp())
        .map(str::to_owned)
}

#[cfg_attr(not(feature = "quotes"), allow(dead_code))]
pub(crate) async fn fetch_user_active_emoji_status_id(
    bot: &AppBot,
    state: &AppState,
    user_id: i64,
) -> Option<String> {
    fetch_user_active_emoji_status_id_with(bot, &state.assets, &state.metrics, user_id).await
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../tests/common/telegram_mock.rs"]
pub(crate) mod telegram_mock;

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        sync::{Arc, atomic::Ordering},
    };

    use image::{DynamicImage, ImageFormat};
    use serde_json::json;

    use super::telegram_mock::MockTelegram;
    use super::*;

    fn png_32x32() -> Vec<u8> {
        let mut buf = Vec::new();
        DynamicImage::ImageRgba8(RgbaImage::new(32, 32))
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    fn test_cache_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("test_avatar_{tag}_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn fixture(tag: &str) -> (MockTelegram, AppBot, AssetCache, std::path::PathBuf) {
        let mock = MockTelegram::start().await;
        let url = mock.url();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let raw_bot = Bot::with_client("test-token", http.clone()).set_api_url(url);
        let tg = tg_raw::TgRaw::new(
            http.clone(),
            raw_bot.api_url().as_str(),
            "test-token",
            Arc::new(tg_raw::NoopObserver),
        );
        let bot: AppBot = tg_raw::StyledBot::new(raw_bot, tg, Arc::new(tg_raw::NoopButtonPolicy))
            .throttle(teloxide::adaptors::throttle::Limits::default());
        let dir = test_cache_dir(tag);
        let assets = AssetCache::new(dir.clone(), "https://example.invalid".to_owned(), http);
        (mock, bot, assets, dir)
    }

    #[tokio::test]
    async fn fallback_to_public_photo_prefers_big_and_caches() {
        let (mock, bot, assets, dir) = fixture("big").await;
        let metrics = Metrics::default();
        mock.set_response(
            "getuserprofilephotos",
            json!({"total_count": 0, "photos": []}),
        );
        mock.set_response(
            "getchat",
            json!({
                "id": 7,
                "type": "private",
                "photo": {"small_file_id": "s1", "big_file_id": "b1"}
            }),
        );
        mock.set_file("b1.png", png_32x32());

        let img = fetch_user_avatar_with(&bot, &assets, &metrics, 7)
            .await
            .expect("публичное фото должно скачиваться");
        assert_eq!(img.width(), 32);
        assert_eq!(mock.requests("getfile")[0].fields["file_id"], "b1");
        assert_eq!(mock.requests("GET_FILE")[0].fields["file_path"], "b1.png");

        let photos_calls = mock.requests("getuserprofilephotos").len();
        let chat_calls = mock.requests("getchat").len();
        let file_calls = mock.requests("GET_FILE").len();

        let img2 = fetch_user_avatar_with(&bot, &assets, &metrics, 7)
            .await
            .expect("кэш должен отдавать аватарку");
        assert_eq!(img2.width(), 32);
        assert_eq!(mock.requests("getuserprofilephotos").len(), photos_calls);
        assert_eq!(mock.requests("getchat").len(), chat_calls);
        assert_eq!(mock.requests("GET_FILE").len(), file_calls);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn fallback_to_small_photo_when_big_download_fails() {
        let (mock, bot, assets, dir) = fixture("small").await;
        let metrics = Metrics::default();
        mock.set_response(
            "getuserprofilephotos",
            json!({"total_count": 0, "photos": []}),
        );
        mock.set_response(
            "getchat",
            json!({
                "id": 8,
                "type": "private",
                "photo": {"small_file_id": "s1", "big_file_id": "b1"}
            }),
        );
        mock.enqueue(
            "getfile",
            200,
            json!({"ok": true, "result": {
                "file_id": "b1", "file_unique_id": "u_b1", "file_size": 128, "file_path": "b1.png"}}),
        );
        mock.enqueue(
            "getfile",
            200,
            json!({"ok": true, "result": {
                "file_id": "s1", "file_unique_id": "u_s1", "file_size": 128, "file_path": "s1.png"}}),
        );
        mock.set_file("s1.png", png_32x32());

        let img = fetch_user_avatar_with(&bot, &assets, &metrics, 8)
            .await
            .expect("fallback на small photo");
        assert_eq!(img.width(), 32);
        assert_eq!(mock.requests("GET_FILE").len(), 2);
        assert_eq!(mock.requests("GET_FILE")[1].fields["file_path"], "s1.png");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn negative_cache_only_on_deterministic_absence() {
        let (mock, bot, assets, dir) = fixture("neg").await;
        let metrics = Metrics::default();
        mock.set_response(
            "getuserprofilephotos",
            json!({"total_count": 0, "photos": []}),
        );
        mock.enqueue_error("getchat", 500, "Internal Server Error");
        mock.enqueue_error("getchat", 500, "Internal Server Error");
        mock.enqueue_error("getchat", 400, "Bad Request: chat not found");

        let errors_before_500 = metrics.telegram_api_errors_total.load(Ordering::Relaxed);
        assert!(
            fetch_user_avatar_with(&bot, &assets, &metrics, 9)
                .await
                .is_none()
        );
        assert!(
            fetch_user_avatar_with(&bot, &assets, &metrics, 9)
                .await
                .is_none()
        );
        // Временная ошибка 500: негативный кэш не ставится, метрика ошибок растет.
        assert_eq!(mock.requests("getchat").len(), 2);
        assert_eq!(
            metrics.telegram_api_errors_total.load(Ordering::Relaxed),
            errors_before_500 + 2
        );

        let errors_before = metrics.telegram_api_errors_total.load(Ordering::Relaxed);
        assert!(
            fetch_user_avatar_with(&bot, &assets, &metrics, 9)
                .await
                .is_none()
        );
        assert_eq!(
            metrics.telegram_api_errors_total.load(Ordering::Relaxed),
            errors_before
        );
        assert_eq!(mock.requests("getchat").len(), 3);
        assert_eq!(mock.requests("getuserprofilephotos").len(), 3);

        // Детерминированный 400 "chat not found": негативный кэш поставлен,
        // четвертый вызов не ходит ни в getuserprofilephotos, ни в getchat.
        assert!(
            fetch_user_avatar_with(&bot, &assets, &metrics, 9)
                .await
                .is_none()
        );
        assert_eq!(mock.requests("getchat").len(), 3);
        assert_eq!(mock.requests("getuserprofilephotos").len(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn coalesces_parallel_get_chat_and_filters_expired_status() {
        let (mock, bot, assets, dir) = fixture("coalesce").await;
        let metrics = Metrics::default();
        let now = chrono::Utc::now().timestamp();
        mock.set_response(
            "getuserprofilephotos",
            json!({"total_count": 0, "photos": []}),
        );
        mock.set_response(
            "getchat",
            json!({
                "id": 5,
                "type": "private",
                "emoji_status_custom_emoji_id": "st1",
                "emoji_status_expiration_date": now + 3600
            }),
        );
        mock.set_delay("getchat", Duration::from_millis(50));

        let (avatar, status) = tokio::join!(
            fetch_user_avatar_with(&bot, &assets, &metrics, 5),
            fetch_user_active_emoji_status_id_with(&bot, &assets, &metrics, 5),
        );
        assert!(avatar.is_none());
        assert_eq!(status.as_deref(), Some("st1"));
        assert_eq!(mock.requests("getchat").len(), 1);

        let profile = |expires: Option<i64>| CachedUserChatProfile {
            photo_big_file_id: None,
            photo_small_file_id: None,
            emoji_status_id: Some("st".to_owned()),
            emoji_status_expires_at: expires,
        };
        assert!(
            profile(Some(now - 10))
                .active_emoji_status_id(now)
                .is_none()
        );
        assert!(
            profile(Some(now + 3600))
                .active_emoji_status_id(now)
                .is_some()
        );
        assert!(profile(Some(0)).active_emoji_status_id(now).is_some());
        assert!(profile(None).active_emoji_status_id(now).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn persistent_negative_avatar_marker_survives_fresh_asset_cache() {
        let (mock, bot, assets, dir) = fixture("persist_neg").await;
        let metrics = Metrics::default();
        mock.set_response(
            "getuserprofilephotos",
            json!({"total_count": 0, "photos": []}),
        );
        mock.enqueue_error("getchat", 400, "Bad Request: chat not found");

        assert!(
            fetch_user_avatar_with(&bot, &assets, &metrics, 42)
                .await
                .is_none()
        );
        assert!(dir.join("avatars").join("42.none").exists());

        let photos_calls = mock.requests("getuserprofilephotos").len();
        let chat_calls = mock.requests("getchat").len();
        let assets2 = AssetCache::new(
            dir.clone(),
            "https://example.invalid".to_owned(),
            reqwest::Client::builder().no_proxy().build().unwrap(),
        );

        assert!(
            fetch_user_avatar_with(&bot, &assets2, &metrics, 42)
                .await
                .is_none()
        );
        assert_eq!(mock.requests("getuserprofilephotos").len(), photos_calls);
        assert_eq!(mock.requests("getchat").len(), chat_calls);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
