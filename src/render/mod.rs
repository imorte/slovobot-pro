#[cfg(feature = "renderer")]
pub mod assets;
#[cfg(feature = "renderer")]
pub mod cards;
#[cfg(feature = "renderer")]
pub mod encode;
#[cfg(feature = "renderer")]
pub mod painter;
#[cfg(feature = "renderer")]
pub mod smart_crop;

#[cfg(feature = "renderer")]
use std::collections::HashMap;
#[cfg(feature = "renderer")]
use std::sync::Arc;

#[cfg(feature = "renderer")]
use image::RgbaImage;
use serde::{Deserialize, Serialize};
#[cfg(feature = "renderer")]
use tokio::sync::Semaphore;
#[cfg(feature = "renderer")]
use tracing::{Instrument, Span, field, info_span};

#[cfg(feature = "renderer")]
use crate::error::{AppError, AppResult};
#[cfg(feature = "renderer")]
use crate::features::daily_games::DailyGameKind;
#[cfg(feature = "renderer")]
use crate::observability::record_span_error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuoteBubbleStyle {
    #[default]
    Glass,
    Classic,
}

impl QuoteBubbleStyle {
    pub fn from_db(s: &str) -> Self {
        if s.eq_ignore_ascii_case("classic") {
            Self::Classic
        } else {
            Self::Glass
        }
    }

    pub fn as_db(self) -> &'static str {
        match self {
            Self::Glass => "glass",
            Self::Classic => "classic",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuoteBackdrop {
    #[default]
    Aurora,
    Mesh,
    Doodle,
}

impl QuoteBackdrop {
    pub fn from_db(s: &str) -> Self {
        if s.eq_ignore_ascii_case("mesh") {
            Self::Mesh
        } else if s.eq_ignore_ascii_case("doodle") {
            Self::Doodle
        } else {
            Self::Aurora
        }
    }

    pub fn as_db(self) -> &'static str {
        match self {
            Self::Aurora => "aurora",
            Self::Mesh => "mesh",
            Self::Doodle => "doodle",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PartialQuoteMode {
    #[default]
    Framed,
    Plain,
    Off,
}

impl PartialQuoteMode {
    pub fn from_db(s: &str) -> Self {
        if s.eq_ignore_ascii_case("plain") {
            Self::Plain
        } else if s.eq_ignore_ascii_case("off") {
            Self::Off
        } else {
            Self::Framed
        }
    }

    pub fn as_db(self) -> &'static str {
        match self {
            Self::Framed => "framed",
            Self::Plain => "plain",
            Self::Off => "off",
        }
    }
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteOutputFormat {
    WebpSticker {
        exact_512_edge: bool,
    },
    /// Decorated backdrop image sent as photo (`/q i` / `/q img`)
    BackdropPhoto {
        backdrop: QuoteBackdrop,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", content = "value")]
pub enum QuoteEntityKind {
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Code,
    Pre,
    Link,
    Spoiler,
    Blockquote,
    CustomEmoji(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuoteEntity {
    pub offset_utf16: usize,
    pub length_utf16: usize,
    pub kind: QuoteEntityKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PollOptionCard {
    pub text: String,
    pub voter_count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QuoteSpecialCard {
    Poll {
        question: String,
        is_quiz: bool,
        is_closed: bool,
        total_voters: u32,
        options: Vec<PollOptionCard>,
    },
    Voice {
        duration_secs: u32,
        seed: u64,
    },
    Audio {
        title: String,
        performer: Option<String>,
        duration_secs: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thumbnail_file_id: Option<String>,
    },
    VideoNote {
        duration_secs: u32,
    },
    Contact {
        name: String,
        phone: String,
    },
    Location {
        latitude: f64,
        longitude: f64,
        title: Option<String>,
        address: Option<String>,
    },
    Document {
        file_name: String,
        size_bytes: u32,
        mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thumbnail_file_id: Option<String>,
    },
    Giveaway {
        title: String,
        subtitle: String,
    },
    Story {
        chat_title: String,
    },
    Service {
        text: String,
    },
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct QuoteReplyPreview {
    pub author_id: i64,
    pub author_name: String,
    pub snippet: String,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct QuotedFragment {
    pub text: String,
    pub entities: Vec<QuoteEntity>,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct QuoteStatusEmoji {
    pub image: Arc<RgbaImage>,
    pub needs_repainting: bool,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QuoteMediaKind {
    #[default]
    Photo,
    Sticker,
    Gif,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct QuoteBubbleInput {
    pub sender_id: i64,
    pub sender_name: String,
    pub role_badge: Option<String>,
    pub topic_name: Option<String>,
    pub avatar_rgba: Option<Arc<RgbaImage>>,
    pub emoji_status: Option<QuoteStatusEmoji>,
    pub text: String,
    pub entities: Vec<QuoteEntity>,
    pub quoted_fragment: Option<QuotedFragment>,
    pub reply: Option<QuoteReplyPreview>,
    pub media_rgba: Option<Arc<RgbaImage>>,
    pub media_kind: QuoteMediaKind,
    pub album_media: Vec<Arc<RgbaImage>>,
    pub special: Option<QuoteSpecialCard>,
    pub custom_emojis: HashMap<String, Arc<RgbaImage>>,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct StatCardInput {
    pub user_id: i64,
    pub display_name: String,
    pub subtitle: String,
    pub avatar_rgba: Option<Arc<RgbaImage>>,
    pub metric_1_label: String,
    pub metric_1_value: String,
    pub metric_2_label: String,
    pub metric_2_value: String,
    pub metric_3_label: String,
    pub metric_3_value: String,
    pub metric_4_label: String,
    pub metric_4_value: String,
    pub top_words: Vec<String>,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct DailyBadgeInput {
    pub game_kind: DailyGameKind,
    pub winner_user_id: i64,
    pub winner_name: String,
    pub avatar_rgba: Option<Arc<RgbaImage>>,
    pub date_label: String,
    pub total_wins: i64,
    pub streak_len: i32,
    pub is_combo: bool,
    pub twemoji_map: HashMap<String, Arc<RgbaImage>>,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct QuoteRenderJob {
    pub messages: Vec<QuoteBubbleInput>,
    pub scale: f32,
    pub style: QuoteBubbleStyle,
    pub output_format: QuoteOutputFormat,
    pub show_role_badge: bool,
    pub show_topic_badge: bool,
    pub smart_crop: bool,
    pub twemoji_map: HashMap<String, Arc<RgbaImage>>,
}

#[cfg(feature = "renderer")]
#[derive(Debug, Clone)]
pub struct RenderedQuote {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub format: QuoteOutputFormat,
}

#[cfg(feature = "renderer")]
#[derive(Clone)]
pub struct QuoteRenderer {
    semaphore: Arc<Semaphore>,
    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    admission: Arc<Semaphore>,
}

#[cfg(feature = "renderer")]
impl QuoteRenderer {
    pub fn new(max_workers: usize) -> Self {
        let workers = max_workers.max(1);
        Self {
            semaphore: Arc::new(Semaphore::new(workers)),
            admission: Arc::new(Semaphore::new(workers.max(2))),
        }
    }

    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub(crate) fn try_admit(
        &self,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, tokio::sync::TryAcquireError> {
        self.admission.try_acquire()
    }

    #[cfg_attr(not(feature = "quotes"), allow(dead_code))]
    pub(crate) async fn admit(
        &self,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, tokio::sync::AcquireError> {
        self.admission.acquire().await
    }

    pub async fn render(&self, job: QuoteRenderJob) -> AppResult<RenderedQuote> {
        let format = match job.output_format {
            QuoteOutputFormat::WebpSticker { .. } => "webp",
            QuoteOutputFormat::BackdropPhoto { .. } => "img",
        };
        let span = info_span!(
            "quote.render",
            otel.kind = "internal",
            quotly.bubbles = job.messages.len(),
            quotly.output_format = format,
            quotly.style = job.style.as_db(),
            quotly.smart_crop = job.smart_crop,
            error.kind = field::Empty,
        );
        async {
            let result = self.render_in_worker(job).await;
            if let Err(err) = &result {
                record_span_error(err);
            }
            result
        }
        .instrument(span)
        .await
    }

    async fn render_in_worker(&self, job: QuoteRenderJob) -> AppResult<RenderedQuote> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| AppError::Render(format!("render semaphore closed: {err}")))?;

        let span = Span::current();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| render_sync(&job))
        })
        .await
        .map_err(|err| AppError::Render(format!("render worker panicked: {err}")))?
    }

    /// Render a 512x512 WebP badge sticker for a daily game winner inside the same bounded
    /// render worker semaphore as `/q`.
    pub async fn render_daily_badge(&self, input: DailyBadgeInput) -> AppResult<Vec<u8>> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| AppError::Render(format!("render semaphore closed: {err}")))?;
        let span = info_span!(
            "daily_badge.render",
            otel.kind = "internal",
            daily_game.kind = input.game_kind.as_db(),
            error.kind = field::Empty,
        );
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| render_daily_badge_sync(&input))
        })
        .await
        .map_err(|err| AppError::Render(format!("badge render worker panicked: {err}")))?
    }

    /// Render a compact dark-glass PNG stat card for `/me` inside the same bounded
    /// render worker semaphore as `/q`.
    #[cfg_attr(not(feature = "stats"), allow(dead_code))]
    pub async fn render_stat_card(&self, input: StatCardInput) -> AppResult<Vec<u8>> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|err| AppError::Render(format!("render semaphore closed: {err}")))?;
        let span = info_span!(
            "stat_card.render",
            otel.kind = "internal",
            error.kind = field::Empty,
        );
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            span.in_scope(|| render_stat_card_sync(&input))
        })
        .await
        .map_err(|err| AppError::Render(format!("stat card render worker panicked: {err}")))?
    }
}

#[cfg(feature = "renderer")]
pub fn render_stat_card_sync(input: &StatCardInput) -> AppResult<Vec<u8>> {
    let rgba = painter::paint_stat_card(input)?;
    encode::encode_png(&rgba)
}

#[cfg(feature = "renderer")]
pub fn render_daily_badge_sync(input: &DailyBadgeInput) -> AppResult<Vec<u8>> {
    let rgba = painter::paint_daily_badge(input)?;
    let (bytes, _, _) = encode::encode_webp_sticker(&rgba, true, input.avatar_rgba.is_some())?;
    Ok(bytes)
}

#[cfg(feature = "renderer")]
pub fn render_sync(job: &QuoteRenderJob) -> AppResult<RenderedQuote> {
    if job.messages.is_empty() {
        return Err(AppError::Render(
            "cannot render quote with 0 messages".to_owned(),
        ));
    }
    let rgba = painter::paint_quote(job)?;
    match job.output_format {
        QuoteOutputFormat::BackdropPhoto { .. } => {
            let (w, h) = (rgba.width(), rgba.height());
            let bytes = encode::encode_png(&rgba)?;
            Ok(RenderedQuote {
                bytes,
                width: w,
                height: h,
                format: job.output_format,
            })
        }
        QuoteOutputFormat::WebpSticker { exact_512_edge } => {
            let has_photo = job
                .messages
                .iter()
                .any(|m| m.media_rgba.is_some() || !m.album_media.is_empty());
            let (bytes, w, h) = encode::encode_webp_sticker(&rgba, exact_512_edge, has_photo)?;
            Ok(RenderedQuote {
                bytes,
                width: w,
                height: h,
                format: QuoteOutputFormat::WebpSticker { exact_512_edge },
            })
        }
    }
}
