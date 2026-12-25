#[allow(unused_imports)]
use super::*;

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

/// Badge next to the author's name in a quote. Telegram keeps it in two places: owners and
/// administrators have `custom_title` (fallback "владелец" / "админ"), everyone else has a member `tag`.
pub(super) fn role_badge(member: &tg_raw::ChatMemberExt) -> Option<String> {
    let fallback = match member.member.kind {
        ChatMemberKind::Owner(_) => "владелец",
        ChatMemberKind::Administrator(_) => "админ",
        _ => return member.tag().map(str::to_owned),
    };
    let title = member.custom_title().filter(|s| !s.trim().is_empty());
    Some(title.unwrap_or(fallback).to_owned())
}

/// Resolve and cache the author's admin title or member tag for QuotLy bubbles.
pub async fn resolve_role_badge(
    bot: &AppBot,
    pool: &PgPool,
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
    // `tg_raw` reports request errors to `Metrics` through its observer.
    let member = bot
        .get_chat_member_ext(ChatId(chat_id), UserId(uid))
        .timeout(std::time::Duration::from_secs(5))
        .await
        .ok()?;
    let badge = role_badge(&member);

    let _ = archive::update_member_admin_info(
        pool,
        chat_id,
        user_id,
        member.is_privileged(),
        badge.as_deref(),
    )
    .await;
    badge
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
