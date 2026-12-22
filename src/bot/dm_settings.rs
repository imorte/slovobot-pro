//! Панель настроек чата в личных сообщениях и выбор чатов для `/forget_me`.
//!
//! Точки подключения:
//! * `/settings` в личке и диплинк `?start=cfg_<chat_id>` -> `handle_dm_settings_entry`;
//! * inline-кнопки `cfg:<chat_id>:<section>:<action>` -> `handle_dm_settings_callback`;
//! * `/forget_me` в личке -> `handle_dm_forget_me_entry`;
//! * inline-кнопки `fm:<chat_id|all|cancel>` -> `handle_dm_forget_me_callback`;
//! * `flush_all_audit_notices` -> при остановке бота, до дренажа `outbound`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters, SendMessageSetters};
use teloxide::prelude::*;
#[cfg(feature = "quotes")]
use teloxide::types::InputFile;
use teloxide::types::{
    ChatId, InlineKeyboardButton, InlineKeyboardMarkup, LinkPreviewOptions, Message, MessageId,
    ParseMode, ThreadId, User,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::bot::modules::{ChatModules, FeatureModule, sync_chat_commands};
use crate::bot::telegram::{is_chat_admin, send_ephemeral_html};
use crate::bot::{AppBot, AppState};
use crate::db::archive;
use crate::db::cooldowns as db_cooldowns;
#[cfg(feature = "daily")]
use crate::db::daily_games as db_daily;
#[cfg(feature = "challenges")]
use crate::db::nofuck;
#[cfg(feature = "quotes")]
use crate::db::quotes;
#[cfg(feature = "reputation")]
use crate::db::rep;
use crate::error::AppResult;
#[cfg(feature = "daily")]
use crate::features::daily_games::{DailyGameKind, DailyPoolMode};
use crate::features::text::escape_html;
#[cfg(feature = "quotes")]
use crate::render::{
    QuoteBackdrop, QuoteBubbleInput, QuoteBubbleStyle, QuoteOutputFormat, QuoteRenderJob,
};

const CALLBACK_PREFIX: &str = "cfg:";
const FORGET_ME_PREFIX: &str = "fm:";
const AUDIT_DEBOUNCE: Duration = Duration::from_secs(15);
const PURGE_CONFIRM_WINDOW: Duration = Duration::from_secs(30);

const MODULE_ORDER: [FeatureModule; 7] = [
    FeatureModule::Stats,
    FeatureModule::Reputation,
    FeatureModule::Quotes,
    FeatureModule::Daily,
    FeatureModule::Challenges,
    FeatureModule::Fun,
    FeatureModule::MiniApp,
];

const CLEANUP_STEPS: &[u64] = &[0, 30, 45, 60, 120];
const COOLDOWN_STEPS: &[u64] = &[0, 5, 15, 30];
#[cfg(feature = "daily")]
const AUTODRAW_HOURS: &[i16] = &[9, 12, 15, 18, 21];
#[cfg(feature = "daily")]
const TIMEZONES: &[&str] = &[
    "Europe/Moscow",
    "UTC",
    "Asia/Yekaterinburg",
    "Asia/Novosibirsk",
    "Asia/Almaty",
];
#[cfg(feature = "quotes")]
const QUOTE_EMOJIS: &[&str] = &["💜", "💬", "🔥", "😂", "⭐", "🗿"];

const SELECT_CHAT_PANEL_SQL: &str = "SELECT archive_texts, delete_archive_on_leave, release_notifications, \
     home_thread_id, rating_enabled, nofuck_hardcore, weekly_digest_enabled, daily_summary_enabled, \
     daily_autodraw_enabled, daily_autodraw_hour, mat_weekly_quiz_enabled \
     FROM chats WHERE chat_id = $1";

const SELECT_USER_GROUP_CHATS_SQL: &str = "SELECT u.chat_id \
     FROM user_chat_counters u \
     JOIN chats c ON c.chat_id = u.chat_id \
     WHERE u.user_id = $1 AND u.chat_id < 0 AND c.bot_status NOT IN ('left', 'kicked') \
     ORDER BY c.updated_at DESC LIMIT 20";

const SELECT_HOME_THREAD_SQL: &str = "SELECT home_thread_id FROM chats WHERE chat_id = $1";
const SET_RELEASE_NOTIFICATIONS_SQL: &str =
    "UPDATE chats SET release_notifications = $2, updated_at = NOW() WHERE chat_id = $1";
const RESET_HOME_THREAD_SQL: &str =
    "UPDATE chats SET home_thread_id = NULL, updated_at = NOW() WHERE chat_id = $1";
const SET_HOME_THREAD_SQL: &str =
    "UPDATE chats SET home_thread_id = $2, updated_at = NOW() WHERE chat_id = $1";
const SET_WEEKLY_DIGEST_SQL: &str =
    "UPDATE chats SET weekly_digest_enabled = $2, updated_at = NOW() WHERE chat_id = $1";
const TOGGLE_DAILY_SUMMARY_SQL: &str = "UPDATE chats SET daily_summary_enabled = NOT daily_summary_enabled, updated_at = NOW() \
     WHERE chat_id = $1 RETURNING daily_summary_enabled";
#[cfg(feature = "stats")]
const TOGGLE_MAT_QUIZ_SQL: &str = "UPDATE chats SET mat_weekly_quiz_enabled = NOT mat_weekly_quiz_enabled, updated_at = NOW() \
     WHERE chat_id = $1 RETURNING mat_weekly_quiz_enabled";
#[cfg(feature = "daily")]
const SET_AUTODRAW_SQL: &str =
    "UPDATE chats SET daily_autodraw_enabled = $2, updated_at = NOW() WHERE chat_id = $1";
#[cfg(feature = "daily")]
const SET_AUTODRAW_HOUR_SQL: &str =
    "UPDATE chats SET daily_autodraw_hour = $2, updated_at = NOW() WHERE chat_id = $1";
const REDACT_ALL_USER_GROUP_TEXTS_SQL: &str = r#"
    WITH cleared_summaries AS (
        DELETE FROM public.chat_daily_summaries s
        WHERE s.chat_id < 0 AND EXISTS (
            SELECT 1 FROM messages m WHERE m.chat_id = s.chat_id AND m.user_id = $1
        )
    )
    UPDATE messages
    SET text = NULL, entities = NULL, special_payload = NULL, text_redacted = TRUE
    WHERE user_id = $1 AND chat_id < 0
      AND (text IS NOT NULL OR entities IS NOT NULL OR special_payload IS NOT NULL)
"#;
const SCRUB_ALL_USER_QUOTE_CONTEXTS_SQL: &str = "DELETE FROM quote_sticker_contexts q \
     WHERE q.chat_id < 0 \
       AND ( \
           EXISTS ( \
               SELECT 1 \
               FROM jsonb_array_elements(COALESCE(q.payload_json->'fallback_bubbles', '[]'::jsonb)) AS b \
               WHERE (b->>'sender_id')::BIGINT = $1 \
           ) \
           OR EXISTS ( \
               SELECT 1 \
               FROM messages m \
               WHERE m.chat_id = q.chat_id \
                 AND m.user_id = $1 \
                 AND m.message_id = ANY ( \
                     ARRAY( \
                         SELECT (v)::INT \
                         FROM jsonb_array_elements_text(COALESCE(q.payload_json->'message_ids', '[]'::jsonb)) AS v \
                     ) \
                 ) \
           ) \
       )";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Home,
    Mods,
    Priv,
    Clean,
    Social,
    #[cfg(feature = "quotes")]
    Quotes,
    Done,
}

impl Section {
    fn from_raw(raw: &str) -> Option<Self> {
        match raw {
            "home" => Some(Self::Home),
            "mods" => Some(Self::Mods),
            "priv" => Some(Self::Priv),
            "clean" => Some(Self::Clean),
            "social" => Some(Self::Social),
            #[cfg(feature = "quotes")]
            "quotes" => Some(Self::Quotes),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

#[derive(sqlx::FromRow)]
struct ChatPanelFlags {
    archive_texts: bool,
    delete_archive_on_leave: bool,
    release_notifications: bool,
    home_thread_id: Option<i64>,
    #[cfg_attr(not(feature = "reputation"), allow(dead_code))]
    rating_enabled: bool,
    #[cfg_attr(not(feature = "challenges"), allow(dead_code))]
    nofuck_hardcore: bool,
    weekly_digest_enabled: bool,
    daily_summary_enabled: bool,
    #[cfg_attr(not(feature = "daily"), allow(dead_code))]
    daily_autodraw_enabled: bool,
    #[cfg_attr(not(feature = "daily"), allow(dead_code))]
    daily_autodraw_hour: i16,
    #[cfg_attr(not(feature = "stats"), allow(dead_code))]
    mat_weekly_quiz_enabled: bool,
}

impl Default for ChatPanelFlags {
    fn default() -> Self {
        Self {
            archive_texts: true,
            delete_archive_on_leave: false,
            release_notifications: true,
            home_thread_id: None,
            rating_enabled: true,
            nofuck_hardcore: false,
            weekly_digest_enabled: true,
            daily_summary_enabled: true,
            daily_autodraw_enabled: true,
            daily_autodraw_hour: 12,
            mat_weekly_quiz_enabled: false,
        }
    }
}

struct PanelView {
    title: String,
    modules: ChatModules,
    archive_texts: bool,
    delete_archive_on_leave: bool,
    release_notifications: bool,
    home_thread_id: Option<i64>,
    cleanup_secs: u64,
    delete_triggers: bool,
    global_cooldown: u64,
    #[cfg_attr(not(feature = "reputation"), allow(dead_code))]
    rating_enabled: bool,
    #[cfg_attr(not(feature = "challenges"), allow(dead_code))]
    nofuck_hardcore: bool,
    weekly_digest: bool,
    daily_summary: bool,
    #[cfg_attr(not(feature = "stats"), allow(dead_code))]
    mat_weekly_quiz: bool,
    #[cfg(feature = "daily")]
    autodraw_on: bool,
    #[cfg(feature = "daily")]
    autodraw_hour: i16,
    #[cfg(feature = "daily")]
    pidor_enabled: bool,
    #[cfg(feature = "daily")]
    human_enabled: bool,
    #[cfg(feature = "daily")]
    pool_mode: DailyPoolMode,
    #[cfg(feature = "daily")]
    timezone: String,
}

pub struct PendingAudit {
    pub chat_id: i64,
    pub has_major: bool,
    pub lines: Vec<String>,
    cancel: CancellationToken,
}

/// Состояние отложенных аудиторных уведомлений и двухшаговых подтверждений на экземпляр [`AppState`].
pub struct PendingAuditState {
    pending: Mutex<HashMap<i64, PendingAudit>>,
    purge_confirms: DashMap<(i64, u64), Instant>,
    debounce: Duration,
}

impl Default for PendingAuditState {
    fn default() -> Self {
        Self::new()
    }
}

impl PendingAuditState {
    pub fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            purge_confirms: DashMap::new(),
            debounce: AUDIT_DEBOUNCE,
        }
    }

    pub fn with_debounce(debounce: Duration) -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            purge_confirms: DashMap::new(),
            debounce,
        }
    }

    async fn record(&self, chat_id: i64, major: bool, line: String) -> Option<CancellationToken> {
        const MAX_AUDIT_LINES: usize = 20;
        let mut pending = self.pending.lock().await;
        if let Some(audit) = pending.get_mut(&chat_id) {
            audit.has_major |= major;
            // Replace previous state of the same setting (prefix before `:`) so rapid toggles show only the final value.
            if let Some((prefix, _)) = line.split_once(':') {
                let needle = format!("{prefix}:");
                if let Some(existing) = audit.lines.iter_mut().find(|l| l.starts_with(&needle)) {
                    *existing = line;
                } else if audit.lines.len() < MAX_AUDIT_LINES {
                    audit.lines.push(line);
                }
            } else if audit.lines.len() < MAX_AUDIT_LINES && !audit.lines.contains(&line) {
                audit.lines.push(line);
            }
            // True debounce: reset the 15s timer on every new change so rapid edits coalesce into one notice.
            audit.cancel.cancel();
            let cancel = CancellationToken::new();
            audit.cancel = cancel.clone();
            Some(cancel)
        } else {
            let cancel = CancellationToken::new();
            pending.insert(
                chat_id,
                PendingAudit {
                    chat_id,
                    has_major: major,
                    lines: vec![line],
                    cancel: cancel.clone(),
                },
            );
            Some(cancel)
        }
    }

    async fn take(&self, chat_id: i64) -> Option<PendingAudit> {
        self.pending.lock().await.remove(&chat_id)
    }

    async fn take_all(&self) -> Vec<PendingAudit> {
        self.pending
            .lock()
            .await
            .drain()
            .map(|(_, audit)| audit)
            .collect()
    }

    fn confirm_purge(&self, chat_id: i64, user_id: u64) -> bool {
        let now = Instant::now();
        self.purge_confirms
            .retain(|_, at| now.duration_since(*at) <= PURGE_CONFIRM_WINDOW);
        let key = (chat_id, user_id);
        match self.purge_confirms.entry(key) {
            dashmap::mapref::entry::Entry::Occupied(mut occ) => {
                if now.duration_since(*occ.get()) <= PURGE_CONFIRM_WINDOW {
                    occ.remove();
                    true
                } else {
                    occ.insert(now);
                    false
                }
            }
            dashmap::mapref::entry::Entry::Vacant(vac) => {
                vac.insert(now);
                false
            }
        }
    }
}

/// Открывает панель настроек в личке: конкретный чат (`?start=cfg_<chat_id>`)
/// или выбор чата, где пользователь администратор (`/settings`).
pub async fn handle_dm_settings_entry(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    target_chat_id: Option<i64>,
) -> AppResult<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    if !msg.chat.is_private() {
        return Ok(());
    }
    state
        .metrics
        .bot_dm_settings_opens_total
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let Some(chat_id) = target_chat_id.filter(|cid| *cid < 0) else {
        return send_chat_picker(bot, state, msg.chat.id, user, false, None).await;
    };

    if !is_chat_admin(bot, &state.metrics, ChatId(chat_id), user.id).await {
        let _ = bot
            .send_message(
                msg.chat.id,
                "Настраивать этот чат могут только его администраторы.",
            )
            .parse_mode(ParseMode::Html)
            .link_preview_options(no_preview())
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    let view = load_panel_view(bot, state, chat_id).await?;
    let (text, markup) = render_home(chat_id, &view);
    bot.send_message(msg.chat.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(markup)
        .link_preview_options(no_preview())
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err))?;
    Ok(())
}

/// Строит эфемерное приглашение в ЛС для группы при вызове `/settings` (или `/service`).
pub fn group_settings_bridge(
    chat_id: i64,
    thread_id: Option<ThreadId>,
    bot_username: &str,
) -> (String, InlineKeyboardMarkup) {
    let bot_name = if bot_username.is_empty() {
        "slovobot_pro_bot"
    } else {
        bot_username
    };
    let text = String::from(
        "⚙️ <b>Настройки чата</b>\n\n\
         Настройки модулей, приватности, очистки и цитат открываются в личных сообщениях, чтобы не засорять чат.",
    );
    let mut rows = vec![vec![
        InlineKeyboardButton::url(
            "⚙️ Настроить чат в ЛС",
            format!("https://t.me/{bot_name}?start=cfg_{chat_id}")
                .parse()
                .expect("valid Telegram deep link"),
        ),
        InlineKeyboardButton::callback("❌ Закрыть", format!("h1:{chat_id}:close:0")),
    ]];
    if let Some(tid) = thread_id.filter(|t| t.0.0 > 0) {
        rows.push(vec![InlineKeyboardButton::callback(
            "🧵 Сделать эту тему домашней",
            format!("cfg_th:{}", tid.0.0),
        )]);
    }
    (text, InlineKeyboardMarkup::new(rows))
}

/// Обрабатывает кнопку «Сделать эту тему домашней» (`cfg_th:<thread_id>`) из моста `/settings` в форуме.
pub async fn handle_set_home_thread_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(tid) = q
        .data
        .as_deref()
        .and_then(|d| d.strip_prefix("cfg_th:"))
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|&v| v > 0)
    else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let chat_id = msg.chat.id;
    if !(msg.chat.is_group() || msg.chat.is_supergroup())
        || !is_chat_admin(bot, &state.metrics, chat_id, q.from.id).await
    {
        alert(bot, state, q, "Только для администраторов чата.").await;
        return Ok(());
    }
    sqlx::query(SET_HOME_THREAD_SQL)
        .bind(chat_id.0)
        .bind(tid)
        .execute(state.db.pool())
        .await?;
    toast(
        bot,
        state,
        q,
        &format!("Домашняя тема установлена (#{tid})."),
    )
    .await;
    Ok(())
}

/// Разбирает callback `cfg:<chat_id>:<section>:<action>`.
pub async fn handle_dm_settings_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<bool> {
    let Some(data) = q.data.as_deref() else {
        return Ok(false);
    };
    let Some(rest) = data.strip_prefix(CALLBACK_PREFIX) else {
        return Ok(false);
    };

    let mut parts = rest.split(':');
    let (Some(chat_raw), Some(section_raw), Some(action), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        stale_panel_alert(bot, state, q).await;
        return Ok(true);
    };
    let Ok(chat_id) = chat_raw.parse::<i64>() else {
        stale_panel_alert(bot, state, q).await;
        return Ok(true);
    };
    let Some(msg) = q.regular_message() else {
        return Ok(true);
    };
    if !msg.chat.is_private() {
        alert(
            bot,
            state,
            q,
            "Панель настроек доступна только в личных сообщениях.",
        )
        .await;
        return Ok(true);
    }

    // Список чатов, где пользователь администратор (`cfg:0:list:0`).
    if chat_id == 0 && section_raw == "list" {
        let edit_in_place = action == "edit";
        send_chat_picker(bot, state, msg.chat.id, &q.from, edit_in_place, Some(msg)).await?;
        toast(bot, state, q, "").await;
        return Ok(true);
    }

    if chat_id >= 0 {
        stale_panel_alert(bot, state, q).await;
        return Ok(true);
    }
    if !is_chat_admin(bot, &state.metrics, ChatId(chat_id), q.from.id).await {
        alert(
            bot,
            state,
            q,
            "Только администраторы чата меняют его настройки.",
        )
        .await;
        return Ok(true);
    }
    let Some(section) = Section::from_raw(section_raw) else {
        alert(
            bot,
            state,
            q,
            "Раздел настроек не найден. Откройте /settings заново.",
        )
        .await;
        return Ok(true);
    };

    match section {
        Section::Done => {
            flush_one_audit(bot, state, chat_id).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        Section::Home => {
            if action != "0" {
                return unknown_action(bot, state, q).await;
            }
            show_section(bot, state, msg, chat_id, Section::Home).await?;
            toast(bot, state, q, "").await;
            Ok(true)
        }
        Section::Mods => match action {
            "0" => {
                show_section(bot, state, msg, chat_id, Section::Mods).await?;
                toast(bot, state, q, "").await;
                Ok(true)
            }
            name => match module_for_action(name) {
                Some(module) if module.is_compiled() => {
                    toggle_module(bot, state, chat_id, module).await?;
                    show_section(bot, state, msg, chat_id, Section::Mods).await?;
                    toast(bot, state, q, "Сохранено").await;
                    Ok(true)
                }
                _ => unknown_action(bot, state, q).await,
            },
        },
        Section::Priv => handle_priv_action(bot, state, q, msg, chat_id, action).await,
        Section::Clean => handle_clean_action(bot, state, q, msg, chat_id, action).await,
        Section::Social => handle_social_action(bot, state, q, msg, chat_id, action).await,
        #[cfg(feature = "quotes")]
        Section::Quotes => handle_quotes_action(bot, state, q, msg, chat_id, action).await,
    }
}

async fn handle_priv_action(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    msg: &Message,
    chat_id: i64,
    action: &str,
) -> AppResult<bool> {
    match action {
        "0" => {
            show_section(bot, state, msg, chat_id, Section::Priv).await?;
            toast(bot, state, q, "").await;
            Ok(true)
        }
        "archive" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.archive_texts;
            archive::set_chat_archive_texts(state.db.pool(), chat_id, next).await?;
            state.archive_texts.insert(chat_id, next);
            record_audit_change(
                bot,
                state,
                chat_id,
                true,
                format!("Архив текстов: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Priv).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "leave" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.delete_archive_on_leave;
            archive::set_chat_delete_archive_on_leave(state.db.pool(), chat_id, next).await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                true,
                format!("Чистка архива при выходе: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Priv).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "releases" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.release_notifications;
            sqlx::query(SET_RELEASE_NOTIFICATIONS_SQL)
                .bind(chat_id)
                .bind(next)
                .execute(state.db.pool())
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Уведомления о релизах: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Priv).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "th_reset" => {
            let current = sqlx::query_scalar::<_, Option<i64>>(SELECT_HOME_THREAD_SQL)
                .bind(chat_id)
                .fetch_optional(state.db.pool())
                .await?
                .flatten();
            if current.is_none() {
                toast(
                    bot,
                    state,
                    q,
                    "Домашняя тема не задана. Вызовите /settings в нужной теме.",
                )
                .await;
                return Ok(true);
            }
            sqlx::query(RESET_HOME_THREAD_SQL)
                .bind(chat_id)
                .execute(state.db.pool())
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                String::from("Домашняя тема сброшена"),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Priv).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "purge" => {
            if state.pending_audits.confirm_purge(chat_id, q.from.id.0) {
                let cleared = archive::redact_chat_texts(state.db.pool(), chat_id).await?;
                record_audit_change(
                    bot,
                    state,
                    chat_id,
                    true,
                    format!("Архив текстов очищен (записей: {cleared})"),
                )
                .await;
                alert(
                    bot,
                    state,
                    q,
                    &format!("Архив текстов очищен (обезличено записей: {cleared})."),
                )
                .await;
            } else {
                alert(
                    bot,
                    state,
                    q,
                    "Нажмите «Очистить архив текстов» еще раз в течение 30 секунд для подтверждения.",
                )
                .await;
            }
            show_section(bot, state, msg, chat_id, Section::Priv).await?;
            Ok(true)
        }
        _ => unknown_action(bot, state, q).await,
    }
}

async fn handle_clean_action(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    msg: &Message,
    chat_id: i64,
    action: &str,
) -> AppResult<bool> {
    match action {
        "0" => {
            show_section(bot, state, msg, chat_id, Section::Clean).await?;
            toast(bot, state, q, "").await;
            Ok(true)
        }
        "cleanup" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = next_step(CLEANUP_STEPS, view.cleanup_secs);
            state
                .chat_settings()
                .set_auto_cleanup_secs(chat_id, Some(next as i32))
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Автоочистка: {}", seconds_label(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Clean).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "triggers" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.delete_triggers;
            state
                .chat_settings()
                .set_delete_trigger_commands(chat_id, next)
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Удаление команд-триггеров: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Clean).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "cooldown" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = next_step(COOLDOWN_STEPS, view.global_cooldown);
            let updated =
                db_cooldowns::update_chat_cooldowns(state.db.pool(), chat_id, |settings| {
                    settings.global_secs = Some(next);
                })
                .await?;
            state
                .chat_cooldowns
                .insert(chat_id, std::sync::Arc::new(updated));
            state.command_cooldowns.clear_chat(chat_id);
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Глобальный кулдаун: {}", seconds_label(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Clean).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        _ => unknown_action(bot, state, q).await,
    }
}

async fn handle_social_action(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    msg: &Message,
    chat_id: i64,
    action: &str,
) -> AppResult<bool> {
    match action {
        "0" => {
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "").await;
            Ok(true)
        }
        #[cfg(feature = "reputation")]
        "rating" => {
            let next = rep::toggle_rating_switch(state.db.pool(), chat_id).await?;
            state.rating_enabled.insert(chat_id, next);
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Уведомления рейтинга: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "challenges")]
        "hardcore" => {
            let next = nofuck::toggle_hardcore(state.db.pool(), chat_id).await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Хардкор «Без мата»: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "digest" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.weekly_digest;
            sqlx::query(SET_WEEKLY_DIGEST_SQL)
                .bind(chat_id)
                .bind(next)
                .execute(state.db.pool())
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Недельный дайджест: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        "daily_summary" => {
            let next: bool = sqlx::query_scalar(TOGGLE_DAILY_SUMMARY_SQL)
                .bind(chat_id)
                .fetch_optional(state.db.pool())
                .await?
                .unwrap_or(false);
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Итоги дня (21:55): {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "stats")]
        "mat_quiz" => {
            let next: bool = sqlx::query_scalar(TOGGLE_MAT_QUIZ_SQL)
                .bind(chat_id)
                .fetch_optional(state.db.pool())
                .await?
                .unwrap_or(false);
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Квиз по мату (вс): {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "daily")]
        "autodraw" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.autodraw_on;
            sqlx::query(SET_AUTODRAW_SQL)
                .bind(chat_id)
                .bind(next)
                .execute(state.db.pool())
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Автозапуск игр: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "daily")]
        "hour" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = next_step(AUTODRAW_HOURS, view.autodraw_hour);
            sqlx::query(SET_AUTODRAW_HOUR_SQL)
                .bind(chat_id)
                .bind(next)
                .execute(state.db.pool())
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Час автозапуска: {}", hour_label(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "daily")]
        "pidor" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.pidor_enabled;
            db_daily::set_game_enabled(state.db.pool(), chat_id, DailyGameKind::Pidor, next)
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Пидор дня: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "daily")]
        "human" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = !view.human_enabled;
            db_daily::set_game_enabled(state.db.pool(), chat_id, DailyGameKind::Human, next)
                .await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Человек дня: {}", on_off(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "daily")]
        "pool" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = match view.pool_mode {
                DailyPoolMode::Active => DailyPoolMode::Reg,
                DailyPoolMode::Reg => DailyPoolMode::Active,
            };
            db_daily::set_pool_mode(state.db.pool(), chat_id, next, None).await?;
            record_audit_change(
                bot,
                state,
                chat_id,
                false,
                format!("Пул дня: {}", pool_label(next)),
            )
            .await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        #[cfg(feature = "daily")]
        "tz" => {
            let view = load_panel_view(bot, state, chat_id).await?;
            let next = next_step(TIMEZONES, view.timezone.as_str());
            let _ = db_daily::set_timezone(state.db.pool(), chat_id, next).await?;
            record_audit_change(bot, state, chat_id, false, format!("Часовой пояс: {next}")).await;
            show_section(bot, state, msg, chat_id, Section::Social).await?;
            toast(bot, state, q, "Сохранено").await;
            Ok(true)
        }
        _ => unknown_action(bot, state, q).await,
    }
}

#[cfg(feature = "quotes")]
async fn handle_quotes_action(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    msg: &Message,
    chat_id: i64,
    action: &str,
) -> AppResult<bool> {
    let mut settings =
        quotes::get_or_default_settings(state.db.pool(), chat_id, state.cfg.quotes.default_scale)
            .await?;
    let summary = match action {
        "0" => None,
        "preview" => {
            send_quote_preview(bot, state, msg, &settings).await?;
            toast(bot, state, q, "Пример цитаты отправлен.").await;
            return Ok(true);
        }
        "bubble" => {
            settings.bubble_style = cycle_bubble_style(&settings.bubble_style);
            Some(format!("стиль «{}»", quote_style_label(&settings)))
        }
        "backdrop" => {
            settings.backdrop_style = cycle_backdrop_style(&settings.backdrop_style);
            Some(format!("фон «{}»", quote_bg_label(&settings)))
        }
        "format" => {
            settings.output_format = cycle_output_format(&settings.output_format);
            Some(format!("формат «{}»", quote_fmt_label(&settings)))
        }
        "partial" => {
            settings.partial_quote_mode = cycle_partial_mode(&settings.partial_quote_mode);
            Some(format!(
                "частичная цитата «{}»",
                quote_partial_label(&settings)
            ))
        }
        "reply" => {
            settings.include_reply = !settings.include_reply;
            Some(format!("ответ: {}", on_off(settings.include_reply)))
        }
        "media" => {
            settings.include_media = !settings.include_media;
            Some(format!("медиа: {}", on_off(settings.include_media)))
        }
        "crop" => {
            settings.smart_crop = !settings.smart_crop;
            Some(format!("умная обрезка: {}", on_off(settings.smart_crop)))
        }
        "role" => {
            settings.show_role_badge = !settings.show_role_badge;
            Some(format!("роль автора: {}", on_off(settings.show_role_badge)))
        }
        "emoji" => {
            settings.sticker_emoji = cycle_quote_emoji(&settings.sticker_emoji);
            Some(format!("эмодзи стикера «{}»", settings.sticker_emoji))
        }
        _ => return unknown_action(bot, state, q).await,
    };
    if let Some(summary) = summary {
        quotes::upsert_settings(state.db.pool(), &settings).await?;
        record_audit_change(bot, state, chat_id, false, format!("Цитаты: {summary}")).await;
    }
    show_section(bot, state, msg, chat_id, Section::Quotes).await?;
    toast(bot, state, q, "Сохранено").await;
    Ok(true)
}

/// Открывает выбор чатов в ЛС для команды `/forget_me`.
pub async fn handle_dm_forget_me_entry(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
) -> AppResult<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let chat_ids = sqlx::query_scalar::<_, i64>(SELECT_USER_GROUP_CHATS_SQL)
        .bind(user.id.0 as i64)
        .fetch_all(state.db.pool())
        .await?;
    if chat_ids.is_empty() {
        bot.send_message(
            msg.chat.id,
            "Пока нет общих групп с сохраненной активностью.\n\nВы также можете выполнить /forget_me прямо внутри любой группы.",
        )
        .parse_mode(ParseMode::Html)
        .link_preview_options(no_preview())
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err))?;
        return Ok(());
    }
    let mut rows = Vec::with_capacity(chat_ids.len() + 2);
    for chat_id in chat_ids {
        let title = chat_title(bot, state, chat_id).await;
        rows.push(vec![InlineKeyboardButton::callback(
            format!("🗑 {title}"),
            format!("{FORGET_ME_PREFIX}{chat_id}"),
        )]);
    }
    rows.push(vec![InlineKeyboardButton::callback(
        "🗑 Удалить тексты во всех чатах",
        format!("{FORGET_ME_PREFIX}all"),
    )]);
    rows.push(vec![InlineKeyboardButton::callback(
        "❌ Отмена",
        format!("{FORGET_ME_PREFIX}cancel"),
    )]);
    bot.send_message(
        msg.chat.id,
        "🔒 <b>Удаление сохраненных текстов</b>\n\n\
         Выберите чат, в котором нужно удалить ваши сохраненные тексты сообщений.\n\
         Счетчики статистики и уже созданные стикеры сохранятся.",
    )
    .parse_mode(ParseMode::Html)
    .reply_markup(InlineKeyboardMarkup::new(rows))
    .link_preview_options(no_preview())
    .await
    .inspect_err(|err| state.metrics.record_telegram_error(err))?;
    Ok(())
}

/// Обрабатывает callback `fm:<chat_id|all|cancel>` из DM `/forget_me`.
pub async fn handle_dm_forget_me_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<bool> {
    let Some(data) = q.data.as_deref() else {
        return Ok(false);
    };
    let Some(target) = data.strip_prefix(FORGET_ME_PREFIX) else {
        return Ok(false);
    };
    let Some(msg) = q.regular_message() else {
        return Ok(true);
    };
    if !msg.chat.is_private() {
        alert(bot, state, q, "Доступно только в личных сообщениях.").await;
        return Ok(true);
    }
    let uid = q.from.id.0 as i64;
    let reply = match target {
        "cancel" => String::from("Удаление текстов отменено."),
        "all" => {
            let cleared = sqlx::query(REDACT_ALL_USER_GROUP_TEXTS_SQL)
                .bind(uid)
                .execute(state.db.pool())
                .await?
                .rows_affected();
            let _ = sqlx::query(SCRUB_ALL_USER_QUOTE_CONTEXTS_SQL)
                .bind(uid)
                .execute(state.db.pool())
                .await;
            let _ =
                sqlx::query("DELETE FROM user_chat_daily_stats WHERE user_id = $1 AND chat_id < 0")
                    .bind(uid)
                    .execute(state.db.pool())
                    .await;
            format!(
                "✅ Ваши сохраненные тексты удалены во всех общих группах (обработано записей: <b>{cleared}</b>)."
            )
        }
        raw => match raw.parse::<i64>() {
            Ok(chat_id) if chat_id < 0 => {
                let cleared =
                    archive::redact_user_texts_in_chat(state.db.pool(), chat_id, uid).await?;
                let raw_title = chat_title(bot, state, chat_id).await;
                let title = escape_html(&raw_title);
                format!(
                    "✅ Ваши сохраненные тексты в чате «{title}» удалены (обработано записей: <b>{cleared}</b>)."
                )
            }
            _ => {
                stale_panel_alert(bot, state, q).await;
                return Ok(true);
            }
        },
    };
    edit_panel(bot, state, msg, reply, InlineKeyboardMarkup::default()).await;
    toast(bot, state, q, "Готово").await;
    Ok(true)
}

/// Сбрасывает все отложенные аудиторные уведомления (вызывать при остановке бота).
pub async fn flush_all_audit_notices(bot: &AppBot, state: &AppState) -> AppResult<()> {
    let taken = state.pending_audits.take_all().await;
    for audit in taken {
        audit.cancel.cancel();
        if let Err(err) = send_audit_notice(bot, state, &audit).await {
            tracing::warn!(
                chat_id = audit.chat_id,
                ?err,
                "не удалось отправить уведомление об изменениях настроек"
            );
        }
    }
    Ok(())
}

pub(crate) async fn record_audit_change(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    major: bool,
    line: String,
) {
    let Some(cancel) = state.pending_audits.record(chat_id, major, line).await else {
        return;
    };
    let bot = bot.clone();
    let state_task = state.clone();
    let shutdown = state.shutdown.clone();
    let delay = state.pending_audits.debounce;
    state.tasks.spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(delay) => {
                if let Err(err) = flush_one_audit(&bot, &state_task, chat_id).await {
                    tracing::warn!(
                        chat_id,
                        ?err,
                        "не удалось отправить уведомление об изменениях настроек"
                    );
                }
            }
            _ = cancel.cancelled() => {}
            _ = shutdown.cancelled() => {}
        }
    });
}

async fn flush_one_audit(bot: &AppBot, state: &AppState, chat_id: i64) -> AppResult<()> {
    let Some(audit) = state.pending_audits.take(chat_id).await else {
        return Ok(());
    };
    audit.cancel.cancel();
    send_audit_notice(bot, state, &audit).await
}

async fn send_audit_notice(bot: &AppBot, state: &AppState, audit: &PendingAudit) -> AppResult<()> {
    let text = render_audit_notice(audit);
    let thread_id = sqlx::query_scalar::<_, Option<i64>>(SELECT_HOME_THREAD_SQL)
        .bind(audit.chat_id)
        .fetch_optional(state.db.pool())
        .await?
        .flatten()
        .and_then(|id| i32::try_from(id).ok())
        .filter(|&id| id > 0)
        .map(|id| ThreadId(MessageId(id)));
    if audit.has_major {
        crate::bot::telegram::send_content_html_keep_parent(
            bot,
            state,
            ChatId(audit.chat_id),
            thread_id,
            None,
            text.as_str(),
        )
        .await?;
    } else {
        send_ephemeral_html(
            bot,
            state,
            ChatId(audit.chat_id),
            thread_id,
            None,
            text.as_str(),
        )
        .await?;
    }
    Ok(())
}

fn render_audit_notice(audit: &PendingAudit) -> String {
    let mut text = if audit.has_major {
        String::from("🔔 <b>Настройки чата обновлены</b>")
    } else {
        String::from("⚙️ <b>Настройки обновлены</b>")
    };
    for line in &audit.lines {
        text.push_str("\n• ");
        text.push_str(line);
    }
    if audit.has_major {
        text.push_str("\n\nИзменения приватности и модулей применились к этому чату.");
    }
    text
}

async fn load_panel_view(bot: &AppBot, state: &AppState, chat_id: i64) -> AppResult<PanelView> {
    let title = chat_title(bot, state, chat_id).await;
    let modules = state.chat_settings().chat_modules(chat_id).await?;
    let flags = sqlx::query_as::<_, ChatPanelFlags>(SELECT_CHAT_PANEL_SQL)
        .bind(chat_id)
        .fetch_optional(state.db.pool())
        .await?
        .unwrap_or_default();
    let cleanup_secs = state.chat_settings().auto_cleanup_secs(chat_id).await?;
    let delete_triggers = state
        .chat_settings()
        .delete_trigger_commands(chat_id)
        .await?;
    let cooldowns = state.chat_settings().chat_cooldowns(chat_id).await?;
    let global_cooldown = cooldowns
        .global_secs
        .unwrap_or(state.cfg.cooldowns.global_secs);
    #[cfg(feature = "daily")]
    let daily_cfg = db_daily::get_settings(state.db.pool(), chat_id).await?;
    Ok(PanelView {
        title,
        modules,
        archive_texts: flags.archive_texts,
        delete_archive_on_leave: flags.delete_archive_on_leave,
        release_notifications: flags.release_notifications,
        home_thread_id: flags.home_thread_id,
        cleanup_secs,
        delete_triggers,
        global_cooldown,
        rating_enabled: flags.rating_enabled,
        nofuck_hardcore: flags.nofuck_hardcore,
        weekly_digest: flags.weekly_digest_enabled,
        daily_summary: flags.daily_summary_enabled,
        mat_weekly_quiz: flags.mat_weekly_quiz_enabled,
        #[cfg(feature = "daily")]
        autodraw_on: flags.daily_autodraw_enabled,
        #[cfg(feature = "daily")]
        autodraw_hour: flags.daily_autodraw_hour,
        #[cfg(feature = "daily")]
        pidor_enabled: daily_cfg.pidor_enabled,
        #[cfg(feature = "daily")]
        human_enabled: daily_cfg.human_enabled,
        #[cfg(feature = "daily")]
        pool_mode: daily_cfg.pool_mode,
        #[cfg(feature = "daily")]
        timezone: daily_cfg.timezone,
    })
}

async fn chat_title(bot: &AppBot, state: &AppState, chat_id: i64) -> String {
    if let Some(meta) = state.known_chats.get(&chat_id)
        && let Some(title) = meta.title.as_deref()
        && !title.trim().is_empty()
    {
        return title.to_owned();
    }
    if let Ok(Some(Some(title))) =
        sqlx::query_scalar::<_, Option<String>>("SELECT title FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_optional(state.db.pool())
            .await
        && !title.trim().is_empty()
    {
        return title;
    }
    match bot.get_chat(ChatId(chat_id)).await {
        Ok(chat) => chat.title().unwrap_or("Группа").to_owned(),
        Err(err) => {
            state.metrics.record_telegram_error(&err);
            String::from("Группа")
        }
    }
}

fn render_home(chat_id: i64, view: &PanelView) -> (String, InlineKeyboardMarkup) {
    let modules_line = {
        let titles: Vec<&str> = MODULE_ORDER
            .iter()
            .copied()
            .filter(|module| module.is_compiled() && view.modules.is_enabled(*module))
            .map(FeatureModule::title)
            .collect();
        if titles.is_empty() {
            String::from("все модули отключены")
        } else {
            titles.join(" · ")
        }
    };
    let text = format!(
        "🛠 <b>Настройки чата</b>\n\
         «{}»\n\n\
         <b>Модули:</b> {}\n\
         <b>Архив текстов:</b> {}\n\
         <b>Автоочистка:</b> {}\n\
         <b>Удаление команд-триггеров:</b> {}\n\
         <b>Итоги дня (21:55):</b> {}\n\
         <b>Недельный дайджест:</b> {}",
        escape_html(&view.title),
        modules_line,
        on_off(view.archive_texts),
        seconds_label(view.cleanup_secs),
        on_off(view.delete_triggers),
        on_off(view.daily_summary),
        on_off(view.weekly_digest),
    );
    let mut rows = vec![
        vec![
            button(chat_id, "mods", "0", "🧩 Модули"),
            button(chat_id, "priv", "0", "🔒 Приватность"),
        ],
        vec![
            button(chat_id, "clean", "0", "🧹 Очистка"),
            button(chat_id, "social", "0", "🎛 Социальное"),
        ],
    ];
    #[cfg(feature = "quotes")]
    rows.push(vec![button(chat_id, "quotes", "0", "🖼 Цитаты")]);
    rows.push(vec![
        InlineKeyboardButton::callback("📋 Другие чаты", "cfg:0:list:edit"),
        button(chat_id, "done", "0", "✅ Готово"),
    ]);
    (text, InlineKeyboardMarkup::new(rows))
}

fn render_mods(chat_id: i64, view: &PanelView) -> (String, InlineKeyboardMarkup) {
    let mut text =
        String::from("🧩 <b>Модули чата</b>\n\nОтключите или включите функции в этом чате:\n\n");
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    for module in MODULE_ORDER {
        if !module.is_compiled() {
            continue;
        }
        let enabled = view.modules.is_enabled(module);
        let label = format!(
            "{} {}: {}",
            module_icon(module),
            module.title(),
            on_off(enabled)
        );
        text.push_str(&format!("{label}\n"));
        rows.push(vec![button(chat_id, "mods", module_action(module), &label)]);
    }
    rows.extend(nav_rows(chat_id));
    (text, InlineKeyboardMarkup::new(rows))
}

fn render_priv(chat_id: i64, view: &PanelView) -> (String, InlineKeyboardMarkup) {
    let home_thread = match view.home_thread_id {
        Some(id) => format!("Домашняя тема: #{id} (сбросить)"),
        None => String::from("Домашняя тема: не задана"),
    };
    let text = format!(
        "🔒 <b>Приватность</b>\n\n\
         Хранение данных и автоочистка архива.\n\n\
         <b>Архив текстов:</b> {}\n\
         <b>Чистка при выходе:</b> {}\n\
         <b>Уведомления о релизах:</b> {}",
        on_off(view.archive_texts),
        on_off(view.delete_archive_on_leave),
        on_off(view.release_notifications),
    );
    let mut rows = vec![
        vec![button(
            chat_id,
            "priv",
            "archive",
            &format!("🔒 Архив текстов: {}", on_off(view.archive_texts)),
        )],
        vec![button(
            chat_id,
            "priv",
            "leave",
            &format!(
                "🚪 Чистка при выходе: {}",
                on_off(view.delete_archive_on_leave)
            ),
        )],
        vec![button(
            chat_id,
            "priv",
            "releases",
            &format!(
                "📢 Уведомления о релизах: {}",
                on_off(view.release_notifications)
            ),
        )],
        vec![button(
            chat_id,
            "priv",
            "th_reset",
            &format!("🧵 {home_thread}"),
        )],
        vec![button(chat_id, "priv", "purge", "🗑 Очистить архив текстов")],
    ];
    rows.extend(nav_rows(chat_id));
    (text, InlineKeyboardMarkup::new(rows))
}

fn render_clean(chat_id: i64, view: &PanelView) -> (String, InlineKeyboardMarkup) {
    let text = format!(
        "🧹 <b>Очистка и кулдауны</b>\n\n\
         Удаление служебных сообщений и задержки команд.\n\n\
         <b>Автоочистка:</b> {}\n\
         <b>Удаление команд-триггеров:</b> {}\n\
         <b>Глобальный кулдаун:</b> {}",
        seconds_label(view.cleanup_secs),
        on_off(view.delete_triggers),
        seconds_label(view.global_cooldown),
    );
    let mut rows = vec![
        vec![button(
            chat_id,
            "clean",
            "cleanup",
            &format!("🧹 Автоочистка: {}", seconds_label(view.cleanup_secs)),
        )],
        vec![button(
            chat_id,
            "clean",
            "triggers",
            &format!(
                "🗑 Удаление команд-триггеров: {}",
                on_off(view.delete_triggers)
            ),
        )],
        vec![button(
            chat_id,
            "clean",
            "cooldown",
            &format!(
                "⏱ Глобальный кулдаун: {}",
                seconds_label(view.global_cooldown)
            ),
        )],
    ];
    rows.extend(nav_rows(chat_id));
    (text, InlineKeyboardMarkup::new(rows))
}

fn render_social(chat_id: i64, view: &PanelView) -> (String, InlineKeyboardMarkup) {
    let mut text = String::from("🎛 <b>Социальное</b>\n\nИгры дня, рейтинг и уведомления.\n\n");
    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    #[cfg(feature = "reputation")]
    {
        let label = format!("⭐ Уведомления рейтинга: {}", on_off(view.rating_enabled));
        text.push_str(&format!("{label}\n"));
        rows.push(vec![button(chat_id, "social", "rating", &label)]);
    }
    #[cfg(feature = "challenges")]
    {
        let label = format!("🔥 Хардкор «Без мата»: {}", on_off(view.nofuck_hardcore));
        text.push_str(&format!("{label}\n"));
        rows.push(vec![button(chat_id, "social", "hardcore", &label)]);
    }
    {
        let label = format!("🌙 Итоги дня (21:55): {}", on_off(view.daily_summary));
        text.push_str(&format!("{label}\n"));
        rows.push(vec![button(chat_id, "social", "daily_summary", &label)]);
    }
    {
        let label = format!("📰 Недельный дайджест: {}", on_off(view.weekly_digest));
        text.push_str(&format!("{label}\n"));
        rows.push(vec![button(chat_id, "social", "digest", &label)]);
    }
    #[cfg(feature = "stats")]
    {
        let label = format!("🤬 Квиз по мату (вс): {}", on_off(view.mat_weekly_quiz));
        text.push_str(&format!("{label}\n"));
        rows.push(vec![button(chat_id, "social", "mat_quiz", &label)]);
    }
    #[cfg(feature = "daily")]
    {
        let daily = [
            (
                "autodraw",
                format!("🎰 Автозапуск игр: {}", on_off(view.autodraw_on)),
            ),
            (
                "hour",
                format!("🕘 Час автозапуска: {}", hour_label(view.autodraw_hour)),
            ),
            (
                "pidor",
                format!("🌈 Пидор дня: {}", on_off(view.pidor_enabled)),
            ),
            (
                "human",
                format!("🧍 Человек дня: {}", on_off(view.human_enabled)),
            ),
            (
                "pool",
                format!("🎲 Пул дня: {}", pool_label(view.pool_mode)),
            ),
            ("tz", format!("🌍 Часовой пояс: {}", view.timezone)),
        ];
        for (action, label) in daily {
            text.push_str(&format!("{label}\n"));
            rows.push(vec![button(chat_id, "social", action, &label)]);
        }
    }
    rows.extend(nav_rows(chat_id));
    (text, InlineKeyboardMarkup::new(rows))
}

#[cfg(feature = "quotes")]
fn render_quotes(chat_id: i64, settings: &quotes::QuoteSettings) -> (String, InlineKeyboardMarkup) {
    let text = format!(
        "🖼 <b>Цитаты</b>\n\n\
         Оформление карточек цитат в этом чате.\n\n\
         <b>Стиль:</b> {}\n\
         <b>Фон:</b> {}\n\
         <b>Формат:</b> {}\n\
         <b>Частичная цитата:</b> {}",
        quote_style_label(settings),
        quote_bg_label(settings),
        quote_fmt_label(settings),
        quote_partial_label(settings),
    );
    let mut rows = vec![
        vec![button(
            chat_id,
            "quotes",
            "bubble",
            &format!("💬 Стиль: {}", quote_style_label(settings)),
        )],
        vec![button(
            chat_id,
            "quotes",
            "backdrop",
            &format!("🎨 Фон: {}", quote_bg_label(settings)),
        )],
        vec![button(
            chat_id,
            "quotes",
            "format",
            &format!("🖥 Формат: {}", quote_fmt_label(settings)),
        )],
        vec![button(
            chat_id,
            "quotes",
            "partial",
            &format!("❝ Частичная цитата: {}", quote_partial_label(settings)),
        )],
        vec![
            button(
                chat_id,
                "quotes",
                "reply",
                &format!("💬 Ответ: {}", on_off(settings.include_reply)),
            ),
            button(
                chat_id,
                "quotes",
                "media",
                &format!("📎 Медиа: {}", on_off(settings.include_media)),
            ),
        ],
        vec![
            button(
                chat_id,
                "quotes",
                "crop",
                &format!("🖼 Умная обрезка: {}", on_off(settings.smart_crop)),
            ),
            button(
                chat_id,
                "quotes",
                "role",
                &format!("🏷 Роль автора: {}", on_off(settings.show_role_badge)),
            ),
        ],
        vec![button(
            chat_id,
            "quotes",
            "emoji",
            &format!("✨ Эмодзи: {}", settings.sticker_emoji),
        )],
        vec![button(chat_id, "quotes", "preview", "👁 Пример цитаты")],
    ];
    rows.extend(nav_rows(chat_id));
    (text, InlineKeyboardMarkup::new(rows))
}

#[cfg(feature = "quotes")]
async fn send_quote_preview(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    settings: &quotes::QuoteSettings,
) -> AppResult<()> {
    let backdrop = QuoteBackdrop::from_db(&settings.backdrop_style);
    let output_format = match settings.output_format.as_str() {
        "img" | "image" => QuoteOutputFormat::BackdropPhoto { backdrop },
        _ => QuoteOutputFormat::WebpSticker {
            exact_512_edge: true,
        },
    };
    let job = QuoteRenderJob {
        messages: vec![QuoteBubbleInput {
            sender_id: 777,
            sender_name: String::from("Словобот"),
            role_badge: settings.show_role_badge.then(|| String::from("админ")),
            topic_name: None,
            avatar_rgba: None,
            text: String::from("Вот так будут выглядеть цитаты в вашем чате."),
            entities: Vec::new(),
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: Vec::new(),
            special: None,
            custom_emojis: HashMap::new(),
        }],
        scale: settings.scale,
        style: QuoteBubbleStyle::from_db(&settings.bubble_style),
        output_format,
        show_role_badge: settings.show_role_badge,
        show_topic_badge: settings.show_topic_badge,
        smart_crop: settings.smart_crop,
        twemoji_map: HashMap::new(),
    };
    let rendered = state.renderer.render(job).await?;
    match rendered.format {
        QuoteOutputFormat::WebpSticker { .. } => {
            bot.send_sticker(
                msg.chat.id,
                InputFile::memory(rendered.bytes).file_name("preview.webp"),
            )
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err))?;
        }
        QuoteOutputFormat::BackdropPhoto { .. } => {
            bot.send_photo(
                msg.chat.id,
                InputFile::memory(rendered.bytes).file_name("preview.png"),
            )
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err))?;
        }
    }
    Ok(())
}

async fn show_section(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    chat_id: i64,
    section: Section,
) -> AppResult<()> {
    let view = load_panel_view(bot, state, chat_id).await?;
    let (text, markup) = match section {
        Section::Home | Section::Done => render_home(chat_id, &view),
        Section::Mods => render_mods(chat_id, &view),
        Section::Priv => render_priv(chat_id, &view),
        Section::Clean => render_clean(chat_id, &view),
        Section::Social => render_social(chat_id, &view),
        #[cfg(feature = "quotes")]
        Section::Quotes => {
            let settings = quotes::get_or_default_settings(
                state.db.pool(),
                chat_id,
                state.cfg.quotes.default_scale,
            )
            .await?;
            render_quotes(chat_id, &settings)
        }
    };
    edit_panel(bot, state, msg, text, markup).await;
    Ok(())
}

async fn edit_panel(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    text: String,
    markup: InlineKeyboardMarkup,
) {
    let result = bot
        .edit_message_text(msg.chat.id, msg.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(markup)
        .await;
    match result {
        Ok(_) | Err(teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)) => {}
        Err(err) => state.metrics.record_telegram_error(&err),
    }
}

async fn send_chat_picker(
    bot: &AppBot,
    state: &AppState,
    dm_chat_id: ChatId,
    user: &User,
    edit_in_place: bool,
    source_msg: Option<&Message>,
) -> AppResult<()> {
    let chat_ids = sqlx::query_scalar::<_, i64>(SELECT_USER_GROUP_CHATS_SQL)
        .bind(user.id.0 as i64)
        .fetch_all(state.db.pool())
        .await?;
    let mut rows = Vec::new();
    for chat_id in chat_ids {
        if !is_chat_admin(bot, &state.metrics, ChatId(chat_id), user.id).await {
            continue;
        }
        let title = chat_title(bot, state, chat_id).await;
        rows.push(vec![InlineKeyboardButton::callback(
            title,
            cb(chat_id, "home", "0"),
        )]);
    }
    let text = if rows.is_empty() {
        String::from(
            "У вас нет общих групп, где вы администратор.\n\n\
             Добавьте бота в группу, напишите там любое сообщение и откройте /settings заново.",
        )
    } else {
        String::from("🛠 <b>Настройки чатов</b>\n\nВыберите чат, которым вы управляете:")
    };
    let markup = InlineKeyboardMarkup::new(rows);
    if edit_in_place && let Some(msg) = source_msg {
        edit_panel(bot, state, msg, text, markup).await;
    } else {
        bot.send_message(dm_chat_id, text)
            .parse_mode(ParseMode::Html)
            .reply_markup(markup)
            .link_preview_options(no_preview())
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err))?;
    }
    Ok(())
}

async fn toggle_module(
    bot: &AppBot,
    state: &AppState,
    chat_id: i64,
    module: FeatureModule,
) -> AppResult<()> {
    let current = state.chat_settings().chat_modules(chat_id).await?;
    let next = !current.is_enabled(module);
    let modules = state
        .chat_settings()
        .set_chat_module(chat_id, module, next)
        .await?;
    sync_chat_commands(bot, state, ChatId(chat_id), modules).await?;
    record_audit_change(
        bot,
        state,
        chat_id,
        true,
        format!("Модуль «{}»: {}", module.title(), on_off(next)),
    )
    .await;
    Ok(())
}

fn module_for_action(action: &str) -> Option<FeatureModule> {
    match action {
        "stats" => Some(FeatureModule::Stats),
        "reputation" => Some(FeatureModule::Reputation),
        "quotes" => Some(FeatureModule::Quotes),
        "daily" => Some(FeatureModule::Daily),
        "challenges" => Some(FeatureModule::Challenges),
        "fun" => Some(FeatureModule::Fun),
        "miniapp" => Some(FeatureModule::MiniApp),
        _ => None,
    }
}

fn module_icon(module: FeatureModule) -> &'static str {
    match module {
        FeatureModule::Stats => "📊",
        FeatureModule::Reputation => "👍",
        FeatureModule::Quotes => "🖼",
        FeatureModule::Daily => "🌈",
        FeatureModule::Challenges => "🔥",
        FeatureModule::Fun => "😂",
        FeatureModule::MiniApp => "🎮",
        FeatureModule::Core => "⚙️",
    }
}

fn module_action(module: FeatureModule) -> &'static str {
    match module {
        FeatureModule::Stats => "stats",
        FeatureModule::Reputation => "reputation",
        FeatureModule::Quotes => "quotes",
        FeatureModule::Daily => "daily",
        FeatureModule::Challenges => "challenges",
        FeatureModule::Fun => "fun",
        FeatureModule::MiniApp => "miniapp",
        FeatureModule::Core => "0",
    }
}

fn cb(chat_id: i64, section: &str, action: &str) -> String {
    format!("{CALLBACK_PREFIX}{chat_id}:{section}:{action}")
}

fn button(chat_id: i64, section: &str, action: &str, label: &str) -> InlineKeyboardButton {
    InlineKeyboardButton::callback(label, cb(chat_id, section, action))
}

fn nav_rows(chat_id: i64) -> Vec<Vec<InlineKeyboardButton>> {
    vec![vec![
        button(chat_id, "home", "0", "← Назад"),
        button(chat_id, "done", "0", "✅ Готово"),
    ]]
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "вкл" } else { "выкл" }
}

fn seconds_label(secs: u64) -> String {
    if secs == 0 {
        String::from("выкл")
    } else {
        format!("{secs} сек")
    }
}

#[cfg(feature = "daily")]
fn hour_label(hour: i16) -> String {
    format!("{hour:02}:00")
}

#[cfg(feature = "daily")]
fn pool_label(mode: DailyPoolMode) -> &'static str {
    match mode {
        DailyPoolMode::Active => "активные",
        DailyPoolMode::Reg => "регистрация",
    }
}

fn next_step<T: Copy + PartialEq>(steps: &[T], current: T) -> T {
    steps
        .iter()
        .position(|&step| step == current)
        .map_or(steps[0], |idx| steps[(idx + 1) % steps.len()])
}

fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

async fn alert(bot: &AppBot, state: &AppState, q: &CallbackQuery, text: &str) {
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text(text)
        .show_alert(true)
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err));
}

async fn toast(bot: &AppBot, state: &AppState, q: &CallbackQuery, text: &str) {
    let mut req = bot.answer_callback_query(q.id.clone());
    if !text.is_empty() {
        req = req.text(text);
    }
    let _ = req
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err));
}

async fn stale_panel_alert(bot: &AppBot, state: &AppState, q: &CallbackQuery) {
    alert(
        bot,
        state,
        q,
        "Устаревшая панель настроек. Откройте /settings заново.",
    )
    .await;
}

async fn unknown_action(bot: &AppBot, state: &AppState, q: &CallbackQuery) -> AppResult<bool> {
    toast(bot, state, q, "Действие недоступно в этой сборке.").await;
    Ok(true)
}

#[cfg(feature = "quotes")]
fn quote_style_label(settings: &quotes::QuoteSettings) -> &'static str {
    if settings.bubble_style.eq_ignore_ascii_case("classic") {
        "Классика"
    } else {
        "Стекло"
    }
}

#[cfg(feature = "quotes")]
fn quote_bg_label(settings: &quotes::QuoteSettings) -> &'static str {
    match settings.backdrop_style.as_str() {
        "mesh" => "Меш",
        "doodle" => "Дудл",
        _ => "Аврора",
    }
}

#[cfg(feature = "quotes")]
fn quote_fmt_label(settings: &quotes::QuoteSettings) -> &'static str {
    match settings.output_format.as_str() {
        "img" | "image" => "Фото на фоне",
        _ => "Стикер",
    }
}

#[cfg(feature = "quotes")]
fn quote_partial_label(settings: &quotes::QuoteSettings) -> &'static str {
    match settings.partial_quote_mode.as_str() {
        "plain" => "Текст",
        "off" => "Выкл.",
        _ => "В рамке",
    }
}

#[cfg(feature = "quotes")]
fn cycle_bubble_style(current: &str) -> String {
    if current.eq_ignore_ascii_case("classic") {
        String::from("glass")
    } else {
        String::from("classic")
    }
}

#[cfg(feature = "quotes")]
fn cycle_backdrop_style(current: &str) -> String {
    match current {
        "aurora" => String::from("mesh"),
        "mesh" => String::from("doodle"),
        _ => String::from("aurora"),
    }
}

#[cfg(feature = "quotes")]
fn cycle_output_format(current: &str) -> String {
    match current {
        "webp" => String::from("img"),
        _ => String::from("webp"),
    }
}

#[cfg(feature = "quotes")]
fn cycle_partial_mode(current: &str) -> String {
    match current {
        "framed" => String::from("plain"),
        "plain" => String::from("off"),
        _ => String::from("framed"),
    }
}

#[cfg(feature = "quotes")]
fn cycle_quote_emoji(current: &str) -> String {
    let next = QUOTE_EMOJIS
        .iter()
        .position(|&emoji| emoji == current)
        .map_or(0, |idx| (idx + 1) % QUOTE_EMOJIS.len());
    QUOTE_EMOJIS[next].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use teloxide::types::InlineKeyboardButtonKind;

    fn assert_typography(text: &str) {
        assert!(!text.contains(['ё', 'Ё', '—', '\u{202f}']), "{text}");
        assert!(!text.contains("--"), "{text}");
    }

    fn assert_markup(markup: InlineKeyboardMarkup) {
        for button in markup.inline_keyboard.into_iter().flatten() {
            assert_typography(&button.text);
            if let InlineKeyboardButtonKind::CallbackData(data) = button.kind {
                assert!(data.len() <= 64, "{data}");
            }
        }
    }

    fn sample_view() -> PanelView {
        PanelView {
            title: String::from("Тестовый чат <script>"),
            modules: ChatModules::all_compiled(),
            archive_texts: true,
            delete_archive_on_leave: false,
            release_notifications: true,
            home_thread_id: Some(42),
            cleanup_secs: 60,
            delete_triggers: true,
            global_cooldown: 5,
            rating_enabled: true,
            nofuck_hardcore: false,
            weekly_digest: true,
            daily_summary: true,
            mat_weekly_quiz: false,
            #[cfg(feature = "daily")]
            autodraw_on: true,
            #[cfg(feature = "daily")]
            autodraw_hour: 12,
            #[cfg(feature = "daily")]
            pidor_enabled: true,
            #[cfg(feature = "daily")]
            human_enabled: false,
            #[cfg(feature = "daily")]
            pool_mode: DailyPoolMode::Reg,
            #[cfg(feature = "daily")]
            timezone: String::from("Europe/Moscow"),
        }
    }

    #[test]
    fn panels_are_typography_safe_escaped_and_fit_callback_limits() {
        let chat_id = -100_123_456_789_012_i64;
        let view = sample_view();
        let (home_text, home_kb) = render_home(chat_id, &view);
        assert!(home_text.contains("&lt;script&gt;"));
        let renders: Vec<(String, InlineKeyboardMarkup)> = vec![
            (home_text, home_kb),
            render_mods(chat_id, &view),
            render_priv(chat_id, &view),
            render_clean(chat_id, &view),
            render_social(chat_id, &view),
        ];
        for (text, markup) in renders {
            assert_typography(&text);
            assert_markup(markup);
        }
        #[cfg(feature = "quotes")]
        {
            let settings = quotes::QuoteSettings::default_for(chat_id, 1.0);
            let (text, markup) = render_quotes(chat_id, &settings);
            assert_typography(&text);
            assert_markup(markup);
        }
    }

    #[test]
    fn callback_data_fits_sixty_four_bytes_for_worst_case_chat_id() {
        let sections = ["home", "mods", "priv", "clean", "social", "done"];
        let actions = [
            "0",
            "stats",
            "reputation",
            "quotes",
            "daily",
            "challenges",
            "fun",
            "archive",
            "leave",
            "releases",
            "th_reset",
            "purge",
            "cleanup",
            "triggers",
            "cooldown",
            "rating",
            "hardcore",
            "digest",
            "mat_quiz",
            "autodraw",
            "hour",
            "pidor",
            "human",
            "pool",
            "tz",
        ];
        for section in sections {
            for action in actions {
                assert!(cb(i64::MIN, section, action).len() <= 64);
            }
        }
        #[cfg(feature = "quotes")]
        for action in [
            "bubble", "backdrop", "format", "partial", "reply", "media", "crop", "role", "emoji",
            "preview",
        ] {
            assert!(cb(i64::MIN, "quotes", action).len() <= 64);
        }
    }

    #[test]
    fn audit_notice_is_typography_safe() {
        let audit = PendingAudit {
            chat_id: -100_123_456_789_012,
            has_major: true,
            lines: vec![
                String::from("Архив текстов: выкл"),
                String::from("Модуль «Статистика»: вкл"),
            ],
            cancel: CancellationToken::new(),
        };
        let text = render_audit_notice(&audit);
        assert_typography(&text);
        assert!(text.contains("Настройки чата обновлены"));
    }

    #[test]
    fn step_cycling_wraps_and_recovers_from_unknown_value() {
        assert_eq!(next_step(CLEANUP_STEPS, 0), 30);
        assert_eq!(next_step(CLEANUP_STEPS, 120), 0);
        assert_eq!(next_step(COOLDOWN_STEPS, 15), 30);
        #[cfg(feature = "daily")]
        {
            assert_eq!(next_step(AUTODRAW_HOURS, 21), 9);
            assert_eq!(next_step(AUTODRAW_HOURS, 10), 9);
            assert_eq!(next_step(TIMEZONES, "Asia/Almaty"), "Europe/Moscow");
        }
    }
}
