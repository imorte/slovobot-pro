mod actions;
mod dm_batch;
mod pack_helpers;
mod pack_import;
mod pack_stickers;
mod packs;
mod qtop;
mod render;
mod settings;

#[cfg(test)]
mod tests;

pub use crate::bot::telegram::extract_forward_json;
pub use actions::handle_quote_action_callback;
pub use dm_batch::{PendingForwardBatch, enqueue_dm_forwarded_quote, flush_all_dm_batches};
pub use pack_import::PendingPackImport;
pub use pack_stickers::{handle_quote_delete, handle_quote_position, handle_quote_save};
pub use packs::{PendingPackCreation, handle_qpack_callback, handle_quote_pack_command};
pub use qtop::{handle_qtop_callback, handle_sticker_top_command};
pub use render::{handle_quote_command, message_to_archived};
pub use settings::{handle_qsettings_callback, handle_qsettings_command};

use teloxide::payloads::SendMessageSetters;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardMarkup, LinkPreviewOptions, ParseMode, ReplyParameters, ThreadId,
};

use crate::bot::AppBot;
use crate::bot::telegram::is_thread_not_found;
use crate::error::AppResult;
use crate::observability::Metrics;

// Keep tracing filters on the original module target.
const LOG_TARGET: &str = module_path!();

async fn send_html_returning(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
) -> AppResult<Message> {
    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };

    let build = |tid: Option<ThreadId>| {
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
        req
    };

    match build(thread_id).await {
        Ok(m) => Ok(m),
        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
            metrics.record_telegram_error(&err);
            Ok(build(None).await?)
        }
        Err(err) => Err(err.into()),
    }
}

async fn send_html_kb_message(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    kb: InlineKeyboardMarkup,
) -> AppResult<Message> {
    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };

    let build = |tid: Option<ThreadId>, markup: InlineKeyboardMarkup| {
        let mut req = bot
            .send_message(chat_id, html)
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview.clone())
            .reply_markup(markup);
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        if let Some(r) = reply_to {
            req = req.reply_parameters(ReplyParameters::new(r).allow_sending_without_reply());
        }
        req
    };

    match build(thread_id, kb.clone()).await {
        Ok(m) => Ok(m),
        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
            metrics.record_telegram_error(&err);
            Ok(build(None, kb).await?)
        }
        Err(err) => Err(err.into()),
    }
}

async fn send_html_with_kb(
    bot: &AppBot,
    metrics: &Metrics,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    html: &str,
    kb: InlineKeyboardMarkup,
) -> AppResult<()> {
    send_html_kb_message(bot, metrics, chat_id, thread_id, reply_to, html, kb)
        .await
        .map(|_| ())
}
