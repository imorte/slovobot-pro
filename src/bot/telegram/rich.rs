#[allow(unused_imports)]
use super::*;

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
