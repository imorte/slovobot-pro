#[allow(unused_imports)]
use std::sync::Arc;

use chrono::{Duration, Utc};
use sqlx::PgPool;
use teloxide::net::Download;
use teloxide::payloads::{
    AnswerCallbackQuerySetters, EditMessageTextSetters, SendChatActionSetters, SendMessageSetters,
    SendPhotoSetters, SendStickerSetters,
};
use teloxide::prelude::*;
#[cfg(any(test, feature = "reputation"))]
use teloxide::types::Chat;
use teloxide::types::{
    ChatAction, ChatKind, ChatMemberKind, InlineKeyboardButton, InlineKeyboardButtonKind,
    InlineKeyboardMarkup, InputFile, LinkPreviewOptions, MessageEntity, MessageEntityKind,
    MessageId, ParseMode, PollType, ReplyParameters, ThreadId, UserId,
};
use tg_raw::payloads::setters::*;
use tg_raw::{BotApi10Ext, EphemeralMessageId, EphemeralMessageParameters};
use tracing::{debug, info, warn};
#[cfg(any(test, feature = "reputation"))]
use unicode_segmentation::UnicodeSegmentation;

use crate::bot::{AppBot, AppState};
use crate::db::archive;
use crate::error::AppResult;
use crate::features::reputation::RatingNotice;
use crate::features::text::escape_html;
use crate::observability::Metrics;
use crate::render::{PollOptionCard, QuoteEntity, QuoteEntityKind, QuoteSpecialCard};

pub use tg_raw::{build_telegram_http_client, telegram_http_client_builder};

/// Safe per-chunk ceiling (Telegram enforces 4096 UTF-16 code units for text messages).
pub(crate) const MAX_TELEGRAM_HTML_UTF16: usize = 3950;

mod cleanup;
mod delete_controls;
mod extract;
mod formatting;
mod media_auth;
mod notices;
mod rich;
#[cfg(test)]
mod tests;

pub use cleanup::*;
pub use delete_controls::*;
pub use extract::*;
pub use formatting::*;
pub use media_auth::*;
pub use notices::*;
pub use rich::*;
