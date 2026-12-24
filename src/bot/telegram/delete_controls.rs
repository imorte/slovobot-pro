#[allow(unused_imports)]
use super::*;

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

pub(super) fn delete_callback_data(owner_uid: i64, extra_msg_id: Option<i32>) -> String {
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
