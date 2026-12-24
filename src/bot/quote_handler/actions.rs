//! Контекстные inline-кнопки для стикеров `/q` (`qt:v`, `qt:t`).
//! На нативном macOS Telegram кнопки под самим стикером сразу не видны, поэтому
//! бот отправляет стикер и отдельное текстовое сообщение с кнопками в ответ на него.
//! Callbackdata кнопок панели несут id исходного стикера
//! (`qt:<sticker_msg_id>:v|t|done`), а legacy-кнопки прямо на стикере
//! (`qt:v`, `qt:t`) продолжают работать. Голосование участников за
//! сохранение цитаты в стикерпак группы (`5` голосов или `1` клик админа).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use image::RgbaImage;

use moka::sync::Cache as SyncCache;
use serde::{Deserialize, Serialize};
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageReplyMarkupSetters};
use teloxide::prelude::*;
use teloxide::types::{
    ChatId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputSticker, MessageId,
    StickerFormat, ThreadId, UserId,
};
use tokio::sync::Mutex;
use tracing::warn;

use crate::bot::avatar::{fetch_user_active_emoji_status_id, fetch_user_avatar};
use crate::bot::telegram::{
    CONTENT_AUTO_CLEANUP_SECS, append_delete_button, extract_delete_owner, is_chat_admin_cached,
    is_group_chat, lookup_command_owner, record_bot_message_owner, record_bot_message_trigger,
    record_bot_reply_group, schedule_linked_message_cleanup, send_ephemeral_html_keep_parent,
    send_webp_sticker,
};
use crate::bot::{AppBot, AppState};
use crate::db::archive::{self, ArchivedMessage};
use crate::db::quotes;
use crate::error::AppResult;
use crate::features::text::escape_html;
use crate::observability::{StickerPackOp, StickerPackOutcome};
use crate::render::{QuoteBubbleStyle, QuoteOutputFormat, QuoteRenderJob, QuoteStatusEmoji};

use super::render::{
    HydrateOptions, collect_twemoji_texts, fetch_custom_emojis_batch, hydrate_bubbles,
};

pub(super) const PACK_VOTE_THRESHOLD: i64 = 5;
const MAX_REGULAR_STICKERS_PER_PACK: i32 = 120;
const QUOTE_CONTEXT_TTL_SECS: i64 = 24 * 3600;
const QUOTE_ACTION_COOLDOWN_SECS: u64 = 10;
const QUOTE_CONTROLS_TEXT: &str = "👇 Действия с цитатой";

fn quote_action_cooldown_cache() -> &'static SyncCache<(i64, i32, u8), ()> {
    static CACHE: OnceLock<SyncCache<(i64, i32, u8), ()>> = OnceLock::new();
    CACHE.get_or_init(|| {
        SyncCache::builder()
            .max_capacity(2_048)
            .time_to_live(Duration::from_secs(QUOTE_ACTION_COOLDOWN_SECS))
            .build()
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredQuoteContext {
    pub message_ids: Vec<i32>,
    #[serde(default)]
    pub fallback_bubbles: Vec<StoredFallbackBubble>,
    pub include_reply: bool,
    pub include_media: bool,
    pub text_only: bool,
    pub smart_crop: bool,
    pub show_role_badge: bool,
    pub show_topic_badge: bool,
    pub style: String,
    pub backdrop: String,
    pub sticker_emoji: String,
    pub is_group: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_message_id: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredFallbackBubble {
    pub sender_id: i64,
    pub sender_name: String,
    pub text: String,
    /// Владелец аватарки и emoji-статуса для восстановления на fallback-пути.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_user_id: Option<i64>,
}

pub(super) fn group_quote_keyboard(votes: i64, saved: bool) -> InlineKeyboardMarkup {
    let pack_btn = if saved {
        InlineKeyboardButton::callback("✅ В паке", "qt:done")
    } else {
        InlineKeyboardButton::callback(format!("📌 В пак ({votes}/{PACK_VOTE_THRESHOLD})"), "qt:v")
    };
    InlineKeyboardMarkup::new(vec![vec![pack_btn]])
}

pub(super) fn dm_quote_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "✨ Стиль",
        "qt:t",
    )]])
}

/// Клавиатура панели-сообщения, отправляемого в ответ на стикер. Callbackdata
/// несут id исходного стикера (`qt:<sticker_msg_id>:<action>`), чтобы колбэк
/// надежно связывался именно с исходным стикером, а не с панелью кнопок.
pub(super) fn quote_controls_keyboard(
    sticker_msg_id: i32,
    votes: i64,
    saved: bool,
    is_group: bool,
) -> InlineKeyboardMarkup {
    let prefix = format!("qt:{sticker_msg_id}:");
    let pack_btn = if saved {
        InlineKeyboardButton::callback("✅ В паке", format!("{prefix}done"))
    } else {
        InlineKeyboardButton::callback(
            format!("📌 В пак ({votes}/{PACK_VOTE_THRESHOLD})"),
            format!("{prefix}v"),
        )
    };
    let buttons = if is_group {
        vec![pack_btn]
    } else {
        vec![InlineKeyboardButton::callback(
            "✨ Стиль",
            format!("{prefix}t"),
        )]
    };
    InlineKeyboardMarkup::new(vec![buttons])
}

/// Пересобирает клавиатуру в том же формате, в котором кнопки были отправлены:
/// legacy-кнопки на стикере используют `qt:<action>`, панель — `qt:<id>:<action>`.
#[allow(clippy::too_many_arguments)]
fn quote_keyboard_for(
    state: &AppState,
    chat_id: ChatId,
    panel_msg: &Message,
    sticker_msg_id: i32,
    legacy: bool,
    is_group: bool,
    votes: i64,
    saved: bool,
) -> InlineKeyboardMarkup {
    if legacy {
        if is_group {
            group_quote_keyboard(votes, saved)
        } else {
            dm_quote_keyboard()
        }
    } else {
        let kb = quote_controls_keyboard(sticker_msg_id, votes, saved, is_group);
        if is_group {
            let owner_uid = extract_delete_owner(panel_msg)
                .or_else(|| state.bot_message_owners.get(&(chat_id.0, panel_msg.id.0)))
                .or_else(|| state.bot_message_owners.get(&(chat_id.0, sticker_msg_id)))
                .unwrap_or(0);
            append_delete_button(kb, owner_uid, Some(sticker_msg_id))
        } else {
            kb
        }
    }
}

/// Отправляет стикер `/q` и отдельное текстовое сообщение с кнопками, отвечающее
/// на стикер. На нативном macOS Telegram кнопки под самим стикером сразу не видны,
/// поэтому панель вынесена в reply-сообщение; контекст и автоочистка привязаны
/// к id стикера, а кнопки панели ссылаются на него через callback data.
///
/// `command_msg_id`: id исходного сообщения с командой `/q` (в отличие от
/// `reply_to`, которое может указывать на цитируемое сообщение). В групповом чате
/// стикер, панель кнопок и сама команда связываются в единую цепочку автоочистки.
#[allow(clippy::too_many_arguments)]
pub(super) async fn send_quote_sticker_with_controls(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<MessageId>,
    bytes: Vec<u8>,
    ctx: &StoredQuoteContext,
    source_message_id: Option<i32>,
    command_msg_id: Option<MessageId>,
) -> AppResult<()> {
    let sent = send_webp_sticker(bot, &state.metrics, chat_id, thread_id, reply_to, bytes).await?;
    let mut ctx_saved = false;
    match serde_json::to_value(ctx) {
        Ok(payload) => {
            if let Err(err) = quotes::save_quote_sticker_context(
                state.db.pool(),
                chat_id.0,
                sent.id.0,
                source_message_id,
                thread_id.map(|t| i64::from(t.0.0)),
                &payload,
                QUOTE_CONTEXT_TTL_SECS,
            )
            .await
            {
                warn!(chat_id = chat_id.0, error = %err, "failed saving quote sticker context");
            } else {
                ctx_saved = true;
            }
        }
        Err(err) => {
            warn!(chat_id = chat_id.0, error = %err, "failed serializing quote sticker context");
        }
    }
    let effective_trigger =
        command_msg_id.or_else(|| ctx.command_message_id.filter(|&id| id > 0).map(MessageId));
    let owner_uid = if ctx.is_group {
        lookup_command_owner(state, chat_id, effective_trigger)
    } else {
        None
    };
    if ctx.is_group {
        record_bot_message_owner(state, chat_id, sent.id, owner_uid);
        record_bot_message_trigger(state, chat_id, sent.id, effective_trigger);
    }
    let controls = if ctx_saved {
        let kb = quote_controls_keyboard(sent.id.0, 0, false, ctx.is_group);
        let kb = if ctx.is_group {
            append_delete_button(kb, owner_uid.unwrap_or(0), Some(sent.id.0))
        } else {
            kb
        };
        match super::send_html_kb_message(
            bot,
            &state.metrics,
            chat_id,
            thread_id,
            Some(sent.id),
            QUOTE_CONTROLS_TEXT,
            kb,
        )
        .await
        {
            Ok(controls) => {
                if ctx.is_group {
                    record_bot_message_owner(state, chat_id, controls.id, owner_uid);
                    record_bot_message_trigger(state, chat_id, controls.id, effective_trigger);
                    record_bot_reply_group(state, chat_id, &[sent.id.0, controls.id.0]);
                }
                Some(controls)
            }
            Err(err) => {
                warn!(chat_id = chat_id.0, error = %err, "failed sending quote controls");
                None
            }
        }
    } else {
        None
    };
    if ctx.is_group
        && state
            .chat_settings()
            .auto_cleanup_secs(chat_id.0)
            .await
            .unwrap_or(0)
            > 0
    {
        let ttl = Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS);
        let group_root = effective_trigger.or(Some(sent.id));
        if let Err(err) = schedule_linked_message_cleanup(
            bot,
            state,
            chat_id,
            sent.id,
            ttl,
            effective_trigger,
            group_root,
        )
        .await
        {
            warn!(chat_id = chat_id.0, error = %err, "failed scheduling quote sticker cleanup");
        }
        if let Some(controls) = &controls
            && let Err(err) = schedule_linked_message_cleanup(
                bot,
                state,
                chat_id,
                controls.id,
                ttl,
                effective_trigger,
                group_root,
            )
            .await
        {
            warn!(chat_id = chat_id.0, error = %err, "failed scheduling quote controls cleanup");
        }
    }
    Ok(())
}

/// Обрабатывает callback кнопок цитаты: `qt:<sticker_msg_id>:<s|p|v|t|done>` для
/// панели-сообщения и legacy `qt:<s|p|v|t|done>` для старых кнопок на стикере.
pub async fn handle_quote_action_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let Some(rest) = data.strip_prefix("qt:") else {
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };

    // Панель-сообщение несет id исходного стикера в callback data:
    // `qt:<sticker_msg_id>:<action>`. Если id нет — это legacy-кнопка прямо на
    // стикере, и целью остается сообщение с кнопками (оно же стикер).
    let (sticker_msg_id, legacy, action) = match rest.rsplit_once(':').and_then(|(id_str, act)| {
        id_str
            .parse::<i32>()
            .ok()
            .filter(|id| *id > 0)
            .map(|id| (id, act))
    }) {
        Some((id, act)) => (id, false, act),
        None => (msg.id.0, true, rest),
    };

    let chat_id = msg.chat.id;
    let ctx_row =
        quotes::get_quote_sticker_context(state.db.pool(), chat_id.0, sticker_msg_id).await?;

    let valid_target = if legacy {
        msg.sticker().is_some()
    } else {
        let reply_ok = match msg.reply_to_message() {
            Some(reply)
                if msg.is_topic_message && msg.thread_id.is_some_and(|t| t.0.0 == reply.id.0) =>
            {
                true
            }
            Some(reply) => reply.id.0 == sticker_msg_id,
            None => true,
        };
        msg.sticker().is_none() && reply_ok && ctx_row.is_some()
    };
    if !valid_target || !matches!(action, "t" | "v" | "done") {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Кнопка цитаты устарела.")
            .await;
        return Ok(());
    }
    let _ = super::super::telegram::cancel_message_cleanup(state, chat_id, msg.id).await;
    let _ =
        super::super::telegram::cancel_message_cleanup(state, chat_id, MessageId(sticker_msg_id))
            .await;

    if action == "done" {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта цитата уже сохранена в стикерпак чата.")
            .await;
        return Ok(());
    }

    let thread_id = msg.thread_id;
    let is_group = is_group_chat(&msg.chat);
    let Some(row) = ctx_row else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Контекст цитаты устарел. Вызовите /q еще раз.")
            .show_alert(true)
            .await;
        let _ = bot
            .edit_message_reply_markup(chat_id, msg.id)
            .reply_markup(InlineKeyboardMarkup::default())
            .await;
        return Ok(());
    };
    let Ok(mut stored) = serde_json::from_value::<StoredQuoteContext>(row.payload_json) else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Не удалось прочитать контекст цитаты.")
            .show_alert(true)
            .await;
        return Ok(());
    };

    match action {
        "t" => {
            if is_group_chat(&msg.chat) {
                let _ = bot.answer_callback_query(q.id.clone()).await;
                return Ok(());
            }
            let cd_key = (chat_id.0, sticker_msg_id, 3u8);
            let cd_cache = quote_action_cooldown_cache();
            if cd_cache.get(&cd_key).is_some() {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Подождите пару секунд перед повторным нажатием.")
                    .await;
                return Ok(());
            }
            let Ok(_permit) = state.renderer.try_admit() else {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Рендерер занят, попробуйте через пару секунд.")
                    .await;
                return Ok(());
            };
            cd_cache.insert(cd_key, ());
            let _ = bot.answer_callback_query(q.id.clone()).await;

            stored.style = if stored.style.eq_ignore_ascii_case("classic") {
                "glass".to_owned()
            } else {
                "classic".to_owned()
            };

            let bubbles = rebuild_bubbles(bot, state, chat_id.0, &stored).await?;
            if bubbles.is_empty() {
                send_ephemeral_html_keep_parent(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Исходное сообщение для цитаты больше недоступно в архиве.",
                )
                .await?;
                return Ok(());
            }

            let twemoji_texts = collect_twemoji_texts(&bubbles);
            let twemoji_map = state
                .assets
                .prefetch_twemojis_for_texts(twemoji_texts)
                .await;
            let job = QuoteRenderJob {
                messages: bubbles,
                scale: state.cfg.quotes.default_scale.clamp(1.0, 4.0),
                style: QuoteBubbleStyle::from_db(&stored.style),
                output_format: QuoteOutputFormat::WebpSticker {
                    exact_512_edge: false,
                },
                show_role_badge: stored.show_role_badge,
                show_topic_badge: stored.show_topic_badge,
                smart_crop: stored.smart_crop,
                twemoji_map,
            };
            let rendered = state.renderer.render(job).await?;
            send_quote_sticker_with_controls(
                bot,
                state,
                chat_id,
                thread_id,
                Some(MessageId(sticker_msg_id)),
                rendered.bytes,
                &stored,
                row.source_message_id,
                None,
            )
            .await?;
        }
        "v" => {
            if !is_group_chat(&msg.chat) {
                let _ = bot.answer_callback_query(q.id.clone()).await;
                return Ok(());
            }
            if row.saved_to_pack {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Эта цитата уже в стикерпаке чата.")
                    .await;
                return Ok(());
            }
            let is_admin = is_chat_admin_cached(bot, state, chat_id, q.from.id).await;
            let (inserted, votes) = quotes::record_quote_pack_vote(
                state.db.pool(),
                chat_id.0,
                sticker_msg_id,
                q.from.id.0 as i64,
            )
            .await?;
            if inserted {
                state
                    .metrics
                    .bot_quote_pack_votes_total
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }

            if !is_admin && votes < PACK_VOTE_THRESHOLD {
                let toast = if inserted {
                    format!("Голос учтен ({votes}/{PACK_VOTE_THRESHOLD})!")
                } else {
                    format!("Вы уже голосовали ({votes}/{PACK_VOTE_THRESHOLD}).")
                };
                if let Ok(Some((saved_now, votes_now))) =
                    quotes::get_quote_pack_vote_state(state.db.pool(), chat_id.0, sticker_msg_id)
                        .await
                {
                    let _ = bot
                        .edit_message_reply_markup(chat_id, msg.id)
                        .reply_markup(quote_keyboard_for(
                            state,
                            chat_id,
                            msg,
                            sticker_msg_id,
                            legacy,
                            is_group,
                            votes_now,
                            saved_now,
                        ))
                        .await;
                }
                let _ = bot.answer_callback_query(q.id.clone()).text(toast).await;
                return Ok(());
            }

            if !quotes::claim_quote_pack_save(state.db.pool(), chat_id.0, sticker_msg_id).await? {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Цитата уже сохраняется в стикерпак.")
                    .await;
                return Ok(());
            }
            // Подтверждаем callback сразу до долгого рендера и сетевых запросов.
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Сохраняю цитату в стикерпак…")
                .await;

            let save_res = save_voted_quote_to_pack(
                bot,
                state,
                chat_id,
                row.source_message_id,
                q.from.id.0 as i64,
                &stored,
            )
            .await;

            match save_res {
                Ok(SaveVoteOutcome::Added {
                    pack_title,
                    pack_name,
                    count,
                }) => {
                    let _ = bot
                        .edit_message_reply_markup(chat_id, msg.id)
                        .reply_markup(quote_keyboard_for(
                            state,
                            chat_id,
                            msg,
                            sticker_msg_id,
                            legacy,
                            is_group,
                            votes.max(PACK_VOTE_THRESHOLD),
                            true,
                        ))
                        .await;
                    let html = format!(
                        "✅ Цитата добавлена в стикерпак <a href=\"https://t.me/addstickers/{}\">{}</a> ({count}/{MAX_REGULAR_STICKERS_PER_PACK}).",
                        escape_html(&pack_name),
                        escape_html(&pack_title),
                    );
                    send_ephemeral_html_keep_parent(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &html,
                    )
                    .await?;
                }
                Ok(SaveVoteOutcome::NoActivePack) => {
                    let _ =
                        quotes::unclaim_quote_pack_save(state.db.pool(), chat_id.0, sticker_msg_id)
                            .await;
                    let _ = bot
                        .edit_message_reply_markup(chat_id, msg.id)
                        .reply_markup(quote_keyboard_for(
                            state,
                            chat_id,
                            msg,
                            sticker_msg_id,
                            legacy,
                            is_group,
                            votes,
                            false,
                        ))
                        .await;
                    send_ephemeral_html_keep_parent(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        "У чата пока нет стикерпака. Админ может создать его командой /qs.",
                    )
                    .await?;
                }
                Ok(SaveVoteOutcome::PackFull { pack_title }) => {
                    let _ =
                        quotes::unclaim_quote_pack_save(state.db.pool(), chat_id.0, sticker_msg_id)
                            .await;
                    let _ = bot
                        .edit_message_reply_markup(chat_id, msg.id)
                        .reply_markup(quote_keyboard_for(
                            state,
                            chat_id,
                            msg,
                            sticker_msg_id,
                            legacy,
                            is_group,
                            votes,
                            false,
                        ))
                        .await;
                    let html = format!(
                        "Пак «{}» заполнен (120/120). Админ может создать новый через /qpack.",
                        escape_html(&pack_title)
                    );
                    send_ephemeral_html_keep_parent(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &html,
                    )
                    .await?;
                }
                Err(err) => {
                    let _ =
                        quotes::unclaim_quote_pack_save(state.db.pool(), chat_id.0, sticker_msg_id)
                            .await;
                    let _ = bot
                        .edit_message_reply_markup(chat_id, msg.id)
                        .reply_markup(quote_keyboard_for(
                            state,
                            chat_id,
                            msg,
                            sticker_msg_id,
                            legacy,
                            is_group,
                            votes,
                            false,
                        ))
                        .await;
                    warn!(chat_id = chat_id.0, error = %err, "failed saving voted quote to pack");
                    send_ephemeral_html_keep_parent(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        "Не удалось добавить стикер в пак. Попробуйте /qs.",
                    )
                    .await?;
                }
            }
        }
        _ => {
            let _ = bot.answer_callback_query(q.id.clone()).await;
        }
    }
    Ok(())
}

enum SaveVoteOutcome {
    Added {
        pack_title: String,
        pack_name: String,
        count: i32,
    },
    NoActivePack,
    PackFull {
        pack_title: String,
    },
}

async fn save_voted_quote_to_pack(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    source_message_id: Option<i32>,
    added_by_user_id: i64,
    stored: &StoredQuoteContext,
) -> AppResult<SaveVoteOutcome> {
    let chat_lock = state
        .pack_locks
        .entry(chat_id.0)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _pack_guard = chat_lock.lock().await;

    let Some(mut pack) = quotes::get_active_pack(state.db.pool(), chat_id.0).await? else {
        return Ok(SaveVoteOutcome::NoActivePack);
    };
    if pack.sticker_count >= MAX_REGULAR_STICKERS_PER_PACK {
        return Ok(SaveVoteOutcome::PackFull {
            pack_title: pack.pack_title,
        });
    }

    let bubbles = rebuild_bubbles(bot, state, chat_id.0, stored).await?;
    if bubbles.is_empty() {
        return Err(crate::error::AppError::Other(anyhow::anyhow!(
            "quote source message unavailable for pack save"
        )));
    }
    let twemoji_texts = collect_twemoji_texts(&bubbles);
    let twemoji_map = state
        .assets
        .prefetch_twemojis_for_texts(twemoji_texts)
        .await;
    let job = QuoteRenderJob {
        messages: bubbles,
        scale: state.cfg.quotes.default_scale.clamp(1.0, 4.0),
        style: QuoteBubbleStyle::from_db(&stored.style),
        output_format: QuoteOutputFormat::WebpSticker {
            exact_512_edge: true,
        },
        show_role_badge: stored.show_role_badge,
        show_topic_badge: stored.show_topic_badge,
        smart_crop: stored.smart_crop,
        twemoji_map,
    };
    let rendered = state.renderer.render(job).await?;
    let emoji = if stored.sticker_emoji.trim().is_empty() {
        "💜".to_owned()
    } else {
        stored.sticker_emoji.clone()
    };
    let sticker = InputSticker {
        sticker: InputFile::memory(rendered.bytes).file_name("quote.webp"),
        format: StickerFormat::Static,
        emoji_list: vec![emoji.clone()],
        mask_position: None,
        keywords: vec![],
    };
    bot.add_sticker_to_set(UserId(pack.owner_user_id as u64), &pack.pack_name, sticker)
        .await
        .inspect_err(|err| {
            state.metrics.record_telegram_error(err);
            state
                .metrics
                .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::Error);
        })?;

    state
        .metrics
        .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::Ok);
    let mut live_count = pack.sticker_count + 1;
    if let Ok(set) = bot.get_sticker_set(&pack.pack_name).await {
        live_count = set.stickers.len() as i32;
        let _ =
            quotes::sync_pack_state(state.db.pool(), pack.id, live_count, Some(&set.title)).await;
        pack.pack_title = set.title;
        if live_count > pack.sticker_count
            && let Some(last) = set.stickers.last()
        {
            let _ = quotes::record_pack_item(
                state.db.pool(),
                pack.id,
                &last.file.id.0,
                &last.file.unique_id.0,
                chat_id.0,
                source_message_id,
                added_by_user_id,
                Some(live_count),
            )
            .await;
        }
    } else {
        let _ = quotes::sync_pack_state(state.db.pool(), pack.id, live_count, None).await;
    }

    Ok(SaveVoteOutcome::Added {
        pack_title: pack.pack_title,
        pack_name: pack.pack_name,
        count: live_count,
    })
}

async fn rebuild_bubbles(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    stored: &StoredQuoteContext,
) -> AppResult<Vec<crate::render::QuoteBubbleInput>> {
    let mut archived: Vec<ArchivedMessage> = Vec::new();
    for &mid in &stored.message_ids {
        if let Some(row) = archive::get_message(state.db.pool(), chat_id, mid).await? {
            if row.text.is_none() && row.file_id.is_none() && row.special_payload.is_none() {
                continue;
            }
            archived.push(row);
        }
    }
    if !archived.is_empty() {
        return Ok(hydrate_bubbles(
            bot,
            state,
            &archived,
            HydrateOptions {
                include_reply: stored.include_reply,
                include_media: stored.include_media,
                text_only: stored.text_only,
                allow_album_collage: !stored.text_only && stored.include_media,
                fetch_albums_from_db: true,
                show_role_badge: stored.show_role_badge,
                show_topic_badge: stored.show_topic_badge,
                first_quote_override: None,
            },
        )
        .await);
    }
    // Fallback-путь (сообщений уже нет в архиве): параллельно восстанавливаем
    // аватарки и Premium emoji-статусы сохраненных авторов.
    let avatar_uids: Vec<i64> = stored
        .fallback_bubbles
        .iter()
        .filter_map(|b| b.avatar_user_id)
        .collect::<HashSet<i64>>()
        .into_iter()
        .collect();

    let fetched: Vec<(i64, Option<Arc<RgbaImage>>, Option<String>)> = stream::iter(avatar_uids)
        .map(|uid| async move {
            let (avatar, status_id) = tokio::join!(
                fetch_user_avatar(bot, state, uid),
                fetch_user_active_emoji_status_id(bot, state, uid),
            );
            (uid, avatar, status_id)
        })
        .buffer_unordered(2)
        .collect()
        .await;

    let mut avatars_map: HashMap<i64, Arc<RgbaImage>> = HashMap::new();
    let mut status_ids_map: HashMap<i64, String> = HashMap::new();
    for (uid, avatar, status_id) in fetched {
        if let Some(img) = avatar {
            avatars_map.insert(uid, img);
        }
        if let Some(status_id) = status_id {
            status_ids_map.insert(uid, status_id);
        }
    }

    let mut all_cemoji_ids: HashSet<String> = HashSet::new();
    for status_id in status_ids_map.values() {
        all_cemoji_ids.insert(status_id.clone());
    }
    let cemojis_map = fetch_custom_emojis_batch(bot, state, all_cemoji_ids).await;

    Ok(stored
        .fallback_bubbles
        .iter()
        .map(|b| {
            let avatar_rgba = b
                .avatar_user_id
                .and_then(|uid| avatars_map.get(&uid).cloned());
            let emoji_status = b
                .avatar_user_id
                .and_then(|uid| status_ids_map.get(&uid))
                .and_then(|cid| cemojis_map.get(cid))
                .map(|ce| QuoteStatusEmoji {
                    image: Arc::clone(&ce.image),
                    needs_repainting: ce.needs_repainting,
                });
            crate::render::QuoteBubbleInput {
                sender_id: b.sender_id,
                sender_name: b.sender_name.clone(),
                role_badge: None,
                topic_name: None,
                avatar_rgba,
                emoji_status,
                text: b.text.clone(),
                entities: Vec::new(),
                quoted_fragment: None,
                reply: None,
                media_rgba: None,
                media_kind: crate::render::QuoteMediaKind::Photo,
                album_media: Vec::new(),
                special: None,
                custom_emojis: HashMap::new(),
            }
        })
        .collect())
}
