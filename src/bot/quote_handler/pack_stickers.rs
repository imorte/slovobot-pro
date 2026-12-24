use std::sync::Arc;

use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardMarkup, InputFile, InputSticker, StickerFormat,
};
use tokio::sync::Mutex;
use tracing::{debug, warn};

use crate::bot::telegram::{is_message_from_chat_admin_cached, send_ephemeral_html};
use crate::bot::{AppBot, AppState};
use crate::db::quotes;
use crate::error::AppResult;
use crate::features::text::escape_html;
use crate::observability::{StickerPackOp, StickerPackOutcome};

use super::pack_helpers::{
    extract_emoji_list, is_owner_unavailable, is_sticker_not_found, is_stickerset_full,
    is_stickerset_invalid, prepare_sticker_source, send_deleted_pack_prompt,
    send_owner_unreachable_prompt, send_pack_full_prompt,
};
use super::packs::{
    MAX_REGULAR_STICKERS_PER_PACK, PackCreateError, PendingPackCreation, create_next_pack_locked,
    resolve_alternate_pack_owners, store_pending_pack,
};

const RECONCILE_STICKER_THRESHOLD: i32 = 118;

/// Handle `/qs [emoji]` — save a replied static sticker, photo, image document, or rendered quote
/// into the group's sticker pack (strictly group administrators, 1:1 with @QuotLyBot).
///
/// Never silently creates a new pack when the 120-sticker Telegram limit is reached: warns the
/// admin, suggests cleaning via `/qd`, and offers explicit confirmation to open pack `#2`, `#3`...
pub async fn handle_quote_save(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if chat_id.0 > 0 {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Команда <code>/qs</code> работает только в группах.",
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
            "Сохранять стикеры в стикерпак чата могут только администраторы группы.",
        )
        .await?;
        return Ok(());
    }

    let Some(replied) = msg.reply_to_message() else {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Ответьте командой <code>/qs [эмодзи]</code> на статический стикер, фото, изображение (PNG/JPEG) или обычное сообщение, чтобы сохранить его в стикерпак чата.",
        )
        .await?;
        return Ok(());
    };

    let caller_uid = msg.from.as_ref().map(|u| u.id.0);
    let settings =
        quotes::get_or_default_settings(state.db.pool(), chat_id.0, state.cfg.quotes.default_scale)
            .await?;

    let (webp_bytes, source_emoji) =
        match prepare_sticker_source(bot, state, chat_id, replied, &settings).await {
            Ok(v) => v,
            Err(friendly) => {
                send_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), &friendly)
                    .await?;
                return Ok(());
            }
        };

    let emoji_list = extract_emoji_list(args, source_emoji.as_deref(), &settings.sticker_emoji);
    let chat_title = msg.chat.title().unwrap_or("Цитаты чата").to_owned();

    let chat_lock = state
        .pack_locks
        .entry(chat_id.0)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone();
    let _pack_guard = chat_lock.lock().await;

    let active_pack = quotes::get_active_pack(state.db.pool(), chat_id.0).await?;

    if let Some(mut pack) = active_pack {
        if pack.owner_unreachable {
            let next_idx = quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
            let token = store_pending_pack(
                state,
                PendingPackCreation {
                    chat_id: chat_id.0,
                    chat_title,
                    webp_bytes,
                    emoji_list,
                    source_message_id: Some(replied.id.0),
                    custom_title: None,
                },
            );
            drop(_pack_guard);
            send_owner_unreachable_prompt(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                &pack,
                next_idx,
                &token,
            )
            .await?;
            return Ok(());
        }

        // Reconcile live Telegram count near or at the 120 limit (self-heals @Stickers deletions)
        if pack.sticker_count >= RECONCILE_STICKER_THRESHOLD {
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
                    state
                        .metrics
                        .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::Error);
                    let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
                    let next_idx = quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
                    let token = store_pending_pack(
                        state,
                        PendingPackCreation {
                            chat_id: chat_id.0,
                            chat_title,
                            webp_bytes,
                            emoji_list,
                            source_message_id: Some(replied.id.0),
                            custom_title: None,
                        },
                    );
                    drop(_pack_guard);
                    send_deleted_pack_prompt(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &pack,
                        next_idx,
                        &token,
                    )
                    .await?;
                    return Ok(());
                }
                Err(err) => {
                    debug!(
                        target: super::LOG_TARGET,
                        error = %err,
                        pack_name = %pack.pack_name,
                        "getStickerSet reconcile failed; proceeding"
                    );
                }
            }
        }

        if pack.sticker_count >= MAX_REGULAR_STICKERS_PER_PACK {
            state
                .metrics
                .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::PackFull);
            let next_idx = quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
            let token = store_pending_pack(
                state,
                PendingPackCreation {
                    chat_id: chat_id.0,
                    chat_title,
                    webp_bytes,
                    emoji_list,
                    source_message_id: Some(replied.id.0),
                    custom_title: None,
                },
            );
            drop(_pack_guard);
            send_pack_full_prompt(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                &pack,
                next_idx,
                &token,
            )
            .await?;
            return Ok(());
        }

        let sticker = InputSticker {
            sticker: InputFile::memory(webp_bytes.clone()).file_name("quote.webp"),
            format: StickerFormat::Static,
            emoji_list: emoji_list.clone(),
            mask_position: None,
            keywords: vec![],
        };

        match bot
            .add_sticker_to_set(UserId(pack.owner_user_id as u64), &pack.pack_name, sticker)
            .await
        {
            Ok(_) => {
                state
                    .metrics
                    .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::Ok);
                let mut live_count = pack.sticker_count + 1;
                if let Ok(set) = bot
                    .get_sticker_set(&pack.pack_name)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err))
                {
                    live_count = set.stickers.len() as i32;
                    let _ = quotes::sync_pack_state(
                        state.db.pool(),
                        pack.id,
                        live_count,
                        Some(&set.title),
                    )
                    .await;
                    pack.pack_title = set.title;
                    if let Some(last) = set.stickers.last() {
                        let _ = quotes::record_pack_item(
                            state.db.pool(),
                            pack.id,
                            &last.file.id.0,
                            &last.file.unique_id.0,
                            chat_id.0,
                            Some(replied.id.0),
                            caller_uid.unwrap_or(0) as i64,
                            Some(live_count),
                        )
                        .await;
                    }
                } else {
                    let _ =
                        quotes::sync_pack_state(state.db.pool(), pack.id, live_count, None).await;
                }
                drop(_pack_guard);
                let emoji_preview = emoji_list.join("");
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    &format!(
                        "Стикер сохранен в <a href=\"https://t.me/addstickers/{}\">{}</a> ({live_count}/{MAX_REGULAR_STICKERS_PER_PACK}) {}",
                        escape_html(&pack.pack_name),
                        escape_html(&pack.pack_title),
                        escape_html(&emoji_preview),
                    ),
                )
                .await?;
                return Ok(());
            }
            Err(err) => {
                state.metrics.record_telegram_error(&err);
                let err_str = err.to_string();
                if is_stickerset_full(&err_str) {
                    state
                        .metrics
                        .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::PackFull);
                    let live_count = match bot
                        .get_sticker_set(&pack.pack_name)
                        .await
                        .inspect_err(|err| state.metrics.record_telegram_error(err))
                    {
                        Ok(set) => {
                            let cnt = set.stickers.len() as i32;
                            let _ = quotes::sync_pack_state(
                                state.db.pool(),
                                pack.id,
                                cnt,
                                Some(&set.title),
                            )
                            .await;
                            pack.pack_title = set.title;
                            cnt
                        }
                        Err(_) => MAX_REGULAR_STICKERS_PER_PACK,
                    };
                    pack.sticker_count = live_count.max(MAX_REGULAR_STICKERS_PER_PACK);
                    let next_idx = quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
                    let token = store_pending_pack(
                        state,
                        PendingPackCreation {
                            chat_id: chat_id.0,
                            chat_title,
                            webp_bytes,
                            emoji_list,
                            source_message_id: Some(replied.id.0),
                            custom_title: None,
                        },
                    );
                    drop(_pack_guard);
                    send_pack_full_prompt(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        &pack,
                        next_idx,
                        &token,
                    )
                    .await?;
                    return Ok(());
                }
                if is_stickerset_invalid(&err_str) || is_owner_unavailable(&err_str) {
                    // Distinguish genuinely deleted set from stale/wrong owner_user_id (e.g. after `/qpack link`)
                    match bot
                        .get_sticker_set(&pack.pack_name)
                        .await
                        .inspect_err(|err| state.metrics.record_telegram_error(err))
                    {
                        Err(e) if is_stickerset_invalid(&e.to_string()) => {
                            state.metrics.record_sticker_pack_op(
                                StickerPackOp::Add,
                                StickerPackOutcome::Error,
                            );
                            let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
                            let next_idx =
                                quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
                            let token = store_pending_pack(
                                state,
                                PendingPackCreation {
                                    chat_id: chat_id.0,
                                    chat_title,
                                    webp_bytes,
                                    emoji_list,
                                    source_message_id: Some(replied.id.0),
                                    custom_title: None,
                                },
                            );
                            drop(_pack_guard);
                            send_deleted_pack_prompt(
                                bot,
                                state,
                                chat_id,
                                thread_id,
                                Some(msg.id),
                                &pack,
                                next_idx,
                                &token,
                            )
                            .await?;
                            return Ok(());
                        }
                        _ => {
                            // Pack still exists: try alternate admin/owner candidates to self-heal owner_user_id
                            let alt_owners = resolve_alternate_pack_owners(
                                bot,
                                state,
                                chat_id,
                                caller_uid,
                                state.cfg.telegram.owner_user_id,
                                pack.owner_user_id,
                            )
                            .await;
                            for alt_uid in alt_owners {
                                let retry_sticker = InputSticker {
                                    sticker: InputFile::memory(webp_bytes.clone())
                                        .file_name("quote.webp"),
                                    format: StickerFormat::Static,
                                    emoji_list: emoji_list.clone(),
                                    mask_position: None,
                                    keywords: vec![],
                                };
                                if bot
                                    .add_sticker_to_set(
                                        UserId(alt_uid as u64),
                                        &pack.pack_name,
                                        retry_sticker,
                                    )
                                    .await
                                    .inspect_err(|err| state.metrics.record_telegram_error(err))
                                    .is_ok()
                                {
                                    state.metrics.record_sticker_pack_op(
                                        StickerPackOp::Add,
                                        StickerPackOutcome::Ok,
                                    );
                                    let _ = quotes::update_pack_owner(
                                        state.db.pool(),
                                        pack.id,
                                        alt_uid,
                                    )
                                    .await;
                                    let mut live_count = pack.sticker_count + 1;
                                    if let Ok(set) = bot
                                        .get_sticker_set(&pack.pack_name)
                                        .await
                                        .inspect_err(|err| state.metrics.record_telegram_error(err))
                                    {
                                        live_count = set.stickers.len() as i32;
                                        let _ = quotes::sync_pack_state(
                                            state.db.pool(),
                                            pack.id,
                                            live_count,
                                            Some(&set.title),
                                        )
                                        .await;
                                        pack.pack_title = set.title;
                                        if let Some(last) = set.stickers.last() {
                                            let _ = quotes::record_pack_item(
                                                state.db.pool(),
                                                pack.id,
                                                &last.file.id.0,
                                                &last.file.unique_id.0,
                                                chat_id.0,
                                                Some(replied.id.0),
                                                caller_uid.unwrap_or(0) as i64,
                                                Some(live_count),
                                            )
                                            .await;
                                        }
                                    } else {
                                        let _ = quotes::sync_pack_state(
                                            state.db.pool(),
                                            pack.id,
                                            live_count,
                                            None,
                                        )
                                        .await;
                                    }
                                    drop(_pack_guard);
                                    let emoji_preview = emoji_list.join("");
                                    send_ephemeral_html(
                                        bot,
                                        state,
                                        chat_id,
                                        thread_id,
                                        Some(msg.id),
                                        &format!(
                                            "Стикер сохранен в <a href=\"https://t.me/addstickers/{}\">{}</a> ({live_count}/{MAX_REGULAR_STICKERS_PER_PACK}) {}",
                                            escape_html(&pack.pack_name),
                                            escape_html(&pack.pack_title),
                                            escape_html(&emoji_preview),
                                        ),
                                    )
                                    .await?;
                                    return Ok(());
                                }
                            }

                            state.metrics.record_sticker_pack_op(
                                StickerPackOp::Add,
                                StickerPackOutcome::NeedsStart,
                            );
                            let _ =
                                quotes::mark_pack_owner_unreachable(state.db.pool(), pack.id).await;
                            let next_idx =
                                quotes::next_pack_index(state.db.pool(), chat_id.0).await?;
                            let token = store_pending_pack(
                                state,
                                PendingPackCreation {
                                    chat_id: chat_id.0,
                                    chat_title,
                                    webp_bytes,
                                    emoji_list,
                                    source_message_id: Some(replied.id.0),
                                    custom_title: None,
                                },
                            );
                            drop(_pack_guard);
                            send_owner_unreachable_prompt(
                                bot,
                                state,
                                chat_id,
                                thread_id,
                                Some(msg.id),
                                &pack,
                                next_idx,
                                &token,
                            )
                            .await?;
                            return Ok(());
                        }
                    }
                }
                state
                    .metrics
                    .record_sticker_pack_op(StickerPackOp::Add, StickerPackOutcome::Error);
                warn!(
                    target: super::LOG_TARGET,
                    error = %err_str,
                    chat_id = chat_id.0,
                    pack_name = %pack.pack_name,
                    "addStickerToSet failed"
                );
                drop(_pack_guard);
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Не удалось добавить стикер в пак. Попробуйте еще раз позже.",
                )
                .await?;
                return Ok(());
            }
        }
    }

    // No active pack yet -> create the first (or next) pack owned by the invoking admin
    let created = create_next_pack_locked(
        bot,
        state,
        chat_id,
        &chat_title,
        None,
        caller_uid,
        &webp_bytes,
        &emoji_list,
        Some(replied.id.0),
    )
    .await;

    match created {
        Ok(pack) => {
            drop(_pack_guard);
            let emoji_preview = emoji_list.join("");
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                &format!(
                    "Создан стикерпак чата <a href=\"https://t.me/addstickers/{}\">{}</a> ({}/{MAX_REGULAR_STICKERS_PER_PACK}) {}",
                    escape_html(&pack.pack_name),
                    escape_html(&pack.pack_title),
                    pack.sticker_count,
                    escape_html(&emoji_preview),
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
                    custom_title: None,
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
                    "Чтобы создать стикерпак группы, сначала откройте ЛС с @{} и нажмите /start (требование Telegram), затем повторите <code>/qs</code>.",
                    escape_html(&state.bot_username)
                ),
            )
            .await?;
        }
        Err(PackCreateError::Upstream(err_text)) => {
            warn!(
                target: super::LOG_TARGET,
                error = %err_text,
                chat_id = chat_id.0,
                "createNewStickerSet failed"
            );
            drop(_pack_guard);
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Не удалось создать стикерпак чата. Попробуйте еще раз позже.",
            )
            .await?;
        }
    }

    Ok(())
}

/// Handle `/qd` — delete replied sticker from ANY stickerpack owned by this chat (admin only).
pub async fn handle_quote_delete(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if chat_id.0 > 0 {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Команда <code>/qd</code> работает только в группах.",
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
            "Удалять стикеры из пака чата могут только администраторы.",
        )
        .await?;
        return Ok(());
    }

    let Some(sticker) = msg.reply_to_message().and_then(|m| m.sticker()) else {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Ответьте командой <code>/qd</code> на стикер из стикерпака этого чата.",
        )
        .await?;
        return Ok(());
    };

    let Some(set_name) = sticker.set_name.as_deref() else {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Этот стикер не из пака этого чата.",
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

    let Some(pack) = quotes::get_pack_by_name(state.db.pool(), chat_id.0, set_name).await? else {
        drop(_pack_guard);
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Этот стикер не из пака этого чата.",
        )
        .await?;
        return Ok(());
    };

    match bot.delete_sticker_from_set(sticker.file.id.0.clone()).await {
        Ok(_) => {
            state
                .metrics
                .record_sticker_pack_op(StickerPackOp::Delete, StickerPackOutcome::Ok);
        }
        Err(err) => {
            state
                .metrics
                .record_sticker_pack_op(StickerPackOp::Delete, StickerPackOutcome::Error);
            state.metrics.record_telegram_error(&err);
            let err_str = err.to_string();
            if is_sticker_not_found(&err_str) {
                let exact_cnt = bot
                    .get_sticker_set(&pack.pack_name)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err))
                    .ok()
                    .map(|s| s.stickers.len() as i32);
                let _ = quotes::remove_pack_item(
                    state.db.pool(),
                    pack.id,
                    &sticker.file.unique_id.0,
                    exact_cnt,
                )
                .await;
                if exact_cnt.is_none() && is_stickerset_invalid(&err_str) {
                    let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
                }
                drop(_pack_guard);
                send_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Этот стикер уже удален из стикерпака чата.",
                )
                .await?;
                return Ok(());
            }
            warn!(
                target: super::LOG_TARGET,
                error = %err_str,
                chat_id = chat_id.0,
                pack_name = %pack.pack_name,
                "deleteStickerFromSet failed"
            );
            drop(_pack_guard);
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Не удалось удалить стикер из пака. Попробуйте еще раз позже.",
            )
            .await?;
            return Ok(());
        }
    }

    let reply_text = match bot
        .get_sticker_set(&pack.pack_name)
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err))
    {
        Ok(set) => {
            let live_count = set.stickers.len() as i32;
            let _ = quotes::remove_pack_item(
                state.db.pool(),
                pack.id,
                &sticker.file.unique_id.0,
                Some(live_count),
            )
            .await;
            let _ = quotes::sync_pack_state(state.db.pool(), pack.id, live_count, Some(&set.title))
                .await;
            format!(
                "Стикер удален из <a href=\"https://t.me/addstickers/{}\">{}</a> ({live_count}/{MAX_REGULAR_STICKERS_PER_PACK}). 🗑",
                escape_html(&pack.pack_name),
                escape_html(&set.title),
            )
        }
        Err(err) if is_stickerset_invalid(&err.to_string()) => {
            // Deleting the last sticker deletes the whole set in Telegram
            let _ = quotes::remove_pack_item(
                state.db.pool(),
                pack.id,
                &sticker.file.unique_id.0,
                Some(0),
            )
            .await;
            let _ = quotes::mark_pack_deleted(state.db.pool(), pack.id).await;
            format!(
                "Удален последний стикер из «{}», поэтому Telegram удалил пустой пак. Следующий <code>/qs</code> создаст новый. 🗑",
                escape_html(&pack.pack_title),
            )
        }
        Err(_) => {
            let _ =
                quotes::remove_pack_item(state.db.pool(), pack.id, &sticker.file.unique_id.0, None)
                    .await;
            "Стикер удален из стикерпака чата. 🗑".to_owned()
        }
    };

    drop(_pack_guard);
    send_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), &reply_text).await?;
    Ok(())
}

/// Handle `/qpos <n>` — move the replied sticker to 1-based position `n` in its chat stickerpack
/// (admin only, 1:1 with @QuotLyBot).
pub async fn handle_quote_position(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if chat_id.0 > 0 {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Команда <code>/qpos</code> работает только в группах.",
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
            "Менять порядок стикеров в паке чата могут только администраторы.",
        )
        .await?;
        return Ok(());
    }

    let pos: u32 = match args.split_whitespace().next().and_then(|s| s.parse().ok()) {
        Some(n) if (1..=MAX_REGULAR_STICKERS_PER_PACK as u32).contains(&n) => n,
        _ => {
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Ответьте на стикер из пака чата и укажите новую позицию от 1 до 120, например: <code>/qpos 1</code>",
            )
            .await?;
            return Ok(());
        }
    };

    let Some(sticker) = msg.reply_to_message().and_then(|m| m.sticker()) else {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Ответьте командой <code>/qpos &lt;номер&gt;</code> на стикер из стикерпака этого чата.",
        )
        .await?;
        return Ok(());
    };

    let Some(set_name) = sticker.set_name.as_deref() else {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Этот стикер не из пака этого чата.",
        )
        .await?;
        return Ok(());
    };

    let Some(pack) = quotes::get_pack_by_name(state.db.pool(), chat_id.0, set_name).await? else {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Этот стикер не из пака этого чата.",
        )
        .await?;
        return Ok(());
    };

    match bot
        .set_sticker_position_in_set(sticker.file.id.0.clone(), pos - 1)
        .await
    {
        Ok(_) => {
            state
                .metrics
                .record_sticker_pack_op(StickerPackOp::Reorder, StickerPackOutcome::Ok);
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                &format!(
                    "Стикер перемещен на позицию {pos} в <a href=\"https://t.me/addstickers/{}\">{}</a> 📌",
                    escape_html(&pack.pack_name),
                    escape_html(&pack.pack_title),
                ),
            )
            .await?;
        }
        Err(err) => {
            state
                .metrics
                .record_sticker_pack_op(StickerPackOp::Reorder, StickerPackOutcome::Error);
            state.metrics.record_telegram_error(&err);
            warn!(
                target: super::LOG_TARGET,
                error = %err,
                chat_id = chat_id.0,
                pack_name = %pack.pack_name,
                "setStickerPositionInSet failed"
            );
            send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Не удалось переместить стикер. Убедитесь, что стикер еще есть в паке.",
            )
            .await?;
        }
    }

    Ok(())
}
