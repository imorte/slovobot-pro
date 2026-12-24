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
pub(super) const MAX_TELEGRAM_HTML_UTF16: usize = 3950;
/// Default thresholds for collapsing long jokes into `<blockquote expandable>`.
pub const DEFAULT_EXPANDABLE_HTML_MAX_CHARS: usize = 800;
pub const DEFAULT_EXPANDABLE_HTML_MAX_LINES: usize = 15;
pub const INTERACTIVE_PANEL_MIN_CLEANUP_SECS: u64 = 120;
/// Default auto-cleanup TTL (7 minutes) for content replies to group commands.
pub const CONTENT_AUTO_CLEANUP_SECS: u64 = 420;
/// Auto-cleanup TTL (1 hour) for evening daily summary digests in group chats.
pub const DAILY_SUMMARY_AUTO_CLEANUP_SECS: u64 = 3600;
/// Delay (20 seconds) AFTER a bot reply is deleted before deleting the trigger command.
pub const TRIGGER_CLEANUP_DELAY_SECS: i32 = 20;
const EXPANDABLE_BLOCKQUOTE_OPEN: &str = "<blockquote expandable>";
const EXPANDABLE_BLOCKQUOTE_CLOSE: &str = "</blockquote>";
const EXPANDABLE_WRAPPER_UTF16: usize =
    EXPANDABLE_BLOCKQUOTE_OPEN.len() + EXPANDABLE_BLOCKQUOTE_CLOSE.len();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollapseThresholds {
    pub max_chars: usize,
    pub max_lines: usize,
}

impl Default for CollapseThresholds {
    fn default() -> Self {
        Self {
            max_chars: DEFAULT_EXPANDABLE_HTML_MAX_CHARS,
            max_lines: DEFAULT_EXPANDABLE_HTML_MAX_LINES,
        }
    }
}

/// Send an HTML text message preserving Telegram Forum `message_thread_id`,
/// splitting cleanly on line boundaries when exceeding Telegram's 4096-char limit,
/// and retrying without thread_id if Telegram rejects General topic thread_id == 1.
pub async fn send_html(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
) -> AppResult<Message> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_html_chunks(bot, metrics, chat_id, thread_id, reply_to, &chunks).await
}

/// Like [`send_html`] for long jokes:
/// collapses it into `<blockquote expandable>` above the thresholds and prepends
/// `<b>{title}:</b>` when the message does not already start with its own single-line
/// `<b>...</b>` heading. Short messages are sent unchanged without the title.
#[allow(clippy::too_many_arguments)]
pub async fn send_html_with_collapse_title(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    collapse_title: Option<&str>,
    thresholds: CollapseThresholds,
) -> AppResult<Message> {
    let chunks = format_telegram_html_chunks_with_thresholds(
        html,
        collapse_title,
        MAX_TELEGRAM_HTML_UTF16,
        thresholds,
    );
    send_html_chunks(bot, metrics, chat_id, thread_id, reply_to, &chunks).await
}

async fn send_html_chunks(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    chunks: &[String],
) -> AppResult<Message> {
    let mut last_msg = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        let r_to = if idx == 0 { reply_to } else { None };
        let msg = send_html_single(bot, metrics, chat_id, thread_id, r_to, chunk, true).await?;
        last_msg = Some(msg);
    }
    Ok(last_msg.expect("HTML splitting always yields at least 1 chunk"))
}

async fn send_html_single(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    allow_topic_fallback: bool,
) -> AppResult<Message> {
    send_html_single_with_markup(
        bot,
        metrics,
        chat_id,
        thread_id,
        reply_to,
        html,
        None,
        allow_topic_fallback,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_html_single_with_markup(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    reply_markup: Option<InlineKeyboardMarkup>,
    allow_topic_fallback: bool,
) -> AppResult<Message> {
    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };

    let build = |tid: Option<ThreadId>, kb: Option<InlineKeyboardMarkup>| {
        let mut req = bot
            .send_message(chat_id, html)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview.clone());
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        if let Some(r) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(r).allow_sending_without_reply());
        }
        if let Some(m) = kb {
            req = req.reply_markup(m);
        }
        req
    };

    let started = std::time::Instant::now();
    let result = match build(thread_id, reply_markup.clone()).await {
        Ok(m) => Ok(m),
        Err(err)
            if thread_id.is_some_and(|id| allow_topic_fallback || id.0.0 == 1)
                && is_thread_not_found(&err) =>
        {
            metrics.record_telegram_error(&err);
            debug!(error = %err, "retrying send_message without message_thread_id");
            Ok(build(None, reply_markup).await?)
        }
        Err(err) => Err(err.into()),
    };
    metrics.record_telegram_send_duration_ms(started.elapsed().as_millis() as u64);
    result
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventNotice {
    /// Single slot per chat+topic so rapid reputation votes replace previous notices.
    Reputation,
    ReputationRejected,
    Toxic,
    ToxicRejected,
    NoFuck,
    GifVote,
    StickerVote,
    DailyReg,
    Cooldown,
    Hint,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SlotPolicy {
    pub key: &'static str,
    pub ttl_cap_secs: Option<u64>,
    pub fixed_ttl_secs: Option<u64>,
    pub min_visible_secs: i32,
}

impl EventNotice {
    pub(crate) const fn policy(self) -> SlotPolicy {
        match self {
            Self::Reputation => SlotPolicy {
                key: "reputation",
                ttl_cap_secs: None,
                fixed_ttl_secs: None,
                min_visible_secs: 3,
            },
            Self::ReputationRejected => SlotPolicy {
                key: "reputation_rejected",
                ttl_cap_secs: Some(20),
                fixed_ttl_secs: None,
                min_visible_secs: 0,
            },
            Self::Toxic => SlotPolicy {
                key: "toxic",
                ttl_cap_secs: None,
                fixed_ttl_secs: Some(120),
                min_visible_secs: 0,
            },
            Self::ToxicRejected => SlotPolicy {
                key: "toxic_rejected",
                ttl_cap_secs: Some(20),
                fixed_ttl_secs: None,
                min_visible_secs: 0,
            },
            Self::NoFuck => SlotPolicy {
                key: "nomat_event",
                ttl_cap_secs: None,
                fixed_ttl_secs: Some(120),
                min_visible_secs: 0,
            },
            Self::GifVote => SlotPolicy {
                key: "gif_vote",
                ttl_cap_secs: None,
                fixed_ttl_secs: None,
                min_visible_secs: 0,
            },
            Self::StickerVote => SlotPolicy {
                key: "sticker_vote",
                ttl_cap_secs: None,
                fixed_ttl_secs: None,
                min_visible_secs: 0,
            },
            Self::DailyReg => SlotPolicy {
                key: "reg",
                ttl_cap_secs: None,
                fixed_ttl_secs: None,
                min_visible_secs: 0,
            },
            Self::Cooldown => SlotPolicy {
                key: "cooldown",
                ttl_cap_secs: Some(30),
                fixed_ttl_secs: None,
                min_visible_secs: 0,
            },
            Self::Hint => SlotPolicy {
                key: "hint",
                ttl_cap_secs: Some(30),
                fixed_ttl_secs: None,
                min_visible_secs: 4,
            },
        }
    }
}

/// Longest excerpt of the rated post quoted in a reputation notice.
#[cfg(any(test, feature = "reputation"))]
const RATING_QUOTE_MAX_GRAPHEMES: usize = 200;
#[cfg(any(test, feature = "reputation"))]
const RATING_QUOTE_MAX_LINES: usize = 4;

/// Quote the start of the rated post as plain text, without carrying over Telegram
/// entities or turning a username in the post into another notification, then link
/// to the post when Telegram can open it by URL. Media without a caption gets only
/// the link.
#[cfg(any(test, feature = "reputation"))]
pub(super) fn append_rating_context(
    html: &mut String,
    chat: &Chat,
    message_id: MessageId,
    text: Option<&str>,
) {
    if let Some(text) = text.map(str::trim).filter(|s| !s.is_empty()) {
        // Cut on grapheme boundaries before escaping so emoji and entities stay whole.
        let text = text.replace('@', "＠");
        let mut excerpt = String::new();
        let mut lines = 1;
        let mut cut = false;
        for (count, grapheme) in text.graphemes(true).enumerate() {
            let line_break = matches!(grapheme, "\n" | "\r\n");
            if count == RATING_QUOTE_MAX_GRAPHEMES
                || (line_break && lines == RATING_QUOTE_MAX_LINES)
            {
                cut = true;
                break;
            }
            lines += usize::from(line_break);
            excerpt.push_str(grapheme);
        }
        html.push_str("\n<blockquote>");
        html.push_str(&escape_html(excerpt.trim_end()));
        if cut {
            html.push('…');
        }
        html.push_str("</blockquote>");
    }
    if message_id.0 > 0
        && chat.is_supergroup()
        && let Some(url) = Message::url_of(chat.id, chat.username(), message_id)
    {
        html.push_str(&format!(
            "\n<a href=\"{}\">к сообщению</a>",
            escape_html(url.as_str())
        ));
    }
}

pub async fn schedule_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
) -> AppResult<bool> {
    if ttl.is_zero() || message_id.0 <= 0 {
        return Ok(false);
    }
    upsert_message_cleanup(bot, state, chat_id, message_id, ttl, None, 1).await
}

pub async fn schedule_linked_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
    trigger_message_id: Option<MessageId>,
    group_root_id: Option<MessageId>,
) -> AppResult<bool> {
    if ttl.is_zero() || message_id.0 <= 0 {
        return Ok(false);
    }
    let trigger_id = trigger_message_id.filter(|id| id.0 > 0);
    let root_id = group_root_id.filter(|id| id.0 > 0).or(trigger_id);
    let scheduled = sqlx::query(
        "INSERT INTO bot_event_notice_deletions
             (chat_id, message_id, next_attempt_at, expires_at, trigger_message_id, group_root_id, trigger_delay_secs)
         VALUES ($1, $2, NOW() + make_interval(secs => $3), NOW() + INTERVAL '48 hours', $4, $5, $6)
         ON CONFLICT (chat_id, message_id) DO UPDATE SET
             next_attempt_at = EXCLUDED.next_attempt_at,
             expires_at = EXCLUDED.expires_at,
             trigger_message_id = COALESCE(EXCLUDED.trigger_message_id, bot_event_notice_deletions.trigger_message_id),
             group_root_id = COALESCE(EXCLUDED.group_root_id, bot_event_notice_deletions.group_root_id),
             trigger_delay_secs = EXCLUDED.trigger_delay_secs
         WHERE NOT bot_event_notice_deletions.deleting",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .bind(ttl.as_secs_f64())
    .bind(trigger_id.map(|m| m.0))
    .bind(root_id.map(|m| m.0))
    .bind(TRIGGER_CLEANUP_DELAY_SECS)
    .execute(state.db.pool())
    .await?
    .rows_affected()
        != 0;

    if scheduled {
        spawn_message_cleanup(bot, state, chat_id, message_id, ttl);
    }
    Ok(scheduled)
}

/// Schedules a content reply (and its trigger command +20s after deletion) for 7-minute cleanup
/// in group chats when auto-cleanup is enabled for the chat.
pub async fn schedule_content_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    trigger_message_id: Option<MessageId>,
    group_root_id: Option<MessageId>,
) -> AppResult<bool> {
    schedule_content_message_cleanup_with_ttl(
        bot,
        state,
        chat_id,
        message_id,
        trigger_message_id,
        group_root_id,
        std::time::Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS),
    )
    .await
}

/// Schedules a content reply for cleanup with a custom TTL (respecting chat `auto_cleanup_secs == 0`).
pub async fn schedule_content_message_cleanup_with_ttl(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    trigger_message_id: Option<MessageId>,
    group_root_id: Option<MessageId>,
    ttl: std::time::Duration,
) -> AppResult<bool> {
    if chat_id.0 >= 0 || message_id.0 <= 0 {
        return Ok(false);
    }
    let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
    if seconds == 0 {
        return Ok(false);
    }
    schedule_linked_message_cleanup(
        bot,
        state,
        chat_id,
        message_id,
        ttl,
        trigger_message_id,
        group_root_id.or(trigger_message_id).or(Some(message_id)),
    )
    .await
}

pub async fn schedule_trigger_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    bot_msg_id: Option<MessageId>,
    trigger_msg_id: Option<MessageId>,
    ttl: std::time::Duration,
) -> AppResult<bool> {
    let Some(msg_id) = trigger_msg_id else {
        return Ok(false);
    };
    if chat_id.0 >= 0 || ttl.is_zero() || msg_id.0 <= 0 {
        return Ok(false);
    }
    if !state
        .chat_settings()
        .delete_trigger_commands(chat_id.0)
        .await?
    {
        return Ok(false);
    }
    let scheduled = upsert_message_cleanup(bot, state, chat_id, msg_id, ttl, None, 1).await?;
    if scheduled && let Some(bm) = bot_msg_id {
        state.outbound.paired_triggers.insert((chat_id, bm), msg_id);
    }
    Ok(scheduled)
}

pub fn interactive_panel_cleanup_ttl(auto_cleanup_secs: u64) -> std::time::Duration {
    if auto_cleanup_secs == 0 {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_secs(auto_cleanup_secs.max(INTERACTIVE_PANEL_MIN_CLEANUP_SECS))
    }
}

pub(super) async fn schedule_interactive_panel_cleanup(
    bot: &AppBot,
    state: &AppState,
    message: &Message,
) -> AppResult<()> {
    if message.chat.is_group() || message.chat.is_supergroup() {
        let seconds = state
            .chat_settings()
            .auto_cleanup_secs(message.chat.id.0)
            .await?;
        schedule_message_cleanup(
            bot,
            state,
            message.chat.id,
            message.id,
            interactive_panel_cleanup_ttl(seconds),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn refresh_interactive_panel_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
) -> AppResult<bool> {
    if chat_id.0 >= 0 {
        return Ok(true);
    }
    let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
    let ttl = interactive_panel_cleanup_ttl(seconds);
    if ttl.is_zero() {
        cancel_message_cleanup(state, chat_id, message_id).await
    } else {
        schedule_message_cleanup(bot, state, chat_id, message_id, ttl).await
    }
}

pub(crate) async fn cancel_message_cleanup(
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
) -> AppResult<bool> {
    if message_id.0 <= 0 {
        return Ok(false);
    }
    // Fast-path prefilter so ordinary replies/reactions on non-queued messages avoid recursive CTE.
    let maybe_queued: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM bot_event_notice_deletions
             WHERE chat_id = $1
               AND (message_id = $2 OR trigger_message_id = $2 OR group_root_id = $2)
         )",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .fetch_one(state.db.pool())
    .await?;

    if !maybe_queued {
        cancel_cleanup_timer(state, chat_id, message_id);
        if let Some((_, trigger_id)) = state
            .outbound
            .paired_triggers
            .remove(&(chat_id, message_id))
        {
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(trigger_id.0)
            .execute(state.db.pool())
            .await;
            cancel_cleanup_timer(state, chat_id, trigger_id);
        }
        return Ok(true);
    }

    // Mark in-flight (`deleting = TRUE`) rows as cancelled so they never arm trigger cleanup
    // after finishing, and delete all non-deleting rows in the same linked group atomically.
    let cancelled_ids: Vec<i32> = sqlx::query_scalar(
        "WITH RECURSIVE links AS (
             SELECT message_id, trigger_message_id, group_root_id
             FROM bot_event_notice_deletions
             WHERE chat_id = $1
               AND (message_id = $2 OR trigger_message_id = $2 OR group_root_id = $2)
           UNION
             SELECT d.message_id, d.trigger_message_id, d.group_root_id
             FROM bot_event_notice_deletions d
             JOIN links l
               ON d.group_root_id = l.group_root_id
               OR d.trigger_message_id = l.trigger_message_id
               OR d.trigger_message_id = l.message_id
               OR d.trigger_message_id = l.group_root_id
               OR d.message_id = l.trigger_message_id
               OR d.message_id = l.group_root_id
             WHERE d.chat_id = $1
         ),
         marked_inflight AS (
             UPDATE bot_event_notice_deletions d
             SET cancelled = TRUE
             FROM (SELECT DISTINCT message_id FROM links) v
             WHERE d.chat_id = $1
               AND d.message_id = v.message_id
               AND d.deleting
         )
         DELETE FROM bot_event_notice_deletions d
         USING (SELECT DISTINCT message_id FROM links) v
         WHERE d.chat_id = $1
           AND d.message_id = v.message_id
           AND NOT d.deleting
         RETURNING d.message_id",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .fetch_all(state.db.pool())
    .await?;

    let cancelled = if !cancelled_ids.is_empty() {
        true
    } else {
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM bot_event_notice_deletions
                 WHERE chat_id = $1 AND message_id = $2
             )",
        )
        .bind(chat_id.0)
        .bind(message_id.0)
        .fetch_one(state.db.pool())
        .await?
    };

    for mid in cancelled_ids {
        let mid = MessageId(mid);
        cancel_cleanup_timer(state, chat_id, mid);
        if let Some((_, trigger_id)) = state.outbound.paired_triggers.remove(&(chat_id, mid)) {
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(trigger_id.0)
            .execute(state.db.pool())
            .await;
            cancel_cleanup_timer(state, chat_id, trigger_id);
        }
    }
    if cancelled {
        state.metrics.record_cleanup_cancelled();
        cancel_cleanup_timer(state, chat_id, message_id);
        if let Some((_, trigger_id)) = state
            .outbound
            .paired_triggers
            .remove(&(chat_id, message_id))
        {
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(trigger_id.0)
            .execute(state.db.pool())
            .await;
            cancel_cleanup_timer(state, chat_id, trigger_id);
        }
    }
    Ok(cancelled)
}

fn cancel_cleanup_timer(state: &AppState, chat_id: ChatId, message_id: MessageId) {
    if let Some((_, timer)) = state.outbound.cleanup_timers.remove(&(chat_id, message_id)) {
        timer.cancel();
    }
}

pub(super) async fn refresh_notice_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: i32,
    message_id: MessageId,
    kind: &str,
) -> AppResult<bool> {
    let thread_id = thread_id.max(1);
    let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
    let ttl = interactive_panel_cleanup_ttl(seconds);
    if !ttl.is_zero() {
        return upsert_message_cleanup(bot, state, chat_id, message_id, ttl, Some(kind), thread_id)
            .await;
    }

    // A chat can turn cleanup off while this panel still has an earlier deadline.
    let active = sqlx::query_scalar(
        "WITH active AS (
             SELECT 1 FROM bot_event_notices
             WHERE chat_id = $1 AND thread_id = $4 AND kind = $3 AND message_id = $2 FOR UPDATE
         ), cancelled AS (
             DELETE FROM bot_event_notice_deletions
             WHERE chat_id = $1 AND message_id = $2 AND NOT deleting AND EXISTS (SELECT 1 FROM active)
             RETURNING 1
         )
         SELECT EXISTS (SELECT 1 FROM active) AND (
             EXISTS (SELECT 1 FROM cancelled) OR NOT EXISTS (
                 SELECT 1 FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2
             )
         )",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .bind(kind)
    .bind(thread_id)
    .fetch_one(state.db.pool())
    .await?;
    if active {
        cancel_cleanup_timer(state, chat_id, message_id);
    }
    Ok(active)
}

async fn upsert_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
    kind: Option<&str>,
    thread_id: i32,
) -> AppResult<bool> {
    let scheduled = sqlx::query(
        "WITH active AS (
             SELECT 1 FROM bot_event_notices
             WHERE chat_id = $1 AND thread_id = $5 AND kind = $4 AND message_id = $2 FOR UPDATE
         )
         INSERT INTO bot_event_notice_deletions (chat_id, message_id, next_attempt_at, expires_at)
         SELECT $1, $2, NOW() + make_interval(secs => $3), NOW() + INTERVAL '48 hours'
         WHERE $4::TEXT IS NULL OR EXISTS (SELECT 1 FROM active)
         ON CONFLICT (chat_id, message_id) DO UPDATE SET
             next_attempt_at = EXCLUDED.next_attempt_at, expires_at = EXCLUDED.expires_at
         WHERE NOT bot_event_notice_deletions.deleting",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .bind(ttl.as_secs_f64())
    .bind(kind)
    .bind(thread_id.max(1))
    .execute(state.db.pool())
    .await?
    .rows_affected()
        != 0;

    if scheduled {
        spawn_message_cleanup(bot, state, chat_id, message_id, ttl);
    }
    Ok(scheduled)
}

pub(super) fn spawn_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
) {
    let key = (chat_id, message_id);
    let timer = Arc::new(state.shutdown.child_token());
    if let Some(previous) = state
        .outbound
        .cleanup_timers
        .insert(key, Arc::clone(&timer))
    {
        previous.cancel();
    }
    let bot = bot.clone();
    let state = state.clone();
    state.tasks.clone().spawn(async move {
        tokio::select! {
            biased;
            () = timer.cancelled() => {}
            () = tokio::time::sleep(ttl) => {
                if let Err(err) = delete_due_event_notices_with_state(&bot, &state, Some(chat_id), Some(message_id)).await {
                    warn!(chat_id = chat_id.0, error_kind = err.kind_str(), "scheduled bot message cleanup failed");
                }
                state.outbound.paired_triggers.remove(&key);
            }
        }
        state.outbound.cleanup_timers.remove_if(&key, |_, current| Arc::ptr_eq(current, &timer));
    });
}

pub async fn schedule_chat_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    message: &Message,
) -> AppResult<()> {
    if message.chat.is_group() || message.chat.is_supergroup() {
        let seconds = state
            .chat_settings()
            .auto_cleanup_secs(message.chat.id.0)
            .await?;
        schedule_message_cleanup(
            bot,
            state,
            message.chat.id,
            message.id,
            std::time::Duration::from_secs(seconds),
        )
        .await?;
    }
    Ok(())
}

pub async fn send_ephemeral_html(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    html: &str,
) -> AppResult<()> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_ephemeral_html_chunks_inner(bot, state, chat_id, thread_id, reply_to, &chunks, true).await
}

/// Sends an ephemeral HTML reply without ever scheduling `reply_to` for trigger-command deletion
/// (used when replying to the bot's own content, such as a `/q` quote sticker).
pub async fn send_ephemeral_html_keep_parent(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    html: &str,
) -> AppResult<()> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_ephemeral_html_chunks_inner(bot, state, chat_id, thread_id, reply_to, &chunks, false).await
}

pub(super) async fn send_ephemeral_html_chunks(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    chunks: &[String],
) -> AppResult<()> {
    send_ephemeral_html_chunks_inner(bot, state, chat_id, thread_id, reply_to, chunks, true).await
}

/// Sends an HTML reply to a group command and schedules it (plus the trigger command +20s after deletion)
/// for 7-minute auto-cleanup unless a user interacts with it.
pub async fn send_content_html(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    html: &str,
) -> AppResult<Message> {
    send_content_html_with_ttl(
        bot,
        state,
        chat_id,
        thread_id,
        reply_to,
        html,
        std::time::Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS),
    )
    .await
}

/// Like [`send_content_html`], but uses a custom auto-cleanup TTL (e.g. 1 hour for evening daily summaries).
pub async fn send_content_html_with_ttl(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    html: &str,
    ttl: std::time::Duration,
) -> AppResult<Message> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_content_html_chunks_inner(
        bot, state, chat_id, thread_id, reply_to, reply_to, &chunks, ttl, None,
    )
    .await
}

/// Sends `html` like `send_content_html` but attaches `custom_markup` to the last chunk.
pub async fn send_content_html_with_optional_markup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    html: &str,
    custom_markup: Option<InlineKeyboardMarkup>,
) -> AppResult<Message> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_content_html_chunks_inner(
        bot,
        state,
        chat_id,
        thread_id,
        reply_to,
        reply_to,
        &chunks,
        std::time::Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS),
        custom_markup,
    )
    .await
}

/// Sends an HTML reply to a non-command group message (e.g. a taboo violation notice) and schedules
/// only the bot's reply for 7-minute auto-cleanup, never deleting `reply_to`.
pub async fn send_content_html_keep_parent(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    html: &str,
) -> AppResult<Message> {
    let chunks = split_telegram_html(html, MAX_TELEGRAM_HTML_UTF16);
    send_content_html_chunks_inner(
        bot,
        state,
        chat_id,
        thread_id,
        reply_to,
        None,
        &chunks,
        std::time::Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS),
        None,
    )
    .await
}

/// Sends HTML chunks for a group message and schedules all chunks
/// (plus the trigger command +20s after deletion) for 7-minute auto-cleanup unless interacted with.
pub(super) async fn send_content_html_chunks(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    chunks: &[String],
) -> AppResult<Message> {
    send_content_html_chunks_inner(
        bot,
        state,
        chat_id,
        thread_id,
        reply_to,
        reply_to,
        chunks,
        std::time::Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS),
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn send_content_html_chunks_inner(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    trigger_message_id: Option<MessageId>,
    chunks: &[String],
    ttl: std::time::Duration,
    custom_markup: Option<InlineKeyboardMarkup>,
) -> AppResult<Message> {
    let mut group_root = trigger_message_id;
    let mut last_msg = None;
    let mut sent_ids = Vec::with_capacity(chunks.len());
    let owner_uid = lookup_command_owner(state, chat_id, trigger_message_id);
    let attach_delete = chat_id.0 < 0 && trigger_message_id.is_some();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == chunks.len();
        let markup = if is_last {
            match &custom_markup {
                Some(cm) => Some(cm.clone()),
                None if attach_delete => Some(delete_button_markup(owner_uid.unwrap_or(0), None)),
                None => None,
            }
        } else {
            None
        };
        let sent = send_html_single_with_markup(
            bot,
            &state.metrics,
            chat_id,
            thread_id,
            if idx == 0 { reply_to } else { None },
            chunk,
            markup,
            true,
        )
        .await?;
        if sent.chat.is_group() || sent.chat.is_supergroup() {
            sent_ids.push(sent.id.0);
            record_bot_message_owner(state, chat_id, sent.id, owner_uid);
            record_bot_message_trigger(state, chat_id, sent.id, trigger_message_id);
            let root = group_root.get_or_insert(sent.id);
            if let Err(err) = schedule_content_message_cleanup_with_ttl(
                bot,
                state,
                chat_id,
                sent.id,
                trigger_message_id,
                Some(*root),
                ttl,
            )
            .await
            {
                warn!(
                    chat_id = chat_id.0,
                    error_kind = err.kind_str(),
                    "could not schedule content bot message cleanup"
                );
            }
        }
        last_msg = Some(sent);
    }
    if sent_ids.len() > 1 {
        record_bot_reply_group(state, chat_id, &sent_ids);
    }
    let last = last_msg.expect("HTML splitting always yields at least 1 chunk");
    crate::bot::mark_active_command_delivered(&state.metrics);
    Ok(last)
}

async fn send_ephemeral_html_chunks_inner(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    chunks: &[String],
    cleanup_reply_to_trigger: bool,
) -> AppResult<()> {
    let mut group_root = if cleanup_reply_to_trigger {
        reply_to
    } else {
        None
    };
    let trigger_id = if cleanup_reply_to_trigger {
        reply_to
    } else {
        None
    };
    let seconds = if chat_id.0 < 0 {
        state
            .chat_settings()
            .auto_cleanup_secs(chat_id.0)
            .await
            .unwrap_or(0)
    } else {
        0
    };
    for (idx, chunk) in chunks.iter().enumerate() {
        let sent = send_html_single(
            bot,
            &state.metrics,
            chat_id,
            thread_id,
            if idx == 0 { reply_to } else { None },
            chunk,
            true,
        )
        .await?;
        if seconds > 0 && (sent.chat.is_group() || sent.chat.is_supergroup()) {
            let root = group_root.get_or_insert(sent.id);
            if let Err(err) = schedule_linked_message_cleanup(
                bot,
                state,
                chat_id,
                sent.id,
                std::time::Duration::from_secs(seconds),
                trigger_id,
                Some(*root),
            )
            .await
            {
                warn!(
                    chat_id = chat_id.0,
                    error_kind = err.kind_str(),
                    "could not schedule linked bot message cleanup"
                );
            }
        }
    }
    crate::bot::mark_active_command_delivered(&state.metrics);
    Ok(())
}

pub async fn send_event_notice(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: impl Into<Option<MessageId>>,
    kind: EventNotice,
    text: &str,
) -> AppResult<()> {
    let sent = send_html_single(
        bot,
        &state.metrics,
        chat_id,
        thread_id,
        reply_to.into(),
        text,
        false,
    )
    .await?;
    let policy = kind.policy();
    if sent.chat.is_group() || sent.chat.is_supergroup() {
        let chat_secs = state
            .chat_settings()
            .auto_cleanup_secs(chat_id.0)
            .await
            .unwrap_or(0);
        let ttl_secs = if chat_secs > 0 {
            if let Some(fixed) = policy.fixed_ttl_secs {
                Some(fixed)
            } else {
                Some(
                    policy
                        .ttl_cap_secs
                        .map_or(chat_secs, |cap| chat_secs.min(cap)),
                )
            }
        } else {
            None
        };
        if let Some(secs) = ttl_secs
            && let Err(err) = schedule_message_cleanup(
                bot,
                state,
                chat_id,
                sent.id,
                std::time::Duration::from_secs(secs),
            )
            .await
        {
            warn!(
                chat_id = chat_id.0,
                error_kind = err.kind_str(),
                "could not schedule bot notice cleanup"
            );
        }
        replace_slot_message(
            bot,
            state,
            chat_id,
            sent.thread_id,
            thread_id,
            policy.key,
            sent.id,
            policy.min_visible_secs,
        )
        .await?;
    }
    Ok(())
}

/// State of a single in-memory aggregating notice slot per `(chat_id, norm_thread_id, slot_key)`.
#[derive(Debug, Clone)]
pub struct AggregatedSlotState {
    pub message_id: i32,
    pub started_at: std::time::Instant,
    pub blocks: Vec<NoticeBlock>,
}

/// One entry of an aggregated notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeBlock {
    Line(String),
    Rating(RatingNotice),
}

impl From<String> for NoticeBlock {
    fn from(line: String) -> Self {
        Self::Line(line)
    }
}

/// Append `block` as the newest entry. A repeated line moves to the end, and votes for a
/// message that is already listed join its block.
fn push_notice_block(blocks: &mut Vec<NoticeBlock>, mut block: NoticeBlock, max_lines: usize) {
    let existing = blocks.iter().position(|old| match (old, &block) {
        (NoticeBlock::Rating(old), NoticeBlock::Rating(new)) => old.rated_id == new.rated_id,
        (old, new) => old == new,
    });
    if let Some(pos) = existing
        && let NoticeBlock::Rating(old) = blocks.remove(pos)
        && let NoticeBlock::Rating(new) = &mut block
    {
        new.votes.splice(0..0, old.votes);
        // A reaction has no post text when the chat does not archive messages.
        if !new.context_html.contains("<blockquote>") {
            new.context_html = old.context_html;
        }
    }
    blocks.push(block);
    let excess = blocks.len().saturating_sub(max_lines);
    blocks.drain(..excess);
}

fn format_aggregated_slot_html(blocks: &[NoticeBlock], footer: Option<&str>) -> String {
    let mut html = blocks
        .iter()
        .map(|block| match block {
            NoticeBlock::Line(line) => line.clone(),
            NoticeBlock::Rating(notice) => notice.to_html(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(footer) = footer
        && !footer.is_empty()
    {
        html.push('\n');
        html.push_str(footer);
    }
    html
}

/// Sends a single-slot notice or edits the existing fresh slot message in place to aggregate
/// bursts of fast events (such as `/reg` bursts or concurrent reputation votes) into one message.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_or_edit_aggregated_notice(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    trigger_msg_id: Option<MessageId>,
    kind: EventNotice,
    block: NoticeBlock,
    footer: Option<&str>,
    window_secs: u64,
    max_lines: usize,
    max_id_gap: i32,
    delete_trigger_after_secs: Option<u64>,
) -> AppResult<()> {
    let policy = kind.policy();
    let max_lines = max_lines.max(1);
    let norm_thread = thread_id.map_or(1, |t| t.0.0).max(1);
    let key = (chat_id.0, norm_thread, policy.key);

    let edit_candidate: Option<(i32, String)> = {
        let mut candidate = None;
        if let Some(mut entry) = state.aggregated_slots.get_mut(&key) {
            let fresh = entry.started_at.elapsed().as_secs() < window_secs;
            let near = trigger_msg_id
                .is_none_or(|tid| tid.0.abs_diff(entry.message_id) <= max_id_gap.unsigned_abs());
            if fresh && near {
                push_notice_block(&mut entry.blocks, block.clone(), max_lines);
                candidate = Some((
                    entry.message_id,
                    format_aggregated_slot_html(&entry.blocks, footer),
                ));
            }
        }
        candidate
    };

    let chat_secs = state
        .chat_settings()
        .auto_cleanup_secs(chat_id.0)
        .await
        .unwrap_or(0);
    let ttl_secs = if let Some(fixed) = policy.fixed_ttl_secs {
        Some(fixed)
    } else if chat_secs > 0 {
        Some(
            policy
                .ttl_cap_secs
                .map_or(chat_secs, |cap| chat_secs.min(cap)),
        )
    } else {
        None
    };

    let mut handled_via_edit = false;
    let mut final_msg_id = None;
    if let Some((msg_id, html)) = edit_candidate {
        let no_preview = LinkPreviewOptions {
            is_disabled: true,
            url: None,
            prefer_small_media: false,
            prefer_large_media: false,
            show_above_text: false,
        };
        match bot
            .edit_message_text(chat_id, MessageId(msg_id), &html)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview)
            .await
        {
            Ok(_) | Err(teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)) => {
                if let Some(secs) = ttl_secs {
                    let _ = schedule_message_cleanup(
                        bot,
                        state,
                        chat_id,
                        MessageId(msg_id),
                        std::time::Duration::from_secs(secs),
                    )
                    .await;
                }
                handled_via_edit = true;
                final_msg_id = Some(MessageId(msg_id));
            }
            Err(_) => {
                state.aggregated_slots.remove(&key);
            }
        }
    }

    if !handled_via_edit {
        let blocks = vec![block];
        let html = format_aggregated_slot_html(&blocks, footer);
        let sent =
            send_html_single(bot, &state.metrics, chat_id, thread_id, None, &html, false).await?;
        if sent.chat.is_group() || sent.chat.is_supergroup() {
            if let Some(secs) = ttl_secs
                && let Err(err) = schedule_message_cleanup(
                    bot,
                    state,
                    chat_id,
                    sent.id,
                    std::time::Duration::from_secs(secs),
                )
                .await
            {
                warn!(
                    chat_id = chat_id.0,
                    error_kind = err.kind_str(),
                    "could not schedule aggregated notice cleanup"
                );
            }
            replace_slot_message(
                bot,
                state,
                chat_id,
                sent.thread_id,
                thread_id,
                policy.key,
                sent.id,
                policy.min_visible_secs,
            )
            .await?;
            let actual_thread = sent.thread_id.map_or(1, |t| t.0.0).max(1);
            state.aggregated_slots.insert(
                (chat_id.0, actual_thread, policy.key),
                AggregatedSlotState {
                    message_id: sent.id.0,
                    started_at: std::time::Instant::now(),
                    blocks,
                },
            );
        }
        final_msg_id = Some(sent.id);
    }

    if let (Some(delay_secs), Some(tid)) = (delete_trigger_after_secs, trigger_msg_id)
        && final_msg_id != Some(tid)
        && chat_id.0 < 0
        && state
            .chat_settings()
            .delete_trigger_commands(chat_id.0)
            .await
            .unwrap_or(false)
    {
        let _ = schedule_message_cleanup(
            bot,
            state,
            chat_id,
            tid,
            std::time::Duration::from_secs(delay_secs),
        )
        .await;
    }

    Ok(())
}

/// Registers `message_id` in single-slot `(chat_id, thread_id, slot_key)` and schedules
/// immediate or `min_visible_secs`-delayed deletion of the previous message in that slot.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn replace_slot_message(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    sent_thread_id: Option<ThreadId>,
    expected_thread_id: Option<ThreadId>,
    slot_key: &str,
    message_id: MessageId,
    min_visible_secs: i32,
) -> AppResult<()> {
    let actual_thread = sent_thread_id.map_or(1, |id| id.0.0);
    if message_id.0 <= 0
        || expected_thread_id.is_some_and(|id| id.0.0 > 1 && id.0.0 != actual_thread)
    {
        return Ok(());
    }
    if let Some((previous, delay_secs)) = replace_event_notice(
        state.db.pool(),
        chat_id,
        actual_thread.max(1),
        slot_key,
        message_id,
        min_visible_secs,
    )
    .await?
    {
        if delay_secs <= 0 {
            if let Err(err) =
                delete_due_event_notices_with_state(bot, state, Some(chat_id), Some(previous)).await
            {
                warn!(
                    chat_id = chat_id.0,
                    error_kind = err.kind_str(),
                    "deferred cleanup of older bot notice failed"
                );
            }
        } else {
            spawn_message_cleanup(
                bot,
                state,
                chat_id,
                previous,
                std::time::Duration::from_secs(delay_secs as u64),
            );
        }
    }
    Ok(())
}

pub(super) async fn replace_event_notice(
    pool: &PgPool,
    chat_id: ChatId,
    thread_id: i32,
    kind: &str,
    message_id: MessageId,
    min_visible_secs: i32,
) -> AppResult<Option<(MessageId, i64)>> {
    // Keep the newest ID even if two send requests return in reverse order.
    let previous = sqlx::query_as::<_, (i32, i64)>(
        "WITH previous AS (
             INSERT INTO bot_event_notices AS n (chat_id, thread_id, kind, message_id)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (chat_id, thread_id, kind) DO UPDATE SET
                 message_id = GREATEST(n.message_id, EXCLUDED.message_id),
                 sent_at = CASE WHEN n.message_id < EXCLUDED.message_id THEN EXCLUDED.sent_at ELSE n.sent_at END
             RETURNING OLD.message_id AS id, OLD.sent_at
         )
         INSERT INTO bot_event_notice_deletions (chat_id, message_id, expires_at, next_attempt_at)
         SELECT $1,
                LEAST(id, $4),
                (CASE WHEN id < $4 THEN sent_at ELSE NOW() END) + INTERVAL '48 hours',
                CASE
                    WHEN $5 > 0 THEN GREATEST(NOW(), (CASE WHEN id < $4 THEN sent_at ELSE NOW() END) + make_interval(secs => $5))
                    ELSE NOW()
                END
         FROM previous WHERE id <> $4
           AND (id > $4 OR sent_at > NOW() - INTERVAL '48 hours')
         ON CONFLICT (chat_id, message_id) DO UPDATE SET
             next_attempt_at = LEAST(bot_event_notice_deletions.next_attempt_at, EXCLUDED.next_attempt_at)
         WHERE NOT bot_event_notice_deletions.deleting
         RETURNING message_id,
                   GREATEST(0, CEIL(EXTRACT(EPOCH FROM (next_attempt_at - NOW()))))::bigint",
    )
    .bind(chat_id.0)
    .bind(thread_id)
    .bind(kind)
    .bind(message_id.0)
    .bind(f64::from(min_visible_secs.max(0)))
    .fetch_optional(pool)
    .await?;
    Ok(previous.map(|(id, delay)| (MessageId(id), delay)))
}

pub async fn delete_event_notices(
    bot: &AppBot,
    metrics: &Metrics,
    pool: &PgPool,
    chat: Option<ChatId>,
) -> AppResult<()> {
    let (_, migrated_chats) =
        delete_due_event_notices_inner(bot, metrics, pool, chat, None).await?;
    for (old_chat_id, new_chat_id) in migrated_chats {
        info!(
            old_chat_id,
            new_chat_id, "stale notice cleanup hit MigrateToChatId (no AppState available)"
        );
    }
    Ok(())
}

async fn delete_due_event_notices_with_state(
    bot: &AppBot,
    state: &AppState,
    chat: Option<ChatId>,
    message: Option<MessageId>,
) -> AppResult<()> {
    let (armed_triggers, mut migrated_chats) =
        delete_due_event_notices_inner(bot, &state.metrics, state.db.pool(), chat, message).await?;
    for (chat_id, trigger_id, delay_secs) in armed_triggers {
        let delay = std::time::Duration::from_secs(u64::try_from(delay_secs.max(0)).unwrap_or(0));
        spawn_message_cleanup(bot, state, chat_id, trigger_id, delay);
    }
    migrated_chats.sort_unstable();
    migrated_chats.dedup();
    for (old_chat_id, new_chat_id) in migrated_chats {
        info!(
            old_chat_id,
            new_chat_id, "notice cleanup hit MigrateToChatId; migrating chat state"
        );
        if let Err(err) =
            crate::bot::handlers::handle_chat_migration(state, old_chat_id, new_chat_id).await
        {
            warn!(
                old_chat_id,
                new_chat_id,
                error = %err,
                "handle_chat_migration failed after notice cleanup"
            );
        }
    }
    Ok(())
}

async fn arm_trigger_command_cleanup(
    pool: &PgPool,
    chat_id: ChatId,
    trigger_message_id: MessageId,
    trigger_delay_secs: i32,
) -> AppResult<bool> {
    if chat_id.0 >= 0 || trigger_message_id.0 <= 0 {
        return Ok(false);
    }
    let enabled: Option<bool> =
        sqlx::query_scalar("SELECT delete_trigger_commands FROM chats WHERE chat_id = $1")
            .bind(chat_id.0)
            .fetch_optional(pool)
            .await?;
    if !enabled.unwrap_or(false) {
        return Ok(false);
    }
    let delay = trigger_delay_secs.max(0);
    let inserted = sqlx::query(
        "INSERT INTO bot_event_notice_deletions
             (chat_id, message_id, next_attempt_at, expires_at, trigger_message_id, group_root_id, trigger_delay_secs, cancelled)
         VALUES ($1, $2, NOW() + make_interval(secs => $3), NOW() + INTERVAL '48 hours', NULL, NULL, 0, FALSE)
         ON CONFLICT (chat_id, message_id) DO UPDATE SET
             next_attempt_at = GREATEST(bot_event_notice_deletions.next_attempt_at, EXCLUDED.next_attempt_at),
             expires_at = EXCLUDED.expires_at
         WHERE NOT bot_event_notice_deletions.deleting AND NOT bot_event_notice_deletions.cancelled",
    )
    .bind(chat_id.0)
    .bind(trigger_message_id.0)
    .bind(f64::from(delay))
    .execute(pool)
    .await?
    .rows_affected()
        != 0;
    Ok(inserted)
}

async fn delete_due_event_notices_inner(
    bot: &AppBot,
    metrics: &Metrics,
    pool: &PgPool,
    chat: Option<ChatId>,
    message: Option<MessageId>,
) -> AppResult<(Vec<(ChatId, MessageId, i32)>, Vec<(i64, i64)>)> {
    let mut armed_triggers = Vec::new();
    let mut migrated_chats = Vec::new();
    let chat_id = chat.map(|id| id.0);
    if chat_id.is_none() {
        sqlx::query("DELETE FROM bot_event_notice_deletions WHERE expires_at <= NOW()")
            .execute(pool)
            .await?;
    }
    let pending = sqlx::query_as::<_, (i64, i32, chrono::DateTime<Utc>)>(
        "WITH due AS (
             SELECT chat_id, message_id FROM bot_event_notice_deletions
             WHERE next_attempt_at <= NOW() AND expires_at > NOW() AND NOT cancelled
               AND ($1::BIGINT IS NULL OR chat_id = $1)
               AND ($3::INTEGER IS NULL OR message_id = $3)
             ORDER BY next_attempt_at LIMIT $2 FOR UPDATE SKIP LOCKED
         )
         UPDATE bot_event_notice_deletions d SET next_attempt_at = NOW() + INTERVAL '5 minutes', deleting = TRUE
         FROM due WHERE (d.chat_id, d.message_id) = (due.chat_id, due.message_id)
         RETURNING d.chat_id, d.message_id, d.next_attempt_at",
    )
    .bind(chat_id)
    .bind(if chat_id.is_some() { 1_i64 } else { 10 })
    .bind(message.map(|id| id.0))
    .fetch_all(pool)
    .await?;
    for (chat_id, message_id, claimed_until) in pending {
        let deleted = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            bot.delete_message(ChatId(chat_id), MessageId(message_id)),
        )
        .await;
        match deleted {
            Ok(
                Ok(_)
                | Err(teloxide::RequestError::MigrateToChatId(_))
                | Err(teloxide::RequestError::Api(
                    teloxide::ApiError::MessageToDeleteNotFound
                    | teloxide::ApiError::MessageCantBeDeleted
                    | teloxide::ApiError::BotKicked
                    | teloxide::ApiError::BotKickedFromSupergroup
                    | teloxide::ApiError::BotKickedFromChannel
                    | teloxide::ApiError::BotBlocked
                    | teloxide::ApiError::ChatNotFound
                    | teloxide::ApiError::GroupDeactivated
                    | teloxide::ApiError::UserDeactivated,
                )),
            ) => {
                if let Ok(Err(teloxide::RequestError::MigrateToChatId(new_id))) = &deleted {
                    migrated_chats.push((chat_id, new_id.0));
                }
                sqlx::query("DELETE FROM bot_event_notices WHERE chat_id = $1 AND message_id = $2")
                    .bind(chat_id)
                    .bind(message_id)
                    .execute(pool)
                    .await?;
                metrics.record_cleanup_deleted(1);
                let deleted_row = sqlx::query_as::<_, (Option<i32>, i32, bool)>(
                    "DELETE FROM bot_event_notice_deletions
                     WHERE chat_id = $1 AND message_id = $2 AND next_attempt_at = $3
                     RETURNING trigger_message_id, trigger_delay_secs, cancelled",
                )
                .bind(chat_id)
                .bind(message_id)
                .bind(claimed_until)
                .fetch_optional(pool)
                .await?;
                if let Some((Some(trigger_id), delay_secs, false)) = deleted_row {
                    let remaining: bool = sqlx::query_scalar(
                        "SELECT EXISTS (
                             SELECT 1 FROM bot_event_notice_deletions
                             WHERE chat_id = $1 AND trigger_message_id = $2
                         )",
                    )
                    .bind(chat_id)
                    .bind(trigger_id)
                    .fetch_one(pool)
                    .await?;
                    if !remaining
                        && arm_trigger_command_cleanup(
                            pool,
                            ChatId(chat_id),
                            MessageId(trigger_id),
                            delay_secs,
                        )
                        .await?
                    {
                        armed_triggers.push((ChatId(chat_id), MessageId(trigger_id), delay_secs));
                    }
                }
            }
            error => {
                if let Ok(Err(err)) = error {
                    metrics.record_telegram_error(&err);
                    warn!(chat_id, message_id, "could not remove older bot notice");
                }
                sqlx::query(
                    "DELETE FROM bot_event_notice_deletions
                     WHERE chat_id = $1 AND message_id = $2 AND next_attempt_at = $3 AND cancelled",
                )
                .bind(chat_id)
                .bind(message_id)
                .bind(claimed_until)
                .execute(pool)
                .await?;
                sqlx::query(
                    "UPDATE bot_event_notice_deletions SET deleting = FALSE
                     WHERE chat_id = $1 AND message_id = $2 AND next_attempt_at = $3 AND NOT cancelled",
                )
                .bind(chat_id)
                .bind(message_id)
                .bind(claimed_until)
                .execute(pool)
                .await?;
            }
        }
    }
    Ok((armed_triggers, migrated_chats))
}

/// Timeout for a Bot API 10.2 ephemeral `sendMessage` request.
const EPHEMERAL_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
/// TTL for a shareable ephemeral snapshot ("📢 Показать в чат"): 15 minutes.
pub const SHARE_SNAPSHOT_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

#[derive(Debug, Clone)]
pub struct ShareSnapshot {
    pub chat_id: i64,
    pub user_id: u64,
    pub author_label: String,
    pub html: String,
    summary: Option<(chrono::NaiveDate, chrono::DateTime<chrono::Utc>)>,
    pub ephemeral_message_id: Option<EphemeralMessageId>,
}

fn new_share_id() -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::Hasher;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut hasher = DefaultHasher::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    hasher.write_u64(nanos);
    hasher.write_u64(SEQ.fetch_add(1, Ordering::Relaxed));
    hasher.write_u64(u64::from(std::process::id()));
    format!("{:08x}", (hasher.finish() & 0xffff_ffff) as u32)
}

/// Saves a snapshot for the "📢 Показать в чат" button (15m TTL) and returns its 8-hex id.
pub fn create_shareable_snapshot(
    state: &AppState,
    chat_id: ChatId,
    user_id: u64,
    author_label: &str,
    html: &str,
    summary: Option<&crate::features::ai_summary::SavedDailySummary>,
) -> String {
    let snapshot = ShareSnapshot {
        chat_id: chat_id.0,
        user_id,
        author_label: author_label.to_owned(),
        html: html.to_owned(),
        summary: summary.map(|s| (s.summary_date, s.created_at)),
        ephemeral_message_id: None,
    };
    loop {
        let id = new_share_id();
        if !state.share_snapshots.contains_key(&id) {
            state.share_snapshots.insert(id.clone(), snapshot);
            return id;
        }
    }
}

pub fn set_share_snapshot_ephemeral_id(
    state: &AppState,
    share_id: &str,
    ephemeral_message_id: EphemeralMessageId,
) {
    if let Some(mut snapshot) = state.share_snapshots.get(share_id) {
        snapshot.ephemeral_message_id = Some(ephemeral_message_id);
        state.share_snapshots.insert(share_id.to_owned(), snapshot);
    }
}

pub fn share_to_chat_button(share_id: &str) -> teloxide::types::InlineKeyboardButton {
    teloxide::types::InlineKeyboardButton::callback("📢 Показать в чат", format!("sh:{share_id}"))
}

/// Handles `sh:<8-hex-id>` callbacks: publishes the saved snapshot to the group chat once
/// with an author caption, automatically subject to the 7-minute auto-cleanup rule.
pub async fn handle_share_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let Some(share_id) = data.strip_prefix("sh:") else {
        return Ok(());
    };
    let share_id = share_id.to_owned();
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let Some(snapshot) = state.share_snapshots.get(&share_id) else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Снимок устарел: живет 15 минут. Вызовите команду еще раз.")
            .show_alert(true)
            .await;
        if msg.chat.id.0 < 0 {
            let eph_res = bot
                .delete_ephemeral_message(msg.chat.id, q.from.id, EphemeralMessageId(msg.id.0))
                .timeout(EPHEMERAL_REQUEST_TIMEOUT)
                .await;
            if matches!(
                eph_res,
                Err(err) if matches!(err.request_error, teloxide::RequestError::Api(_))
            ) {
                let _ = bot.delete_message(msg.chat.id, msg.id).await;
            }
        } else {
            let _ = bot.delete_message(msg.chat.id, msg.id).await;
        }
        return Ok(());
    };
    if snapshot.chat_id != msg.chat.id.0 || snapshot.user_id != q.from.id.0 {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Этот снимок принадлежит другому пользователю.")
            .show_alert(true)
            .await;
        return Ok(());
    }
    if state.share_snapshots.remove(&share_id).is_none() {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Снимок уже был опубликован.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    // A summary can be erased or regenerated during the lifetime of the button.
    // Only its header is cached; fetch the original revision or refuse to share.
    let mut html = snapshot.html;
    if let Some((date, created_at)) = snapshot.summary {
        let saved: Option<String> = sqlx::query_scalar(
            "SELECT html FROM public.chat_daily_summaries
             WHERE chat_id = $1 AND summary_date = $2 AND created_at = $3",
        )
        .bind(snapshot.chat_id)
        .bind(date)
        .bind(created_at)
        .fetch_optional(state.db.pool())
        .await?;
        let Some(body) = saved else {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Сводка удалена или обновлена. Вызовите /summary еще раз.")
                .show_alert(true)
                .await;
            return Ok(());
        };
        html.push_str(&body);
    }
    let author = escape_html(&snapshot.author_label);
    let captioned = format!("{html}\n\n<i>По запросу {author}</i>");
    send_content_html_keep_parent(bot, state, msg.chat.id, msg.thread_id, None, &captioned).await?;
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text("📢 Опубликовано в чат.")
        .await;
    if msg.chat.id.0 < 0 {
        let eph_id = snapshot
            .ephemeral_message_id
            .unwrap_or(EphemeralMessageId(msg.id.0));
        let eph_res = bot
            .edit_ephemeral_message_text(msg.chat.id, q.from.id, eph_id)
            .text("✅ Опубликовано в чат.")
            .parse_mode(ParseMode::Html)
            .link_preview_options(LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            })
            .timeout(EPHEMERAL_REQUEST_TIMEOUT)
            .await;
        if matches!(
            eph_res,
            Err(err) if matches!(err.request_error, teloxide::RequestError::Api(_))
        ) {
            let _ = bot
                .edit_message_text(msg.chat.id, msg.id, "✅ Опубликовано в чат.")
                .await;
        }
    } else {
        let _ = bot
            .edit_message_text(msg.chat.id, msg.id, "✅ Опубликовано в чат.")
            .await;
    }
    Ok(())
}

/// Returns `true` for Telegram synthetic/service sender accounts that are shared across
/// multiple humans (Telegram service `777000`, `GroupAnonymousBot` `1087968824`, `Channel_Bot` `136817688`).
pub(crate) const fn is_service_telegram_user(uid: i64) -> bool {
    matches!(uid, 777_000 | 1_087_968_824 | 136_817_688)
}

/// Returns the human Telegram user ID for `msg`, excluding channel posts (`sender_chat`)
/// and shared synthetic service accounts so different channel posters never share ownership.
pub(crate) fn human_sender_user_id(msg: &Message) -> Option<i64> {
    if msg.sender_chat.is_some() {
        return None;
    }
    let uid = i64::try_from(msg.from.as_ref()?.id.0).ok()?;
    if uid <= 0 || is_service_telegram_user(uid) {
        return None;
    }
    Some(uid)
}

/// Looks up the user ID that invoked the command at `trigger_msg_id` in `chat_id`.
pub(crate) fn lookup_command_owner(
    state: &AppState,
    chat_id: ChatId,
    trigger_msg_id: Option<MessageId>,
) -> Option<i64> {
    trigger_msg_id.and_then(|mid| state.command_authors.get(&(chat_id.0, mid.0)))
}

/// Records `owner_uid` as the owner of `bot_msg_id` in `chat_id` for `/del` and `🗑 Удалить`.
pub(crate) fn record_bot_message_owner(
    state: &AppState,
    chat_id: ChatId,
    bot_msg_id: MessageId,
    owner_uid: Option<i64>,
) {
    if let Some(uid) = owner_uid
        && uid > 0
        && !is_service_telegram_user(uid)
    {
        state
            .bot_message_owners
            .insert((chat_id.0, bot_msg_id.0), uid);
        state
            .last_user_bot_msg
            .insert((chat_id.0, uid), bot_msg_id.0);
    }
}

/// Records the trigger command message paired with a bot reply in a group chat, so manual
/// deletion (the 🗑 button, ❌ close, `/del`) can always remove the original command message.
pub(crate) fn record_bot_message_trigger(
    state: &AppState,
    chat_id: ChatId,
    bot_msg_id: MessageId,
    trigger_msg_id: Option<MessageId>,
) {
    if chat_id.0 < 0
        && bot_msg_id.0 > 0
        && let Some(tid) = trigger_msg_id
        && tid.0 > 0
        && tid != bot_msg_id
    {
        state
            .bot_message_triggers
            .insert((chat_id.0, bot_msg_id.0), tid.0);
    }
}

/// Links all message IDs belonging to a single multi-part bot reply (multi-chunk HTML or `/q` sticker + panel)
/// so deleting any part via button or `/del` removes the entire group atomically.
pub(crate) fn record_bot_reply_group(state: &AppState, chat_id: ChatId, msg_ids: &[i32]) {
    if msg_ids.len() < 2 {
        return;
    }
    let group = Arc::new(msg_ids.to_vec());
    for &id in msg_ids {
        state
            .bot_reply_groups
            .insert((chat_id.0, id), group.clone());
    }
}

/// Extracts `owner_uid` from an existing `del:<owner_uid>[:<extra>]` button on `msg`,
/// preserving ownership across bot restarts and cache TTL expirations during keyboard edits.
pub(crate) fn extract_delete_owner(msg: &Message) -> Option<i64> {
    let kb = msg.reply_markup()?;
    for btn in kb.inline_keyboard.iter().flatten() {
        if let InlineKeyboardButtonKind::CallbackData(data) = &btn.kind
            && let Some((owner_uid, _)) = parse_delete_callback(data)
            && owner_uid > 0
        {
            return Some(owner_uid);
        }
    }
    None
}

fn delete_callback_data(owner_uid: i64, extra_msg_id: Option<i32>) -> String {
    let owner = owner_uid.max(0);
    match extra_msg_id.filter(|&id| id > 0) {
        Some(extra) => format!("del:{owner}:{extra}"),
        None => format!("del:{owner}"),
    }
}

/// Builds a single-button inline keyboard with `🗑 Удалить` for a bot reply in a group chat.
pub fn delete_button_markup(owner_uid: i64, extra_msg_id: Option<i32>) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "🗑 Удалить",
        delete_callback_data(owner_uid, extra_msg_id),
    )]])
}

/// Appends a bottom `🗑 Удалить` row to `kb` unless it already has a `del:` button or is a `qset:` panel.
pub fn append_delete_button(
    mut kb: InlineKeyboardMarkup,
    owner_uid: i64,
    extra_msg_id: Option<i32>,
) -> InlineKeyboardMarkup {
    let skip = kb.inline_keyboard.iter().flatten().any(|btn| {
        matches!(
            &btn.kind,
            InlineKeyboardButtonKind::CallbackData(d)
                if d.starts_with("del:") || d.starts_with("qset:") || d.contains(":close:")
        )
    });
    if !skip {
        kb.inline_keyboard.push(vec![InlineKeyboardButton::callback(
            "🗑 Удалить",
            delete_callback_data(owner_uid, extra_msg_id),
        )]);
    }
    kb
}

/// Parses `del:<owner_uid>` or `del:<owner_uid>:<extra_msg_id>`.
pub(crate) fn parse_delete_callback(data: &str) -> Option<(i64, Option<i32>)> {
    let rest = data.strip_prefix("del:")?;
    let mut parts = rest.split(':');
    let owner_uid = parts.next()?.parse::<i64>().ok()?;
    if owner_uid < 0 {
        return None;
    }
    let extra = match parts.next() {
        None => None,
        Some(s) => {
            let id = s.parse::<i32>().ok()?;
            if id <= 0 {
                return None;
            }
            Some(id)
        }
    };
    if parts.next().is_some() {
        return None;
    }
    Some((owner_uid, extra))
}

/// Recovers the trigger command message id from `msg.reply_to_message()`: the replied-to
/// message must live in the same chat, come from a non-bot user and start with `/`.
pub(crate) fn fallback_reply_trigger_id(msg: &Message) -> Option<MessageId> {
    let parent = msg.reply_to_message()?;
    if parent.chat.id != msg.chat.id {
        return None;
    }
    let user = parent.from.as_ref()?;
    let uid = i64::try_from(user.id.0).unwrap_or(0);
    if user.is_bot || is_service_telegram_user(uid) {
        return None;
    }
    let text = parent.text().or(parent.caption())?;
    if text.starts_with('/') {
        Some(parent.id)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteBotMessageOutcome {
    Deleted,
    NotFound,
    CantBeDeleted,
}

/// Deletes a single bot message immediately, cancels its pending auto-cleanup row/timer,
/// and returns `(outcome, paired_trigger_id)` if a trigger command was linked to it.
async fn delete_single_bot_message_now(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
) -> AppResult<(DeleteBotMessageOutcome, Option<MessageId>)> {
    let outcome = match bot.delete_message(chat_id, message_id).await {
        Ok(_) => DeleteBotMessageOutcome::Deleted,
        Err(teloxide::RequestError::Api(teloxide::ApiError::MessageToDeleteNotFound)) => {
            DeleteBotMessageOutcome::NotFound
        }
        Err(teloxide::RequestError::Api(teloxide::ApiError::MessageCantBeDeleted)) => {
            return Ok((DeleteBotMessageOutcome::CantBeDeleted, None));
        }
        Err(err) => {
            state.metrics.record_telegram_error(&err);
            return Err(err.into());
        }
    };
    cancel_cleanup_timer(state, chat_id, message_id);
    let mut trigger_id = state
        .outbound
        .paired_triggers
        .remove(&(chat_id, message_id))
        .map(|(_, tid)| tid);
    if trigger_id.is_none() {
        trigger_id = state
            .bot_message_triggers
            .remove(&(chat_id.0, message_id.0))
            .map(MessageId);
    }
    state.bot_message_owners.remove(&(chat_id.0, message_id.0));
    match sqlx::query_scalar::<_, Option<i32>>(
        "DELETE FROM bot_event_notice_deletions
         WHERE chat_id = $1 AND message_id = $2 AND NOT deleting
         RETURNING trigger_message_id",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .fetch_optional(state.db.pool())
    .await
    {
        Ok(Some(Some(tid))) if trigger_id.is_none() => {
            trigger_id = Some(MessageId(tid));
        }
        Ok(_) => {}
        Err(err) => {
            warn!(
                chat_id = chat_id.0,
                message_id = message_id.0,
                error = %err,
                "failed deleting auto-cleanup row for manually deleted bot message"
            );
        }
    }
    #[cfg(feature = "quotes")]
    if trigger_id.is_none()
        && let Ok(Some(row)) =
            crate::db::quotes::get_quote_sticker_context(state.db.pool(), chat_id.0, message_id.0)
                .await
    {
        trigger_id = row
            .payload_json
            .get("command_message_id")
            .and_then(|v| v.as_i64())
            .and_then(|v| i32::try_from(v).ok())
            .filter(|&v| v > 0)
            .map(MessageId);
    }
    Ok((outcome, trigger_id))
}

/// Deletes a bot message together with all sibling parts of the same reply (multi-chunk HTML or
/// `/q` sticker + controls panel).
pub async fn delete_bot_message_group(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    target_id: MessageId,
    verified_extra: Option<MessageId>,
) -> AppResult<DeleteBotMessageOutcome> {
    delete_bot_message_group_with_trigger(bot, state, chat_id, target_id, verified_extra, None)
        .await
}

/// Same as [`delete_bot_message_group`], plus `extra_trigger`: a command message recovered from
/// the bot reply target, deleted unconditionally on manual deletion (🗑 button, ❌ close, `/del`).
pub async fn delete_bot_message_group_with_trigger(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    target_id: MessageId,
    verified_extra: Option<MessageId>,
    extra_trigger: Option<MessageId>,
) -> AppResult<DeleteBotMessageOutcome> {
    let mut ids: Vec<i32> = Vec::new();
    if let Some(group) = state.bot_reply_groups.get(&(chat_id.0, target_id.0)) {
        ids.extend(group.iter().copied());
    }
    if !ids.contains(&target_id.0) {
        ids.push(target_id.0);
    }
    if let Some(extra) = verified_extra
        && !ids.contains(&extra.0)
    {
        ids.push(extra.0);
    }

    let mut any_deleted = false;
    let mut any_cant_delete = false;
    let mut triggers_to_delete: Vec<MessageId> = Vec::new();
    for id in &ids {
        match delete_single_bot_message_now(bot, state, chat_id, MessageId(*id)).await {
            Ok((DeleteBotMessageOutcome::Deleted, trigger)) => {
                state.bot_reply_groups.remove(&(chat_id.0, *id));
                any_deleted = true;
                if let Some(tid) = trigger
                    && !triggers_to_delete.contains(&tid)
                {
                    triggers_to_delete.push(tid);
                }
            }
            Ok((DeleteBotMessageOutcome::NotFound, trigger)) => {
                state.bot_reply_groups.remove(&(chat_id.0, *id));
                if let Some(tid) = trigger
                    && !triggers_to_delete.contains(&tid)
                {
                    triggers_to_delete.push(tid);
                }
            }
            Ok((DeleteBotMessageOutcome::CantBeDeleted, _)) => {
                any_cant_delete = true;
            }
            Err(err) if *id == target_id.0 => return Err(err),
            Err(err) => {
                warn!(
                    chat_id = chat_id.0,
                    message_id = *id,
                    error_kind = err.kind_str(),
                    "failed deleting sibling bot message"
                );
            }
        }
    }

    if let Some(tid) = extra_trigger
        && tid.0 > 0
        && !ids.contains(&tid.0)
        && !triggers_to_delete.contains(&tid)
    {
        triggers_to_delete.push(tid);
    }

    if any_deleted && !triggers_to_delete.is_empty() {
        for tid in triggers_to_delete {
            let _ = bot.delete_message(chat_id, tid).await;
            cancel_cleanup_timer(state, chat_id, tid);
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(tid.0)
            .execute(state.db.pool())
            .await;
        }
    }

    if any_deleted {
        Ok(DeleteBotMessageOutcome::Deleted)
    } else if any_cant_delete {
        Ok(DeleteBotMessageOutcome::CantBeDeleted)
    } else {
        Ok(DeleteBotMessageOutcome::NotFound)
    }
}

/// Handles `del:<owner_uid>[:<extra_msg_id>]` inline button clicks.
/// Allows deletion only by the original command author or a chat administrator.
pub async fn handle_delete_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let Some((owner_uid, extra_msg_id)) = parse_delete_callback(data) else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let clicker_id = i64::try_from(q.from.id.0).unwrap_or(0);
    let is_owner =
        owner_uid > 0 && !is_service_telegram_user(clicker_id) && clicker_id == owner_uid;
    let allowed = is_owner || is_chat_admin_cached(bot, state, chat_id, q.from.id).await;
    if !allowed {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Удалить ответ может автор команды или администратор чата.")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    // Verify `extra_msg_id` (e.g. `/q` sticker paired with controls panel) against either our
    // in-memory reply group or the replied-to message authored by this bot (restart-safe).
    let verified_extra = extra_msg_id.and_then(|extra_id| {
        let in_group = state
            .bot_reply_groups
            .get(&(chat_id.0, msg.id.0))
            .is_some_and(|g| g.contains(&extra_id));
        let is_bot_parent = msg.reply_to_message().is_some_and(|parent| {
            parent.id.0 == extra_id
                && parent
                    .from
                    .as_ref()
                    .and_then(|u| i64::try_from(u.id.0).ok())
                    == Some(state.bot_user_id)
        });
        (in_group || is_bot_parent).then_some(MessageId(extra_id))
    });

    match delete_bot_message_group_with_trigger(
        bot,
        state,
        chat_id,
        msg.id,
        verified_extra,
        fallback_reply_trigger_id(msg),
    )
    .await
    {
        Ok(DeleteBotMessageOutcome::Deleted | DeleteBotMessageOutcome::NotFound) => {
            if owner_uid > 0
                && state.last_user_bot_msg.get(&(chat_id.0, owner_uid)) == Some(msg.id.0)
            {
                state.last_user_bot_msg.remove(&(chat_id.0, owner_uid));
            }
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Удалено")
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
        }
        Ok(DeleteBotMessageOutcome::CantBeDeleted) => {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Telegram не позволяет удалить сообщения старше 48 часов или без прав администратора.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
        }
        Err(err) => {
            warn!(
                chat_id = chat_id.0,
                message_id = msg.id.0,
                error_kind = err.kind_str(),
                "failed deleting bot message via button"
            );
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Не удалось удалить сообщение.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
        }
    }
    Ok(())
}

async fn send_plain_html_with_optional_markup(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    html: &str,
    markup: Option<teloxide::types::InlineKeyboardMarkup>,
) -> AppResult<Message> {
    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };
    let build = |tid: Option<ThreadId>, kb: Option<teloxide::types::InlineKeyboardMarkup>| {
        let mut req = bot
            .send_message(chat_id, html)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview.clone());
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        if let Some(m) = kb {
            req = req.reply_markup(m);
        }
        req
    };
    match build(thread_id, markup.clone()).await {
        Ok(m) => Ok(m),
        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
            metrics.record_telegram_error(&err);
            Ok(build(None, markup).await?)
        }
        Err(err) => Err(err.into()),
    }
}

/// Applies Bot API 10.5 inline button styles (`primary` / `success` / `danger`) using
/// the default Slovobot button theme (kept for unit tests and compatibility).
pub fn style_slovobot_keyboard(kb: &InlineKeyboardMarkup) -> serde_json::Value {
    let policy =
        crate::bot::button_policy::SlovobotButtonPolicy::new(tg_raw::ButtonTheme::default());
    tg_raw::decorate_inline_keyboard(kb, tg_raw::DecorateOptions::default(), |btn| {
        let val = serde_json::to_value(btn).unwrap_or(serde_json::Value::Null);
        tg_raw::ButtonPolicy::button_appearance(&policy, &val, true)
    })
}

/// Sends a Bot API 10.2 ephemeral HTML message visible only to `receiver_user_id` in
/// groups. In private chats sends a regular message. Rate limiting (429/`RetryAfter`)
/// silently drops the message; a `400` API rejection for unsupported ephemeral messages
/// or for `BOT_NOT_ADMIN` / `CHAT_ADMIN_REQUIRED` returns `Ok(None)` without sending a
/// public group message, so callers decide their own fallback. Timeouts, network errors,
/// redirects and 5xx never fall back so private text cannot leak into the public chat.
#[allow(clippy::too_many_arguments)]
pub async fn send_user_only_html(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    receiver_user_id: u64,
    html: &str,
    markup: Option<teloxide::types::InlineKeyboardMarkup>,
) -> AppResult<Option<MessageId>> {
    if chat_id.0 >= 0 {
        let sent = send_plain_html_with_optional_markup(
            bot,
            &state.metrics,
            chat_id,
            thread_id,
            html,
            markup,
        )
        .await?;
        return Ok(Some(sent.id));
    }

    let mut req = bot
        .send_ephemeral_message(
            EphemeralMessageParameters::for_user(UserId(receiver_user_id)),
            html,
        )
        .chat_id(chat_id)
        .parse_mode(ParseMode::Html)
        .link_preview_options(LinkPreviewOptions {
            is_disabled: true,
            url: None,
            prefer_small_media: false,
            prefer_large_media: false,
            show_above_text: false,
        })
        .timeout(EPHEMERAL_REQUEST_TIMEOUT);
    if let Some(tid) = thread_id {
        req = req.message_thread_id(tid);
    }
    if let Some(kb) = markup.clone() {
        req = req.reply_markup(kb);
    }

    match req.await {
        Ok(msg) => {
            let id = msg
                .ephemeral_message_id
                .map(|eph| MessageId(eph.0))
                .unwrap_or(msg.message_id);
            if !msg.is_ephemeral() {
                let _ =
                    schedule_content_message_cleanup(bot, state, chat_id, id, None, Some(id)).await;
            }
            crate::bot::mark_active_command_delivered(&state.metrics);
            Ok(Some(id))
        }
        Err(err) if err.is_unsupported_ephemeral() => {
            debug!(
                chat_id = chat_id.0,
                error = %err.request_error,
                "ephemeral sendMessage unsupported in this chat; caller may fall back"
            );
            Ok(None)
        }
        Err(err) => {
            let is_admin_capability_err =
                matches!(err.request_error, teloxide::RequestError::Api(_)) && {
                    let desc = err.request_error.to_string();
                    desc.contains("BOT_NOT_ADMIN") || desc.contains("CHAT_ADMIN_REQUIRED")
                };
            if is_admin_capability_err {
                debug!(
                    chat_id = chat_id.0,
                    error = %err.request_error,
                    "ephemeral sendMessage requires bot admin rights; caller may fall back"
                );
                return Ok(None);
            }
            warn!(
                chat_id = chat_id.0,
                status = ?err.http_status,
                error = %err.request_error,
                "ephemeral sendMessage failed without public fallback"
            );
            Err(err.request_error.into())
        }
    }
}

/// Circuit breaker for Bot API 10.x `sendRichMessage`: after 3 consecutive API rejections,
/// skip rich attempts for 15 minutes so clicks never pay a repeated round-trip penalty.
static RICH_CONSECUTIVE_ERRORS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RICH_DISABLED_UNTIL_UNIX: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn rich_circuit_open() -> bool {
    let until = RICH_DISABLED_UNTIL_UNIX.load(std::sync::atomic::Ordering::Relaxed);
    if until == 0 {
        return false;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    now < until
}

fn note_rich_success() {
    RICH_CONSECUTIVE_ERRORS.store(0, std::sync::atomic::Ordering::Relaxed);
}

fn note_rich_api_failure() {
    let prev = RICH_CONSECUTIVE_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if prev + 1 >= 3 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        RICH_DISABLED_UNTIL_UNIX.store(now + 15 * 60, std::sync::atomic::Ordering::Relaxed);
        RICH_CONSECUTIVE_ERRORS.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Sends a public [`tg_raw::TableSpec`] message using Bot API 10.x `sendRichMessage` when
/// `cfg.telegram.rich_messages` is enabled, falling back to standard HTML ONLY on definite
/// `400` API rejections (never on timeout/network/429 so duplicate panels cannot be posted).
#[allow(clippy::too_many_arguments)]
pub async fn send_table_spec_public(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    spec: &tg_raw::TableSpec,
    markup: InlineKeyboardMarkup,
) -> AppResult<MessageId> {
    let owner_uid = lookup_command_owner(state, chat_id, reply_to);
    let markup = if chat_id.0 < 0 && reply_to.is_some() {
        append_delete_button(markup, owner_uid.unwrap_or(0), None)
    } else {
        markup
    };
    if state.cfg.telegram.rich_messages && !rich_circuit_open() {
        let mut req = bot
            .send_rich_message(spec.to_rich_message())
            .chat_id(chat_id)
            .reply_markup(markup.clone())
            .timeout(EPHEMERAL_REQUEST_TIMEOUT);
        if let Some(tid) = thread_id {
            req = req.message_thread_id(tid);
        }
        if let Some(r) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(r).allow_sending_without_reply());
        }
        match req.await {
            Ok(sent) => {
                note_rich_success();
                let id = sent.message_id;
                if chat_id.0 < 0 {
                    record_bot_message_owner(state, chat_id, id, owner_uid);
                    record_bot_message_trigger(state, chat_id, id, reply_to);
                    let _ = schedule_content_message_cleanup(
                        bot,
                        state,
                        chat_id,
                        id,
                        reply_to,
                        reply_to.or(Some(id)),
                    )
                    .await;
                }
                crate::bot::mark_active_command_delivered(&state.metrics);
                return Ok(id);
            }
            Err(err) if matches!(err.request_error, teloxide::RequestError::Api(_)) => {
                note_rich_api_failure();
                state.metrics.record_rich_message_fallback();
                warn!(
                    chat_id = chat_id.0,
                    error = %err.request_error,
                    "sendRichMessage rejected by API, falling back to HTML"
                );
            }
            Err(err) => {
                return Err(err.request_error.into());
            }
        }
    }

    let html = spec.to_html_fallback();
    let sent = send_html_single_with_markup(
        bot,
        &state.metrics,
        chat_id,
        thread_id,
        reply_to,
        &html,
        Some(markup),
        true,
    )
    .await?;
    if sent.chat.is_group() || sent.chat.is_supergroup() {
        record_bot_message_owner(state, chat_id, sent.id, owner_uid);
        record_bot_message_trigger(state, chat_id, sent.id, reply_to);
        let _ = schedule_content_message_cleanup(
            bot,
            state,
            chat_id,
            sent.id,
            reply_to,
            reply_to.or(Some(sent.id)),
        )
        .await;
    }
    crate::bot::mark_active_command_delivered(&state.metrics);
    Ok(sent.id)
}

/// Edits an existing public [`tg_raw::TableSpec`] message in place (rich when enabled and circuit
/// closed, with automatic HTML fallback on API rejection; `MessageNotModified` is treated as `Ok`).
pub async fn edit_table_spec_public(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    spec: &tg_raw::TableSpec,
    markup: InlineKeyboardMarkup,
) -> AppResult<()> {
    let markup = if chat_id.0 < 0 {
        let owner_uid = state
            .bot_message_owners
            .get(&(chat_id.0, message_id.0))
            .unwrap_or(0);
        append_delete_button(markup, owner_uid, None)
    } else {
        markup
    };
    if state.cfg.telegram.rich_messages && !rich_circuit_open() {
        match bot
            .edit_rich_message_text(spec.to_rich_message())
            .chat_id(chat_id)
            .message_id(message_id)
            .reply_markup(markup.clone())
            .timeout(EPHEMERAL_REQUEST_TIMEOUT)
            .await
        {
            Ok(_) => {
                note_rich_success();
                return Ok(());
            }
            Err(err)
                if matches!(
                    err.request_error,
                    teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)
                ) =>
            {
                return Ok(());
            }
            Err(err) if matches!(err.request_error, teloxide::RequestError::Api(_)) => {
                note_rich_api_failure();
                state.metrics.record_rich_message_fallback();
                warn!(
                    chat_id = chat_id.0,
                    error = %err.request_error,
                    "editMessageText(rich_message) rejected by API, falling back to HTML"
                );
            }
            Err(err) => {
                return Err(err.request_error.into());
            }
        }
    }

    let html = spec.to_html_fallback();
    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };
    if let Err(err) = bot
        .edit_message_text(chat_id, message_id, html)
        .parse_mode(ParseMode::Html)
        .link_preview_options(no_preview)
        .reply_markup(markup)
        .await
        && !matches!(
            err,
            teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)
        )
    {
        state.metrics.record_telegram_error(&err);
        warn!(chat_id = chat_id.0, error = %err, "edit_table_spec_public HTML edit failed");
    }
    Ok(())
}

/// Best-effort chat action feedback (e.g., `Typing`, `ChooseSticker`) for slow/backgrounded commands.
pub async fn send_chat_action(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    action: ChatAction,
) {
    let mut req = bot.send_chat_action(chat_id, action);
    if let Some(tid) = thread_id {
        req = req.message_thread_id(tid);
    }
    if let Err(err) = req.await {
        metrics.record_telegram_error(&err);
        if thread_id.is_some()
            && is_thread_not_found(&err)
            && let Err(err) = bot.send_chat_action(chat_id, action).await
        {
            metrics.record_telegram_error(&err);
        }
    }
}

pub fn spawn_chat_action(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    action: ChatAction,
) {
    let bot = bot.clone();
    let metrics = std::sync::Arc::clone(&state.metrics);
    state.command_tasks.spawn(async move {
        send_chat_action(&bot, &metrics, chat_id, thread_id, action).await;
    });
}

fn visible_html_stats(html: &str) -> (usize, usize) {
    let trimmed = html.trim_matches('\n');
    if trimmed.is_empty() {
        return (0, 0);
    }

    let mut chars = 0usize;
    let mut lines = 1usize;
    let mut iter = trimmed.chars();
    while let Some(ch) = iter.next() {
        match ch {
            '<' => {
                for tag_ch in iter.by_ref() {
                    if tag_ch == '>' {
                        break;
                    }
                }
            }
            '&' => {
                let mut lookahead = iter.clone();
                let mut closed = false;
                for (entity_len, entity_ch) in lookahead.by_ref().enumerate() {
                    if entity_ch == ';' && entity_len > 0 {
                        closed = true;
                        break;
                    }
                    if !(entity_ch.is_ascii_alphanumeric() || entity_ch == '#') || entity_len >= 10
                    {
                        break;
                    }
                }
                if closed {
                    iter = lookahead;
                }
                chars += 1;
            }
            '\n' => {
                lines += 1;
                chars += 1;
            }
            _ => {
                chars += 1;
            }
        }
    }
    (chars, lines)
}

fn has_block_tag(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("<blockquote") || lower.contains("<pre")
}

fn should_collapse_html(html: &str, thresholds: CollapseThresholds) -> bool {
    if has_block_tag(html) || (thresholds.max_chars == 0 && thresholds.max_lines == 0) {
        return false;
    }
    let (chars, lines) = visible_html_stats(html);
    (thresholds.max_chars > 0 && chars > thresholds.max_chars)
        || (thresholds.max_lines > 0 && lines > thresholds.max_lines)
}

fn split_leading_bold_header(html: &str) -> Option<(&str, &str)> {
    let (header, rest) = html.split_once("\n\n")?;
    let header = header.trim_matches('\n');
    let body = rest.trim_matches('\n');
    if body.is_empty()
        || header.contains('\n')
        || !header.starts_with("<b>")
        || !header.ends_with("</b>")
        || header.matches("<b>").count() != 1
        || header.matches("</b>").count() != 1
    {
        return None;
    }
    Some((header, body))
}

/// Format an HTML message for Telegram using default collapse thresholds (`800` chars / `15` lines).
pub fn format_telegram_html_chunks(html: &str, max_utf16: usize) -> Vec<String> {
    format_telegram_html_chunks_with_thresholds(
        html,
        None,
        max_utf16,
        CollapseThresholds::default(),
    )
}

/// Like [`format_telegram_html_chunks`], but when the message is collapsed and does not already
/// have a leading `<b>...</b>` heading, places `<b>{collapse_title}:</b>` above the quote.
pub fn format_telegram_html_chunks_with_title(
    html: &str,
    collapse_title: Option<&str>,
    max_utf16: usize,
) -> Vec<String> {
    format_telegram_html_chunks_with_thresholds(
        html,
        collapse_title,
        max_utf16,
        CollapseThresholds::default(),
    )
}

pub fn format_telegram_html_chunks_with_thresholds(
    html: &str,
    collapse_title: Option<&str>,
    max_utf16: usize,
    thresholds: CollapseThresholds,
) -> Vec<String> {
    let max_utf16 = max_utf16.max(64);
    if !should_collapse_html(html, thresholds) || max_utf16 <= EXPANDABLE_WRAPPER_UTF16 + 16 {
        return split_telegram_html(html, max_utf16);
    }

    let headed = if let Some((header, body)) = split_leading_bold_header(html) {
        Some((std::borrow::Cow::Borrowed(header), body))
    } else {
        collapse_title
            .map(|t| t.trim().trim_end_matches(':').trim_end())
            .filter(|t| !t.is_empty())
            .map(|title| {
                (
                    std::borrow::Cow::Owned(format!("<b>{}:</b>", escape_html(title))),
                    html.trim_matches('\n'),
                )
            })
    };

    if let Some((header, body)) = headed {
        let header_prefix_u16 = header.encode_utf16().count() + 1;
        let chunk_budget = max_utf16.saturating_sub(EXPANDABLE_WRAPPER_UTF16 + header_prefix_u16);
        if chunk_budget >= 64 {
            return split_telegram_html(body, chunk_budget)
                .into_iter()
                .enumerate()
                .map(|(idx, chunk)| {
                    let trimmed = chunk.trim_matches('\n');
                    let wrapped = if trimmed.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "{EXPANDABLE_BLOCKQUOTE_OPEN}{trimmed}{EXPANDABLE_BLOCKQUOTE_CLOSE}"
                        )
                    };
                    if idx == 0 {
                        format!("{header}\n{wrapped}")
                    } else {
                        wrapped
                    }
                })
                .filter(|chunk| !chunk.is_empty())
                .collect();
        }
    }

    let trimmed_all = html.trim_matches('\n');
    let chunk_budget = max_utf16 - EXPANDABLE_WRAPPER_UTF16;
    split_telegram_html(trimmed_all, chunk_budget)
        .into_iter()
        .filter_map(|chunk| {
            let trimmed = chunk.trim_matches('\n');
            if trimmed.is_empty() {
                None
            } else {
                Some(format!(
                    "{EXPANDABLE_BLOCKQUOTE_OPEN}{trimmed}{EXPANDABLE_BLOCKQUOTE_CLOSE}"
                ))
            }
        })
        .collect()
}

/// Split an HTML message into chunks whose UTF-16 length does not exceed `max_utf16`,
/// preferring newline boundaries so inline HTML tags stay balanced.
pub fn split_telegram_html(html: &str, max_utf16: usize) -> Vec<String> {
    let max_utf16 = max_utf16.max(64);
    // UTF-16 length is always <= UTF-8 byte length, so short messages skip scanning altogether.
    if html.len() <= max_utf16 || html.encode_utf16().count() <= max_utf16 {
        return vec![html.to_owned()];
    }

    let mut chunks: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_u16 = 0usize;

    for line in html.split('\n') {
        let line_u16 = line.encode_utf16().count();
        let sep_u16 = usize::from(!current.is_empty());

        if current_u16 + sep_u16 + line_u16 <= max_utf16 {
            if !current.is_empty() {
                current.push('\n');
                current_u16 += 1;
            }
            current.push_str(line);
            current_u16 += line_u16;
            continue;
        }

        if !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            current_u16 = 0;
        }

        if line_u16 <= max_utf16 {
            current.push_str(line);
            current_u16 = line_u16;
        } else {
            // Single oversized line: split on char boundaries while avoiding breaking inside `<...>` tags.
            let mut in_tag = false;
            for ch in line.chars() {
                let ch_u16 = ch.len_utf16();
                if ch == '<' {
                    in_tag = true;
                }
                if !in_tag && current_u16 + ch_u16 > max_utf16 && !current.is_empty() {
                    chunks.push(std::mem::take(&mut current));
                    current_u16 = 0;
                }
                current.push(ch);
                current_u16 += ch_u16;
                if ch == '>' {
                    in_tag = false;
                }
            }
        }
    }

    if !current.is_empty() || chunks.is_empty() {
        chunks.push(current);
    }
    chunks
}

pub async fn send_webp_sticker(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    bytes: Vec<u8>,
) -> AppResult<Message> {
    send_webp_sticker_with_markup(bot, metrics, chat_id, thread_id, reply_to, bytes, None).await
}

pub async fn send_webp_sticker_with_markup(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    bytes: Vec<u8>,
    markup: Option<teloxide::types::InlineKeyboardMarkup>,
) -> AppResult<Message> {
    let build = |tid: Option<ThreadId>, data: Vec<u8>| {
        let mut req = bot.send_sticker(chat_id, InputFile::memory(data).file_name("quote.webp"));
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        if let Some(r) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(r).allow_sending_without_reply());
        }
        if let Some(ref kb) = markup {
            req = req.reply_markup(kb.clone());
        }
        req
    };

    match build(thread_id, bytes.clone()).await {
        Ok(m) => {
            crate::bot::mark_active_command_delivered(metrics);
            Ok(m)
        }
        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
            metrics.record_telegram_error(&err);
            let m = build(None, bytes).await?;
            crate::bot::mark_active_command_delivered(metrics);
            Ok(m)
        }
        Err(err) => Err(err.into()),
    }
}

pub async fn send_png_photo(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    bytes: Vec<u8>,
) -> AppResult<Message> {
    send_png_photo_with_markup(bot, metrics, chat_id, thread_id, reply_to, bytes, None).await
}

pub async fn send_png_photo_with_markup(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    bytes: Vec<u8>,
    reply_markup: Option<InlineKeyboardMarkup>,
) -> AppResult<Message> {
    let build = |tid: Option<ThreadId>, data: Vec<u8>| {
        let mut req = bot.send_photo(chat_id, InputFile::memory(data).file_name("quote.png"));
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        if let Some(r) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(r).allow_sending_without_reply());
        }
        if let Some(markup) = reply_markup.clone() {
            req = req.reply_markup(markup);
        }
        req
    };

    match build(thread_id, bytes.clone()).await {
        Ok(m) => {
            crate::bot::mark_active_command_delivered(metrics);
            Ok(m)
        }
        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
            metrics.record_telegram_error(&err);
            let m = build(None, bytes).await?;
            crate::bot::mark_active_command_delivered(metrics);
            Ok(m)
        }
        Err(err) => Err(err.into()),
    }
}

pub fn is_thread_not_found(err: &teloxide::RequestError) -> bool {
    let msg = err.to_string().to_lowercase();
    msg.contains("message thread not found") || msg.contains("topic_closed")
}

pub fn chat_type_str(chat: &teloxide::types::Chat) -> &'static str {
    match &chat.kind {
        ChatKind::Private(_) => "private",
        ChatKind::Public(pub_chat) => match pub_chat.kind {
            teloxide::types::PublicChatKind::Group => "group",
            teloxide::types::PublicChatKind::Supergroup(_) => "supergroup",
            teloxide::types::PublicChatKind::Channel(_) => "channel",
        },
    }
}

pub fn is_group_chat(chat: &teloxide::types::Chat) -> bool {
    !chat.is_private()
}

pub fn is_forum_chat(chat: &teloxide::types::Chat) -> bool {
    match &chat.kind {
        ChatKind::Public(pub_chat) => match &pub_chat.kind {
            teloxide::types::PublicChatKind::Supergroup(sg) => sg.is_forum,
            _ => false,
        },
        ChatKind::Private(_) => false,
    }
}

/// Telegram's synthetic user ID used when an anonymous group administrator posts as the group.
pub const GROUP_ANONYMOUS_BOT_ID: u64 = 1_087_968_824;

/// Maximum media file size downloaded from Telegram Bot API (10 MiB).
const MAX_TELEGRAM_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;

/// Check if user is an administrator or owner in a group chat (always true in private DM).
pub async fn is_chat_admin(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    user_id: UserId,
) -> bool {
    if chat_id.0 > 0 {
        return true;
    }
    match bot.get_chat_member(chat_id, user_id).await {
        Ok(member) => matches!(
            member.kind,
            ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_)
        ),
        Err(err) => {
            metrics.record_telegram_error(&err);
            false
        }
    }
}

/// Fail-closed administrator authorization check for a Telegram `Message`.
/// Rejects messages where `msg.from` is `None` (e.g., linked channel posts),
/// permits genuine anonymous admins posting as this exact group, and verifies
/// membership via `getChatMember` for regular users.
pub async fn is_message_from_chat_admin(bot: &AppBot, metrics: &Metrics, msg: &Message) -> bool {
    let chat_id = msg.chat.id;
    if msg.chat.is_private() {
        return true;
    }
    if chat_id.0 >= 0 || !(msg.chat.is_group() || msg.chat.is_supergroup()) {
        return false;
    }
    let Some(user) = msg.from.as_ref() else {
        return false;
    };
    if user.id.0 == GROUP_ANONYMOUS_BOT_ID
        && msg.sender_chat.as_ref().map(|c| c.id) == Some(chat_id)
    {
        return true;
    }
    is_chat_admin(bot, metrics, chat_id, user.id).await
}

pub async fn is_chat_admin_cached(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    user_id: UserId,
) -> bool {
    if chat_id.0 > 0 {
        return true;
    }

    let cache_enabled = state.cfg.telegram.admin_cache_ttl_secs > 0;
    let key = (chat_id.0, user_id.0);
    if cache_enabled && let Some(is_admin) = state.admin_status_cache.get(&key) {
        return is_admin;
    }

    match bot.get_chat_member(chat_id, user_id).await {
        Ok(member) => {
            let is_admin = matches!(
                member.kind,
                ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_)
            );
            if cache_enabled {
                state.admin_status_cache.insert(key, is_admin);
            }
            is_admin
        }
        Err(err) => {
            state.metrics.record_telegram_error(&err);
            false
        }
    }
}

pub async fn is_message_from_chat_admin_cached(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
) -> bool {
    let chat_id = msg.chat.id;
    if msg.chat.is_private() {
        return true;
    }
    if chat_id.0 >= 0 || !(msg.chat.is_group() || msg.chat.is_supergroup()) {
        return false;
    }
    let Some(user) = msg.from.as_ref() else {
        return false;
    };
    if user.id.0 == GROUP_ANONYMOUS_BOT_ID
        && msg.sender_chat.as_ref().map(|c| c.id) == Some(chat_id)
    {
        return true;
    }
    is_chat_admin_cached(bot, state, chat_id, user.id).await
}

/// Resolve and cache Telegram admin custom_title / role badge ("владелец" / "админ") for QuotLy bubbles.
pub async fn resolve_role_badge(
    bot: &AppBot,
    pool: &PgPool,
    metrics: &Metrics,
    chat_id: i64,
    user_id: i64,
) -> Option<String> {
    if chat_id > 0 {
        return None;
    }
    if let Ok(Some(member)) = archive::get_chat_member(pool, chat_id, user_id).await
        && let Some(checked) = member.admin_checked_at
        && Utc::now() - checked < Duration::minutes(10)
    {
        return member.tg_admin_title;
    }

    let Ok(uid) = u64::try_from(user_id) else {
        return None;
    };
    let (is_admin, title) = match bot.get_chat_member(ChatId(chat_id), UserId(uid)).await {
        Ok(cm) => match cm.kind {
            ChatMemberKind::Owner(o) => {
                let badge = o
                    .custom_title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "владелец".to_owned());
                (true, Some(badge))
            }
            ChatMemberKind::Administrator(a) => {
                let badge = a
                    .custom_title
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "админ".to_owned());
                (true, Some(badge))
            }
            _ => (false, None),
        },
        Err(err) => {
            metrics.record_telegram_error(&err);
            return None;
        }
    };

    let _ =
        archive::update_member_admin_info(pool, chat_id, user_id, is_admin, title.as_deref()).await;
    title
}

struct BoundedWriter {
    buf: Vec<u8>,
    limit: usize,
}

impl BoundedWriter {
    fn with_capacity(cap: usize, limit: usize) -> Self {
        Self {
            buf: Vec::with_capacity(cap.min(limit)),
            limit,
        }
    }
}

impl tokio::io::AsyncWrite for BoundedWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            return std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "downloaded file exceeds size limit",
            )));
        }
        self.buf.extend_from_slice(data);
        std::task::Poll::Ready(Ok(data.len()))
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

pub async fn download_file_bytes(
    bot: &AppBot,
    metrics: &Metrics,
    file_id: &str,
) -> Option<Vec<u8>> {
    download_file_bytes_limited(bot, metrics, file_id, MAX_TELEGRAM_DOWNLOAD_BYTES).await
}

pub async fn download_file_bytes_limited(
    bot: &AppBot,
    metrics: &Metrics,
    file_id: &str,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let file = bot
        .get_file(teloxide::types::FileId(file_id.to_owned()))
        .await
        .inspect_err(|err| metrics.record_telegram_error(err))
        .ok()?;
    if (file.size as usize) > max_bytes {
        debug!(size = file.size, "skipping oversized Telegram file");
        return None;
    }
    let mut writer = BoundedWriter::with_capacity(file.size as usize, max_bytes);
    bot.inner()
        .download_file(&file.path, &mut writer)
        .await
        .inspect_err(|err| {
            if let teloxide::DownloadError::Network(err) = err {
                metrics.record_telegram_error(&teloxide::RequestError::Network(err.clone()));
            }
        })
        .ok()?;
    Some(writer.buf)
}

/// Convert a slice of Telegram `MessageEntity` items into serializable `QuoteEntity` items.
pub fn convert_message_entities(list: &[MessageEntity]) -> Vec<QuoteEntity> {
    let mut out = Vec::with_capacity(list.len());
    for ent in list {
        let kind = match &ent.kind {
            MessageEntityKind::Bold => QuoteEntityKind::Bold,
            MessageEntityKind::Italic => QuoteEntityKind::Italic,
            MessageEntityKind::Underline => QuoteEntityKind::Underline,
            MessageEntityKind::Strikethrough => QuoteEntityKind::Strikethrough,
            MessageEntityKind::Code => QuoteEntityKind::Code,
            MessageEntityKind::Pre { .. } => QuoteEntityKind::Pre,
            MessageEntityKind::Spoiler => QuoteEntityKind::Spoiler,
            MessageEntityKind::Blockquote | MessageEntityKind::ExpandableBlockquote => {
                QuoteEntityKind::Blockquote
            }
            MessageEntityKind::Mention
            | MessageEntityKind::Hashtag
            | MessageEntityKind::Cashtag
            | MessageEntityKind::BotCommand
            | MessageEntityKind::Url
            | MessageEntityKind::Email
            | MessageEntityKind::PhoneNumber
            | MessageEntityKind::TextLink { .. }
            | MessageEntityKind::TextMention { .. } => QuoteEntityKind::Link,
            MessageEntityKind::CustomEmoji { custom_emoji_id } => {
                QuoteEntityKind::CustomEmoji(custom_emoji_id.0.clone())
            }
        };
        out.push(QuoteEntity {
            offset_utf16: ent.offset,
            length_utf16: ent.length,
            kind,
        });
    }
    out
}

/// Convert Telegram `MessageEntity` list from a `Message` into serializable `QuoteEntity` items.
pub fn extract_quote_entities(msg: &Message) -> Vec<QuoteEntity> {
    let raw = msg.entities().or_else(|| msg.caption_entities());
    match raw {
        Some(list) => convert_message_entities(list),
        None => Vec::new(),
    }
}

/// Extract structured rich-card metadata for special message types (polls, voice, audio,
/// video notes, contacts, locations, venues, documents, giveaways, stories, and service events).
pub fn extract_special_card(msg: &Message) -> Option<QuoteSpecialCard> {
    if let Some(poll) = msg.poll() {
        return Some(QuoteSpecialCard::Poll {
            question: poll.question.clone(),
            is_quiz: matches!(poll.poll_type, PollType::Quiz),
            is_closed: poll.is_closed,
            total_voters: poll.total_voter_count,
            options: poll
                .options
                .iter()
                .map(|o| PollOptionCard {
                    text: o.text.clone(),
                    voter_count: o.voter_count,
                })
                .collect(),
        });
    }
    if let Some(voice) = msg.voice() {
        let seed = voice.file.unique_id.0.bytes().fold(
            u64::from(voice.duration.seconds()).wrapping_add(17),
            |acc, b| acc.wrapping_mul(31).wrapping_add(u64::from(b)),
        );
        return Some(QuoteSpecialCard::Voice {
            duration_secs: voice.duration.seconds(),
            seed,
        });
    }
    if let Some(audio) = msg.audio() {
        let title = audio
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| audio.file_name.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| "Аудиозапись".to_owned());
        return Some(QuoteSpecialCard::Audio {
            title,
            performer: audio.performer.clone(),
            duration_secs: audio.duration.seconds(),
            thumbnail_file_id: audio.thumbnail.as_ref().map(|t| t.file.id.0.clone()),
        });
    }
    if let Some(vn) = msg.video_note() {
        return Some(QuoteSpecialCard::VideoNote {
            duration_secs: vn.duration.seconds(),
        });
    }
    if let Some(contact) = msg.contact() {
        let name = match contact.last_name.as_deref() {
            Some(last) if !last.trim().is_empty() => format!("{} {last}", contact.first_name),
            _ => contact.first_name.clone(),
        };
        return Some(QuoteSpecialCard::Contact {
            name,
            phone: contact.phone_number.clone(),
        });
    }
    if let Some(venue) = msg.venue() {
        return Some(QuoteSpecialCard::Location {
            latitude: venue.location.latitude,
            longitude: venue.location.longitude,
            title: Some(venue.title.clone()),
            address: Some(venue.address.clone()),
        });
    }
    if let Some(loc) = msg.location() {
        return Some(QuoteSpecialCard::Location {
            latitude: loc.latitude,
            longitude: loc.longitude,
            title: None,
            address: None,
        });
    }
    if let Some(doc) = msg.document() {
        return Some(QuoteSpecialCard::Document {
            file_name: doc
                .file_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Файл".to_owned()),
            size_bytes: doc.file.size,
            mime: doc.mime_type.as_ref().map(|m| m.to_string()),
            thumbnail_file_id: doc.thumbnail.as_ref().map(|t| t.file.id.0.clone()),
        });
    }
    if let Some(gw) = msg.giveaway() {
        return Some(QuoteSpecialCard::Giveaway {
            title: format!("Розыгрыш · {} поб.", gw.winner_count),
            subtitle: format!("Итоги {}", gw.winners_selection_date.format("%d.%m.%Y")),
        });
    }
    if let Some(gww) = msg.giveaway_winners() {
        return Some(QuoteSpecialCard::Giveaway {
            title: "Победители розыгрыша".to_owned(),
            subtitle: format!("Победителей: {}", gww.winner_count),
        });
    }
    if let Some(gwc) = msg.giveaway_completed() {
        return Some(QuoteSpecialCard::Giveaway {
            title: "Розыгрыш завершен".to_owned(),
            subtitle: format!("Победителей: {}", gwc.winner_count),
        });
    }
    if let Some(story) = msg.story() {
        let chat_title = story
            .chat
            .title()
            .or_else(|| story.chat.first_name())
            .unwrap_or("Telegram")
            .to_owned();
        return Some(QuoteSpecialCard::Story { chat_title });
    }

    // Service messages (rendered as centered glass pills)
    if let Some(pinned) = msg.pinned_message() {
        let snippet = pinned
            .regular_message()
            .and_then(|m| m.text().or_else(|| m.caption()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let short: String = s.chars().take(40).collect();
                if s.chars().count() > 40 {
                    format!("Закреплено: «{short}…»")
                } else {
                    format!("Закреплено: «{short}»")
                }
            })
            .unwrap_or_else(|| "Закреплено сообщение".to_owned());
        return Some(QuoteSpecialCard::Service { text: snippet });
    }
    if let Some(title) = msg.new_chat_title() {
        return Some(QuoteSpecialCard::Service {
            text: format!("Название группы изменено на «{title}»"),
        });
    }
    if msg.new_chat_photo().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Фото группы обновлено".to_owned(),
        });
    }
    if msg.is_delete_chat_photo() {
        return Some(QuoteSpecialCard::Service {
            text: "Фото группы удалено".to_owned(),
        });
    }
    if let Some(members) = msg.new_chat_members() {
        let names: Vec<String> = members
            .iter()
            .take(4)
            .map(|u| u.first_name.clone())
            .collect();
        let text = if names.is_empty() {
            "Новые участники в группе".to_owned()
        } else {
            format!("В группе: {}", names.join(", "))
        };
        return Some(QuoteSpecialCard::Service { text });
    }
    if let Some(left) = msg.left_chat_member() {
        return Some(QuoteSpecialCard::Service {
            text: format!("{} покидает группу", left.first_name),
        });
    }
    if let Some(ftc) = msg.forum_topic_created() {
        return Some(QuoteSpecialCard::Service {
            text: format!("Создана тема «{}»", ftc.name),
        });
    }
    if let Some(fte) = msg.forum_topic_edited() {
        let text = match fte.name.as_deref() {
            Some(n) if !n.trim().is_empty() => format!("Тема переименована в «{n}»"),
            _ => "Значок темы изменен".to_owned(),
        };
        return Some(QuoteSpecialCard::Service { text });
    }
    if msg.forum_topic_closed().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема закрыта".to_owned(),
        });
    }
    if msg.forum_topic_reopened().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема снова открыта".to_owned(),
        });
    }
    if msg.general_forum_topic_hidden().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема «General» скрыта".to_owned(),
        });
    }
    if msg.general_forum_topic_unhidden().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема «General» снова показана".to_owned(),
        });
    }
    if let Some(boost) = msg.boost_added() {
        return Some(QuoteSpecialCard::Service {
            text: format!("Группа получила буст (+{})", boost.boost_count),
        });
    }
    if msg.video_chat_started().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Видеочат начат".to_owned(),
        });
    }
    if msg.video_chat_ended().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Видеочат завершен".to_owned(),
        });
    }
    if let Some(vcs) = msg.video_chat_scheduled() {
        return Some(QuoteSpecialCard::Service {
            text: format!(
                "Видеочат запланирован на {}",
                vcs.start_date.format("%d.%m %H:%M UTC")
            ),
        });
    }

    None
}

fn build_utf16_offset_map(text: &str) -> Vec<usize> {
    let mut map = Vec::with_capacity(text.len() + 1);
    for (byte_idx, ch) in text.char_indices() {
        for _ in 0..ch.len_utf16() {
            map.push(byte_idx);
        }
    }
    map.push(text.len());
    map
}

/// Extract UTF-8 byte ranges for code/pre/url entities so profanity detection skips code blocks and URLs.
pub fn extract_profanity_skip_ranges(text: &str, entities: &[QuoteEntity]) -> Vec<(usize, usize)> {
    let map = build_utf16_offset_map(text);
    let max_u16 = map.len().saturating_sub(1);
    let mut ranges = Vec::new();
    for ent in entities {
        if matches!(
            ent.kind,
            QuoteEntityKind::Code | QuoteEntityKind::Pre | QuoteEntityKind::Link
        ) {
            let s = map[ent.offset_utf16.min(max_u16)];
            let e = map[ent
                .offset_utf16
                .saturating_add(ent.length_utf16)
                .min(max_u16)];
            if s < e {
                ranges.push((s, e));
            }
        }
    }
    ranges
}

/// Extract normalized media type + (file_id, file_unique_id) for archival & media pool indexing.
pub fn extract_media_info(msg: &Message) -> (&'static str, Option<String>, Option<String>) {
    if let Some(photos) = msg.photo() {
        if let Some(best) = photos.last() {
            return (
                "photo",
                Some(best.file.id.0.clone()),
                Some(best.file.unique_id.0.clone()),
            );
        }
        return ("photo", None, None);
    }
    if let Some(anim) = msg.animation() {
        // Quotes show only a GIF thumbnail (or a real image/gif animation);
        // never download an undecodable MP4 payload for a quote preview.
        let quote_fid = anim
            .thumbnail
            .as_ref()
            .map(|t| t.file.id.0.clone())
            .or_else(|| {
                let mime = anim.mime_type.as_ref().map(|m| m.as_ref());
                // Расширение .gif доверяем только если MIME не задан или равен
                // application/octet-stream (как в image_document_hint): video/mp4
                // с именем fake.gif считается видео, и file_id не отдается.
                let gif_by_name = mime
                    .is_none_or(|m| m.eq_ignore_ascii_case("application/octet-stream"))
                    && anim
                        .file_name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".gif"));
                let is_gif =
                    mime.is_some_and(|m| m.eq_ignore_ascii_case("image/gif")) || gif_by_name;
                is_gif.then(|| anim.file.id.0.clone())
            });
        return ("animation", quote_fid, Some(anim.file.unique_id.0.clone()));
    }
    if let Some(sticker) = msg.sticker() {
        // Animated/video stickers have no decodable body: quotes use only
        // the thumbnail, never the .tgs/.webm file id.
        let fid = if sticker.is_animated() || sticker.is_video() {
            sticker.thumbnail.as_ref().map(|t| t.file.id.0.clone())
        } else {
            Some(sticker.file.id.0.clone())
        };
        return ("sticker", fid, Some(sticker.file.unique_id.0.clone()));
    }
    if let Some(video) = msg.video() {
        let fid = video
            .thumbnail
            .as_ref()
            .map(|t| t.file.id.0.clone())
            .unwrap_or_else(|| video.file.id.0.clone());
        return ("video", Some(fid), Some(video.file.unique_id.0.clone()));
    }
    if let Some(vn) = msg.video_note() {
        let fid = vn
            .thumbnail
            .as_ref()
            .map(|t| t.file.id.0.clone())
            .unwrap_or_else(|| vn.file.id.0.clone());
        return ("video_note", Some(fid), Some(vn.file.unique_id.0.clone()));
    }
    if let Some(voice) = msg.voice() {
        return (
            "voice",
            Some(voice.file.id.0.clone()),
            Some(voice.file.unique_id.0.clone()),
        );
    }
    if let Some(audio) = msg.audio() {
        return (
            "audio",
            Some(audio.file.id.0.clone()),
            Some(audio.file.unique_id.0.clone()),
        );
    }
    if let Some(doc) = msg.document() {
        return (
            "document",
            Some(doc.file.id.0.clone()),
            Some(doc.file.unique_id.0.clone()),
        );
    }
    if msg.poll().is_some() {
        return ("poll", None, None);
    }
    if msg.contact().is_some() {
        return ("contact", None, None);
    }
    if msg.venue().is_some() || msg.location().is_some() {
        return ("location", None, None);
    }
    if msg.story().is_some() {
        return ("story", None, None);
    }
    if msg.giveaway().is_some()
        || msg.giveaway_winners().is_some()
        || msg.giveaway_completed().is_some()
    {
        return ("giveaway", None, None);
    }
    ("text", None, None)
}

/// Sticker emoji metadata for quote rebuilds: .tgs/.webm stickers have no
/// decodable preview, so the archived emoji drives the Twemoji fallback.
pub fn extract_sticker_meta_json(msg: &Message) -> Option<serde_json::Value> {
    let emoji = msg.sticker()?.emoji.as_deref()?.trim();
    if emoji.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "kind": "sticker_meta",
        "emoji": emoji,
    }))
}

pub fn extract_forward_json(msg: &Message) -> Option<serde_json::Value> {
    let origin = msg.forward_origin()?;
    let val = match origin {
        teloxide::types::MessageOrigin::User { sender_user, .. } => {
            let name = match &sender_user.last_name {
                Some(l) if !l.trim().is_empty() => format!("{} {}", sender_user.first_name, l),
                _ => sender_user.first_name.clone(),
            };
            serde_json::json!({
                "kind": "user",
                "sender_id": sender_user.id.0 as i64,
                "avatar_user_id": sender_user.id.0 as i64,
                "sender_name": name,
            })
        }
        teloxide::types::MessageOrigin::HiddenUser {
            sender_user_name, ..
        } => {
            serde_json::json!({
                "kind": "hidden_user",
                "sender_name": sender_user_name,
            })
        }
        teloxide::types::MessageOrigin::Chat {
            sender_chat,
            author_signature,
            ..
        } => {
            let name = author_signature
                .clone()
                .or_else(|| sender_chat.title().map(str::to_owned))
                .unwrap_or_else(|| "Чат".to_owned());
            serde_json::json!({
                "kind": "chat",
                "sender_id": sender_chat.id.0,
                "sender_name": name,
            })
        }
        teloxide::types::MessageOrigin::Channel {
            chat,
            author_signature,
            ..
        } => {
            let name = chat
                .title()
                .map(str::to_owned)
                .or_else(|| author_signature.clone())
                .unwrap_or_else(|| "Канал".to_owned());
            serde_json::json!({
                "kind": "channel",
                "sender_id": chat.id.0,
                "sender_name": name,
            })
        }
    };
    Some(val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_context_links_only_to_addressable_messages() {
        let public: Chat = serde_json::from_value(serde_json::json!({
            "id": -1001234567183_i64, "type": "supergroup", "username": "sample_chat"
        }))
        .unwrap();
        let mut notice = "Оценка".to_owned();
        append_rating_context(&mut notice, &public, MessageId(37), Some("  \n"));
        assert_eq!(
            notice,
            "Оценка\n<a href=\"https://t.me/sample_chat/37\">к сообщению</a>"
        );

        let group: Chat = serde_json::from_value(serde_json::json!({
            "id": -123456, "type": "group", "title": "Группа"
        }))
        .unwrap();
        for (chat, id) in [(&group, 37), (&public, 0)] {
            let mut notice = "Оценка".to_owned();
            append_rating_context(&mut notice, chat, MessageId(id), None);
            assert_eq!(notice, "Оценка");
        }

        let mut notice = "Оценка".to_owned();
        append_rating_context(
            &mut notice,
            &public,
            MessageId(37),
            Some(" Пост для @name "),
        );
        assert_eq!(
            notice,
            "Оценка\n<blockquote>Пост для ＠name</blockquote>\n<a href=\"https://t.me/sample_chat/37\">к сообщению</a>"
        );
    }

    #[test]
    fn long_rating_context_is_cut_without_splitting_emoji_or_entities() {
        let chat: Chat = serde_json::from_value(serde_json::json!({
            "id": -123456, "type": "group", "title": "Группа"
        }))
        .unwrap();
        let mut notice = "Оценка".to_owned();
        let text = "👩‍💻&".repeat(800);
        append_rating_context(&mut notice, &chat, MessageId(37), Some(&text));
        let excerpt = notice
            .strip_prefix("Оценка\n<blockquote>")
            .unwrap()
            .strip_suffix("…</blockquote>")
            .unwrap();
        assert_eq!(excerpt, "👩‍💻&amp;".repeat(100));

        let mut notice = "Оценка".to_owned();
        append_rating_context(
            &mut notice,
            &chat,
            MessageId(37),
            Some("1\n2\r\n3\n4\n5\n6"),
        );
        assert_eq!(notice, "Оценка\n<blockquote>1\n2\r\n3\n4…</blockquote>");

        let mut notice = "Оценка".to_owned();
        append_rating_context(&mut notice, &chat, MessageId(37), Some("1\n2\n3\n4"));
        assert_eq!(notice, "Оценка\n<blockquote>1\n2\n3\n4</blockquote>");
    }

    #[test]
    fn splits_long_html_on_line_boundaries_within_utf16_limit() {
        let mut big = String::from("<b>Топ-100</b>\n\n");
        for i in 1..=100 {
            big.push_str(&format!("{i}. Программирование 🚀 ({})\n", 1000 - i));
        }
        let chunks = split_telegram_html(&big, 500);
        assert!(chunks.len() > 2);
        for c in &chunks {
            assert!(
                c.encode_utf16().count() <= 500,
                "chunk exceeded UTF-16 limit"
            );
        }
        assert_eq!(chunks.join("\n"), big);
    }

    #[test]
    fn keeps_short_messages_unwrapped_and_counts_visible_html_only() {
        let short_toxic = "Токсик чата: Иван 🙊";
        assert_eq!(
            format_telegram_html_chunks(short_toxic, MAX_TELEGRAM_HTML_UTF16),
            vec![short_toxic]
        );

        let at_limit_lines = ["строка"; DEFAULT_EXPANDABLE_HTML_MAX_LINES].join("\n");
        assert_eq!(
            format_telegram_html_chunks(&at_limit_lines, MAX_TELEGRAM_HTML_UTF16),
            vec![at_limit_lines]
        );

        let exact_limit_with_tags = format!(
            "<b>{}</b> <a href=\"https://www.anekdot.ru/id/123456/\">.</a>",
            "&lt;".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS - 2)
        );
        let chunks = format_telegram_html_chunks(&exact_limit_with_tags, MAX_TELEGRAM_HTML_UTF16);
        assert_eq!(chunks, vec![exact_limit_with_tags]);
    }

    #[test]
    fn collapses_long_plain_messages_like_jokes_by_chars_or_lines() {
        let long_joke = format!(
            "{} <a href=\"https://www.anekdot.ru/id/42/\">.</a>",
            "а".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 1)
        );
        let chunks = format_telegram_html_chunks(&long_joke, MAX_TELEGRAM_HTML_UTF16);
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].starts_with("<blockquote expandable>"));
        assert!(
            chunks[0].ends_with("<a href=\"https://www.anekdot.ru/id/42/\">.</a></blockquote>")
        );

        let over_limit_lines = ["Привет"; DEFAULT_EXPANDABLE_HTML_MAX_LINES + 1].join("\n");
        let chunks = format_telegram_html_chunks(&over_limit_lines, MAX_TELEGRAM_HTML_UTF16);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0],
            format!("<blockquote expandable>{over_limit_lines}</blockquote>")
        );

        // Zero thresholds disable collapsing cleanly.
        let disabled = format_telegram_html_chunks_with_thresholds(
            &long_joke,
            Some("Анекдот"),
            MAX_TELEGRAM_HTML_UTF16,
            CollapseThresholds {
                max_chars: 0,
                max_lines: 0,
            },
        );
        assert_eq!(disabled, vec![long_joke]);
    }

    #[test]
    fn keeps_leading_bold_header_outside_expandable_blockquote() {
        let mut rating = String::from("<b>Рейтинг чата</b>\n\n");
        for i in 1..=10 {
            rating.push_str(&format!("{i}. Участник {i}: {}\n", 100 - i));
        }
        let chunks = format_telegram_html_chunks_with_thresholds(
            &rating,
            None,
            MAX_TELEGRAM_HTML_UTF16,
            CollapseThresholds {
                max_chars: 100,
                max_lines: 6,
            },
        );
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].starts_with("<b>Рейтинг чата</b>\n<blockquote expandable>1. Участник 1"));
        assert!(chunks[0].ends_with("10. Участник 10: 90</blockquote>"));
    }

    #[test]
    fn interactive_panel_cleanup_respects_off_and_floors_enabled_ttls() {
        for (configured, expected) in [(0, 0), (10, 120), (45, 120), (300, 300)] {
            assert_eq!(
                interactive_panel_cleanup_ttl(configured),
                std::time::Duration::from_secs(expected),
            );
        }
    }

    #[test]
    fn never_double_wraps_existing_blockquote_or_pre() {
        let existing = format!(
            "<blockquote expandable>{}</blockquote>",
            "а".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 50)
        );
        assert_eq!(
            format_telegram_html_chunks(&existing, MAX_TELEGRAM_HTML_UTF16),
            vec![existing]
        );

        let pre = format!("<pre>{}</pre>", "x\n".repeat(20));
        assert_eq!(
            format_telegram_html_chunks(&pre, MAX_TELEGRAM_HTML_UTF16),
            vec![pre]
        );
    }

    #[test]
    fn multi_chunk_collapsible_messages_keep_balanced_tags_within_utf16_limit() {
        let mut big_top = String::from("<b>Топ-20 слов чата</b>\n\n");
        for i in 1..=100 {
            big_top.push_str(&format!("{i}. Программирование 🚀 ({})\n", 1000 - i));
        }
        let chunks = format_telegram_html_chunks(&big_top, 500);
        assert!(chunks.len() > 2);
        assert!(chunks[0].starts_with("<b>Топ-20 слов чата</b>\n<blockquote expandable>"));
        for (idx, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.encode_utf16().count() <= 500,
                "chunk {idx} exceeded UTF-16 limit"
            );
            assert_eq!(chunk.matches("<blockquote expandable>").count(), 1);
            assert_eq!(chunk.matches("</blockquote>").count(), 1);
            assert!(chunk.ends_with("</blockquote>"));
        }
    }

    #[test]
    fn adds_collapse_title_only_when_collapsed_and_escapes_html() {
        let short_joke = "Короткий анекдот.";
        assert_eq!(
            format_telegram_html_chunks_with_title(
                short_joke,
                Some("Анекдот:"),
                MAX_TELEGRAM_HTML_UTF16
            ),
            vec![short_joke]
        );

        let long_joke = "а".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 10);
        let chunks = format_telegram_html_chunks_with_title(
            &long_joke,
            Some("Анекдот <1>"),
            MAX_TELEGRAM_HTML_UTF16,
        );
        assert_eq!(
            chunks,
            vec![format!(
                "<b>Анекдот &lt;1&gt;:</b>\n<blockquote expandable>{long_joke}</blockquote>"
            )]
        );

        let with_own_header = format!(
            "<b>Свой заголовок</b>\n\n{}",
            "б".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 20)
        );
        let chunks = format_telegram_html_chunks_with_title(
            &with_own_header,
            Some("Fallback"),
            MAX_TELEGRAM_HTML_UTF16,
        );
        assert!(chunks[0].starts_with("<b>Свой заголовок</b>\n<blockquote expandable>"));
    }

    #[test]
    fn delete_callback_parsing_and_button_appending_work() {
        assert_eq!(parse_delete_callback("del:42"), Some((42, None)));
        assert_eq!(parse_delete_callback("del:0"), Some((0, None)));
        assert_eq!(parse_delete_callback("del:42:999"), Some((42, Some(999))));
        assert_eq!(parse_delete_callback("del:-1"), None);
        assert_eq!(parse_delete_callback("del:42:0"), None);
        assert_eq!(parse_delete_callback("del:42:1:2"), None);
        assert_eq!(parse_delete_callback("other:42"), None);

        let cb = delete_callback_data(i64::MAX, Some(i32::MAX));
        assert!(
            cb.len() <= 64,
            "callback_data must fit Telegram 64-byte cap"
        );

        let kb =
            InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback("OK", "st:1")]]);
        let with_del = append_delete_button(kb, 777, None);
        assert_eq!(with_del.inline_keyboard.len(), 2);
        let deduped = append_delete_button(with_del.clone(), 777, None);
        assert_eq!(deduped.inline_keyboard.len(), 2);

        let qset_kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
            "Style",
            "qset:1:style",
        )]]);
        let untouched = append_delete_button(qset_kb, 777, None);
        assert_eq!(untouched.inline_keyboard.len(), 1);
    }

    #[test]
    fn style_slovobot_keyboard_assigns_expected_button_styles() {
        let kb = InlineKeyboardMarkup::new(vec![
            vec![
                InlineKeyboardButton::callback("За", "tagv:5:yes"),
                InlineKeyboardButton::callback("Против", "tagv:5:no"),
                InlineKeyboardButton::callback("Отказаться", "tagv:5:veto"),
                InlineKeyboardButton::callback("Отменить", "tagv:5:cancel"),
            ],
            vec![
                InlineKeyboardButton::callback("Показать", "sh:deadbeef"),
                InlineKeyboardButton::callback("Удалить", "del:123"),
            ],
        ]);
        let styled = style_slovobot_keyboard(&kb);
        let rows = styled["inline_keyboard"].as_array().unwrap();
        assert_eq!(rows[0][0]["style"].as_str(), Some("success"));
        assert_eq!(rows[0][1]["style"].as_str(), Some("danger"));
        assert!(rows[0][2].get("style").is_none());
        assert_eq!(rows[0][3]["style"].as_str(), Some("danger"));
        assert_eq!(rows[1][0]["style"].as_str(), Some("primary"));
        assert_eq!(rows[1][1]["style"].as_str(), Some("danger"));
    }

    #[test]
    fn extract_media_info_handles_stickers_and_animations() {
        fn message_with(content_key: &str, content: serde_json::Value) -> teloxide::types::Message {
            let mut base = serde_json::json!({
                "message_id": 101,
                "date": 1_767_225_600,
                "chat": {"id": -1001234567890i64, "type": "supergroup", "title": "Медиа-тест"},
            });
            base[content_key] = content;
            serde_json::from_value(base).unwrap()
        }

        fn assert_sticker_meta(msg: &teloxide::types::Message, emoji: &str) {
            let parsed = extract_sticker_meta_json(msg).expect("sticker meta json");
            assert_eq!(parsed["kind"], serde_json::json!("sticker_meta"));
            assert_eq!(parsed["emoji"], serde_json::json!(emoji));
        }

        let msg = message_with(
            "animation",
            serde_json::json!({
                "file_id": "anim_raw",
                "file_unique_id": "u_anim",
                "width": 480,
                "height": 270,
                "duration": 2,
                "mime_type": "video/mp4",
                "thumbnail": {
                    "file_id": "anim_thumb",
                    "file_unique_id": "u_anim_thumb",
                    "width": 160,
                    "height": 90,
                },
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "animation");
        assert_eq!(file_id.as_deref(), Some("anim_thumb"));
        assert_eq!(unique_id.as_deref(), Some("u_anim"));

        let msg = message_with(
            "animation",
            serde_json::json!({
                "file_id": "anim_raw2",
                "file_unique_id": "u_anim2",
                "width": 480,
                "height": 270,
                "duration": 1,
                "mime_type": "video/mp4",
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "animation");
        assert!(file_id.is_none());
        assert_eq!(unique_id.as_deref(), Some("u_anim2"));

        let msg = message_with(
            "animation",
            serde_json::json!({
                "file_id": "gif_anim",
                "file_unique_id": "u_gif",
                "width": 320,
                "height": 320,
                "duration": 2,
                "mime_type": "image/gif",
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "animation");
        assert_eq!(file_id.as_deref(), Some("gif_anim"));
        assert_eq!(unique_id.as_deref(), Some("u_gif"));

        // video/mp4 с именем fake.gif без миниатюры: превью не скачиваем.
        let msg = message_with(
            "animation",
            serde_json::json!({
                "file_id": "fake_gif",
                "file_unique_id": "u_fake_gif",
                "mime_type": "video/mp4",
                "file_name": "fake.gif",
                "width": 480,
                "height": 270,
                "duration": 2,
            }),
        );
        let (kind, file_id, _unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "animation");
        assert!(
            file_id.is_none(),
            "video/mp4 с именем fake.gif без миниатюры должен давать file_id None"
        );

        // octet-stream с именем loop.gif: расширению .gif доверяем.
        let msg = message_with(
            "animation",
            serde_json::json!({
                "file_id": "oct_gif",
                "file_unique_id": "u_oct_gif",
                "mime_type": "application/octet-stream",
                "file_name": "loop.gif",
                "width": 320,
                "height": 240,
                "duration": 1,
            }),
        );
        let (kind, file_id, _unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "animation");
        assert_eq!(
            file_id.as_deref(),
            Some("oct_gif"),
            "application/octet-stream с именем loop.gif должен доверять расширению .gif"
        );

        let msg = message_with(
            "sticker",
            serde_json::json!({
                "file_id": "st_static",
                "file_unique_id": "u_static",
                "type": "regular",
                "width": 512,
                "height": 512,
                "is_animated": false,
                "is_video": false,
                "emoji": "😎",
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "sticker");
        assert_eq!(file_id.as_deref(), Some("st_static"));
        assert_eq!(unique_id.as_deref(), Some("u_static"));
        assert_sticker_meta(&msg, "😎");

        let msg = message_with(
            "sticker",
            serde_json::json!({
                "file_id": "tgs_raw",
                "file_unique_id": "u_tgs",
                "type": "regular",
                "width": 320,
                "height": 320,
                "is_animated": true,
                "is_video": false,
                "thumbnail": {
                    "file_id": "tgs_thumb",
                    "file_unique_id": "u_tgs_thumb",
                    "width": 512,
                    "height": 512,
                },
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "sticker");
        assert_eq!(file_id.as_deref(), Some("tgs_thumb"));
        assert_eq!(unique_id.as_deref(), Some("u_tgs"));

        let msg = message_with(
            "sticker",
            serde_json::json!({
                "file_id": "tgs_raw2",
                "file_unique_id": "u_tgs2",
                "type": "regular",
                "width": 320,
                "height": 320,
                "is_animated": true,
                "is_video": false,
                "emoji": "🔥",
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "sticker");
        assert!(file_id.is_none());
        assert_eq!(unique_id.as_deref(), Some("u_tgs2"));
        assert_sticker_meta(&msg, "🔥");

        let msg = message_with(
            "sticker",
            serde_json::json!({
                "file_id": "webm_st",
                "file_unique_id": "u_webm",
                "type": "regular",
                "width": 256,
                "height": 256,
                "is_animated": false,
                "is_video": true,
            }),
        );
        let (kind, file_id, unique_id) = extract_media_info(&msg);
        assert_eq!(kind, "sticker");
        assert!(file_id.is_none());
        assert_eq!(unique_id.as_deref(), Some("u_webm"));
        assert!(extract_sticker_meta_json(&msg).is_none());
    }
}
