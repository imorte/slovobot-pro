use std::sync::Arc;

use rand::RngExt;
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters};
use teloxide::prelude::*;
use teloxide::types::{
    ChatMemberKind, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputSticker, MessageId,
    ParseMode, StickerFormat, ThreadId,
};
use tokio::sync::Mutex;
use tracing::warn;

use crate::bot::telegram::{
    GROUP_ANONYMOUS_BOT_ID, cancel_message_cleanup, is_chat_admin_cached,
    is_message_from_chat_admin_cached, refresh_interactive_panel_cleanup,
    schedule_chat_message_cleanup, schedule_interactive_panel_cleanup, send_content_html,
    send_ephemeral_html, send_html,
};
use crate::bot::{AppBot, AppState};
use crate::db::quotes::{self, LinkPackOutcome, StickerPackRow};
use crate::error::AppResult;
use crate::features::text::{escape_html, plural_ru};
use crate::observability::{StickerPackOp, StickerPackOutcome};

use super::pack_helpers::{
    build_default_pack_title, extract_emoji_list, is_owner_unavailable, is_stickerset_invalid,
    is_title_invalid, make_pack_name, parse_pack_name_arg, parse_rename_args,
    prepare_sticker_source, sanitize_custom_pack_title,
};
use super::pack_import::{
    PackImportError, PendingPackImport, format_import_success_html, import_external_pack_locked,
    store_pending_import,
};
use super::send_html_returning;
use super::settings::cycle_pack_emoji;

/// Short-lived encoded sticker payload awaiting explicit admin confirmation to create pack #N+1.
#[derive(Clone)]
pub struct PendingPackCreation {
    pub chat_id: i64,
    pub chat_title: String,
    pub webp_bytes: Vec<u8>,
    pub emoji_list: Vec<String>,
    pub source_message_id: Option<i32>,
    pub custom_title: Option<String>,
}

pub(super) const MAX_REGULAR_STICKERS_PER_PACK: i32 = 120;

const QPACK_COMMANDS_HELP: &str = "\
• <code>/qpack link &lt;ссылка&gt;</code>: привязать пак (или ответом на стикер)\n\
• <code>/qpack import &lt;ссылка&gt;</code>: скопировать чужой пак в пак чата\n\
• <code>/qpack rename [#номер] &lt;название&gt;</code>: переименовать пак\n\
• <code>/qpack use &lt;номер&gt;</code>: сделать пак активным для <code>/qs</code>\n\
• <code>/qpack new [название]</code>: создать новый пак (ответом на стикер или сообщение)\n\
• <code>/qpos &lt;номер&gt;</code>: переместить стикер в паке (ответом на стикер)";

/// Handle `/qpack` — list, rename, switch active pack, or explicitly create a new pack volume
/// (strictly group administrators).
pub async fn handle_quote_pack_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if chat_id.0 > 0 {
        send_html(
            bot,
            &state.metrics,
            chat_id,
            thread_id,
            Some(msg.id),
            "Управление стикерпаками работает только в группах.",
        )
        .await?;
        return Ok(());
    }

    if !is_message_from_chat_admin_cached(bot, state, msg).await {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Управлять стикерпаками чата могут только администраторы группы.",
        )
        .await?;
        return Ok(());
    }

    let trimmed = args.trim();
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").to_lowercase();
    let rest = parts.next().unwrap_or("").trim();

    match sub.as_str() {
        "" | "list" => {
            let mut packs = quotes::list_chat_packs(state.db.pool(), chat_id.0).await?;
            // Refresh active pack live count & title best-effort
            if let Some(active) = packs.iter_mut().find(|p| p.is_active)
                && let Ok(set) = bot
                    .get_sticker_set(&active.pack_name)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err))
            {
                let live_count = set.stickers.len() as i32;
                let _ = quotes::sync_pack_state(
                    state.db.pool(),
                    active.id,
                    live_count,
                    Some(&set.title),
                )
                .await;
                active.sticker_count = live_count;
                active.pack_title = set.title;
            }
            let settings = quotes::get_or_default_settings(
                state.db.pool(),
                chat_id.0,
                state.cfg.quotes.default_scale,
            )
            .await?;
            let (html, kb) = render_qpack_list_ui(chat_id.0, &packs, &settings.sticker_emoji);
            state.outbound.enqueue_ephemeral_markup_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                html,
                kb,
            );
        }
        "rename" | "title" => {
            let (explicit_index, raw_title) = parse_rename_args(rest);
            let new_title = match sanitize_custom_pack_title(raw_title) {
                Ok(t) => t,
                Err(hint) => {
                    send_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &format!(
                            "{hint}\nПримеры:\n<code>/qpack rename Цитаты нашей группы</code>\n<code>/qpack rename #2 Золотой фонд</code>"
                        ),
                    )
                    .await?;
                    return Ok(());
                }
            };

            let chat_lock = state
                .pack_locks
                .entry(chat_id.0)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone();
            let _pack_guard = chat_lock.lock().await;

            let target_pack = if let Some(idx) = explicit_index {
                quotes::get_pack_by_index(state.db.pool(), chat_id.0, idx).await?
            } else if let Some(set_name) = msg
                .reply_to_message()
                .and_then(|r| r.sticker())
                .and_then(|s| s.set_name.as_deref())
            {
                quotes::get_pack_by_name(state.db.pool(), chat_id.0, set_name).await?
            } else {
                match quotes::get_active_pack(state.db.pool(), chat_id.0).await? {
                    Some(p) => Some(p),
                    None => quotes::list_chat_packs(state.db.pool(), chat_id.0)
                        .await?
                        .into_iter()
                        .last(),
                }
            };

            let Some(pack) = target_pack else {
                drop(_pack_guard);
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Подходящий стикерпак чата не найден. Список паков: <code>/qpack</code>",
                )
                .await?;
                return Ok(());
            };

            match bot.set_sticker_set_title(&pack.pack_name, &new_title).await {
                Ok(_) => {
                    quotes::rename_pack(state.db.pool(), pack.id, &new_title)
                        .await
                        .inspect_err(|_| {
                            state.metrics.record_sticker_pack_op(
                                StickerPackOp::Rename,
                                StickerPackOutcome::Error,
                            )
                        })?;
                    state
                        .metrics
                        .record_sticker_pack_op(StickerPackOp::Rename, StickerPackOutcome::Ok);
                    drop(_pack_guard);
                    send_content_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &format!(
                            "Стикерпак #{} переименован в <a href=\"https://t.me/addstickers/{}\">{}</a> ✏️",
                            pack.pack_index,
                            escape_html(&pack.pack_name),
                            escape_html(&new_title),
                        ),
                    )
                    .await?;
                }
                Err(err) => {
                    state
                        .metrics
                        .record_sticker_pack_op(StickerPackOp::Rename, StickerPackOutcome::Error);
                    state.metrics.record_telegram_error(&err);
                    let err_str = err.to_string();
                    if is_stickerset_invalid(&err_str) {
                        let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
                        drop(_pack_guard);
                        send_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Этот стикерпак был удален в Telegram и больше недоступен.",
                        )
                        .await?;
                    } else if is_title_invalid(&err_str) {
                        drop(_pack_guard);
                        send_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Telegram отклонил это название. Используйте обычный текст длиной от 1 до 64 символов.",
                        )
                        .await?;
                    } else {
                        warn!(
                            target: super::LOG_TARGET,
                            error = %err_str,
                            chat_id = chat_id.0,
                            pack_name = %pack.pack_name,
                            "setStickerSetTitle failed"
                        );
                        drop(_pack_guard);
                        send_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Не удалось переименовать стикерпак. Попробуйте еще раз позже.",
                        )
                        .await?;
                    }
                }
            }
        }
        "use" | "select" => {
            let idx_str = rest.split_whitespace().next().unwrap_or("");
            let idx = idx_str
                .strip_prefix('#')
                .unwrap_or(idx_str)
                .parse::<i32>()
                .ok();
            let Some(pack_index) = idx.filter(|&n| n > 0) else {
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Укажите номер пака из списка <code>/qpack</code>, например: <code>/qpack use 1</code>",
                )
                .await?;
                return Ok(());
            };

            let chat_lock = state
                .pack_locks
                .entry(chat_id.0)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone();
            let _pack_guard = chat_lock.lock().await;

            let Some(mut pack) =
                quotes::get_pack_by_index(state.db.pool(), chat_id.0, pack_index).await?
            else {
                drop(_pack_guard);
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Стикерпак с таким номером не найден. Посмотрите список через <code>/qpack</code>.",
                )
                .await?;
                return Ok(());
            };

            match bot
                .get_sticker_set(&pack.pack_name)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err))
            {
                Ok(set) => {
                    let live_count = set.stickers.len() as i32;
                    let _ = quotes::sync_pack_state(
                        state.db.pool(),
                        pack.id,
                        live_count,
                        Some(&set.title),
                    )
                    .await;
                    pack.sticker_count = live_count;
                    pack.pack_title = set.title;
                }
                Err(err) if is_stickerset_invalid(&err.to_string()) => {
                    let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
                    drop(_pack_guard);
                    send_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        "Этот стикерпак уже удален в Telegram.",
                    )
                    .await?;
                    return Ok(());
                }
                Err(_) => {}
            }

            quotes::set_active_pack(state.db.pool(), chat_id.0, pack.id).await?;
            drop(_pack_guard);

            let full_note = if pack.sticker_count >= MAX_REGULAR_STICKERS_PER_PACK {
                "\n⚠️ Пак сейчас заполнен (120/120): сначала освободите место через <code>/qd</code>."
            } else {
                ""
            };
            send_content_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                &format!(
                    "Активным выбран стикерпак #{}: <a href=\"https://t.me/addstickers/{}\">{}</a> ({}/{MAX_REGULAR_STICKERS_PER_PACK}).{full_note}",
                    pack.pack_index,
                    escape_html(&pack.pack_name),
                    escape_html(&pack.pack_title),
                    pack.sticker_count,
                ),
            )
            .await?;
        }
        "new" | "create" => {
            let custom_title = if rest.is_empty() {
                None
            } else {
                match sanitize_custom_pack_title(rest) {
                    Ok(t) => Some(t),
                    Err(hint) => {
                        send_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), &hint)
                            .await?;
                        return Ok(());
                    }
                }
            };

            let Some(replied) = msg.reply_to_message() else {
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Telegram не разрешает создавать пустой стикерпак.\n\
                     Ответьте командой <code>/qpack new [название]</code> на первый стикер, фото или сообщение, либо нажмите кнопку создания нового пака под предупреждением о лимите 120/120.",
                )
                .await?;
                return Ok(());
            };

            let caller_uid = msg.from.as_ref().map(|u| u.id.0);
            let settings = quotes::get_or_default_settings(
                state.db.pool(),
                chat_id.0,
                state.cfg.quotes.default_scale,
            )
            .await?;

            let (webp_bytes, source_emoji) =
                match prepare_sticker_source(bot, state, chat_id, replied, &settings).await {
                    Ok(v) => v,
                    Err(friendly) => {
                        send_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            &friendly,
                        )
                        .await?;
                        return Ok(());
                    }
                };
            let emoji_list =
                extract_emoji_list("", source_emoji.as_deref(), &settings.sticker_emoji);
            let chat_title = msg.chat.title().unwrap_or("Цитаты чата").to_owned();

            let chat_lock = state
                .pack_locks
                .entry(chat_id.0)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone();
            let _pack_guard = chat_lock.lock().await;

            match create_next_pack_locked(
                bot,
                state,
                chat_id,
                &chat_title,
                custom_title.as_deref(),
                caller_uid,
                &webp_bytes,
                &emoji_list,
                Some(replied.id.0),
            )
            .await
            {
                Ok(pack) => {
                    drop(_pack_guard);
                    send_content_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &format!(
                            "Создан новый стикерпак #{}: <a href=\"https://t.me/addstickers/{}\">{}</a> ({}/{MAX_REGULAR_STICKERS_PER_PACK}) ✨",
                            pack.pack_index,
                            escape_html(&pack.pack_name),
                            escape_html(&pack.pack_title),
                            pack.sticker_count,
                        ),
                    )
                    .await?;
                }
                Err(PackCreateError::AnonymousNeedsButton) => {
                    let next_idx = quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
                    let token = store_pending_pack(
                        state,
                        PendingPackCreation {
                            chat_id: chat_id.0,
                            chat_title,
                            webp_bytes,
                            emoji_list,
                            source_message_id: Some(replied.id.0),
                            custom_title,
                        },
                    );
                    drop(_pack_guard);
                    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                        format!("➕ Создать стикерпак #{next_idx} от моего имени"),
                        format!("qpack:new:{token}"),
                    )]]);
                    let html = format!(
                        "Telegram не позволяет назначить анонимного администратора владельцем стикерпака.\n\
                         Откройте ЛС с @{}, нажмите /start и подтвердите создание кнопкой ниже.",
                        escape_html(&state.bot_username),
                    );
                    state.outbound.enqueue_ephemeral_markup_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        html,
                        kb,
                    );
                }
                Err(PackCreateError::NeedsPrivateStart) => {
                    drop(_pack_guard);
                    send_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &format!(
                            "Сначала откройте ЛС с @{} и нажмите /start (требование Telegram), затем повторите <code>/qpack new</code>.",
                            escape_html(&state.bot_username),
                        ),
                    )
                    .await?;
                }
                Err(PackCreateError::Upstream(err_text)) => {
                    warn!(
                        target: super::LOG_TARGET,
                        error = %err_text,
                        chat_id = chat_id.0,
                        "/qpack new failed"
                    );
                    drop(_pack_guard);
                    send_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        "Не удалось создать новый стикерпак. Попробуйте еще раз позже.",
                    )
                    .await?;
                }
            }
        }
        "link" | "attach" => {
            let pack_name = parse_pack_name_arg(rest).or_else(|| {
                msg.reply_to_message()
                    .and_then(|r| r.sticker())
                    .and_then(|s| s.set_name.clone())
            });
            let Some(pack_name) = pack_name else {
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Укажите ссылку или короткое имя стикерпака (например <code>/qpack link https://t.me/addstickers/имя_пака</code>) либо ответьте <code>/qpack link</code> на любой стикер из нужного пака.",
                )
                .await?;
                return Ok(());
            };

            let set = match bot
                .get_sticker_set(&pack_name)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err))
            {
                Ok(s) => s,
                Err(_) => {
                    state
                        .metrics
                        .record_sticker_pack_op(StickerPackOp::Link, StickerPackOutcome::Error);
                    send_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &format!(
                            "Не удалось найти стикерпак <code>{}</code> в Telegram. Проверьте ссылку или короткое имя.",
                            escape_html(&pack_name),
                        ),
                    )
                    .await?;
                    return Ok(());
                }
            };

            let bot_suffix = format!("_by_{}", state.bot_username).to_lowercase();
            let owned_by_this_bot = set.name.to_lowercase().ends_with(&bot_suffix);
            let chat_title = msg.chat.title().unwrap_or("Цитаты чата").to_owned();

            if owned_by_this_bot {
                let caller_uid = msg.from.as_ref().map(|u| u.id.0);
                let owners = resolve_new_pack_owners(
                    bot,
                    state,
                    chat_id,
                    caller_uid,
                    state.cfg.telegram.owner_user_id,
                )
                .await;
                let owner_uid = owners.first().copied().unwrap_or(0);

                let chat_lock = state
                    .pack_locks
                    .entry(chat_id.0)
                    .or_insert_with(|| Arc::new(Mutex::new(())))
                    .clone();
                let _pack_guard = chat_lock.lock().await;

                let outcome = quotes::link_existing_pack(
                    state.db.pool(),
                    chat_id.0,
                    owner_uid,
                    &set.name,
                    &set.title,
                    set.stickers.len() as i32,
                )
                .await
                .inspect_err(|_| {
                    state
                        .metrics
                        .record_sticker_pack_op(StickerPackOp::Link, StickerPackOutcome::Error)
                })?;
                drop(_pack_guard);
                state.metrics.record_sticker_pack_op(
                    StickerPackOp::Link,
                    match &outcome {
                        LinkPackOutcome::Linked(_) | LinkPackOutcome::Reactivated(_) => {
                            StickerPackOutcome::Ok
                        }
                        LinkPackOutcome::BoundToAnotherChat => StickerPackOutcome::Error,
                    },
                );

                match outcome {
                    LinkPackOutcome::Linked(pack) => {
                        send_content_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            &format!(
                                "Стикерпак <a href=\"https://t.me/addstickers/{}\">{}</a> привязан к чату как <b>#{}</b> ({}/{MAX_REGULAR_STICKERS_PER_PACK}) и выбран активным.\n\
                                 Новые команды <code>/qs</code> будут сохраняться в него.",
                                escape_html(&pack.pack_name),
                                escape_html(&pack.pack_title),
                                pack.pack_index,
                                pack.sticker_count,
                            ),
                        )
                        .await?;
                    }
                    LinkPackOutcome::Reactivated(pack) => {
                        send_content_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            &format!(
                                "Стикерпак <a href=\"https://t.me/addstickers/{}\">{}</a> (#{}, {}/{MAX_REGULAR_STICKERS_PER_PACK}) снова выбран активным для этого чата.",
                                escape_html(&pack.pack_name),
                                escape_html(&pack.pack_title),
                                pack.pack_index,
                                pack.sticker_count,
                            ),
                        )
                        .await?;
                    }
                    LinkPackOutcome::BoundToAnotherChat => {
                        let token = store_pending_import(
                            state,
                            PendingPackImport {
                                chat_id: chat_id.0,
                                chat_title,
                                source_pack_name: set.name.clone(),
                                source_pack_title: set.title.clone(),
                            },
                        );
                        let static_cnt = set
                            .stickers
                            .iter()
                            .filter(|s| !s.is_animated() && !s.is_video())
                            .count()
                            .min(MAX_REGULAR_STICKERS_PER_PACK as usize);
                        let html = format!(
                            "Стикерпак <a href=\"https://t.me/addstickers/{}\">{}</a> уже привязан к другому чату.\n\
                             Чтобы перенести его стикеры в отдельный пак этой группы, нажмите кнопку ниже или используйте <code>/qpack import {}</code>.",
                            escape_html(&set.name),
                            escape_html(&set.title),
                            escape_html(&set.name),
                        );
                        if static_cnt > 0 {
                            let kb = InlineKeyboardMarkup::new(vec![vec![
                                InlineKeyboardButton::callback(
                                    format!("📥 Импортировать {static_cnt} стик. в пак чата"),
                                    format!("qpack:import:{token}"),
                                ),
                            ]]);
                            state.outbound.enqueue_ephemeral_markup_html(
                                bot,
                                state,
                                chat_id,
                                thread_id,
                                Some(msg.id),
                                html,
                                kb,
                            );
                        } else {
                            send_ephemeral_html(
                                bot,
                                state,
                                chat_id,
                                thread_id,
                                Some(msg.id),
                                &html,
                            )
                            .await?;
                        }
                    }
                }
            } else {
                state
                    .metrics
                    .record_sticker_pack_op(StickerPackOp::Link, StickerPackOutcome::Error);
                let static_cnt = set
                    .stickers
                    .iter()
                    .filter(|s| !s.is_animated() && !s.is_video())
                    .count();
                let import_cnt = static_cnt.min(MAX_REGULAR_STICKERS_PER_PACK as usize);
                if import_cnt == 0 {
                    send_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &format!(
                            "Telegram не дает ботам добавлять стикеры в чужие паки.\n\
                             В паке <a href=\"https://t.me/addstickers/{}\">{}</a> только анимированные или видеостикеры, скопировать его в статический пак чата нельзя.",
                            escape_html(&set.name),
                            escape_html(&set.title),
                        ),
                    )
                    .await?;
                    return Ok(());
                }

                let skipped_note = if static_cnt < set.stickers.len() {
                    format!(
                        " (анимированные стикеры и видеостикеры будут пропущены: {} шт.)",
                        set.stickers.len() - static_cnt
                    )
                } else {
                    String::new()
                };
                let token = store_pending_import(
                    state,
                    PendingPackImport {
                        chat_id: chat_id.0,
                        chat_title,
                        source_pack_name: set.name.clone(),
                        source_pack_title: set.title.clone(),
                    },
                );
                let sticker_form = plural_ru(
                    import_cnt as i64,
                    "статический стикер",
                    "статических стикера",
                    "статических стикеров",
                );
                let html = format!(
                    "Бот может пополнять только паки, которые сам создал.\n\
                     Напрямую добавить стикеры в <a href=\"https://t.me/addstickers/{}\">{}</a> нельзя, но можно скопировать <b>{import_cnt}</b> {sticker_form} в новый пак чата{skipped_note}. Название, порядок и эмодзи сохранятся.\n\n\
                     После импорта новые <code>/qs</code> пойдут в него.",
                    escape_html(&set.name),
                    escape_html(&set.title),
                );
                let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                    format!("📥 Импортировать {import_cnt} стик. в пак чата"),
                    format!("qpack:import:{token}"),
                )]]);
                state.outbound.enqueue_ephemeral_markup_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    html,
                    kb,
                );
            }
        }
        "import" | "clone" => {
            let pack_name = parse_pack_name_arg(rest).or_else(|| {
                msg.reply_to_message()
                    .and_then(|r| r.sticker())
                    .and_then(|s| s.set_name.clone())
            });
            let Some(pack_name) = pack_name else {
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Укажите ссылку или короткое имя пака для импорта (например <code>/qpack import https://t.me/addstickers/имя_пака</code>) либо ответьте <code>/qpack import</code> на стикер.",
                )
                .await?;
                return Ok(());
            };

            let status_msg = send_html_returning(
                bot,
                &state.metrics,
                chat_id,
                thread_id,
                Some(msg.id),
                &format!(
                    "⏳ Импортирую стикерпак <code>{}</code> в новый пак чата. Это может занять до 30 секунд...",
                    escape_html(&pack_name),
                ),
            )
            .await?;

            let caller_uid = msg.from.as_ref().map(|u| u.id.0);
            let chat_title = msg.chat.title().unwrap_or("Цитаты чата").to_owned();
            let chat_lock = state
                .pack_locks
                .entry(chat_id.0)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone();
            let _pack_guard = chat_lock.lock().await;

            let res = import_external_pack_locked(
                bot,
                state,
                chat_id,
                &chat_title,
                &pack_name,
                caller_uid,
            )
            .await;
            drop(_pack_guard);

            match res {
                Ok(report) => {
                    let done_html = format_import_success_html(&report);
                    let _ = bot
                        .edit_message_text(chat_id, status_msg.id, done_html)
                        .parse_mode(ParseMode::Html)
                        .await
                        .inspect_err(|err| state.metrics.record_telegram_error(err));
                }
                Err(PackImportError::AnonymousNeedsButton {
                    source_pack_name,
                    source_pack_title,
                }) => {
                    let token = store_pending_import(
                        state,
                        PendingPackImport {
                            chat_id: chat_id.0,
                            chat_title,
                            source_pack_name,
                            source_pack_title,
                        },
                    );
                    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                        "📥 Подтвердить импорт от моего имени",
                        format!("qpack:import:{token}"),
                    )]]);
                    let html = format!(
                        "Telegram не позволяет назначить анонимного администратора владельцем нового пака.\n\
                         Откройте ЛС с @{}, нажмите /start и подтвердите импорт кнопкой ниже.",
                        escape_html(&state.bot_username),
                    );
                    let _ = bot
                        .edit_message_text(chat_id, status_msg.id, html)
                        .parse_mode(ParseMode::Html)
                        .reply_markup(kb)
                        .await
                        .inspect_err(|err| state.metrics.record_telegram_error(err));
                    schedule_interactive_panel_cleanup(bot, state, &status_msg).await?;
                }
                Err(PackImportError::NeedsPrivateStart) => {
                    let html = format!(
                        "Чтобы создать импортированный стикерпак, сначала откройте ЛС с @{} и нажмите /start (требование Telegram), затем повторите <code>/qpack import {}</code>.",
                        escape_html(&state.bot_username),
                        escape_html(&pack_name),
                    );
                    let _ = bot
                        .edit_message_text(chat_id, status_msg.id, html)
                        .parse_mode(ParseMode::Html)
                        .await
                        .inspect_err(|err| state.metrics.record_telegram_error(err));
                    schedule_chat_message_cleanup(bot, state, &status_msg).await?;
                }
                Err(PackImportError::Friendly(reason)) => {
                    let _ = bot
                        .edit_message_text(chat_id, status_msg.id, reason)
                        .parse_mode(ParseMode::Html)
                        .await
                        .inspect_err(|err| state.metrics.record_telegram_error(err));
                    schedule_chat_message_cleanup(bot, state, &status_msg).await?;
                }
            }
        }
        _ => {
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                &format!(
                    "<b>Управление стикерпаками</b>\n\
                     • <code>/qpack</code>: список паков чата\n\
                     {QPACK_COMMANDS_HELP}"
                ),
            )
            .await?;
        }
    }

    Ok(())
}

async fn publish_pack_confirmation(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    message_id: MessageId,
    html: &str,
) -> AppResult<()> {
    let panel_active = refresh_interactive_panel_cleanup(bot, state, chat_id, message_id)
        .await
        .inspect_err(|err| state.metrics.record_app_error(err))
        .unwrap_or(false);
    if panel_active
        && bot
            .edit_message_text(chat_id, message_id, html)
            .parse_mode(ParseMode::Html)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err))
            .is_ok()
        && cancel_message_cleanup(state, chat_id, message_id)
            .await
            .inspect_err(|err| state.metrics.record_app_error(err))
            .unwrap_or(false)
    {
        return Ok(());
    }
    send_content_html(bot, state, chat_id, thread_id, None, html)
        .await
        .map(|_| ())
}

/// Handle `qpack:` inline button callbacks.
pub async fn handle_qpack_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(data) = q.data.as_deref() else {
        return Ok(());
    };
    let Some(rest) = data.strip_prefix("qpack:") else {
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        return Ok(());
    };
    let chat_id = msg.chat.id;

    if chat_id.0 > 0 || !is_chat_admin_cached(bot, state, chat_id, q.from.id).await {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Управлять стикерпаками могут только администраторы этого чата.")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    if let Some(scope) = rest.strip_prefix("emoji:") {
        if scope.parse::<i64>() != Ok(chat_id.0) {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Эта панель относится к другому чату.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        }
        let mut settings = quotes::get_or_default_settings(
            state.db.pool(),
            chat_id.0,
            state.cfg.quotes.default_scale,
        )
        .await?;
        refresh_interactive_panel_cleanup(bot, state, chat_id, msg.id).await?;
        cycle_pack_emoji(&mut settings);
        quotes::upsert_settings(state.db.pool(), &settings).await?;

        let packs = quotes::list_chat_packs(state.db.pool(), chat_id.0).await?;
        let (html, kb) = render_qpack_list_ui(chat_id.0, &packs, &settings.sticker_emoji);
        let _ = bot
            .edit_message_text(chat_id, msg.id, html)
            .parse_mode(ParseMode::Html)
            .reply_markup(kb)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Сохранено")
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    if let Some(token) = rest.strip_prefix("new:") {
        let Some(pending) = state.pending_pack_creations.remove(token) else {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Кнопка устарела. Отправьте /qs еще раз или используйте /qpack new ответом на сообщение.")
                .show_alert(true)
                .await
.inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        };

        if pending.chat_id != chat_id.0 {
            state
                .pending_pack_creations
                .insert(token.to_owned(), pending);
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Эта кнопка относится к другому чату.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        }

        let chat_lock = state
            .pack_locks
            .entry(chat_id.0)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _ = refresh_interactive_panel_cleanup(bot, state, chat_id, msg.id)
            .await
            .inspect_err(|err| state.metrics.record_app_error(err));
        let _pack_guard = chat_lock.lock().await;

        let created = create_next_pack_locked(
            bot,
            state,
            chat_id,
            &pending.chat_title,
            pending.custom_title.as_deref(),
            Some(q.from.id.0),
            &pending.webp_bytes,
            &pending.emoji_list,
            pending.source_message_id,
        )
        .await;

        drop(_pack_guard);

        match created {
            Ok(pack) => {
                let emoji_preview = pending.emoji_list.join("");
                let done_html = format!(
                    "Создан стикерпак #{}: <a href=\"https://t.me/addstickers/{}\">{}</a> ({}/{MAX_REGULAR_STICKERS_PER_PACK}) {}\n\
                     Новые команды <code>/qs</code> будут сохраняться в него. Переименовать: <code>/qpack rename #{} &lt;название&gt;</code>",
                    pack.pack_index,
                    escape_html(&pack.pack_name),
                    escape_html(&pack.pack_title),
                    pack.sticker_count,
                    escape_html(&emoji_preview),
                    pack.pack_index,
                );
                let _ = publish_pack_confirmation(
                    bot,
                    state,
                    chat_id,
                    msg.thread_id,
                    msg.id,
                    &done_html,
                )
                .await
                .inspect_err(|err| state.metrics.record_app_error(err));
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Новый стикерпак создан!")
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
            }
            Err(PackCreateError::NeedsPrivateStart | PackCreateError::AnonymousNeedsButton) => {
                // Re-insert so the admin can press /start in DM and click the button again
                state
                    .pending_pack_creations
                    .insert(token.to_owned(), pending);
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text(format!(
                        "Сначала откройте ЛС с @{} и нажмите /start, потом снова нажмите эту кнопку.",
                        state.bot_username
                    ))
                    .show_alert(true)
                    .await
.inspect_err(|err| state.metrics.record_telegram_error(err));
            }
            Err(PackCreateError::Upstream(err_text)) => {
                warn!(
                    target: super::LOG_TARGET,
                    error = %err_text,
                    chat_id = chat_id.0,
                    "callback qpack:new failed"
                );
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Не удалось создать стикерпак. Попробуйте еще раз позже.")
                    .show_alert(true)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
            }
        }
        return Ok(());
    }

    if let Some(token) = rest.strip_prefix("import:") {
        let Some(pending) = state.pending_pack_imports.remove(token) else {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Кнопка устарела. Отправьте /qpack link или /qpack import еще раз.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        };

        if pending.chat_id != chat_id.0 {
            state.pending_pack_imports.insert(token.to_owned(), pending);
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Эта кнопка относится к другому чату.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        }

        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Импорт запущен...")
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));

        let _ = refresh_interactive_panel_cleanup(bot, state, chat_id, msg.id)
            .await
            .inspect_err(|err| state.metrics.record_app_error(err));
        let progress_html = format!(
            "⏳ Импортирую стикерпак «{}» (<code>{}</code>) в новый пак чата. Это может занять до 30 секунд...",
            escape_html(&pending.source_pack_title),
            escape_html(&pending.source_pack_name),
        );
        let _ = bot
            .edit_message_text(chat_id, msg.id, progress_html)
            .parse_mode(ParseMode::Html)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));

        let bot_c = bot.clone();
        let state_c = state.clone();
        let msg_id = msg.id;
        let thread_id = msg.thread_id;
        let caller_uid = q.from.id.0;
        let token_owned = token.to_owned();

        state.tasks.spawn(async move {
            let chat_lock = state_c
                .pack_locks
                .entry(chat_id.0)
                .or_insert_with(|| Arc::new(Mutex::new(())))
                .clone();
            let _pack_guard = chat_lock.lock().await;

            let res = import_external_pack_locked(
                &bot_c,
                &state_c,
                chat_id,
                &pending.chat_title,
                &pending.source_pack_name,
                Some(caller_uid),
            )
            .await;
            drop(_pack_guard);

            match res {
                Ok(report) => {
                    let done_html = format_import_success_html(&report);
                    let _ = publish_pack_confirmation(&bot_c, &state_c, chat_id, thread_id, msg_id, &done_html)
                        .await
                        .inspect_err(|err| state_c.metrics.record_app_error(err));
                }
                Err(PackImportError::NeedsPrivateStart | PackImportError::AnonymousNeedsButton { .. }) => {
                    let panel_active = refresh_interactive_panel_cleanup(&bot_c, &state_c, chat_id, msg_id)
                        .await
                        .inspect_err(|err| state_c.metrics.record_app_error(err))
                        .unwrap_or(false);
                    state_c
                        .pending_pack_imports
                        .insert(token_owned.clone(), pending.clone());
                    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                        "📥 Повторить импорт",
                        format!("qpack:import:{token_owned}"),
                    )]]);
                    let html = format!(
                        "Сначала откройте ЛС с @{} и нажмите /start (требование Telegram), затем снова нажмите кнопку ниже.",
                        escape_html(&state_c.bot_username),
                    );
                    if !panel_active || bot_c
                        .edit_message_text(chat_id, msg_id, &html)
                        .parse_mode(ParseMode::Html)
                        .reply_markup(kb.clone())
                        .await
                        .inspect_err(|err| state_c.metrics.record_telegram_error(err))
                        .is_err()
                    {
                        state_c.outbound.enqueue_ephemeral_markup_html(
                            &bot_c, &state_c, chat_id, thread_id, None, html, kb,
                        );
                    }
                }
                Err(PackImportError::Friendly(reason)) => {
                    let _ = bot_c
                        .edit_message_text(chat_id, msg_id, reason)
                        .parse_mode(ParseMode::Html)
                        .await
.inspect_err(|err| state_c.metrics.record_telegram_error(err));
                }
            }
        });
        return Ok(());
    }

    if let Some(use_rest) = rest.strip_prefix("use:")
        && let Some((scope_str, pack_id_str)) = use_rest.split_once(':')
        && let (Ok(scope_id), Ok(pack_id)) = (scope_str.parse::<i64>(), pack_id_str.parse::<i64>())
    {
        if scope_id != chat_id.0 {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Эта панель относится к другому чату.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        }

        let chat_lock = state
            .pack_locks
            .entry(chat_id.0)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone();
        let _pack_guard = chat_lock.lock().await;

        let Some(pack) = quotes::get_pack_by_id(state.db.pool(), chat_id.0, pack_id).await? else {
            drop(_pack_guard);
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Стикерпак не найден.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        };

        if let Err(err) = bot
            .get_sticker_set(&pack.pack_name)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err))
            && is_stickerset_invalid(&err.to_string())
        {
            let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
            drop(_pack_guard);
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Этот стикерпак уже удален в Telegram.")
                .show_alert(true)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            return Ok(());
        }

        refresh_interactive_panel_cleanup(bot, state, chat_id, msg.id).await?;
        quotes::set_active_pack(state.db.pool(), chat_id.0, pack.id).await?;
        let packs = quotes::list_chat_packs(state.db.pool(), chat_id.0).await?;
        drop(_pack_guard);

        let settings = quotes::get_or_default_settings(
            state.db.pool(),
            chat_id.0,
            state.cfg.quotes.default_scale,
        )
        .await?;
        let (html, kb) = render_qpack_list_ui(chat_id.0, &packs, &settings.sticker_emoji);
        let _ = bot
            .edit_message_text(chat_id, msg.id, html)
            .parse_mode(ParseMode::Html)
            .reply_markup(kb)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text(format!("Активный пак: #{}", pack.pack_index))
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
    }

    Ok(())
}

pub(super) enum PackCreateError {
    AnonymousNeedsButton,
    NeedsPrivateStart,
    Upstream(String),
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn create_next_pack_locked(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    chat_title: &str,
    custom_title: Option<&str>,
    caller_uid: Option<u64>,
    webp_bytes: &[u8],
    emoji_list: &[String],
    source_message_id: Option<i32>,
) -> Result<StickerPackRow, PackCreateError> {
    let result = async {
        let is_anon_caller = caller_uid.is_none() || caller_uid == Some(GROUP_ANONYMOUS_BOT_ID);
        let owner_candidates = resolve_new_pack_owners(
            bot,
            state,
            chat_id,
            caller_uid,
            state.cfg.telegram.owner_user_id,
        )
        .await;

        if owner_candidates.is_empty() {
            return Err(if is_anon_caller {
                PackCreateError::AnonymousNeedsButton
            } else {
                PackCreateError::NeedsPrivateStart
            });
        }

        let pack_index = quotes::next_pack_index(state.db.pool(), chat_id.0)
            .await
            .map_err(|e| PackCreateError::Upstream(e.to_string()))?;
        let pack_name = make_pack_name(chat_id.0, i64::from(pack_index), &state.bot_username);
        let pack_title = match custom_title {
            Some(t) => t.to_owned(),
            None => build_default_pack_title(chat_title, pack_index, &state.bot_username),
        };

        let mut created_owner = None;
        let mut last_err = None;
        for uid in &owner_candidates {
            let sticker = InputSticker {
                sticker: InputFile::memory(webp_bytes.to_vec()).file_name("quote.webp"),
                format: StickerFormat::Static,
                emoji_list: emoji_list.to_vec(),
                mask_position: None,
                keywords: vec![],
            };
            match bot
                .create_new_sticker_set(UserId(*uid as u64), &pack_name, &pack_title, [sticker])
                .await
            {
                Ok(_) => {
                    created_owner = Some(*uid);
                    break;
                }
                Err(err) => {
                    state.metrics.record_telegram_error(&err);
                    last_err = Some(err.to_string());
                }
            }
        }

        let Some(owner_uid) = created_owner else {
            let err_str = last_err.unwrap_or_else(|| "unknown stickerpack error".to_owned());
            if is_owner_unavailable(&err_str) {
                return Err(if is_anon_caller {
                    PackCreateError::AnonymousNeedsButton
                } else {
                    PackCreateError::NeedsPrivateStart
                });
            }
            return Err(PackCreateError::Upstream(err_str));
        };

        let live_set = bot
            .get_sticker_set(&pack_name)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err))
            .ok();
        let initial_count = live_set
            .as_ref()
            .map(|s| s.stickers.len() as i32)
            .unwrap_or(1)
            .max(1);

        let pack = quotes::create_pack_record(
            state.db.pool(),
            chat_id.0,
            pack_index,
            owner_uid,
            &pack_name,
            &pack_title,
            initial_count,
        )
        .await
        .map_err(|e| PackCreateError::Upstream(e.to_string()))?;

        if let Some(last) = live_set.as_ref().and_then(|s| s.stickers.last()) {
            let _ = quotes::record_pack_item(
                state.db.pool(),
                pack.id,
                &last.file.id.0,
                &last.file.unique_id.0,
                chat_id.0,
                source_message_id,
                caller_uid.unwrap_or(owner_uid as u64) as i64,
                Some(initial_count),
            )
            .await;
        }

        Ok(pack)
    }
    .await;
    let outcome = match &result {
        Ok(_) => StickerPackOutcome::Ok,
        Err(PackCreateError::AnonymousNeedsButton | PackCreateError::NeedsPrivateStart) => {
            StickerPackOutcome::NeedsStart
        }
        Err(PackCreateError::Upstream(_)) => StickerPackOutcome::Error,
    };
    state
        .metrics
        .record_sticker_pack_op(StickerPackOp::Create, outcome);
    result
}

pub(super) async fn resolve_new_pack_owners(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    caller_uid: Option<u64>,
    bot_owner_fallback: Option<i64>,
) -> Vec<i64> {
    let mut out = Vec::new();
    if let Some(uid) = caller_uid
        && uid != GROUP_ANONYMOUS_BOT_ID
        && uid > 0
    {
        out.push(uid as i64);
    } else if let Ok(admins) = bot
        .get_chat_administrators(chat_id)
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err))
        && let Some(owner) = admins.into_iter().find(|m| {
            matches!(m.kind, ChatMemberKind::Owner(_))
                && !m.user.is_bot
                && m.user.id.0 != GROUP_ANONYMOUS_BOT_ID
        })
    {
        out.push(owner.user.id.0 as i64);
    }

    if let Some(fb) = bot_owner_fallback
        && fb > 0
        && (fb as u64) != GROUP_ANONYMOUS_BOT_ID
        && !out.contains(&fb)
    {
        out.push(fb);
    }
    out
}

/// Alternate candidate owners used to self-heal `sticker_packs.owner_user_id` after `/qpack link`
/// or when a previously stored owner becomes unreachable.
pub(super) async fn resolve_alternate_pack_owners(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    caller_uid: Option<u64>,
    bot_owner_fallback: Option<i64>,
    skip_uid: i64,
) -> Vec<i64> {
    let mut out = Vec::new();
    let mut push_unique = |uid: i64| {
        if uid > 0
            && (uid as u64) != GROUP_ANONYMOUS_BOT_ID
            && uid != skip_uid
            && !out.contains(&uid)
        {
            out.push(uid);
        }
    };

    if let Some(uid) = caller_uid {
        push_unique(uid as i64);
    }

    if let Ok(admins) = bot
        .get_chat_administrators(chat_id)
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err))
    {
        for member in &admins {
            if matches!(member.kind, ChatMemberKind::Owner(_)) && !member.user.is_bot {
                push_unique(member.user.id.0 as i64);
            }
        }
        for member in &admins {
            if matches!(member.kind, ChatMemberKind::Administrator(_)) && !member.user.is_bot {
                push_unique(member.user.id.0 as i64);
            }
        }
    }

    if let Some(fb) = bot_owner_fallback {
        push_unique(fb);
    }
    out
}

pub(super) fn store_pending_pack(state: &AppState, pending: PendingPackCreation) -> String {
    let token = format!("{:016x}", rand::rng().random::<u64>());
    state.pending_pack_creations.insert(token.clone(), pending);
    token
}

fn render_qpack_list_ui(
    chat_id: i64,
    packs: &[StickerPackRow],
    sticker_emoji: &str,
) -> (String, InlineKeyboardMarkup) {
    let mut rows = vec![vec![InlineKeyboardButton::callback(
        format!("💟 Эмодзи пака (/qs): {sticker_emoji}"),
        format!("qpack:emoji:{chat_id}"),
    )]];
    if packs.is_empty() {
        return (
            "У этого чата еще нет стикерпаков.\n\
             Ответьте командой <code>/qs</code> на стикер, фото или сообщение, чтобы создать первый стикерпак группы."
                .to_owned(),
            InlineKeyboardMarkup::new(rows),
        );
    }

    let mut text = String::from("<b>📦 Стикерпаки чата</b>\n\n");
    let mut current_row: Vec<InlineKeyboardButton> = Vec::new();

    for p in packs {
        let mut status = Vec::new();
        if p.is_active {
            status.push("активный");
        }
        if p.sticker_count >= MAX_REGULAR_STICKERS_PER_PACK {
            status.push("заполнен");
        }
        if p.owner_unreachable {
            status.push("владелец недоступен");
        }
        let status_badge = if status.is_empty() {
            String::new()
        } else {
            format!(" ({})", status.join(", "))
        };
        let marker = if p.is_active { "✅" } else { "▫️" };
        text.push_str(&format!(
            "{marker} <b>#{}</b> <a href=\"https://t.me/addstickers/{}\">{}</a> · {}/{MAX_REGULAR_STICKERS_PER_PACK}{status_badge}\n",
            p.pack_index,
            escape_html(&p.pack_name),
            escape_html(&p.pack_title),
            p.sticker_count,
        ));

        if !p.is_active && !p.owner_unreachable {
            current_row.push(InlineKeyboardButton::callback(
                format!("Выбрать #{}", p.pack_index),
                format!("qpack:use:{chat_id}:{}", p.id),
            ));
            if current_row.len() == 2 {
                rows.push(std::mem::take(&mut current_row));
            }
        }
    }
    if !current_row.is_empty() {
        rows.push(current_row);
    }

    text.push_str("\nКоманды:\n");
    text.push_str(QPACK_COMMANDS_HELP);

    (text, InlineKeyboardMarkup::new(rows))
}
