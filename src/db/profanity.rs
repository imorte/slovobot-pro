//! Profanity leaderboard ("Рейтинг матершинников") database queries, fair Bayesian
//! ranking math, daily summary highlights, weekly quiz candidate selection, and
//! non-destructive resumable backfill from archived messages.

use std::collections::HashMap;
use std::time::Duration as StdDuration;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use sqlx::{Connection, FromRow, PgConnection, PgPool};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::bot::telegram::extract_profanity_skip_ranges;
use crate::db::stats::{StatsPeriod, wait_for_pg_retry};
use crate::error::AppResult;
use crate::features::profanity::count_profanity;
use crate::features::text::extract_text_stats;
use crate::render::QuoteEntity;

/// Bayesian smoothing prior weight (in words) toward the chat average swear rate.
/// Prevents newcomers with e.g. 2 swears out of 3 words from dominating `%` rankings.
pub const BAYESIAN_PRIOR_WORDS: f64 = 200.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfanitySort {
    Pct,
    Count,
    Clean,
}

impl ProfanitySort {
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Pct => "pct",
            Self::Count => "cnt",
            Self::Clean => "clean",
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pct" | "%" | "p" | "процент" | "проценты" => Some(Self::Pct),
            "cnt" | "count" | "c" | "шт" | "штуки" | "количество" => {
                Some(Self::Count)
            }
            "clean" | "saint" | "святые" | "чистые" | "чистюли" => {
                Some(Self::Clean)
            }
            _ => None,
        }
    }

    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::Pct => "По %",
            Self::Count => "По штукам",
            Self::Clean => "Святые",
        }
    }
}

/// Minimum tracked words required to appear on `%` and «Святые» leaderboards for a given period.
pub const fn min_words_for_period(period: StatsPeriod) -> i64 {
    match period {
        StatsPeriod::Today => 20,
        StatsPeriod::Days7 => 50,
        StatsPeriod::Days30 => 100,
        StatsPeriod::All => 200,
    }
}

/// Russian pluralization for «мат» («1 мат», «2 мата», «5 матов»).
pub const fn plural_mat(n: i64) -> &'static str {
    let abs = n.unsigned_abs();
    let mod100 = abs % 100;
    if matches!(mod100, 11..=14) {
        return "матов";
    }
    match abs % 10 {
        1 => "мат",
        2..=4 => "мата",
        _ => "матов",
    }
}

/// Russian pluralization for «слово» («1 слово», «2 слова», «5 слов»).
pub const fn plural_word(n: i64) -> &'static str {
    let abs = n.unsigned_abs();
    let mod100 = abs % 100;
    if matches!(mod100, 11..=14) {
        return "слов";
    }
    match abs % 10 {
        1 => "слово",
        2..=4 => "слова",
        _ => "слов",
    }
}

/// Deterministic Russian density tier for a user's swear percentage.
pub fn profanity_tier_ru(swear_pct: f64) -> &'static str {
    if swear_pct <= 0.0 {
        "Святой чата"
    } else if swear_pct < 0.5 {
        "Интеллигент"
    } else if swear_pct < 2.0 {
        "Иногда проскакивает"
    } else if swear_pct < 5.0 {
        "Бывалый"
    } else if swear_pct < 10.0 {
        "Грузчик"
    } else {
        "Сапожник"
    }
}

/// Computes raw swear percentage (`0.0..=100.0`), clamping the denominator so obfuscated
/// tokens missed by the regular word tokenizer can never display `> 100%`.
pub fn swear_percentage(swear_count: i64, tracked_words: i64) -> f64 {
    if swear_count <= 0 {
        return 0.0;
    }
    let denom = tracked_words.max(swear_count).max(1);
    (swear_count as f64 / denom as f64) * 100.0
}

/// Bayesian-smoothed rate for fair `%` ranking toward `chat_rate` (`0.0..=1.0`).
pub fn bayesian_swear_score(swear_count: i64, tracked_words: i64, chat_rate: f64) -> f64 {
    let swears = swear_count.max(0) as f64;
    let words = tracked_words.max(swear_count).max(0) as f64;
    (swears + BAYESIAN_PRIOR_WORDS * chat_rate) / (words + BAYESIAN_PRIOR_WORDS)
}

#[derive(Debug, Clone)]
pub struct ProfanityLeaderRow {
    pub user_id: i64,
    pub display_name: String,
    pub swear_count: i64,
    pub swear_msg_count: i64,
    pub tracked_words: i64,
    pub msg_count: i64,
    pub swear_pct: f64,
    pub bayesian_score: f64,
}

#[derive(Debug, Clone)]
pub struct ChatProfanityLeaderboard {
    pub period: StatsPeriod,
    pub sort: ProfanitySort,
    pub min_words: i64,
    pub total_swears: i64,
    pub total_words: i64,
    pub chat_pct: f64,
    pub prev_chat_pct: Option<f64>,
    pub rows: Vec<ProfanityLeaderRow>,
    pub cleanest: Option<ProfanityLeaderRow>,
}

#[derive(Debug, Clone)]
pub struct UserProfanityProfile {
    pub swear_count: i64,
    pub swear_msg_count: i64,
    pub tracked_words: i64,
    pub msg_count: i64,
    pub max_swear_in_msg: i32,
    pub last_swear_at: Option<DateTime<Utc>>,
    pub swear_pct: f64,
    pub swear_msg_pct: f64,
    pub rank_by_count: Option<i64>,
    pub clean_days: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct DailyProfanityHighlight {
    pub total_swears: i64,
    pub total_words: i64,
    pub top_swearer: Option<(String, i64, f64)>,
    pub cleanest: Option<(String, i64)>,
}

#[derive(Debug, Clone)]
pub struct WeeklyMatQuizData {
    /// Disambiguated option labels ready for Telegram `sendPoll`.
    pub option_labels: Vec<String>,
    /// All indices tied for #1 (Bot API 10.x `correct_option_ids`).
    pub winner_indices: Vec<u8>,
    pub winner_explanation: String,
}

#[derive(FromRow)]
struct RawProfanityRow {
    user_id: i64,
    display_name: String,
    swear_count: i64,
    swear_msg_count: i64,
    tracked_words: i64,
    msg_count: i64,
}

fn format_display_name(first: Option<&str>, last: Option<&str>, user_id: i64) -> String {
    let f = first.unwrap_or("").trim();
    let l = last.unwrap_or("").trim();
    match (f.is_empty(), l.is_empty()) {
        (false, false) => format!("{f} {l}"),
        (false, true) => f.to_owned(),
        (true, false) => l.to_owned(),
        (true, true) => format!("ID {user_id}"),
    }
}

fn period_day_bounds(period: StatsPeriod, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
    match period {
        StatsPeriod::Today => Some((today, today)),
        StatsPeriod::Days7 => Some((today - Duration::days(6), today)),
        StatsPeriod::Days30 => Some((today - Duration::days(29), today)),
        StatsPeriod::All => None,
    }
}

pub async fn get_chat_profanity_leaderboard(
    pool: &PgPool,
    chat_id: i64,
    period: StatsPeriod,
    sort: ProfanitySort,
    limit: usize,
) -> AppResult<ChatProfanityLeaderboard> {
    let today = Utc::now().date_naive();
    let min_words = min_words_for_period(period);

    let raw_rows: Vec<RawProfanityRow> =
        if let Some((start_day, end_day)) = period_day_bounds(period, today) {
            sqlx::query_as(
                r#"
            SELECT
                d.user_id,
                COALESCE(
                    NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                    'ID ' || d.user_id::TEXT
                ) AS display_name,
                COALESCE(SUM(d.swear_count), 0)::BIGINT AS swear_count,
                COALESCE(SUM(d.swear_msg_count), 0)::BIGINT AS swear_msg_count,
                COALESCE(SUM(d.word_count), 0)::BIGINT AS tracked_words,
                COALESCE(SUM(d.msg_count), 0)::BIGINT AS msg_count
            FROM user_chat_daily_stats d
            LEFT JOIN users u ON u.user_id = d.user_id
            WHERE d.chat_id = $1
              AND d.day >= $2
              AND d.day <= $3
              AND d.user_id NOT IN (777000, 1087968824, 136817688)
              AND NOT COALESCE(u.is_bot, FALSE)
            GROUP BY d.user_id, u.first_name, u.last_name
            "#,
            )
            .bind(chat_id)
            .bind(start_day)
            .bind(end_day)
            .fetch_all(pool)
            .await?
        } else {
            sqlx::query_as(
                r#"
            SELECT
                c.user_id,
                COALESCE(
                    NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                    'ID ' || c.user_id::TEXT
                ) AS display_name,
                c.swear_count,
                c.swear_msg_count,
                c.swear_tracked_words AS tracked_words,
                c.msg_count
            FROM user_chat_counters c
            LEFT JOIN users u ON u.user_id = c.user_id
            WHERE c.chat_id = $1
              AND (c.swear_tracked_words > 0 OR c.swear_count > 0)
              AND c.user_id NOT IN (777000, 1087968824, 136817688)
              AND NOT COALESCE(u.is_bot, FALSE)
            "#,
            )
            .bind(chat_id)
            .fetch_all(pool)
            .await?
        };

    let total_swears: i64 = raw_rows.iter().map(|r| r.swear_count).sum();
    let total_words: i64 = raw_rows
        .iter()
        .map(|r| r.tracked_words.max(r.swear_count))
        .sum();
    let chat_rate = if total_words > 0 {
        total_swears as f64 / total_words as f64
    } else {
        0.0
    };
    let chat_pct = chat_rate * 100.0;

    // Optional previous-period delta for 7d / 30d (with identical bot & service-user filter).
    let prev_chat_pct = match period {
        StatsPeriod::Days7 | StatsPeriod::Days30 => {
            let span_days = if period == StatsPeriod::Days7 { 7 } else { 30 };
            let prev_end = today - Duration::days(span_days);
            let prev_start = prev_end - Duration::days(span_days - 1);
            let (ps, pw): (i64, i64) = sqlx::query_as(
                r#"
                SELECT
                    COALESCE(SUM(d.swear_count), 0)::BIGINT,
                    COALESCE(SUM(d.word_count), 0)::BIGINT
                FROM user_chat_daily_stats d
                LEFT JOIN users u ON u.user_id = d.user_id
                WHERE d.chat_id = $1
                  AND d.day >= $2
                  AND d.day <= $3
                  AND d.user_id NOT IN (777000, 1087968824, 136817688)
                  AND NOT COALESCE(u.is_bot, FALSE)
                "#,
            )
            .bind(chat_id)
            .bind(prev_start)
            .bind(prev_end)
            .fetch_one(pool)
            .await?;
            if pw >= min_words {
                Some(swear_percentage(ps, pw))
            } else {
                None
            }
        }
        _ => None,
    };

    let all_scored: Vec<ProfanityLeaderRow> = raw_rows
        .into_iter()
        .map(|r| {
            let pct = swear_percentage(r.swear_count, r.tracked_words);
            let score = bayesian_swear_score(r.swear_count, r.tracked_words, chat_rate);
            ProfanityLeaderRow {
                user_id: r.user_id,
                display_name: r.display_name,
                swear_count: r.swear_count,
                swear_msg_count: r.swear_msg_count,
                tracked_words: r.tracked_words,
                msg_count: r.msg_count,
                swear_pct: pct,
                bayesian_score: score,
            }
        })
        .collect();

    let cleanest = all_scored
        .iter()
        .filter(|r| r.tracked_words >= min_words)
        .min_by(|a, b| {
            a.swear_pct
                .total_cmp(&b.swear_pct)
                .then_with(|| b.tracked_words.cmp(&a.tracked_words))
                .then_with(|| a.user_id.cmp(&b.user_id))
        })
        .cloned();

    let mut rows: Vec<ProfanityLeaderRow> = match sort {
        ProfanitySort::Pct => all_scored
            .into_iter()
            .filter(|r| r.tracked_words >= min_words && r.swear_count > 0)
            .collect(),
        ProfanitySort::Count => all_scored
            .into_iter()
            .filter(|r| r.swear_count > 0)
            .collect(),
        ProfanitySort::Clean => all_scored
            .into_iter()
            .filter(|r| r.tracked_words >= min_words)
            .collect(),
    };

    match sort {
        ProfanitySort::Pct => rows.sort_by(|a, b| {
            b.bayesian_score
                .total_cmp(&a.bayesian_score)
                .then_with(|| b.swear_pct.total_cmp(&a.swear_pct))
                .then_with(|| b.swear_count.cmp(&a.swear_count))
                .then_with(|| a.user_id.cmp(&b.user_id))
        }),
        ProfanitySort::Count => rows.sort_by(|a, b| {
            b.swear_count
                .cmp(&a.swear_count)
                .then_with(|| b.swear_pct.total_cmp(&a.swear_pct))
                .then_with(|| a.user_id.cmp(&b.user_id))
        }),
        ProfanitySort::Clean => rows.sort_by(|a, b| {
            a.swear_pct
                .total_cmp(&b.swear_pct)
                .then_with(|| b.tracked_words.cmp(&a.tracked_words))
                .then_with(|| a.user_id.cmp(&b.user_id))
        }),
    }
    rows.truncate(limit);

    Ok(ChatProfanityLeaderboard {
        period,
        sort,
        min_words,
        total_swears,
        total_words,
        chat_pct,
        prev_chat_pct,
        rows,
        cleanest,
    })
}

#[derive(FromRow)]
struct UserProfanityRow {
    swear_count: i64,
    swear_msg_count: i64,
    swear_tracked_words: i64,
    msg_count: i64,
    max_swear_in_msg: i32,
    last_swear_at: Option<DateTime<Utc>>,
}

pub async fn get_user_profanity_profile(
    pool: &PgPool,
    chat_id: i64,
    user_id: i64,
) -> AppResult<Option<UserProfanityProfile>> {
    let row: Option<UserProfanityRow> = sqlx::query_as(
        r#"
        SELECT swear_count, swear_msg_count, swear_tracked_words, msg_count, max_swear_in_msg, last_swear_at
        FROM user_chat_counters
        WHERE chat_id = $1 AND user_id = $2
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;

    let Some(r) = row else {
        return Ok(None);
    };
    if r.swear_tracked_words <= 0 && r.swear_count <= 0 {
        return Ok(None);
    }

    let rank_by_count: Option<i64> = if r.swear_count > 0 {
        Some(
            sqlx::query_scalar(
                r#"
                SELECT COUNT(*)::BIGINT + 1
                FROM user_chat_counters c
                LEFT JOIN users u ON u.user_id = c.user_id
                WHERE c.chat_id = $1
                  AND c.swear_count > $2
                  AND c.user_id NOT IN (777000, 1087968824, 136817688)
                  AND NOT COALESCE(u.is_bot, FALSE)
                "#,
            )
            .bind(chat_id)
            .bind(r.swear_count)
            .fetch_one(pool)
            .await?,
        )
    } else {
        None
    };

    let swear_pct = swear_percentage(r.swear_count, r.swear_tracked_words);
    let swear_msg_pct = if r.msg_count > 0 {
        (r.swear_msg_count as f64 / r.msg_count.max(r.swear_msg_count) as f64) * 100.0
    } else {
        0.0
    };
    let clean_days = r
        .last_swear_at
        .map(|ts| Utc::now().signed_duration_since(ts).num_days().max(0));

    Ok(Some(UserProfanityProfile {
        swear_count: r.swear_count,
        swear_msg_count: r.swear_msg_count,
        tracked_words: r.swear_tracked_words,
        msg_count: r.msg_count,
        max_swear_in_msg: r.max_swear_in_msg,
        last_swear_at: r.last_swear_at,
        swear_pct,
        swear_msg_pct,
        rank_by_count,
        clean_days,
    }))
}

pub async fn get_chat_daily_profanity_highlights(
    pool: &PgPool,
    chat_id: i64,
    utc_day: NaiveDate,
) -> AppResult<Option<DailyProfanityHighlight>> {
    let rows: Vec<RawProfanityRow> = sqlx::query_as(
        r#"
        SELECT
            d.user_id,
            COALESCE(
                NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                'ID ' || d.user_id::TEXT
            ) AS display_name,
            d.swear_count::BIGINT AS swear_count,
            d.swear_msg_count::BIGINT AS swear_msg_count,
            d.word_count::BIGINT AS tracked_words,
            d.msg_count::BIGINT AS msg_count
        FROM user_chat_daily_stats d
        LEFT JOIN users u ON u.user_id = d.user_id
        WHERE d.chat_id = $1
          AND d.day = $2
          AND d.user_id NOT IN (777000, 1087968824, 136817688)
          AND NOT COALESCE(u.is_bot, FALSE)
        ORDER BY d.user_id ASC
        "#,
    )
    .bind(chat_id)
    .bind(utc_day)
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(None);
    }

    let total_swears: i64 = rows.iter().map(|r| r.swear_count).sum();
    let total_words: i64 = rows
        .iter()
        .map(|r| r.tracked_words.max(r.swear_count))
        .sum();
    if total_words < 20 {
        return Ok(None);
    }

    let top_swearer = rows
        .iter()
        .filter(|r| r.swear_count > 0)
        .max_by(|a, b| {
            a.swear_count
                .cmp(&b.swear_count)
                .then_with(|| b.user_id.cmp(&a.user_id))
        })
        .map(|r| {
            (
                r.display_name.clone(),
                r.swear_count,
                swear_percentage(r.swear_count, r.tracked_words),
            )
        });

    let cleanest = rows
        .iter()
        .filter(|r| r.tracked_words >= 20 && r.swear_count == 0)
        .max_by(|a, b| {
            a.tracked_words
                .cmp(&b.tracked_words)
                .then_with(|| b.user_id.cmp(&a.user_id))
        })
        .map(|r| (r.display_name.clone(), r.tracked_words));

    Ok(Some(DailyProfanityHighlight {
        total_swears,
        total_words,
        top_swearer,
        cleanest,
    }))
}

fn disambiguate_option_labels(names: &[String]) -> Vec<String> {
    let mut totals: HashMap<String, usize> = HashMap::new();
    let trimmed: Vec<String> = names
        .iter()
        .map(|n| {
            let s: String = n.replace('@', "＠").chars().take(60).collect();
            let s = s.trim().to_owned();
            if s.is_empty() {
                "Участник".to_owned()
            } else {
                s
            }
        })
        .collect();
    for t in &trimmed {
        *totals.entry(t.clone()).or_insert(0) += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    trimmed
        .into_iter()
        .map(|t| {
            if totals.get(&t).copied().unwrap_or(0) <= 1 {
                t
            } else {
                let idx = seen.entry(t.clone()).or_insert(0);
                *idx += 1;
                format!("{t} ({idx})")
            }
        })
        .collect()
}

/// Builds a weekly «Кто главный сапожник недели?» quiz candidate set from the last 7 days.
/// Handles ties cleanly via `winner_indices` and disambiguates duplicate display names.
pub async fn get_weekly_mat_quiz_data(
    pool: &PgPool,
    chat_id: i64,
) -> AppResult<Option<WeeklyMatQuizData>> {
    let board =
        get_chat_profanity_leaderboard(pool, chat_id, StatsPeriod::Days7, ProfanitySort::Count, 6)
            .await?;
    if board.rows.len() < 3 || board.rows[0].swear_count <= 0 {
        return Ok(None);
    }

    let raw_names: Vec<String> = board.rows.iter().map(|r| r.display_name.clone()).collect();
    let option_labels = disambiguate_option_labels(&raw_names);
    let top_count = board.rows[0].swear_count;
    let winner_indices: Vec<u8> = board
        .rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.swear_count == top_count)
        .map(|(idx, _)| idx as u8)
        .collect();

    let winner_name: String = option_labels[0].chars().take(40).collect();
    let explanation = if winner_indices.len() == 1 {
        format!(
            "{winner_name}: {} {} ({:.1}% слов) за последние 7 дней.",
            top_count,
            plural_mat(top_count),
            board.rows[0].swear_pct
        )
    } else {
        format!(
            "Ничья в топе ({} {} за 7 дней), засчитаны все лидеры!",
            top_count,
            plural_mat(top_count)
        )
    };
    let winner_explanation: String = explanation.chars().take(195).collect();

    Ok(Some(WeeklyMatQuizData {
        option_labels,
        winner_indices,
        winner_explanation,
    }))
}

/// Atomically claims the weekly mat quiz slot for `(chat_id, week_key)` before sending.
/// Returns `Ok(true)` if this caller owns the slot and should send the poll.
pub async fn claim_weekly_mat_quiz(pool: &PgPool, chat_id: i64, week_key: &str) -> AppResult<bool> {
    let claimed: Option<i32> = sqlx::query_scalar(
        r#"
        UPDATE chats
        SET mat_weekly_quiz_last_week = $2
        WHERE chat_id = $1
          AND mat_weekly_quiz_enabled = TRUE
          AND module_stats = TRUE
          AND bot_status NOT IN ('left', 'kicked')
          AND mat_weekly_quiz_last_week IS DISTINCT FROM $2
        RETURNING 1
        "#,
    )
    .bind(chat_id)
    .bind(week_key)
    .fetch_optional(pool)
    .await?;
    Ok(claimed.is_some())
}

/// Releases a weekly mat quiz claim after a transient send failure so the next tick retries.
pub async fn release_weekly_mat_quiz_claim(pool: &PgPool, chat_id: i64, week_key: &str) {
    if let Err(err) = sqlx::query(
        r#"
        UPDATE chats
        SET mat_weekly_quiz_last_week = NULL
        WHERE chat_id = $1 AND mat_weekly_quiz_last_week = $2
        "#,
    )
    .bind(chat_id)
    .bind(week_key)
    .execute(pool)
    .await
    {
        warn!(chat_id, error = %err, "failed releasing mat_weekly_quiz_last_week claim");
    }
}

#[derive(FromRow)]
struct BackfillMsgRow {
    chat_id: i64,
    message_id: i32,
    user_id: i64,
    text: String,
    entities: Option<serde_json::Value>,
    created_at: DateTime<Utc>,
}

const BACKFILL_TASK_NAME: &str = "profanity_v1_11";
const BACKFILL_FINGERPRINT: &str = "profanity_v1_11_swear_counted";
const BACKFILL_LOCK_KEY: i64 = 0x534C_4F56_4D41_5431;
const BACKFILL_PAGE_SIZE: i64 = 2000;

/// Drop-safe session advisory lock guard (prevents leaking the lock back to the pool on cancel).
struct ProfanityLockGuard {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
}

impl ProfanityLockGuard {
    async fn try_acquire(pool: &PgPool) -> AppResult<Option<Self>> {
        let mut conn = pool.acquire().await?;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(BACKFILL_LOCK_KEY)
            .fetch_one(&mut *conn)
            .await?;
        if locked {
            Ok(Some(Self { conn: Some(conn) }))
        } else {
            Ok(None)
        }
    }

    async fn unlock(mut self) {
        if let Some(mut conn) = self.conn.take() {
            let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                .bind(BACKFILL_LOCK_KEY)
                .execute(&mut *conn)
                .await;
        }
    }
}

impl Drop for ProfanityLockGuard {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
                    .bind(BACKFILL_LOCK_KEY)
                    .execute(&mut *conn)
                    .await;
            });
        }
    }
}

#[derive(Default)]
struct DailyAgg {
    msgs: i32,
    words: i32,
    swears: i32,
    swear_msgs: i32,
}

#[derive(Default)]
struct TotalAgg {
    swears: i64,
    swear_msgs: i64,
    tracked_words: i64,
    max_swear: i32,
    last_swear_at: Option<DateTime<Utc>>,
}

struct PageAggregation {
    daily: std::collections::BTreeMap<(i64, i64, NaiveDate), DailyAgg>,
    totals: std::collections::BTreeMap<(i64, i64), TotalAgg>,
    counted_cids: Vec<i64>,
    counted_mids: Vec<i32>,
    scanned: u64,
}

/// Resumable, non-destructive background backfill of `user_chat_daily_stats` and
/// `user_chat_counters.{swear_count, swear_msg_count, swear_tracked_words, max_swear_in_msg, last_swear_at}`
/// using the per-message `messages.swear_counted` marker (eliminating live-ingest double-counting).
pub async fn run_profanity_backfill_once(
    pool: &PgPool,
    min_word_len: usize,
    shutdown: Option<CancellationToken>,
) -> AppResult<u64> {
    let Some(mut lock) = ProfanityLockGuard::try_acquire(pool).await? else {
        return Ok(0);
    };
    let result = run_profanity_backfill_locked(
        lock.conn.as_deref_mut().expect("lock connection"),
        min_word_len,
        shutdown,
    )
    .await;
    lock.unlock().await;
    result
}

async fn run_profanity_backfill_locked(
    conn: &mut PgConnection,
    min_word_len: usize,
    shutdown: Option<CancellationToken>,
) -> AppResult<u64> {
    let existing: Option<(bool, i64, i32, i64)> = sqlx::query_as(
        "SELECT completed, last_chat_id, last_message_id, processed_rows FROM backfill_progress WHERE task_name = $1",
    )
    .bind(BACKFILL_TASK_NAME)
    .fetch_optional(&mut *conn)
    .await?;

    let (mut cursor_chat, mut cursor_msg, mut processed_total) = match existing {
        Some((true, _, _, _)) => return Ok(0),
        Some((false, c_chat, c_msg, proc_rows)) => (c_chat, c_msg, proc_rows),
        None => {
            sqlx::query(
                r#"
                INSERT INTO backfill_progress (
                    task_name, last_chat_id, last_message_id, processed_rows, fingerprint, completed, updated_at
                )
                VALUES ($1, -9223372036854775808, -2147483648, 0, $2, FALSE, NOW())
                ON CONFLICT (task_name) DO NOTHING
                "#,
            )
            .bind(BACKFILL_TASK_NAME)
            .bind(BACKFILL_FINGERPRINT)
            .execute(&mut *conn)
            .await?;
            (i64::MIN, i32::MIN, 0_i64)
        }
    };

    let mut total_scanned = 0_u64;
    loop {
        if shutdown
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Ok(total_scanned);
        }

        let rows: Vec<BackfillMsgRow> = sqlx::query_as(
            r#"
            SELECT m.chat_id, m.message_id, m.user_id, m.text, m.entities, m.created_at
            FROM messages m
            LEFT JOIN users u ON u.user_id = m.user_id
            WHERE (m.chat_id, m.message_id) > ($1, $2)
              AND NOT m.swear_counted
              AND m.analytics_counted
              AND m.chat_id < 0
              AND m.user_id IS NOT NULL
              AND m.sender_chat_id IS NULL
              AND m.user_id NOT IN (777000, 1087968824, 136817688)
              AND m.forward_origin IS NULL
              AND m.text IS NOT NULL
              AND NOT m.migrated_history
              AND NOT m.text_redacted
              AND NOT COALESCE(u.is_bot, FALSE)
            ORDER BY m.chat_id ASC, m.message_id ASC
            LIMIT $3
            "#,
        )
        .bind(cursor_chat)
        .bind(cursor_msg)
        .bind(BACKFILL_PAGE_SIZE)
        .fetch_all(&mut *conn)
        .await?;

        if rows.is_empty() {
            sqlx::query(
                "UPDATE backfill_progress SET completed = TRUE, updated_at = NOW() WHERE task_name = $1",
            )
            .bind(BACKFILL_TASK_NAME)
            .execute(&mut *conn)
            .await?;
            if total_scanned > 0 {
                info!(scanned = total_scanned, "profanity backfill completed");
            }
            return Ok(total_scanned);
        }

        let batch_len = rows.len();
        let last = rows.last().expect("non-empty batch");
        cursor_chat = last.chat_id;
        cursor_msg = last.message_id;

        // Offload CPU-bound profanity regex & entity parsing to blocking pool.
        let agg = tokio::task::spawn_blocking(move || {
            let mut out = PageAggregation {
                daily: std::collections::BTreeMap::new(),
                totals: std::collections::BTreeMap::new(),
                counted_cids: Vec::with_capacity(rows.len()),
                counted_mids: Vec::with_capacity(rows.len()),
                scanned: 0,
            };
            for row in rows {
                out.scanned += 1;
                out.counted_cids.push(row.chat_id);
                out.counted_mids.push(row.message_id);
                if row.text.trim_start().starts_with('/') {
                    continue;
                }
                let (_, word_count, _, _, is_cmd) =
                    extract_text_stats(Some(&row.text), min_word_len);
                if is_cmd {
                    continue;
                }
                let ents: Vec<QuoteEntity> = row
                    .entities
                    .as_ref()
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let skip = extract_profanity_skip_ranges(&row.text, &ents);
                let swears = i64::from(count_profanity(&row.text, &skip));
                let tracked = word_count.max(swears);
                if tracked == 0 && swears == 0 {
                    continue;
                }
                let swear_msg = i64::from(swears > 0);
                let day = row.created_at.date_naive();

                let d_entry = out
                    .daily
                    .entry((row.chat_id, row.user_id, day))
                    .or_default();
                d_entry.msgs += 1;
                d_entry.words += tracked as i32;
                d_entry.swears += swears as i32;
                d_entry.swear_msgs += swear_msg as i32;

                let t_entry = out.totals.entry((row.chat_id, row.user_id)).or_default();
                t_entry.swears += swears;
                t_entry.swear_msgs += swear_msg;
                t_entry.tracked_words += tracked;
                t_entry.max_swear = t_entry.max_swear.max(swears as i32);
                if swears > 0 {
                    t_entry.last_swear_at = Some(match t_entry.last_swear_at {
                        Some(prev) => prev.max(row.created_at),
                        None => row.created_at,
                    });
                }
            }
            out
        })
        .await
        .map_err(|err| crate::error::AppError::Other(err.into()))?;

        total_scanned += agg.scanned;
        processed_total += agg.scanned as i64;

        // Pre-build sorted UNNEST slices; commit in strict lock order matching live ingest:
        // messages (swear_counted) -> user_chat_counters -> user_chat_daily_stats -> backfill_progress.
        let t_cids: Vec<i64> = agg.totals.keys().map(|(c, _)| *c).collect();
        let t_uids: Vec<i64> = agg.totals.keys().map(|(_, u)| *u).collect();
        let t_swears: Vec<i64> = agg.totals.values().map(|v| v.swears).collect();
        let t_smsgs: Vec<i64> = agg.totals.values().map(|v| v.swear_msgs).collect();
        let t_words: Vec<i64> = agg.totals.values().map(|v| v.tracked_words).collect();
        let t_max: Vec<i32> = agg.totals.values().map(|v| v.max_swear).collect();
        let t_last: Vec<Option<DateTime<Utc>>> =
            agg.totals.values().map(|v| v.last_swear_at).collect();

        let d_cids: Vec<i64> = agg.daily.keys().map(|(c, _, _)| *c).collect();
        let d_uids: Vec<i64> = agg.daily.keys().map(|(_, u, _)| *u).collect();
        let d_days: Vec<NaiveDate> = agg.daily.keys().map(|(_, _, d)| *d).collect();
        let d_msgs: Vec<i32> = agg.daily.values().map(|v| v.msgs).collect();
        let d_words: Vec<i32> = agg.daily.values().map(|v| v.words).collect();
        let d_swears: Vec<i32> = agg.daily.values().map(|v| v.swears).collect();
        let d_smsgs: Vec<i32> = agg.daily.values().map(|v| v.swear_msgs).collect();

        let is_last_page = (batch_len as i64) < BACKFILL_PAGE_SIZE;

        let mut persist_batch = async || -> AppResult<()> {
            let mut tx = conn.begin().await?;
            sqlx::query("SET LOCAL lock_timeout = '2s'")
                .execute(&mut *tx)
                .await?;
            sqlx::query("SET LOCAL synchronous_commit = off")
                .execute(&mut *tx)
                .await?;

            // 1. Mark messages swear_counted atomically inside the same tx.
            sqlx::query(
                r#"
                UPDATE messages m
                SET swear_counted = TRUE
                FROM UNNEST($1::bigint[], $2::integer[]) AS v(cid, mid)
                WHERE m.chat_id = v.cid AND m.message_id = v.mid AND NOT m.swear_counted
                "#,
            )
            .bind(&agg.counted_cids)
            .bind(&agg.counted_mids)
            .execute(&mut *tx)
            .await?;

            // 2. Counters (same lock order as ingest: messages -> user_chat_counters -> user_chat_daily_stats).
            if !t_cids.is_empty() {
                sqlx::query(
                    r#"
                    INSERT INTO user_chat_counters (
                        chat_id, user_id, swear_count, swear_msg_count, swear_tracked_words,
                        max_swear_in_msg, last_swear_at
                    )
                    SELECT c, u, sc, smc, tw, ms, ls
                    FROM UNNEST(
                        $1::bigint[], $2::bigint[], $3::bigint[], $4::bigint[], $5::bigint[],
                        $6::integer[], $7::timestamptz[]
                    ) AS t(c, u, sc, smc, tw, ms, ls)
                    ORDER BY c, u
                    ON CONFLICT (chat_id, user_id) DO UPDATE SET
                        swear_count = user_chat_counters.swear_count + EXCLUDED.swear_count,
                        swear_msg_count = user_chat_counters.swear_msg_count + EXCLUDED.swear_msg_count,
                        swear_tracked_words = user_chat_counters.swear_tracked_words + EXCLUDED.swear_tracked_words,
                        max_swear_in_msg = GREATEST(user_chat_counters.max_swear_in_msg, EXCLUDED.max_swear_in_msg),
                        last_swear_at = CASE
                            WHEN EXCLUDED.last_swear_at IS NULL THEN user_chat_counters.last_swear_at
                            WHEN user_chat_counters.last_swear_at IS NULL THEN EXCLUDED.last_swear_at
                            ELSE GREATEST(user_chat_counters.last_swear_at, EXCLUDED.last_swear_at)
                        END
                    "#,
                )
                .bind(&t_cids)
                .bind(&t_uids)
                .bind(&t_swears)
                .bind(&t_smsgs)
                .bind(&t_words)
                .bind(&t_max)
                .bind(&t_last)
                .execute(&mut *tx)
                .await?;
            }

            // 3. Daily stats.
            if !d_cids.is_empty() {
                sqlx::query(
                    r#"
                    INSERT INTO user_chat_daily_stats (
                        chat_id, user_id, day, msg_count, word_count, swear_count, swear_msg_count
                    )
                    SELECT c, u, d, mc, wc, sc, smc
                    FROM UNNEST(
                        $1::bigint[], $2::bigint[], $3::date[], $4::integer[], $5::integer[],
                        $6::integer[], $7::integer[]
                    ) AS t(c, u, d, mc, wc, sc, smc)
                    ORDER BY c, u, d
                    ON CONFLICT (chat_id, user_id, day) DO UPDATE SET
                        msg_count = user_chat_daily_stats.msg_count + EXCLUDED.msg_count,
                        word_count = user_chat_daily_stats.word_count + EXCLUDED.word_count,
                        swear_count = user_chat_daily_stats.swear_count + EXCLUDED.swear_count,
                        swear_msg_count = user_chat_daily_stats.swear_msg_count + EXCLUDED.swear_msg_count
                    "#,
                )
                .bind(&d_cids)
                .bind(&d_uids)
                .bind(&d_days)
                .bind(&d_msgs)
                .bind(&d_words)
                .bind(&d_swears)
                .bind(&d_smsgs)
                .execute(&mut *tx)
                .await?;
            }

            // 4. Advance cursor atomically.
            sqlx::query(
                r#"
                UPDATE backfill_progress
                SET last_chat_id = $2,
                    last_message_id = $3,
                    processed_rows = $4,
                    completed = $5,
                    updated_at = NOW()
                WHERE task_name = $1
                "#,
            )
            .bind(BACKFILL_TASK_NAME)
            .bind(cursor_chat)
            .bind(cursor_msg)
            .bind(processed_total)
            .bind(is_last_page)
            .execute(&mut *tx)
            .await?;

            tx.commit().await?;
            Ok(())
        };
        let mut attempt = 0;
        while let Err(err) = persist_batch().await {
            if !wait_for_pg_retry(&err, &mut attempt).await {
                return Err(err);
            }
        }

        if is_last_page {
            info!(scanned = total_scanned, "profanity backfill completed");
            return Ok(total_scanned);
        }
        tokio::time::sleep(StdDuration::from_millis(50)).await;
    }
}

/// Helper used by tests or callers that already have first/last name fields.
pub fn display_name_or_id(first: Option<&str>, last: Option<&str>, user_id: i64) -> String {
    format_display_name(first, last, user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bayesian_smoothing_ranks_consistent_swearer_above_one_word_newcomer() {
        let chat_rate = 0.03; // 3% chat average
        let newcomer = bayesian_swear_score(2, 3, chat_rate); // 66.7% raw, tiny sample
        let regular = bayesian_swear_score(30, 300, chat_rate); // 10% raw, solid sample
        assert!(regular > newcomer);
        assert!((swear_percentage(5, 2) - 100.0).abs() < 1e-6);
        assert_eq!(profanity_tier_ru(0.0), "Святой чата");
        assert_eq!(profanity_tier_ru(0.3), "Интеллигент");
        assert_eq!(profanity_tier_ru(1.5), "Иногда проскакивает");
        assert_eq!(profanity_tier_ru(4.0), "Бывалый");
        assert_eq!(profanity_tier_ru(7.5), "Грузчик");
        assert_eq!(profanity_tier_ru(12.0), "Сапожник");
        assert_eq!(plural_mat(1), "мат");
        assert_eq!(plural_mat(2), "мата");
        assert_eq!(plural_mat(5), "матов");
        assert_eq!(plural_mat(11), "матов");
        assert_eq!(plural_word(1), "слово");
        assert_eq!(plural_word(3), "слова");
        assert_eq!(plural_word(12), "слов");
    }

    #[test]
    fn disambiguates_duplicate_quiz_names() {
        let labels =
            disambiguate_option_labels(&["Саша".to_owned(), "Петя".to_owned(), "Саша".to_owned()]);
        assert_eq!(labels, vec!["Саша (1)", "Петя", "Саша (2)"]);
    }
}
