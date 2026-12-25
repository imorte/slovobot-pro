//! #40: Member tag voting via Telegram Bot API `setChatMemberTag` (Bot API 9.5+).
//!
//! - `/tag <text>` (in reply to a regular chat member): opens a Yes/No vote in the same topic.
//! - `/untag` (in reply to a regular chat member): immediate removal for chat admins, or opens
//!   a removal vote (`proposed_tag = ""`) for regular members.
//! - Protections:
//!   - 1 ballot per user (re-voting updates the ballot).
//!   - Target member can veto (`❌ Отказаться`) while the vote is open.
//!   - Chat admin can cancel (`🛑 Отменить`) while the vote is open.
//!   - Quorum + strict majority (`yes > no`) required at expiry; ties/shortfalls change nothing.
//!   - Live `getChatMember` check before applying ensures an existing/changed tag is never
//!     silently overwritten, and reports exact Telegram errors (e.g. missing `can_manage_tags`).

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::FromRow;
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters, SendMessageSetters};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, Message, MessageId,
    ParseMode, ReplyParameters, ThreadId, UserId,
};
use tg_raw::BotApi10Ext;
use tg_raw::payloads::SetChatMemberTagSetters as _;
use tracing::warn;

use crate::bot::telegram::{is_chat_admin_cached, send_content_html, send_user_only_html};
use crate::bot::{AppBot, AppState};
use crate::error::{AppError, AppResult};
use crate::features::text::escape_html;
pub use tg_raw::ChatMemberExt;

const TAG_MAX_CHARS: usize = 16;
const TAG_VOTE_EXPIRY_BATCH: i64 = 50;
/// Maximum retry window after `expires_at` for transient Telegram failures before marking `failed`.
const TAG_VOTE_APPLY_RETRY_WINDOW_MINS: i64 = 30;

#[derive(Debug, FromRow)]
struct TagVoteSettings {
    tag_votes_enabled: bool,
    tag_vote_quorum: i16,
    tag_vote_duration_mins: i16,
}

#[derive(Debug, FromRow)]
struct TagVoteRow {
    id: i64,
    chat_id: i64,
    message_thread_id: Option<i32>,
    poll_message_id: Option<i32>,
    target_user_id: i64,
    proposed_tag: String,
    previous_tag: Option<String>,
    quorum: i16,
    status: String,
    expires_at: DateTime<Utc>,
}

#[derive(Debug)]
enum TagCheckError {
    Retryable(teloxide::RequestError),
    Permanent(String),
}

impl TagCheckError {
    fn user_message(&self) -> String {
        match self {
            Self::Retryable(_) => "Не удалось связаться с Telegram. Попробуйте позже.".to_owned(),
            Self::Permanent(reason) => reason.clone(),
        }
    }
}

fn tag_check_error(err: tg_raw::RawTelegramError, fallback: &str) -> TagCheckError {
    if err.is_retryable() {
        TagCheckError::Retryable(err.request_error)
    } else {
        TagCheckError::Permanent(fallback.to_owned())
    }
}

/// Fetch `ChatMemberExt` (full `teloxide::types::ChatMember` + Bot API 9.5+ `tag` and `can_manage_tags`).
pub async fn get_chat_member_raw(
    bot: &AppBot,
    _state: &AppState,
    chat_id: i64,
    user_id: u64,
) -> AppResult<ChatMemberExt> {
    bot.get_chat_member_ext(ChatId(chat_id), UserId(user_id))
        .timeout(Duration::from_secs(5))
        .await
        .map_err(|err| AppError::Telegram(err.request_error))
}

/// Every tag change made by the bot goes through here, so quotes never show the previous tag.
async fn set_chat_member_tag_raw(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    user_id: u64,
    tag: &str,
) -> Result<(), tg_raw::RawTelegramError> {
    bot.set_chat_member_tag(ChatId(chat_id), UserId(user_id))
        .tag(tag)
        .timeout(Duration::from_secs(10))
        .await?;
    let expired =
        crate::db::archive::expire_member_badge(state.db.pool(), chat_id, user_id as i64).await;
    if let Err(err) = expired {
        warn!(chat_id, user_id, error = %err, "failed expiring cached quote badge");
    }
    Ok(())
}

/// Set or clear (`tag == ""`) a regular member's tag via Telegram Bot API `setChatMemberTag`.
pub async fn set_chat_member_tag(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    user_id: u64,
    tag: &str,
) -> AppResult<()> {
    set_chat_member_tag_raw(bot, state, chat_id, user_id, tag)
        .await
        .map_err(|err| AppError::Telegram(err.request_error))
}

/// Automatically restore the previous toxic holder's saved Telegram member tag (if applied by bot)
/// and set `"токсик"` on the new toxic holder after saving their fresh current tag.
/// Gracefully no-ops if the bot lacks `can_manage_tags` or if the target is an admin/creator.
#[cfg(all(feature = "reputation", feature = "challenges"))]
pub async fn sync_toxic_member_tags(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    new_holder_id: Option<i64>,
) {
    if chat_id >= 0 {
        return;
    }
    const TOXIC_TAG: &str = "токсик";

    // 1. Restore previous toxic holder's tag if we applied `"токсик"` to them.
    match crate::db::toxic::take_toxic_tag_restore(state.db.pool(), chat_id).await {
        Ok(Some((prev_uid, prev_tag))) => {
            if Some(prev_uid) == new_holder_id {
                let _ = crate::db::toxic::save_toxic_tag_backup(
                    state.db.pool(),
                    chat_id,
                    prev_uid,
                    prev_tag.as_deref(),
                )
                .await;
                return;
            }
            if let Ok(uid) = u64::try_from(prev_uid) {
                let restore = prev_tag.as_deref().unwrap_or("");
                if let Err(err) = set_chat_member_tag(bot, state, chat_id, uid, restore).await {
                    warn!(
                        chat_id,
                        user_id = prev_uid,
                        error = %err,
                        "failed restoring previous member tag after toxic status ended"
                    );
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            warn!(chat_id, error = %err, "failed reading previous toxic tag backup");
        }
    }

    // 2. Apply `"токсик"` to the new holder after fetching their fresh current tag.
    let Some(new_uid) = new_holder_id else {
        return;
    };
    let Ok(uid) = u64::try_from(new_uid) else {
        return;
    };
    let Ok(member) = get_chat_member_raw(bot, state, chat_id, uid).await else {
        return;
    };
    let fresh_prev = member
        .tag()
        .map(str::to_owned)
        .filter(|t| t.trim().to_lowercase() != TOXIC_TAG);
    match set_chat_member_tag(bot, state, chat_id, uid, TOXIC_TAG).await {
        Ok(()) => {
            if let Err(err) = crate::db::toxic::save_toxic_tag_backup(
                state.db.pool(),
                chat_id,
                new_uid,
                fresh_prev.as_deref(),
            )
            .await
            {
                warn!(
                    chat_id,
                    user_id = new_uid,
                    error = %err,
                    "failed saving previous member tag backup for toxic holder"
                );
            }
        }
        Err(err) => {
            tracing::debug!(
                chat_id,
                user_id = new_uid,
                error = %err,
                "could not set toxic member tag (missing can_manage_tags or admin/creator)"
            );
        }
    }
}

fn is_disallowed_tag_char(ch: char) -> bool {
    if ch.is_control() {
        return true;
    }
    let cp = ch as u32;
    matches!(
        cp,
        0x1F000..=0x1FFFF
            | 0x2600..=0x27BF
            | 0x2300..=0x23FF
            | 0x2B00..=0x2BFF
            | 0xFE0E..=0xFE0F
            | 0x200D
            | 0x20E3
            | 0xE0020..=0xE007F
    )
}

/// Validate and normalize a proposed Telegram member tag (1..=16 chars, no emoji, no control chars).
pub fn validate_tag_text(raw: &str) -> Result<String, &'static str> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = collapsed.chars().count();
    if len == 0 {
        return Err("Укажите текст тега после команды, например: /tag Хранитель мемов");
    }
    if len > TAG_MAX_CHARS {
        return Err("Тег не может быть длиннее 16 символов (ограничение Telegram).");
    }
    if collapsed.chars().any(is_disallowed_tag_char) {
        return Err("В теге нельзя использовать эмодзи и управляющие символы.");
    }
    Ok(collapsed)
}

fn thread_opt(raw: Option<i32>) -> Option<ThreadId> {
    raw.filter(|v| *v > 0).map(|v| ThreadId(MessageId(v)))
}

async fn user_display_label(state: &AppState, user_id: i64) -> String {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT first_name, last_name FROM users WHERE user_id = $1")
            .bind(user_id)
            .fetch_optional(state.db.pool())
            .await
            .ok()
            .flatten();
    match row {
        Some((first, Some(last))) if !last.trim().is_empty() => format!("{first} {last}"),
        Some((first, _)) if !first.trim().is_empty() => first,
        _ => format!("ID {user_id}"),
    }
}

fn poll_keyboard(vote_id: i64, yes: i64, no: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(format!("👍 За ({yes})"), format!("tagv:{vote_id}:yes")),
            InlineKeyboardButton::callback(
                format!("👎 Против ({no})"),
                format!("tagv:{vote_id}:no"),
            ),
        ],
        vec![
            InlineKeyboardButton::callback("❌ Отказаться", format!("tagv:{vote_id}:veto")),
            InlineKeyboardButton::callback("Отменить", format!("tagv:{vote_id}:cancel")),
        ],
    ])
}

fn format_poll_text(
    target_name: &str,
    proposer_name: &str,
    proposed_tag: &str,
    previous_tag: Option<&str>,
    quorum: i16,
    duration_mins: i16,
) -> String {
    let target = escape_html(target_name);
    let proposer = escape_html(proposer_name);
    let action_line = if proposed_tag.is_empty() {
        format!(
            "Предложено <b>снять тег</b> «<code>{}</code>» с участника <b>{target}</b>.",
            escape_html(previous_tag.unwrap_or_default())
        )
    } else if let Some(prev) = previous_tag {
        format!(
            "Предложен тег «<code>{}</code>» для <b>{target}</b> (сейчас: «<code>{}</code>»).",
            escape_html(proposed_tag),
            escape_html(prev)
        )
    } else {
        format!(
            "Предложен тег «<code>{}</code>» для <b>{target}</b>.",
            escape_html(proposed_tag)
        )
    };
    format!(
        "🏷 <b>Голосование за тег</b>\n\
         {action_line}\n\
         Инициатор: {proposer}\n\n\
         Кворум: <b>{quorum}</b> голосов, длительность: <b>{duration_mins} мин</b>.\n\
         Участник может нажать «Отказаться», админ может отменить голосование."
    )
}

async fn load_tag_settings(state: &AppState, chat_id: i64) -> AppResult<TagVoteSettings> {
    let row: Option<TagVoteSettings> = sqlx::query_as(
        "SELECT tag_votes_enabled, tag_vote_quorum, tag_vote_duration_mins FROM chats WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_optional(state.db.pool())
    .await?;
    Ok(row.unwrap_or(TagVoteSettings {
        tag_votes_enabled: true,
        tag_vote_quorum: 3,
        tag_vote_duration_mins: 15,
    }))
}

async fn check_bot_and_target(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    target_id: u64,
) -> Result<ChatMemberExt, TagCheckError> {
    let bot_uid = u64::try_from(state.bot_user_id).unwrap_or(0);
    if bot_uid == 0 {
        return Err(TagCheckError::Permanent(
            "Не удалось определить ID бота для проверки прав.".to_owned(),
        ));
    }

    let bot_member = bot
        .get_chat_member_ext(ChatId(chat_id), UserId(bot_uid))
        .timeout(Duration::from_secs(5))
        .await
        .map_err(|err| {
            warn!(chat_id, error = %err.request_error, "getChatMember failed for bot");
            tag_check_error(
                err,
                "Не удалось проверить права бота в Telegram. Попробуйте позже.",
            )
        })?;
    if !bot_member.can_manage_tags() {
        return Err(TagCheckError::Permanent(
            "У бота нет права администратора «Управление тегами» (can_manage_tags). Выдайте его в настройках группы."
                .to_owned(),
        ));
    }

    let target_member = bot
        .get_chat_member_ext(ChatId(chat_id), UserId(target_id))
        .timeout(Duration::from_secs(5))
        .await
        .map_err(|err| {
            warn!(chat_id, target_id, error = %err.request_error, "getChatMember failed for target");
            tag_check_error(
                err,
                "Не удалось проверить статус участника в Telegram. Попробуйте позже.",
            )
        })?;
    if target_member.is_privileged() {
        return Err(TagCheckError::Permanent(
            "Теги через голосование ставятся только обычным участникам (админские подписи не трогаем)."
                .to_owned(),
        ));
    }
    if !target_member.is_present() {
        return Err(TagCheckError::Permanent(
            "Этот пользователь не состоит в группе.".to_owned(),
        ));
    }
    Ok(target_member)
}

#[allow(clippy::too_many_arguments)]
async fn open_tag_vote(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    target_user: &teloxide::types::User,
    proposer_id: i64,
    proposed_tag: String,
    previous_tag: Option<String>,
    settings: TagVoteSettings,
) -> AppResult<()> {
    let chat_id = msg.chat.id.0;
    let target_id = target_user.id.0 as i64;
    let existing: Option<(i64,)> = sqlx::query_as(
        "SELECT id FROM tag_votes WHERE chat_id = $1 AND target_user_id = $2 AND status = 'open' LIMIT 1",
    )
    .bind(chat_id)
    .bind(target_id)
    .fetch_optional(state.db.pool())
    .await?;
    if existing.is_some() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "По этому участнику уже идет активное голосование за тег.",
        )
        .await?;
        return Ok(());
    }

    let quorum = settings.tag_vote_quorum.clamp(2, 10);
    let duration_mins = settings.tag_vote_duration_mins.clamp(1, 1440);
    let expires_at = Utc::now() + chrono::Duration::minutes(i64::from(duration_mins));
    let thread_i32 = msg.thread_id.map(|t| t.0.0);

    let inserted: Option<(i64,)> = sqlx::query_as(
        r#"
        INSERT INTO tag_votes (
            chat_id, message_thread_id, target_user_id, proposer_user_id,
            proposed_tag, previous_tag, quorum, expires_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        ON CONFLICT DO NOTHING
        RETURNING id
        "#,
    )
    .bind(chat_id)
    .bind(thread_i32)
    .bind(target_id)
    .bind(proposer_id)
    .bind(&proposed_tag)
    .bind(&previous_tag)
    .bind(quorum)
    .bind(expires_at)
    .fetch_optional(state.db.pool())
    .await?;
    let Some((vote_id,)) = inserted else {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "По этому участнику уже идет активное голосование за тег.",
        )
        .await?;
        return Ok(());
    };

    let target_name = target_user.full_name();
    let proposer_name = msg
        .from
        .as_ref()
        .map(teloxide::types::User::full_name)
        .unwrap_or_else(|| format!("ID {proposer_id}"));
    let html = format_poll_text(
        &target_name,
        &proposer_name,
        &proposed_tag,
        previous_tag.as_deref(),
        quorum,
        duration_mins,
    );

    let initial_kb = poll_keyboard(vote_id, 0, 0);
    let mut req = bot
        .send_message(msg.chat.id, html)
        .parse_mode(ParseMode::Html)
        .reply_markup(initial_kb.clone())
        .reply_parameters(ReplyParameters::new(msg.id).allow_sending_without_reply());
    if let Some(tid) = msg.thread_id {
        req = req.message_thread_id(tid);
    }
    let sent = req.await?;

    let _ = sqlx::query("UPDATE tag_votes SET poll_message_id = $1 WHERE id = $2")
        .bind(sent.id.0)
        .bind(vote_id)
        .execute(state.db.pool())
        .await;

    Ok(())
}

async fn reply_user_only_or_ephemeral(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    user_id: u64,
    html: &str,
) {
    match send_user_only_html(bot, state, msg.chat.id, msg.thread_id, user_id, html, None).await {
        Ok(Some(_)) => {}
        Ok(None) => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                Some(msg.id),
                html.to_owned(),
            );
        }
        Err(err) => {
            warn!(chat_id = msg.chat.id.0, error = %err, "ephemeral /tag hint failed");
        }
    }
}

/// `/tag <текст>` (in reply to a message): propose a member tag via chat vote.
pub async fn handle_tag_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    if msg.chat.is_private() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Команда /tag работает только в групповых чатах.",
        )
        .await?;
        return Ok(());
    }

    let settings = load_tag_settings(state, msg.chat.id.0).await?;
    if !settings.tag_votes_enabled {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Голосование за теги отключено администратором в /settings.",
        )
        .await?;
        return Ok(());
    }

    let Some(proposer) = msg.from.as_ref() else {
        return Ok(());
    };
    let Some(reply) = msg
        .reply_to_message()
        .filter(|r| r.forum_topic_created().is_none() && msg.thread_id.map(|t| t.0) != Some(r.id))
    else {
        reply_user_only_or_ephemeral(
            bot,
            state,
            msg,
            proposer.id.0,
            "Ответьте командой <code>/tag Текст тега</code> на сообщение участника (до 16 символов, без эмодзи).",
        )
        .await;
        return Ok(());
    };
    let Some(target) = reply.from.as_ref() else {
        reply_user_only_or_ephemeral(
            bot,
            state,
            msg,
            proposer.id.0,
            "Не удалось определить автора сообщения.",
        )
        .await;
        return Ok(());
    };
    if target.is_bot {
        reply_user_only_or_ephemeral(
            bot,
            state,
            msg,
            proposer.id.0,
            "Ботам теги через голосование не назначаются.",
        )
        .await;
        return Ok(());
    }
    if target.id == proposer.id {
        reply_user_only_or_ephemeral(
            bot,
            state,
            msg,
            proposer.id.0,
            "Предложить тег самому себе нельзя, попросите кого-нибудь из чата.",
        )
        .await;
        return Ok(());
    }

    let proposed_tag = match validate_tag_text(args) {
        Ok(t) => t,
        Err(reason) => {
            reply_user_only_or_ephemeral(bot, state, msg, proposer.id.0, &escape_html(reason))
                .await;
            return Ok(());
        }
    };

    let target_member = match check_bot_and_target(bot, state, msg.chat.id.0, target.id.0).await {
        Ok(m) => m,
        Err(err) => {
            reply_user_only_or_ephemeral(
                bot,
                state,
                msg,
                proposer.id.0,
                &escape_html(&err.user_message()),
            )
            .await;
            return Ok(());
        }
    };

    if target_member.tag() == Some(proposed_tag.as_str()) {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            &format!(
                "У участника уже стоит тег «<code>{}</code>».",
                escape_html(&proposed_tag)
            ),
        )
        .await?;
        return Ok(());
    }

    open_tag_vote(
        bot,
        state,
        msg,
        target,
        proposer.id.0 as i64,
        proposed_tag,
        target_member.tag().map(str::to_owned),
        settings,
    )
    .await
}

/// `/untag` (in reply to a message): immediate removal for chat admins, or removal vote for members.
pub async fn handle_untag_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
    if msg.chat.is_private() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Команда /untag работает только в групповых чатах.",
        )
        .await?;
        return Ok(());
    }
    let Some(caller) = msg.from.as_ref() else {
        return Ok(());
    };
    let Some(reply) = msg
        .reply_to_message()
        .filter(|r| r.forum_topic_created().is_none() && msg.thread_id.map(|t| t.0) != Some(r.id))
    else {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Ответьте командой <code>/untag</code> на сообщение участника, чтобы снять его тег.",
        )
        .await?;
        return Ok(());
    };
    let Some(target) = reply.from.as_ref() else {
        return Ok(());
    };
    if target.is_bot {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "У ботов теги не снимаются.",
        )
        .await?;
        return Ok(());
    }

    let target_member = match check_bot_and_target(bot, state, msg.chat.id.0, target.id.0).await {
        Ok(m) => m,
        Err(err) => {
            reply_user_only_or_ephemeral(
                bot,
                state,
                msg,
                caller.id.0,
                &escape_html(&err.user_message()),
            )
            .await;
            return Ok(());
        }
    };

    if target_member.tag().is_none() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "У этого участника сейчас нет тега.",
        )
        .await?;
        return Ok(());
    }

    let caller_can_manage_tags = get_chat_member_raw(bot, state, msg.chat.id.0, caller.id.0)
        .await
        .map(|m| m.can_manage_tags())
        .unwrap_or(false);
    if caller_can_manage_tags && is_chat_admin_cached(bot, state, msg.chat.id, caller.id).await {
        match set_chat_member_tag(bot, state, msg.chat.id.0, target.id.0, "").await {
            Ok(()) => {
                send_content_html(
                    bot,
                    state,
                    msg.chat.id,
                    msg.thread_id,
                    Some(msg.id),
                    &format!(
                        "🏷 Тег участника <b>{}</b> снят администратором.",
                        escape_html(&target.full_name())
                    ),
                )
                .await?;
            }
            Err(err) => {
                warn!(chat_id = msg.chat.id.0, error = %err, "admin /untag setChatMemberTag failed");
                send_content_html(
                    bot,
                    state,
                    msg.chat.id,
                    msg.thread_id,
                    Some(msg.id),
                    "Не удалось снять тег: Telegram отклонил запрос (проверьте право «Управление тегами»).",
                )
                .await?;
            }
        }
        return Ok(());
    }

    // Non-admin: target cannot remove their own tag without a vote, and non-admins open a vote.
    if target.id == caller.id {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Снять уже выданный тег может администратор (/untag) или другой участник через голосование.",
        )
        .await?;
        return Ok(());
    }

    let settings = load_tag_settings(state, msg.chat.id.0).await?;
    if !settings.tag_votes_enabled {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Голосование за теги отключено администратором в /settings.",
        )
        .await?;
        return Ok(());
    }

    open_tag_vote(
        bot,
        state,
        msg,
        target,
        caller.id.0 as i64,
        String::new(),
        target_member.tag().map(str::to_owned),
        settings,
    )
    .await
}

/// Callback handler for `tagv:<vote_id>:<yes|no|veto|cancel>`.
pub async fn handle_tag_vote_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    data: &str,
) -> AppResult<()> {
    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 3 {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let Ok(vote_id) = parts[1].parse::<i64>() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let action = parts[2];

    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };

    let vote: Option<TagVoteRow> = sqlx::query_as(
        r#"
        SELECT id, chat_id, message_thread_id, poll_message_id, target_user_id,
               proposed_tag, previous_tag, quorum, status, expires_at
        FROM tag_votes
        WHERE id = $1
        "#,
    )
    .bind(vote_id)
    .fetch_optional(state.db.pool())
    .await?;

    let Some(vote) = vote else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Голосование не найдено.")
            .show_alert(true)
            .await;
        return Ok(());
    };

    if vote.chat_id != msg.chat.id.0 || vote.poll_message_id != Some(msg.id.0) {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Это голосование не относится к данному сообщению.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    if vote.status != "open" || vote.expires_at <= Utc::now() {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Голосование уже завершено.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    let caller_id = q.from.id.0 as i64;
    match action {
        "yes" | "no" => {
            let voter_member = get_chat_member_raw(bot, state, vote.chat_id, q.from.id.0).await;
            let is_member = voter_member.map(|m| m.is_present()).unwrap_or(false);
            if !is_member {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Голосовать могут только участники этой группы.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            let val: i16 = if action == "yes" { 1 } else { -1 };
            let mut tx = state.db.pool().begin().await?;
            let locked: Option<(String, DateTime<Utc>)> =
                sqlx::query_as("SELECT status, expires_at FROM tag_votes WHERE id = $1 FOR UPDATE")
                    .bind(vote.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some((st, exp)) = locked else {
                tx.rollback().await?;
                let _ = bot.answer_callback_query(q.id.clone()).await;
                return Ok(());
            };
            if st != "open" || exp <= Utc::now() {
                tx.rollback().await?;
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Голосование уже завершено.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            sqlx::query(
                r#"
                INSERT INTO tag_vote_ballots (vote_id, user_id, vote, voted_at)
                VALUES ($1, $2, $3, NOW())
                ON CONFLICT (vote_id, user_id)
                DO UPDATE SET vote = EXCLUDED.vote, voted_at = NOW()
                "#,
            )
            .bind(vote.id)
            .bind(caller_id)
            .bind(val)
            .execute(&mut *tx)
            .await?;

            let (yes, no): (i64, i64) = sqlx::query_as(
                r#"
                SELECT
                    COUNT(*) FILTER (WHERE vote = 1),
                    COUNT(*) FILTER (WHERE vote = -1)
                FROM tag_vote_ballots
                WHERE vote_id = $1
                "#,
            )
            .bind(vote.id)
            .fetch_one(&mut *tx)
            .await?;
            tx.commit().await?;

            let _ = bot
                .edit_message_reply_markup(msg.chat.id, msg.id)
                .reply_markup(poll_keyboard(vote.id, yes, no))
                .await;
            let toast = if val == 1 {
                "Голос «За» учтен."
            } else {
                "Голос «Против» учтен."
            };
            let _ = bot.answer_callback_query(q.id.clone()).text(toast).await;
        }
        "veto" => {
            if caller_id != vote.target_user_id {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Отказаться может только сам участник, которому предлагают тег.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            let updated: Option<(i64,)> = sqlx::query_as(
                "UPDATE tag_votes SET status = 'vetoed', resolved_at = NOW() WHERE id = $1 AND status = 'open' RETURNING id",
            )
            .bind(vote.id)
            .fetch_optional(state.db.pool())
            .await?;
            if updated.is_some() {
                let target_name = user_display_label(state, vote.target_user_id).await;
                let text = format!(
                    "🏷 <b>Голосование остановлено</b>\nУчастник <b>{}</b> отказался от смены тега.",
                    escape_html(&target_name)
                );
                let _ = bot
                    .edit_message_text(msg.chat.id, msg.id, text)
                    .parse_mode(ParseMode::Html)
                    .await;
            }
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Вы отказались от тега.")
                .await;
        }
        "cancel" => {
            if !is_chat_admin_cached(bot, state, msg.chat.id, q.from.id).await {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Отменить голосование может только администратор группы.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            let updated: Option<(i64,)> = sqlx::query_as(
                "UPDATE tag_votes SET status = 'cancelled', resolved_at = NOW() WHERE id = $1 AND status = 'open' RETURNING id",
            )
            .bind(vote.id)
            .fetch_optional(state.db.pool())
            .await?;
            if updated.is_some() {
                let text = "🏷 <b>Голосование отменено администратором.</b>".to_owned();
                let _ = bot
                    .edit_message_text(msg.chat.id, msg.id, text)
                    .parse_mode(ParseMode::Html)
                    .await;
            }
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Голосование отменено.")
                .await;
        }
        _ => {
            let _ = bot.answer_callback_query(q.id.clone()).await;
        }
    }
    Ok(())
}

/// Background scheduler tick: resolve expired open tag votes idempotently.
pub async fn run_tag_votes_expiry_tick(
    bot: &AppBot,
    state: &AppState,
    now: DateTime<Utc>,
) -> AppResult<usize> {
    let due: Vec<TagVoteRow> = sqlx::query_as(
        r#"
        SELECT id, chat_id, message_thread_id, poll_message_id, target_user_id,
               proposed_tag, previous_tag, quorum, status, expires_at
        FROM tag_votes
        WHERE (status = 'open' AND expires_at <= $1)
           OR (status = 'applying' AND resolved_at <= $1 - INTERVAL '2 minutes')
        ORDER BY expires_at ASC
        LIMIT $2
        "#,
    )
    .bind(now)
    .bind(TAG_VOTE_EXPIRY_BATCH)
    .fetch_all(state.db.pool())
    .await?;

    let mut resolved = 0usize;
    for vote in due {
        let mut tx = state.db.pool().begin().await?;
        let locked_status: Option<String> = sqlx::query_scalar(
            r#"
            SELECT status FROM tag_votes
            WHERE id = $1
              AND ((status = 'open' AND expires_at <= $2)
                OR (status = 'applying' AND resolved_at <= $2 - INTERVAL '2 minutes'))
            FOR UPDATE
            "#,
        )
        .bind(vote.id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?;
        if locked_status.is_none() {
            tx.rollback().await?;
            continue;
        }
        let (yes, no): (i64, i64) = sqlx::query_as(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE vote = 1),
                COUNT(*) FILTER (WHERE vote = -1)
            FROM tag_vote_ballots
            WHERE vote_id = $1
            "#,
        )
        .bind(vote.id)
        .fetch_one(&mut *tx)
        .await?;

        let total = yes + no;
        let passed = total >= i64::from(vote.quorum) && yes > no;
        let next_status = if passed { "applying" } else { "rejected" };
        sqlx::query("UPDATE tag_votes SET status = $2, resolved_at = $3 WHERE id = $1")
            .bind(vote.id)
            .bind(next_status)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        let target_name = user_display_label(state, vote.target_user_id).await;
        let target_html = escape_html(&target_name);
        let tally = format!(
            "За: <b>{yes}</b>, против: <b>{no}</b> (кворум: {})",
            vote.quorum
        );

        let outcome_html = if !passed {
            let reason = if total < i64::from(vote.quorum) {
                "Кворум не набран, тег не изменен."
            } else {
                "Голосов «за» недостаточно (ничья или против больше), тег не изменен."
            };
            format!("🏷 <b>Итоги голосования за тег для {target_html}</b>\n{tally}\n{reason}")
        } else {
            let target_uid = u64::try_from(vote.target_user_id).unwrap_or(0);
            let retry_window_open = now.signed_duration_since(vote.expires_at)
                < chrono::Duration::minutes(TAG_VOTE_APPLY_RETRY_WINDOW_MINS);
            match check_bot_and_target(bot, state, vote.chat_id, target_uid).await {
                Err(TagCheckError::Retryable(request_error)) if retry_window_open => {
                    warn!(
                        chat_id = vote.chat_id,
                        vote_id = vote.id,
                        error = %request_error,
                        "tag vote apply deferred: transient Telegram error; stopping tick"
                    );
                    break;
                }
                Err(err) => {
                    let _ = sqlx::query("UPDATE tag_votes SET status = 'failed' WHERE id = $1")
                        .bind(vote.id)
                        .execute(state.db.pool())
                        .await;
                    format!(
                        "🏷 <b>Голосование прошло, но тег не установлен</b>\n{tally}\nПричина: {}",
                        escape_html(&err.user_message())
                    )
                }
                Ok(live_member) if live_member.tag() != vote.previous_tag.as_deref() => {
                    let _ = sqlx::query("UPDATE tag_votes SET status = 'failed' WHERE id = $1")
                        .bind(vote.id)
                        .execute(state.db.pool())
                        .await;
                    format!(
                        "🏷 <b>Голосование прошло, но тег не изменен</b>\n{tally}\n\
                         У участника <b>{target_html}</b> тег изменился во время голосования, поэтому бот не стал перезаписывать его молча."
                    )
                }
                Ok(_) => {
                    match set_chat_member_tag_raw(
                        bot,
                        state,
                        vote.chat_id,
                        target_uid,
                        &vote.proposed_tag,
                    )
                    .await
                    {
                        Ok(()) => {
                            let _ = sqlx::query(
                                "UPDATE tag_votes SET status = 'applied' WHERE id = $1",
                            )
                            .bind(vote.id)
                            .execute(state.db.pool())
                            .await;
                            if vote.proposed_tag.is_empty() {
                                format!(
                                    "🏷 <b>Тег снят по итогам голосования!</b>\nУчастник: <b>{target_html}</b>\n{tally}"
                                )
                            } else {
                                format!(
                                    "🏷 <b>Тег назначен по итогам голосования!</b>\nУчастник: <b>{target_html}</b> -> «<code>{}</code>»\n{tally}",
                                    escape_html(&vote.proposed_tag)
                                )
                            }
                        }
                        Err(err) if err.is_retryable() && retry_window_open => {
                            warn!(
                                chat_id = vote.chat_id,
                                vote_id = vote.id,
                                status = ?err.http_status,
                                error = %err.request_error,
                                "setChatMemberTag deferred: transient Telegram error; stopping tick"
                            );
                            break;
                        }
                        Err(err) => {
                            warn!(
                                chat_id = vote.chat_id,
                                vote_id = vote.id,
                                status = ?err.http_status,
                                error = %err.request_error,
                                "setChatMemberTag failed at vote expiry"
                            );
                            let _ =
                                sqlx::query("UPDATE tag_votes SET status = 'failed' WHERE id = $1")
                                    .bind(vote.id)
                                    .execute(state.db.pool())
                                    .await;
                            format!(
                                "🏷 <b>Голосование прошло, но Telegram отклонил установку тега</b>\n{tally}\n\
                                 Проверьте, что у бота есть право «Управление тегами» и участник не стал администратором."
                            )
                        }
                    }
                }
            }
        };

        resolved += 1;
        let chat_id = ChatId(vote.chat_id);
        let tid = thread_opt(vote.message_thread_id);
        if let Some(poll_mid) = vote.poll_message_id {
            let _ = bot
                .edit_message_text(chat_id, MessageId(poll_mid), outcome_html.clone())
                .parse_mode(ParseMode::Html)
                .await;
        }
        if let Err(err) = send_content_html(bot, state, chat_id, tid, None, &outcome_html).await {
            warn!(chat_id = vote.chat_id, vote_id = vote.id, error = %err, "failed to announce tag vote outcome");
        }
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_member_tag_length_and_forbids_emoji() {
        assert_eq!(
            validate_tag_text("  Хранитель   мемов ").unwrap(),
            "Хранитель мемов"
        );
        assert!(validate_tag_text("   ").is_err());
        assert!(validate_tag_text("Слишком длинный тег 123").is_err());
        assert!(validate_tag_text("Король 🔥").is_err());
        assert!(validate_tag_text("Тег\nперенос").is_ok()); // collapsed to single space
        assert!(validate_tag_text("Тег\x07звонок").is_err());
    }
}
