//! #14: Word category rankings (`/words_top`, `/words_dict`) and timed Taboo word game (`/taboo`).
//!
//! - Tracks daily per-user hits in `word_category_stats` (`mat`, `slang`, `toxic`) and
//!   computes chat-specific `top` word rankings from `chat_word_stats` / `word_stats`.
//! - Timed `/taboo` rounds freeze the banned word list on start, isolate streaks per chat
//!   without affecting `/nomat`, ignore commands/forwards/quoted third-party text, deduplicate
//!   violations by `(round_id, chat_id, message_id)`, and publish results once on expiry.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::FromRow;
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters, SendMessageSetters};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, InlineKeyboardButton, InlineKeyboardMarkup, Message, MessageId,
    ParseMode, ReplyParameters, ThreadId,
};
use tracing::warn;

use crate::bot::telegram::{
    extract_profanity_skip_ranges, extract_quote_entities, is_chat_admin_cached, send_content_html,
    send_content_html_keep_parent,
};
use crate::bot::{AppBot, AppState};
use crate::error::AppResult;
use crate::features::profanity::{contains_profanity, count_profanity};
use crate::features::text::{escape_html, format_number};
use crate::features::word_categories::{
    WordCategory, count_category_hits, match_category_words, merged_category_words, normalize_word,
};

const MAX_CUSTOM_DICT_WORDS: i64 = 100;
const TABOO_EXPIRY_BATCH: i64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankingPeriod {
    Days7,
    Days30,
    All,
}

impl RankingPeriod {
    pub fn from_arg(raw: &str) -> Option<Self> {
        match raw.trim().to_lowercase().as_str() {
            "7d" | "7д" | "week" | "неделя" => Some(Self::Days7),
            "30d" | "30д" | "month" | "месяц" => Some(Self::Days30),
            "all" | "все" => Some(Self::All),
            _ => None,
        }
    }

    pub const fn code(self) -> &'static str {
        match self {
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::All => "all",
        }
    }

    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::Days7 => "7 дней",
            Self::Days30 => "30 дней",
            Self::All => "все время",
        }
    }

    pub fn since_date(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::Days7 => Some(today - chrono::Duration::days(6)),
            Self::Days30 => Some(today - chrono::Duration::days(29)),
            Self::All => None,
        }
    }
}

#[derive(Debug, FromRow)]
struct ActiveTabooRound {
    id: i64,
    chat_id: i64,
    message_thread_id: Option<i32>,
    announce_message_id: Option<i32>,
    creator_user_id: i64,
    category: String,
    words: Vec<String>,
    duration_secs: i32,
    ends_at: DateTime<Utc>,
}

#[derive(Debug, FromRow)]
struct RankedUserRow {
    user_id: i64,
    first_name: String,
    last_name: Option<String>,
    total: i64,
}

fn display_name(first: &str, last: Option<&str>, user_id: i64) -> String {
    match last.map(str::trim).filter(|s| !s.is_empty()) {
        Some(l) if !first.trim().is_empty() => format!("{} {l}", first.trim()),
        _ if !first.trim().is_empty() => first.trim().to_owned(),
        _ => format!("ID {user_id}"),
    }
}

fn thread_opt(raw: Option<i32>) -> Option<ThreadId> {
    raw.filter(|v| *v > 0).map(|v| ThreadId(MessageId(v)))
}

async fn load_chat_dict_words(
    state: &AppState,
    chat_id: i64,
    category: &str,
) -> AppResult<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT word FROM chat_word_dictionaries WHERE chat_id = $1 AND category = $2 ORDER BY word ASC",
    )
    .bind(chat_id)
    .bind(category)
    .fetch_all(state.db.pool())
    .await?;
    Ok(rows.into_iter().map(|(w,)| w).collect())
}

async fn load_top_chat_words(state: &AppState, chat_id: i64, limit: i64) -> AppResult<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT word FROM chat_word_stats WHERE chat_id = $1 ORDER BY cnt DESC, word ASC LIMIT $2",
    )
    .bind(chat_id)
    .bind(limit)
    .fetch_all(state.db.pool())
    .await?;
    Ok(rows.into_iter().map(|(w,)| w).collect())
}

/// Parse duration token like `1h`, `6h`, `12h`, `24h`, `1d`, `7d` (returns seconds).
pub fn parse_taboo_duration(raw: &str) -> Option<i32> {
    let s = raw.trim().to_lowercase();
    match s.as_str() {
        "1h" | "1ч" | "час" => Some(3600),
        "6h" | "6ч" => Some(6 * 3600),
        "12h" | "12ч" => Some(12 * 3600),
        "24h" | "24ч" | "1d" | "1д" | "сутки" | "день" => Some(86_400),
        "3d" | "3д" => Some(3 * 86_400),
        "7d" | "7д" | "неделя" => Some(7 * 86_400),
        _ => None,
    }
}

fn format_duration_ru(secs: i32) -> String {
    if secs >= 86_400 && secs % 86_400 == 0 {
        let d = secs / 86_400;
        match d {
            1 => "24 часа".to_owned(),
            7 => "7 дней".to_owned(),
            _ => format!("{d} дн."),
        }
    } else if secs >= 3600 {
        format!("{} ч.", secs / 3600)
    } else {
        format!("{} мин.", (secs / 60).max(1))
    }
}

fn words_top_keyboard(cat: WordCategory, period: RankingPeriod) -> InlineKeyboardMarkup {
    let p = period.code();
    let c = match cat {
        WordCategory::Mat => "mat",
        WordCategory::Slang => "slang",
        WordCategory::Toxic => "toxic",
        WordCategory::Top => "top",
    };
    let mark = |active: bool, label: &str| {
        if active {
            format!("• {label}")
        } else {
            label.to_owned()
        }
    };
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                mark(cat == WordCategory::Slang, "⚡ Сленг"),
                format!("wt:slang:{p}"),
            ),
            InlineKeyboardButton::callback(
                mark(cat == WordCategory::Mat, "🤬 Мат"),
                format!("wt:mat:{p}"),
            ),
            InlineKeyboardButton::callback(
                mark(cat == WordCategory::Toxic, "☣️ Токсик"),
                format!("wt:toxic:{p}"),
            ),
            InlineKeyboardButton::callback(
                mark(cat == WordCategory::Top, "🏆 Топ"),
                format!("wt:top:{p}"),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                mark(period == RankingPeriod::Days7, "7д"),
                format!("wt:{c}:7d"),
            ),
            InlineKeyboardButton::callback(
                mark(period == RankingPeriod::Days30, "30д"),
                format!("wt:{c}:30d"),
            ),
            InlineKeyboardButton::callback(
                mark(period == RankingPeriod::All, "Все"),
                format!("wt:{c}:all"),
            ),
            InlineKeyboardButton::callback("📖 Слова", format!("wt:words:{c}")),
        ],
    ])
}

async fn render_words_top_html(
    state: &AppState,
    chat_id: i64,
    cat: WordCategory,
    period: RankingPeriod,
) -> AppResult<String> {
    let today = Utc::now().date_naive();
    #[cfg(feature = "stats")]
    if cat == WordCategory::Mat {
        let stats_period = match period {
            RankingPeriod::Days7 => crate::db::stats::StatsPeriod::Days7,
            RankingPeriod::Days30 => crate::db::stats::StatsPeriod::Days30,
            RankingPeriod::All => crate::db::stats::StatsPeriod::All,
        };
        let board = crate::db::profanity::get_chat_profanity_leaderboard(
            state.db.pool(),
            chat_id,
            stats_period,
            crate::db::profanity::ProfanitySort::Count,
            10,
        )
        .await?;
        let mut out = format!(
            "📊 <b>Топ: {} ({})</b>\n\n",
            cat.title_ru(),
            period.label_ru()
        );
        if board.rows.is_empty() {
            out.push_str("<i>За выбранный период совпадений пока нет.</i>");
        } else {
            for (idx, r) in board.rows.iter().enumerate() {
                let medal = match idx {
                    0 => "🥇",
                    1 => "🥈",
                    2 => "🥉",
                    _ => "•",
                };
                let safe_name = r.display_name.replace('@', "＠");
                let name = escape_html(&safe_name);
                out.push_str(&format!(
                    "{medal} <b>{name}</b>: <code>{}</code> ({:.1}%)\n",
                    format_number(r.swear_count),
                    r.swear_pct
                ));
            }
            out.push_str("\n<i>Полная таблица по % и титулам: /mat</i>");
        }
        return Ok(out);
    }
    let rows: Vec<RankedUserRow> = if let Some(db_cat) = cat.as_db() {
        if let Some(since) = period.since_date(today) {
            sqlx::query_as(
                r#"
                SELECT s.user_id, u.first_name, u.last_name, SUM(s.cnt)::BIGINT AS total
                FROM word_category_stats s
                JOIN users u ON u.user_id = s.user_id
                WHERE s.chat_id = $1 AND s.category = $2 AND s.day >= $3
                GROUP BY s.user_id, u.first_name, u.last_name
                HAVING SUM(s.cnt) > 0
                ORDER BY total DESC, s.user_id ASC
                LIMIT 10
                "#,
            )
            .bind(chat_id)
            .bind(db_cat)
            .bind(since)
            .fetch_all(state.db.pool())
            .await?
        } else {
            sqlx::query_as(
                r#"
                SELECT s.user_id, u.first_name, u.last_name, SUM(s.cnt)::BIGINT AS total
                FROM word_category_stats s
                JOIN users u ON u.user_id = s.user_id
                WHERE s.chat_id = $1 AND s.category = $2
                GROUP BY s.user_id, u.first_name, u.last_name
                HAVING SUM(s.cnt) > 0
                ORDER BY total DESC, s.user_id ASC
                LIMIT 10
                "#,
            )
            .bind(chat_id)
            .bind(db_cat)
            .fetch_all(state.db.pool())
            .await?
        }
    } else {
        // Top words of this chat (from chat_word_stats / word_stats).
        let top_words = load_top_chat_words(state, chat_id, 15).await?;
        if top_words.is_empty() {
            Vec::new()
        } else {
            sqlx::query_as(
                r#"
                SELECT ws.user_id, u.first_name, u.last_name, SUM(ws.cnt)::BIGINT AS total
                FROM word_stats ws
                JOIN users u ON u.user_id = ws.user_id
                WHERE ws.chat_id = $1 AND ws.word = ANY($2)
                GROUP BY ws.user_id, u.first_name, u.last_name
                HAVING SUM(ws.cnt) > 0
                ORDER BY total DESC, ws.user_id ASC
                LIMIT 10
                "#,
            )
            .bind(chat_id)
            .bind(&top_words)
            .fetch_all(state.db.pool())
            .await?
        }
    };

    let period_note = if cat == WordCategory::Top {
        "за все время".to_owned()
    } else {
        period.label_ru().to_owned()
    };
    let mut out = format!(
        "📊 <b>Рейтинг по категории «{}» ({period_note})</b>\n",
        cat.title_ru()
    );
    if rows.is_empty() {
        out.push_str("\nПока нет совпадений за выбранный период.");
    } else {
        out.push('\n');
        for (idx, row) in rows.iter().enumerate() {
            let raw_name = display_name(&row.first_name, row.last_name.as_deref(), row.user_id);
            let name = escape_html(&raw_name);
            out.push_str(&format!(
                "{}. <b>{name}</b>: {}\n",
                idx + 1,
                format_number(row.total)
            ));
        }
    }
    out.push_str("\nНажмите «📖 Слова», чтобы увидеть, какие слова учитываются.");
    Ok(out)
}

/// `/words_top [mat|slang|toxic|top] [7d|30d|all]`
pub async fn handle_words_top_command(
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
            "Команда /words_top работает только в групповых чатах.",
        )
        .await?;
        return Ok(());
    }
    let mut cat = WordCategory::Slang;
    let mut period = RankingPeriod::Days7;
    for tok in args.split_whitespace() {
        if let Some(c) = WordCategory::from_arg(tok) {
            cat = c;
        } else if let Some(p) = RankingPeriod::from_arg(tok) {
            period = p;
        }
    }
    let html = render_words_top_html(state, msg.chat.id.0, cat, period).await?;
    let mut req = bot
        .send_message(msg.chat.id, html)
        .parse_mode(ParseMode::Html)
        .reply_markup(words_top_keyboard(cat, period))
        .reply_parameters(ReplyParameters::new(msg.id).allow_sending_without_reply());
    if let Some(tid) = msg.thread_id {
        req = req.message_thread_id(tid);
    }
    req.await?;
    Ok(())
}

/// Callback handler for `wt:<cat>:<period>` and `wt:words:<cat>`.
pub async fn handle_words_top_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    data: &str,
) -> AppResult<()> {
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 3 {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }

    if parts[1] == "words" {
        let cat = WordCategory::from_arg(parts[2]).unwrap_or(WordCategory::Slang);
        let text = match cat {
            WordCategory::Mat => {
                "Категория «Мат» использует встроенный детектор мата (включая транслит и маски)."
                    .to_owned()
            }
            WordCategory::Slang | WordCategory::Toxic => {
                let extra =
                    load_chat_dict_words(state, msg.chat.id.0, cat.as_db().unwrap_or("slang"))
                        .await?;
                let words = merged_category_words(cat, &extra);
                let preview = words
                    .iter()
                    .take(25)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ");
                if words.len() > 25 {
                    format!(
                        "{}: {preview} и еще {} слов. Админы дополняют через /words_dict.",
                        cat.title_ru(),
                        words.len() - 25
                    )
                } else {
                    format!("{}: {preview}", cat.title_ru())
                }
            }
            WordCategory::Top => {
                let top = load_top_chat_words(state, msg.chat.id.0, 15).await?;
                if top.is_empty() {
                    "Топ-слова чата пока не накоплены.".to_owned()
                } else {
                    format!("Топ-слова чата: {}", top.join(", "))
                }
            }
        };
        let clipped: String = text.chars().take(195).collect();
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text(clipped)
            .show_alert(true)
            .await;
        return Ok(());
    }

    let cat = WordCategory::from_arg(parts[1]).unwrap_or(WordCategory::Slang);
    let period = RankingPeriod::from_arg(parts[2]).unwrap_or(RankingPeriod::Days7);
    let html = render_words_top_html(state, msg.chat.id.0, cat, period).await?;
    let _ = bot
        .edit_message_text(msg.chat.id, msg.id, html)
        .parse_mode(ParseMode::Html)
        .reply_markup(words_top_keyboard(cat, period))
        .await;
    let _ = bot.answer_callback_query(q.id.clone()).await;
    Ok(())
}

/// `/words_dict <slang|toxic> <list|add|del> [слово]`
pub async fn handle_words_dict_command(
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
            "Команда /words_dict работает только в групповых чатах.",
        )
        .await?;
        return Ok(());
    }
    let tokens: Vec<&str> = args.split_whitespace().collect();
    if tokens.is_empty() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Использование:\n\
             <code>/words_dict slang list</code>\n\
             <code>/words_dict slang add слово</code> (админ)\n\
             <code>/words_dict toxic del слово</code> (админ)",
        )
        .await?;
        return Ok(());
    }
    let Some(cat) = WordCategory::from_arg(tokens[0])
        .filter(|c| matches!(c, WordCategory::Slang | WordCategory::Toxic))
    else {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Редактировать можно только словари <code>slang</code> или <code>toxic</code>.",
        )
        .await?;
        return Ok(());
    };
    let db_cat = cat.as_db().unwrap_or("slang");
    let action = tokens
        .get(1)
        .map(|s| s.to_lowercase())
        .unwrap_or_else(|| "list".to_owned());

    if action == "list" {
        let extra = load_chat_dict_words(state, msg.chat.id.0, db_cat).await?;
        let merged = merged_category_words(cat, &extra);
        let extra_line = if extra.is_empty() {
            "Своих слов чата пока нет.".to_owned()
        } else {
            format!(
                "Свои слова чата: <code>{}</code>",
                escape_html(&extra.join(", "))
            )
        };
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            &format!(
                "📖 <b>Словарь «{}»</b> ({} слов)\n{extra_line}\n\nВсе слова: <code>{}</code>",
                cat.title_ru(),
                merged.len(),
                escape_html(&merged.join(", "))
            ),
        )
        .await?;
        return Ok(());
    }

    let Some(caller) = msg.from.as_ref() else {
        return Ok(());
    };
    if !is_chat_admin_cached(bot, state, msg.chat.id, caller.id).await {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Изменять словарь чата может только администратор группы.",
        )
        .await?;
        return Ok(());
    }

    let Some(raw_word) = tokens.get(2) else {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Укажите слово, например: <code>/words_dict slang add имба</code>.",
        )
        .await?;
        return Ok(());
    };
    let Some(word) = normalize_word(raw_word) else {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Слово должно быть от 2 до 32 символов без пробелов.",
        )
        .await?;
        return Ok(());
    };

    match action.as_str() {
        "add" | "+" => {
            let (cnt,): (i64,) = sqlx::query_as(
                "SELECT COUNT(*) FROM chat_word_dictionaries WHERE chat_id = $1 AND category = $2",
            )
            .bind(msg.chat.id.0)
            .bind(db_cat)
            .fetch_one(state.db.pool())
            .await?;
            if cnt >= MAX_CUSTOM_DICT_WORDS {
                send_content_html(
                    bot,
                    state,
                    msg.chat.id,
                    msg.thread_id,
                    Some(msg.id),
                    "Достигнут лимит в 100 своих слов для этой категории.",
                )
                .await?;
                return Ok(());
            }
            sqlx::query(
                r#"
                INSERT INTO chat_word_dictionaries (chat_id, category, word, added_by)
                VALUES ($1, $2, $3, $4)
                ON CONFLICT (chat_id, category, word) DO NOTHING
                "#,
            )
            .bind(msg.chat.id.0)
            .bind(db_cat)
            .bind(&word)
            .bind(caller.id.0 as i64)
            .execute(state.db.pool())
            .await?;
            send_content_html(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                Some(msg.id),
                &format!(
                    "✅ Слово «<code>{}</code>» добавлено в словарь «{}».",
                    escape_html(&word),
                    cat.title_ru()
                ),
            )
            .await?;
        }
        "del" | "rm" | "-" => {
            let res = sqlx::query(
                "DELETE FROM chat_word_dictionaries WHERE chat_id = $1 AND category = $2 AND word = $3",
            )
            .bind(msg.chat.id.0)
            .bind(db_cat)
            .bind(&word)
            .execute(state.db.pool())
            .await?;
            let reply = if res.rows_affected() > 0 {
                format!(
                    "🗑 Слово «<code>{}</code>» удалено из словаря чата «{}».",
                    escape_html(&word),
                    cat.title_ru()
                )
            } else {
                format!(
                    "Слова «<code>{}</code>» нет среди добавленных слов чата (встроенные слова не удаляются).",
                    escape_html(&word)
                )
            };
            send_content_html(bot, state, msg.chat.id, msg.thread_id, Some(msg.id), &reply).await?;
        }
        _ => {
            send_content_html(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                Some(msg.id),
                "Доступные действия: <code>list</code>, <code>add</code>, <code>del</code>.",
            )
            .await?;
        }
    }
    Ok(())
}

fn taboo_keyboard(round_id: i64, participants: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                format!("🎯 Участвую ({participants})"),
                format!("taboo:{round_id}:join"),
            ),
            InlineKeyboardButton::callback("📊 Статус", format!("taboo:{round_id}:status")),
        ],
        vec![InlineKeyboardButton::callback(
            "Завершить досрочно",
            format!("taboo:{round_id}:cancel"),
        )],
    ])
}

/// `/taboo [1h|24h|7d] <категория или слова через запятую>`
pub async fn handle_taboo_command(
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
            "Игра /taboo работает только в групповых чатах.",
        )
        .await?;
        return Ok(());
    }
    let Some(caller) = msg.from.as_ref() else {
        return Ok(());
    };
    let chat_id = msg.chat.id.0;

    // Check if a round is already active in this chat.
    let active: Option<ActiveTabooRound> = sqlx::query_as(
        r#"
        SELECT id, chat_id, message_thread_id, announce_message_id, creator_user_id,
               category, words, duration_secs, ends_at
        FROM taboo_rounds
        WHERE chat_id = $1 AND status = 'active'
        LIMIT 1
        "#,
    )
    .bind(chat_id)
    .fetch_optional(state.db.pool())
    .await?;

    if let Some(round) = active {
        let (p_cnt,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM taboo_participants WHERE round_id = $1")
                .bind(round.id)
                .fetch_one(state.db.pool())
                .await?;
        let left_mins = (round.ends_at - Utc::now()).num_minutes().max(1);
        let words_preview = if round.category == "mat" {
            "встроенный фильтр мата".to_owned()
        } else {
            round
                .words
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        let html = format!(
            "🚫 <b>Сейчас уже идет раунд «Табу»</b>\n\
             Категория: <b>{}</b>\n\
             Запрещено: <code>{}</code>\n\
             Осталось: ~<b>{left_mins} мин</b>. Нажмите «Участвую», чтобы присоединиться!",
            escape_html(&round.category),
            escape_html(&words_preview)
        );
        let mut req = bot
            .send_message(msg.chat.id, html)
            .parse_mode(ParseMode::Html)
            .reply_markup(taboo_keyboard(round.id, p_cnt))
            .reply_parameters(ReplyParameters::new(msg.id).allow_sending_without_reply());
        if let Some(tid) = msg.thread_id {
            req = req.message_thread_id(tid);
        }
        req.await?;
        return Ok(());
    }

    let admin_only: bool =
        sqlx::query_scalar("SELECT taboo_admin_only FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_optional(state.db.pool())
            .await?
            .unwrap_or(false);
    if admin_only && !is_chat_admin_cached(bot, state, msg.chat.id, caller.id).await {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "В этом чате запускать раунды /taboo может только администратор (настраивается в /settings).",
        )
        .await?;
        return Ok(());
    }

    let trimmed = args.trim();
    if trimmed.is_empty() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "🚫 <b>Игра «Табу» (продержись без запрещенных слов)</b>\n\n\
             Примеры запуска:\n\
             <code>/taboo 24h slang</code>\n\
             <code>/taboo 1h toxic</code>\n\
             <code>/taboo 24h top</code>\n\
             <code>/taboo 24h mat</code>\n\
             <code>/taboo 24h спасибо, ладно, короче</code>\n\n\
             Длительность: <code>1h</code>, <code>6h</code>, <code>12h</code>, <code>24h</code>, <code>7d</code>.",
        )
        .await?;
        return Ok(());
    }

    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let first = parts.next().unwrap_or("");
    let rest = parts.next().unwrap_or("").trim();

    let (duration_secs, spec) = if let Some(dur) = parse_taboo_duration(first) {
        (dur, rest)
    } else {
        (86_400, trimmed)
    };

    if spec.is_empty() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Укажите категорию (<code>slang</code>, <code>toxic</code>, <code>mat</code>, <code>top</code>) или список слов через запятую.",
        )
        .await?;
        return Ok(());
    }

    let (category_label, words): (String, Vec<String>) = if let Some(cat) =
        WordCategory::from_arg(spec)
    {
        match cat {
            WordCategory::Mat => ("mat".to_owned(), Vec::new()),
            WordCategory::Slang => {
                let extra = load_chat_dict_words(state, chat_id, "slang").await?;
                ("slang".to_owned(), merged_category_words(cat, &extra))
            }
            WordCategory::Toxic => {
                let extra = load_chat_dict_words(state, chat_id, "toxic").await?;
                ("toxic".to_owned(), merged_category_words(cat, &extra))
            }
            WordCategory::Top => {
                let top = load_top_chat_words(state, chat_id, 10).await?;
                if top.len() < 3 {
                    send_content_html(
                        bot,
                        state,
                        msg.chat.id,
                        msg.thread_id,
                        Some(msg.id),
                        "В чате пока меньше 3 слов в /top. Выберите <code>slang</code> или задайте слова через запятую.",
                    )
                    .await?;
                    return Ok(());
                }
                ("top".to_owned(), top)
            }
        }
    } else {
        let mut custom = Vec::new();
        for piece in spec.split([',', ';']) {
            if let Some(norm) = normalize_word(piece)
                && !custom.contains(&norm)
            {
                custom.push(norm);
            }
        }
        if custom.is_empty() || custom.len() > 20 {
            send_content_html(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                Some(msg.id),
                "Укажите от 1 до 20 слов через запятую (каждое слово от 2 до 32 символов без пробелов).",
            )
            .await?;
            return Ok(());
        }
        ("custom".to_owned(), custom)
    };

    let ends_at = Utc::now() + chrono::Duration::seconds(i64::from(duration_secs));
    let thread_i32 = msg.thread_id.map(|t| t.0.0);
    let inserted_round: Option<(i64,)> = sqlx::query_as(
        r#"
        INSERT INTO taboo_rounds (
            chat_id, message_thread_id, creator_user_id, category, words, duration_secs, ends_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        ON CONFLICT DO NOTHING
        RETURNING id
        "#,
    )
    .bind(chat_id)
    .bind(thread_i32)
    .bind(caller.id.0 as i64)
    .bind(&category_label)
    .bind(&words)
    .bind(duration_secs)
    .bind(ends_at)
    .fetch_optional(state.db.pool())
    .await?;
    let Some((round_id,)) = inserted_round else {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "В этом чате уже запущен активный раунд «Табу».",
        )
        .await?;
        return Ok(());
    };

    sqlx::query(
        "INSERT INTO taboo_participants (round_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(round_id)
    .bind(caller.id.0 as i64)
    .execute(state.db.pool())
    .await?;

    let rules_preview = if category_label == "mat" {
        "любой мат (встроенный фильтр)".to_owned()
    } else if words.len() > 15 {
        format!(
            "{} и еще {} слов",
            words
                .iter()
                .take(15)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            words.len() - 15
        )
    } else {
        words.join(", ")
    };

    let html = format!(
        "🚫 <b>Старт игры «Табу» на {}!</b>\n\
         Организатор: <b>{}</b>\n\
         Запрещенные слова: <code>{}</code>\n\n\
         Жмите «🎯 Участвую», чтобы войти в раунд. Список слов заморожен до финиша. \
         Обычная серия /nomat не затрагивается.",
        format_duration_ru(duration_secs),
        escape_html(&caller.full_name()),
        escape_html(&rules_preview)
    );

    let mut req = bot
        .send_message(msg.chat.id, html)
        .parse_mode(ParseMode::Html)
        .reply_markup(taboo_keyboard(round_id, 1))
        .reply_parameters(ReplyParameters::new(msg.id).allow_sending_without_reply());
    if let Some(tid) = msg.thread_id {
        req = req.message_thread_id(tid);
    }
    let sent = req.await?;
    let _ = sqlx::query("UPDATE taboo_rounds SET announce_message_id = $1 WHERE id = $2")
        .bind(sent.id.0)
        .bind(round_id)
        .execute(state.db.pool())
        .await;
    Ok(())
}

/// Callback handler for `taboo:<round_id>:<join|status|cancel>`.
pub async fn handle_taboo_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    data: &str,
) -> AppResult<()> {
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 3 {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let Ok(round_id) = parts[1].parse::<i64>() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let action = parts[2];

    let round: Option<ActiveTabooRound> = sqlx::query_as(
        r#"
        SELECT id, chat_id, message_thread_id, announce_message_id, creator_user_id,
               category, words, duration_secs, ends_at
        FROM taboo_rounds
        WHERE id = $1 AND status = 'active' AND ends_at > NOW()
        "#,
    )
    .bind(round_id)
    .fetch_optional(state.db.pool())
    .await?;

    let Some(round) = round else {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Раунд уже завершен.")
            .show_alert(true)
            .await;
        return Ok(());
    };
    if round.chat_id != msg.chat.id.0 {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Этот раунд из другого чата.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    let caller_id = q.from.id.0 as i64;
    match action {
        "join" => {
            sqlx::query(
                "INSERT INTO taboo_participants (round_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
            )
            .bind(round.id)
            .bind(caller_id)
            .execute(state.db.pool())
            .await?;
            let (p_cnt,): (i64,) =
                sqlx::query_as("SELECT COUNT(*) FROM taboo_participants WHERE round_id = $1")
                    .bind(round.id)
                    .fetch_one(state.db.pool())
                    .await?;
            let _ = bot
                .edit_message_reply_markup(msg.chat.id, msg.id)
                .reply_markup(taboo_keyboard(round.id, p_cnt))
                .await;
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Вы в игре! Держитесь без запрещенных слов.")
                .await;
        }
        "status" => {
            let rows: Vec<(String, Option<String>, i32)> = sqlx::query_as(
                r#"
                SELECT u.first_name, p.broken_word, p.breaks_count
                FROM taboo_participants p
                JOIN users u ON u.user_id = p.user_id
                WHERE p.round_id = $1
                ORDER BY p.breaks_count ASC, p.joined_at ASC
                LIMIT 10
                "#,
            )
            .bind(round.id)
            .fetch_all(state.db.pool())
            .await?;
            let left_mins = (round.ends_at - Utc::now()).num_minutes().max(1);
            let mut summary = format!("Осталось ~{left_mins} мин:\n");
            for (name, bw, breaks) in rows {
                if breaks == 0 {
                    summary.push_str(&format!("✅ {name}\n"));
                } else {
                    summary.push_str(&format!(
                        "💥 {name} ({breaks}, {})\n",
                        bw.as_deref().unwrap_or("слово")
                    ));
                }
            }
            let clipped: String = summary.chars().take(195).collect();
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text(clipped)
                .show_alert(true)
                .await;
        }
        "cancel" => {
            let allowed = caller_id == round.creator_user_id
                || is_chat_admin_cached(bot, state, msg.chat.id, q.from.id).await;
            if !allowed {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Завершить раунд может только организатор или администратор.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            let claimed: Option<(i64,)> = sqlx::query_as(
                "UPDATE taboo_rounds SET status = 'cancelled', finished_at = NOW() WHERE id = $1 AND status = 'active' AND ends_at > NOW() RETURNING id",
            )
            .bind(round.id)
            .fetch_optional(state.db.pool())
            .await?;
            if claimed.is_some() {
                let _ = bot
                    .edit_message_text(
                        msg.chat.id,
                        msg.id,
                        "🚫 <b>Раунд «Табу» завершен досрочно.</b>",
                    )
                    .parse_mode(ParseMode::Html)
                    .await;
            }
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Раунд отменен.")
                .await;
        }
        _ => {
            let _ = bot.answer_callback_query(q.id.clone()).await;
        }
    }
    Ok(())
}

/// Ingest hook called for non-forwarded, non-command group messages & edits.
/// Never touches `/nomat` streaks and deduplicates Taboo violations per `(round_id, chat_id, message_id)`.
pub async fn record_word_categories_and_taboo(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    text: &str,
    is_edit: bool,
) -> AppResult<()> {
    if msg.chat.is_private() || text.trim().is_empty() || msg.forward_origin().is_some() {
        return Ok(());
    }
    if text.trim_start().starts_with('/') {
        return Ok(());
    }
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    if user.is_bot {
        return Ok(());
    }

    let chat_id = msg.chat.id.0;
    let user_id = user.id.0 as i64;

    // 1. Update daily word_category_stats only on initial message (not double-counted on edits).
    if !is_edit {
        let slang_extra = load_chat_dict_words(state, chat_id, "slang")
            .await
            .unwrap_or_default();
        let toxic_extra = load_chat_dict_words(state, chat_id, "toxic")
            .await
            .unwrap_or_default();
        let (slang_hits, toxic_hits) = count_category_hits(text, &slang_extra, &toxic_extra);
        let entities = extract_quote_entities(msg);
        let skip = extract_profanity_skip_ranges(text, &entities);
        let mat_hits = count_profanity(text, &skip) as i32;
        let today = Utc::now().date_naive();

        for (cat, hits) in [
            ("mat", mat_hits),
            ("slang", slang_hits),
            ("toxic", toxic_hits),
        ] {
            if hits > 0 {
                let _ = sqlx::query(
                    r#"
                    INSERT INTO word_category_stats (chat_id, user_id, category, day, cnt)
                    VALUES ($1, $2, $3, $4, $5)
                    ON CONFLICT (chat_id, user_id, category, day)
                    DO UPDATE SET cnt = word_category_stats.cnt + EXCLUDED.cnt
                    "#,
                )
                .bind(chat_id)
                .bind(user_id)
                .bind(cat)
                .bind(today)
                .bind(hits)
                .execute(state.db.pool())
                .await;
            }
        }
    }

    // 2. Check active Taboo round for this chat & participant.
    let round: Option<ActiveTabooRound> = sqlx::query_as(
        r#"
        SELECT r.id, r.chat_id, r.message_thread_id, r.announce_message_id, r.creator_user_id,
               r.category, r.words, r.duration_secs, r.ends_at
        FROM taboo_rounds r
        JOIN taboo_participants p ON p.round_id = r.id AND p.user_id = $2
        WHERE r.chat_id = $1 AND r.status = 'active' AND r.ends_at > NOW()
        LIMIT 1
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_optional(state.db.pool())
    .await?;

    let Some(round) = round else {
        return Ok(());
    };

    let matched = if round.category == "mat" {
        let entities = extract_quote_entities(msg);
        let skip = extract_profanity_skip_ranges(text, &entities);
        contains_profanity(text, &skip).then(|| "мат".to_owned())
    } else {
        match_category_words(text, &round.words)
    };
    let Some(matched_word) = matched else {
        return Ok(());
    };

    // Atomically lock active round (FOR SHARE), record event, and increment participant breaks.
    let mut tx = state.db.pool().begin().await?;
    let still_active: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM taboo_rounds WHERE id = $1 AND status = 'active' AND ends_at > NOW() FOR SHARE",
    )
    .bind(round.id)
    .fetch_optional(&mut *tx)
    .await?;
    if still_active.is_none() {
        tx.rollback().await?;
        return Ok(());
    }

    let inserted: Option<(i64,)> = sqlx::query_as(
        r#"
        INSERT INTO taboo_events (round_id, chat_id, message_id, user_id, matched_word)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (round_id, chat_id, message_id) DO NOTHING
        RETURNING round_id
        "#,
    )
    .bind(round.id)
    .bind(chat_id)
    .bind(msg.id.0)
    .bind(user_id)
    .bind(&matched_word)
    .fetch_optional(&mut *tx)
    .await?;

    if inserted.is_none() {
        tx.rollback().await?;
        return Ok(());
    }

    sqlx::query(
        r#"
        UPDATE taboo_participants
        SET broken_at = NOW(), broken_word = $3, breaks_count = breaks_count + 1
        WHERE round_id = $1 AND user_id = $2
        "#,
    )
    .bind(round.id)
    .bind(user_id)
    .bind(&matched_word)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    let _ = send_content_html_keep_parent(
        bot,
        state,
        msg.chat.id,
        msg.thread_id,
        Some(msg.id),
        &format!(
            "💥 <b>Табу нарушено!</b> Участник <b>{}</b> сказал запрещенное слово «<code>{}</code>».",
            escape_html(&user.full_name()),
            escape_html(&matched_word)
        ),
    )
    .await;

    Ok(())
}

/// Background scheduler tick: finish expired active Taboo rounds once and announce winners.
pub async fn run_taboo_rounds_expiry_tick(
    bot: &AppBot,
    state: &AppState,
    now: DateTime<Utc>,
) -> AppResult<usize> {
    let due: Vec<ActiveTabooRound> = sqlx::query_as(
        r#"
        SELECT id, chat_id, message_thread_id, announce_message_id, creator_user_id,
               category, words, duration_secs, ends_at
        FROM taboo_rounds
        WHERE status = 'active' AND ends_at <= $1
        ORDER BY ends_at ASC
        LIMIT $2
        "#,
    )
    .bind(now)
    .bind(TABOO_EXPIRY_BATCH)
    .fetch_all(state.db.pool())
    .await?;

    let mut finished = 0usize;
    for round in due {
        let claimed: Option<(i64,)> = sqlx::query_as(
            "UPDATE taboo_rounds SET status = 'finished', finished_at = $2 WHERE id = $1 AND status = 'active' RETURNING id",
        )
        .bind(round.id)
        .bind(now)
        .fetch_optional(state.db.pool())
        .await?;
        if claimed.is_none() {
            continue;
        }
        finished += 1;

        #[derive(FromRow)]
        struct ParticipantResultRow {
            user_id: i64,
            first_name: String,
            last_name: Option<String>,
            breaks_count: i32,
            broken_word: Option<String>,
        }
        let participants: Vec<ParticipantResultRow> = sqlx::query_as(
            r#"
            SELECT p.user_id, u.first_name, u.last_name, p.breaks_count, p.broken_word
            FROM taboo_participants p
            JOIN users u ON u.user_id = p.user_id
            WHERE p.round_id = $1
            ORDER BY p.breaks_count ASC, p.joined_at ASC
            "#,
        )
        .bind(round.id)
        .fetch_all(state.db.pool())
        .await?;

        let mut winners = Vec::new();
        let mut fallen = Vec::new();
        for p in participants {
            let raw_label = display_name(&p.first_name, p.last_name.as_deref(), p.user_id);
            let label = escape_html(&raw_label).into_owned();
            if p.breaks_count == 0 {
                winners.push(label);
            } else {
                fallen.push(format!(
                    "{label} (нарушений: {}, слово: <code>{}</code>)",
                    p.breaks_count,
                    escape_html(p.broken_word.as_deref().unwrap_or("?"))
                ));
            }
        }

        let mut html = format!(
            "🏁 <b>Итоги игры «Табу» ({})</b>\n",
            format_duration_ru(round.duration_secs)
        );
        if winners.is_empty() {
            html.push_str("\nНикто не продержался без запрещенных слов.");
        } else {
            html.push_str(&format!(
                "\n🏆 <b>Победители ({}):</b>\n{}",
                winners.len(),
                winners
                    .iter()
                    .map(|w| format!("• <b>{w}</b>"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }
        if !fallen.is_empty() {
            html.push_str(&format!(
                "\n\n💥 <b>Сорвались:</b>\n{}",
                fallen
                    .iter()
                    .map(|f| format!("• {f}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }

        let chat_id = ChatId(round.chat_id);
        let tid = thread_opt(round.message_thread_id);
        if let Some(ann_mid) = round.announce_message_id {
            let _ = bot
                .edit_message_reply_markup(chat_id, MessageId(ann_mid))
                .await;
        }
        if let Err(err) = send_content_html(bot, state, chat_id, tid, None, &html).await {
            warn!(chat_id = round.chat_id, round_id = round.id, error = %err, "failed to publish taboo results");
        }
    }

    Ok(finished)
}
