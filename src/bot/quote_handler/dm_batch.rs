use std::collections::HashSet;
use std::time::Duration;

use dashmap::mapref::entry::Entry;
use futures_util::stream::{self, StreamExt};
use teloxide::prelude::*;
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::{Instrument, Span, field, info_span, warn};

use crate::bot::telegram::send_html;
use crate::bot::{AppBot, AppState};
use crate::db::archive::ArchivedMessage;
use crate::db::quotes::{self, QuoteSettings};
use crate::error::AppResult;
use crate::observability::{HandlerKind, record_span_error};
use crate::render::{QuoteBackdrop, QuoteBubbleStyle, QuoteOutputFormat};

use super::render::{
    HydrateOptions, hydrate_bubbles_with_avatars, message_to_archived, render_and_send_quote,
};

const MAX_BATCH_AGE: Duration = Duration::from_secs(6);

pub struct PendingForwardBatch {
    pub items: Vec<ArchivedMessage>,
    pub first_seen: Instant,
    pub timer: AbortHandle,
    pub last_msg_id: teloxide::types::MessageId,
}

/// Queue a DM forwarded message into a short debounce window so consecutive forwards
/// merge into a single multi-bubble quote sticker with zero pre-debounce network delay!
pub async fn enqueue_dm_forwarded_quote(
    bot: AppBot,
    state: AppState,
    msg: &Message,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let user_id = msg
        .from
        .as_ref()
        .map(|u| u.id.0 as i64)
        .unwrap_or(chat_id.0);

    let archived = message_to_archived(msg);
    let key = (chat_id.0, user_id);
    let max_msgs = state.cfg.quotes.max_messages;
    let debounce = Duration::from_millis(state.cfg.quotes.dm_forward_debounce_ms);
    let new_batch = |archived| {
        let first_seen = Instant::now();
        PendingForwardBatch {
            items: vec![archived],
            first_seen,
            timer: spawn_dm_flush_timer(
                &bot,
                &state,
                key,
                chat_id,
                msg.id,
                first_seen + debounce.min(MAX_BATCH_AGE),
            ),
            last_msg_id: msg.id,
        }
    };

    let flush_now_batch = match state.dm_forward_batches.entry(key) {
        Entry::Occupied(mut occ) => {
            let entry = occ.get_mut();
            entry.timer.abort();

            let now = Instant::now();
            let hard_deadline = entry.first_seen + MAX_BATCH_AGE;
            let incoming_key = archived.bubble_key();
            let keys: HashSet<_> = entry
                .items
                .iter()
                .map(ArchivedMessage::bubble_key)
                .collect();
            let logical_count = keys.len() + usize::from(!keys.contains(&incoming_key));
            let has_album = incoming_key.is_ok() || keys.iter().any(Result::is_ok);
            if now >= hard_deadline || logical_count > max_msgs {
                Some(std::mem::replace(entry, new_batch(archived)))
            } else {
                entry.items.push(archived);
                entry.last_msg_id = msg.id;
                // Keep listening for more album items even if all logical slots are taken.
                let should_flush =
                    (logical_count == max_msgs && !has_album) || entry.items.len() >= max_msgs * 10;
                if should_flush {
                    Some(occ.remove())
                } else {
                    entry.timer = spawn_dm_flush_timer(
                        &bot,
                        &state,
                        key,
                        chat_id,
                        msg.id,
                        (now + debounce).min(hard_deadline),
                    );
                    None
                }
            }
        }
        Entry::Vacant(vac) => {
            let flush = max_msgs == 1 && archived.bubble_key().is_err();
            let batch = new_batch(archived);
            if flush {
                batch.timer.abort();
                Some(batch)
            } else {
                vac.insert(batch);
                None
            }
        }
    };

    if let Some(batch) = flush_now_batch {
        let bot_c = bot;
        let state_c = state.clone();
        state.tasks.spawn(async move {
            render_dm_batch(&bot_c, &state_c, chat_id, batch, false).await;
        });
    }

    Ok(())
}

fn spawn_dm_flush_timer(
    bot: &AppBot,
    state: &AppState,
    key: (i64, i64),
    chat_id: ChatId,
    last_msg_id: teloxide::types::MessageId,
    deadline: Instant,
) -> AbortHandle {
    let bot = bot.clone();
    let state = state.clone();
    let tasks = state.tasks.clone();
    tasks
        .spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some((_, batch)) = state
                .dm_forward_batches
                .remove_if(&key, |_, batch| batch.last_msg_id == last_msg_id)
            {
                render_dm_batch(&bot, &state, chat_id, batch, false).await;
            }
        })
        .abort_handle()
}

/// Flush every pending DM forwarded quote batch during graceful shutdown before closing PostgreSQL.
pub async fn flush_all_dm_batches(bot: &AppBot, state: &AppState) {
    let keys: Vec<(i64, i64)> = state
        .dm_forward_batches
        .iter()
        .map(|entry| *entry.key())
        .collect();
    if keys.is_empty() {
        return;
    }
    stream::iter(keys)
        .for_each_concurrent(4, |key| async move {
            if let Some((_, batch)) = state.dm_forward_batches.remove(&key) {
                batch.timer.abort();
                render_dm_batch(bot, state, ChatId(key.0), batch, true).await;
            }
        })
        .await;
}

async fn render_dm_batch(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    batch: PendingForwardBatch,
    draining: bool,
) {
    if batch.items.is_empty() {
        return;
    }
    let permit = if draining {
        state.renderer.admit().await.ok()
    } else {
        state.renderer.try_admit().ok()
    };
    let Some(_permit) = permit else {
        let _ = send_html(
            bot,
            &state.metrics,
            chat_id,
            None,
            Some(batch.last_msg_id),
            super::render::QUOTE_BUSY,
        )
        .await;
        return;
    };

    let span = info_span!(
        "dm.batch.render",
        otel.kind = "internal",
        quotly.items = batch.items.len(),
        quotly.bubbles = field::Empty,
        error.kind = field::Empty,
    );
    render_dm_items(bot, state, chat_id, batch)
        .instrument(span)
        .await;
}

async fn render_dm_items(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    batch: PendingForwardBatch,
) {
    let settings =
        quotes::get_or_default_settings(state.db.pool(), chat_id.0, state.cfg.quotes.default_scale)
            .await
            .unwrap_or_else(|_| {
                QuoteSettings::default_for(chat_id.0, state.cfg.quotes.default_scale)
            });

    let (bubbles, avatar_user_ids) = hydrate_bubbles_with_avatars(
        bot,
        state,
        &batch.items,
        HydrateOptions {
            include_reply: settings.include_reply,
            include_media: settings.include_media,
            text_only: false,
            allow_album_collage: settings.include_media,
            fetch_albums_from_db: false,
            show_role_badge: false,
            show_topic_badge: false,
            first_quote_override: None,
        },
    )
    .await;

    Span::current().record("quotly.bubbles", bubbles.len());
    let style = QuoteBubbleStyle::from_db(&settings.bubble_style);
    let backdrop = QuoteBackdrop::from_db(&settings.backdrop_style);
    let output_format = if settings.output_format.eq_ignore_ascii_case("img")
        || settings.output_format.eq_ignore_ascii_case("image")
    {
        QuoteOutputFormat::BackdropPhoto { backdrop }
    } else {
        QuoteOutputFormat::WebpSticker {
            exact_512_edge: false,
        }
    };

    let stored_ctx = super::actions::StoredQuoteContext {
        message_ids: Vec::new(),
        fallback_bubbles: bubbles
            .iter()
            .zip(&avatar_user_ids)
            .map(|(b, uid)| super::actions::StoredFallbackBubble {
                sender_id: b.sender_id,
                sender_name: b.sender_name.clone(),
                text: b.text.clone(),
                avatar_user_id: *uid,
            })
            .collect(),
        include_reply: settings.include_reply,
        include_media: settings.include_media,
        text_only: false,
        smart_crop: settings.smart_crop,
        show_role_badge: false,
        show_topic_badge: false,
        style: style.as_db().to_owned(),
        backdrop: backdrop.as_db().to_owned(),
        sticker_emoji: settings.sticker_emoji.clone(),
        is_group: false,
        command_message_id: None,
    };

    if let Err(err) = render_and_send_quote(
        bot,
        state,
        chat_id,
        None,
        Some(batch.last_msg_id),
        bubbles,
        style,
        output_format,
        false,
        false,
        settings.smart_crop,
        Some((&stored_ctx, None)),
        None,
    )
    .await
    {
        record_span_error(&err);
        state
            .metrics
            .record_handler_error(HandlerKind::DmBatch, &err);
        warn!(
            target: super::LOG_TARGET,
            error = %err,
            chat_id = chat_id.0,
            "failed rendering DM forwarded quote batch"
        );
    }
}
