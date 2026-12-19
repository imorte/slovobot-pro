//! Profanity leaderboard ("Рейтинг матершинников") database queries, fair Bayesian
//! ranking math, daily summary highlights, weekly quiz candidate selection, and
//! non-destructive resumable backfill from archived messages.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use sqlx::{FromRow, PgPool};
use tracing::{info, warn};

use crate::db::stats::StatsPeriod;
use crate::error::AppResult;
use crate::features::profanity::count_profanity;
use crate::features::text::extract_text_stats;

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
    pub rank_in_chat: Option<i64>,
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
    /// `(user_id, display_name, swear_count, swear_pct)`
    pub candidates: Vec<(i64, String, i64, f64)>,
    pub winner_index: usize,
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

    // Optional previous-period delta for 7d / 30d.
    let prev_chat_pct = match period {
        StatsPeriod::Days7 | StatsPeriod::Days30 => {
            let span_days = if period == StatsPeriod::Days7 { 7 } else { 30 };
            let prev_end = today - Duration::days(span_days);
            let prev_start = prev_end - Duration::days(span_days - 1);
            let (ps, pw): (i64, i64) = sqlx::query_as(
                r#"
                SELECT
                    COALESCE(SUM(swear_count), 0)::BIGINT,
                    COALESCE(SUM(word_count), 0)::BIGINT
                FROM user_chat_daily_stats
                WHERE chat_id = $1 AND day >= $2 AND day <= $3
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

    let rank_in_chat: Option<i64> = if r.swear_count > 0 {
        sqlx::query_scalar(
            r#"
            SELECT COUNT(*)::BIGINT + 1
            FROM user_chat_counters c
            LEFT JOIN users u ON u.user_id = c.user_id
            WHERE c.chat_id = $1
              AND c.swear_count > $2
              AND NOT COALESCE(u.is_bot, FALSE)
            "#,
        )
        .bind(chat_id)
        .bind(r.swear_count)
        .fetch_one(pool)
        .await
        .ok()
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
        rank_in_chat,
        clean_days,
    }))
}

pub async fn get_chat_daily_profanity_highlights(
    pool: &PgPool,
    chat_id: i64,
    day: NaiveDate,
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
        WHERE d.chat_id = $1 AND d.day = $2 AND NOT COALESCE(u.is_bot, FALSE)
        "#,
    )
    .bind(chat_id)
    .bind(day)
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
                .then_with(|| a.user_id.cmp(&b.user_id))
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
        .max_by(|a, b| a.tracked_words.cmp(&b.tracked_words))
        .map(|r| (r.display_name.clone(), r.tracked_words));

    Ok(Some(DailyProfanityHighlight {
        total_swears,
        total_words,
        top_swearer,
        cleanest,
    }))
}

/// Builds a weekly «Кто главный сапожник недели?» quiz candidate set from the last 7 days.
/// Returns `None` if fewer than 3 active participants or nobody swore this week.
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
    let winner = &board.rows[0];
    let candidates: Vec<(i64, String, i64, f64)> = board
        .rows
        .iter()
        .map(|r| {
            (
                r.user_id,
                r.display_name.clone(),
                r.swear_count,
                r.swear_pct,
            )
        })
        .collect();
    let explanation = format!(
        "{}: {} {} ({:.1}% слов) за последние 7 дней.",
        winner.display_name,
        winner.swear_count,
        plural_mat(winner.swear_count),
        winner.swear_pct
    );
    Ok(Some(WeeklyMatQuizData {
        candidates,
        winner_index: 0,
        winner_explanation: explanation,
    }))
}

#[derive(FromRow)]
struct BackfillMsgRow {
    chat_id: i64,
    message_id: i32,
    user_id: i64,
    text: String,
    created_at: DateTime<Utc>,
}

const BACKFILL_TASK_NAME: &str = "profanity_v1_11";
const BACKFILL_LOCK_KEY: i64 = 0x534C_4F56_4D41_5431;
const BACKFILL_PAGE_SIZE: i64 = 2000;

/// Resumable, non-destructive background backfill of `user_chat_daily_stats` and
/// `user_chat_counters.{swear_count, swear_msg_count, swear_tracked_words, max_swear_in_msg, last_swear_at}`
/// from existing archived group messages. Skips redacted and migrated-history rows.
pub async fn run_profanity_backfill_once(pool: &PgPool, min_word_len: usize) -> AppResult<u64> {
    let mut lock_conn = pool.acquire().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(BACKFILL_LOCK_KEY)
        .fetch_one(&mut *lock_conn)
        .await?;
    if !locked {
        return Ok(0);
    }

    let result = run_profanity_backfill_locked(pool, min_word_len).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(BACKFILL_LOCK_KEY)
        .execute(&mut *lock_conn)
        .await;
    result
}

async fn run_profanity_backfill_locked(pool: &PgPool, min_word_len: usize) -> AppResult<u64> {
    let existing: Option<(bool, i64, i32, Option<String>)> = sqlx::query_as(
        "SELECT done, cursor_chat_id, cursor_message_id, fingerprint FROM backfill_progress WHERE task = $1",
    )
    .bind(BACKFILL_TASK_NAME)
    .fetch_optional(pool)
    .await?;

    let (mut cursor_chat, mut cursor_msg, cutoff_ts) = match existing {
        Some((true, _, _, _)) => return Ok(0),
        Some((false, c_chat, c_msg, Some(fp))) => {
            let ts = DateTime::parse_from_rfc3339(&fp)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            (c_chat, c_msg, ts)
        }
        _ => {
            let now = Utc::now();
            sqlx::query(
                r#"
                INSERT INTO backfill_progress (task, cursor_chat_id, cursor_message_id, fingerprint, done, updated_at)
                VALUES ($1, -9223372036854775808, -2147483648, $2, FALSE, NOW())
                ON CONFLICT (task) DO UPDATE SET
                    fingerprint = COALESCE(backfill_progress.fingerprint, EXCLUDED.fingerprint),
                    updated_at = NOW()
                "#,
            )
            .bind(BACKFILL_TASK_NAME)
            .bind(now.to_rfc3339())
            .execute(pool)
            .await?;
            (i64::MIN, i32::MIN, now)
        }
    };

    let mut total_scanned = 0_u64;
    loop {
        let rows: Vec<BackfillMsgRow> = sqlx::query_as(
            r#"
            SELECT m.chat_id, m.message_id, m.user_id, m.text, m.created_at
            FROM messages m
            LEFT JOIN users u ON u.user_id = m.user_id
            WHERE (m.chat_id, m.message_id) > ($1, $2)
              AND m.chat_id < 0
              AND m.user_id IS NOT NULL
              AND m.forward_origin IS NULL
              AND m.text IS NOT NULL
              AND NOT m.migrated_history
              AND NOT m.text_redacted
              AND m.created_at < $3
              AND NOT COALESCE(u.is_bot, FALSE)
            ORDER BY m.chat_id ASC, m.message_id ASC
            LIMIT $4
            "#,
        )
        .bind(cursor_chat)
        .bind(cursor_msg)
        .bind(cutoff_ts)
        .bind(BACKFILL_PAGE_SIZE)
        .fetch_all(pool)
        .await?;

        if rows.is_empty() {
            sqlx::query(
                "UPDATE backfill_progress SET done = TRUE, updated_at = NOW() WHERE task = $1",
            )
            .bind(BACKFILL_TASK_NAME)
            .execute(pool)
            .await?;
            if total_scanned > 0 {
                info!(scanned = total_scanned, "profanity backfill completed");
            }
            return Ok(total_scanned);
        }

        let last = rows.last().expect("non-empty batch");
        cursor_chat = last.chat_id;
        cursor_msg = last.message_id;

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

        // Aggregate per (chat_id, user_id, day) and per (chat_id, user_id) in memory before upserting.
        let mut daily: std::collections::BTreeMap<(i64, i64, NaiveDate), DailyAgg> =
            std::collections::BTreeMap::new();
        let mut totals: std::collections::BTreeMap<(i64, i64), TotalAgg> =
            std::collections::BTreeMap::new();

        for row in &rows {
            total_scanned += 1;
            let trimmed = row.text.trim_start();
            if trimmed.starts_with('/') {
                continue;
            }
            let (_, word_count, _, _, is_cmd) = extract_text_stats(Some(&row.text), min_word_len);
            if is_cmd {
                continue;
            }
            let swears = i64::from(count_profanity(&row.text, &[]));
            let tracked = word_count.max(swears);
            if tracked == 0 && swears == 0 {
                continue;
            }
            let swear_msg = i64::from(swears > 0);
            let day = row.created_at.date_naive();

            let d_entry = daily.entry((row.chat_id, row.user_id, day)).or_default();
            d_entry.msgs += 1;
            d_entry.words += tracked as i32;
            d_entry.swears += swears as i32;
            d_entry.swear_msgs += swear_msg as i32;

            let t_entry = totals.entry((row.chat_id, row.user_id)).or_default();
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

        let mut tx = pool.begin().await?;
        for ((cid, uid, day), agg) in daily {
            sqlx::query(
                r#"
                INSERT INTO user_chat_daily_stats (chat_id, user_id, day, msg_count, word_count, swear_count, swear_msg_count)
                VALUES ($1, $2, $3, $4, $5, $6, $7)
                ON CONFLICT (chat_id, user_id, day) DO UPDATE SET
                    msg_count = user_chat_daily_stats.msg_count + EXCLUDED.msg_count,
                    word_count = user_chat_daily_stats.word_count + EXCLUDED.word_count,
                    swear_count = user_chat_daily_stats.swear_count + EXCLUDED.swear_count,
                    swear_msg_count = user_chat_daily_stats.swear_msg_count + EXCLUDED.swear_msg_count
                "#,
            )
            .bind(cid)
            .bind(uid)
            .bind(day)
            .bind(agg.msgs)
            .bind(agg.words)
            .bind(agg.swears)
            .bind(agg.swear_msgs)
            .execute(&mut *tx)
            .await?;
        }
        for ((cid, uid), agg) in totals {
            sqlx::query(
                r#"
                UPDATE user_chat_counters
                SET swear_count = swear_count + $3,
                    swear_msg_count = swear_msg_count + $4,
                    swear_tracked_words = swear_tracked_words + $5,
                    max_swear_in_msg = GREATEST(max_swear_in_msg, $6),
                    last_swear_at = CASE
                        WHEN $7::TIMESTAMPTZ IS NULL THEN last_swear_at
                        WHEN last_swear_at IS NULL THEN $7
                        ELSE GREATEST(last_swear_at, $7)
                    END
                WHERE chat_id = $1 AND user_id = $2
                "#,
            )
            .bind(cid)
            .bind(uid)
            .bind(agg.swears)
            .bind(agg.swear_msgs)
            .bind(agg.tracked_words)
            .bind(agg.max_swear)
            .bind(agg.last_swear_at)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE backfill_progress SET cursor_chat_id = $2, cursor_message_id = $3, updated_at = NOW() WHERE task = $1",
        )
        .bind(BACKFILL_TASK_NAME)
        .bind(cursor_chat)
        .bind(cursor_msg)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        if rows.len() < BACKFILL_PAGE_SIZE as usize {
            sqlx::query(
                "UPDATE backfill_progress SET done = TRUE, updated_at = NOW() WHERE task = $1",
            )
            .bind(BACKFILL_TASK_NAME)
            .execute(pool)
            .await?;
            info!(scanned = total_scanned, "profanity backfill completed");
            return Ok(total_scanned);
        }
        tokio::task::yield_now().await;
    }
}

/// Helper used by tests or callers that already have first/last name fields.
pub fn display_name_or_id(first: Option<&str>, last: Option<&str>, user_id: i64) -> String {
    format_display_name(first, last, user_id)
}

pub async fn mark_weekly_mat_quiz_posted(pool: &PgPool, chat_id: i64, week_key: &str) {
    if let Err(err) =
        sqlx::query("UPDATE chats SET mat_weekly_quiz_last_week = $2 WHERE chat_id = $1")
            .bind(chat_id)
            .bind(week_key)
            .execute(pool)
            .await
    {
        warn!(chat_id, error = %err, "failed updating mat_weekly_quiz_last_week");
    }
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
    }
}
