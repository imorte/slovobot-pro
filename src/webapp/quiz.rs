use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::{DateTime, NaiveDate, Utc};
use rand::seq::SliceRandom;
use rand::{RngExt, SeedableRng};
use serde::{Deserialize, Serialize};
use serde_json::json;
use teloxide::payloads::SavePreparedInlineMessageSetters;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardMarkup, InlineQueryResult, InlineQueryResultArticle,
    InputMessageContent, InputMessageContentText, ParseMode, UserId,
};
use tracing::warn;

use crate::features::text::escape_html;
use crate::render::{
    QuoteBackdrop, QuoteBubbleInput, QuoteBubbleStyle, QuoteMediaKind, QuoteOutputFormat,
    QuoteRenderJob,
};
use crate::webapp::auth::{LaunchTab, hmac_sha256};
use crate::webapp::build_direct_link;
use crate::webapp::middleware::{
    ApiError, VerifiedWebAppUser, WebAppRuntime, api_error, require_quiz_module,
    verify_chat_admin_fresh, verify_chat_member,
};

const DAILY_QUESTIONS: usize = 5;
const PARTY_QUESTIONS: usize = 10;
const PARTY_LIVES: i16 = 3;
const BASE_POINTS: i32 = 100;
const MAX_SPEED_BONUS: i32 = 50;
const STREAK_BONUS: i32 = 20;
const HINT_PENALTY: i32 = 35;

pub fn quiz_routes() -> axum::Router<Arc<WebAppRuntime>> {
    axum::Router::new()
        .route("/api/v1/quiz/start", post(start_handler))
        .route("/api/v1/quiz/card/{session_id}/{index}", get(card_handler))
        .route("/api/v1/quiz/hint", post(hint_handler))
        .route("/api/v1/quiz/answer", post(answer_handler))
        .route("/api/v1/quiz/share", post(share_handler))
        .route("/api/v1/quiz/leaderboard", get(leaderboard_handler))
        .route("/api/v1/quiz/optout", post(optout_handler))
        .route("/api/v1/quiz/settings", post(settings_handler))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredQuizQuestion {
    pub message_id: i32,
    pub tier: u8,
    pub correct_user_id: i64,
    pub option_user_ids: Vec<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAnswer {
    index: usize,
    correct: bool,
    chosen_user_id: i64,
    points: i32,
    elapsed_ms: i64,
    #[serde(default)]
    hint_used: bool,
}

#[derive(Debug, sqlx::FromRow)]
struct CandidateRow {
    message_id: i32,
    user_id: i64,
    text: String,
    first_name: Option<String>,
    username: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct EligibleUserRow {
    user_id: i64,
    display_name: String,
}

#[derive(Debug, sqlx::FromRow)]
#[allow(dead_code)]
struct SessionRow {
    id: i64,
    chat_id: i64,
    user_id: i64,
    mode: String,
    round_date: Option<NaiveDate>,
    questions_json: serde_json::Value,
    current_index: i16,
    question_served_at: DateTime<Utc>,
    answers_json: serde_json::Value,
    score: i32,
    streak: i16,
    lives: i16,
    used_hints: i16,
    hinted_question_index: Option<i16>,
    finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, sqlx::FromRow)]
struct ChatQuizFlags {
    archive_texts: bool,
    #[cfg_attr(not(feature = "challenges"), allow(dead_code))]
    quiz_profanity_filter: bool,
}

#[derive(Debug, Deserialize)]
struct StartRequest {
    chat_id: i64,
    #[serde(default = "default_mode")]
    mode: String,
}

fn default_mode() -> String {
    "daily".to_owned()
}

#[derive(Debug, Deserialize)]
struct SessionOnlyRequest {
    session_id: i64,
}

#[derive(Debug, Deserialize)]
struct HintRequest {
    session_id: i64,
    question_index: usize,
}

#[derive(Debug, Deserialize)]
struct AnswerRequest {
    session_id: i64,
    question_index: usize,
    option_id: String,
}

#[derive(Debug, Deserialize)]
struct LeaderboardQuery {
    chat_id: i64,
    #[serde(default)]
    period: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OptOutRequest {
    chat_id: i64,
    opted_out: bool,
}

#[derive(Debug, Deserialize)]
struct QuizSettingsRequest {
    chat_id: i64,
    quiz_profanity_filter: bool,
}

fn valid_mode(mode: &str) -> bool {
    matches!(
        mode,
        "daily" | "party_all" | "party_gold" | "party_fresh" | "party_old"
    )
}

fn contains_pii_or_link(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("t.me/")
        || lower.contains("www.")
    {
        return true;
    }
    // Basic email check
    if text.split_whitespace().any(|tok| {
        let Some((l, r)) = tok.split_once('@') else {
            return false;
        };
        !l.is_empty() && r.contains('.') && r.len() >= 4
    }) {
        return true;
    }
    // Phone/card digit run check (>= 10 digits)
    let mut digits = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
            if digits >= 10 {
                return true;
            }
        } else if !matches!(ch, ' ' | '-' | '(' | ')' | '+') {
            digits = 0;
        }
    }
    false
}

fn mentions_self(text: &str, first_name: Option<&str>, username: Option<&str>) -> bool {
    let lower = text.to_lowercase();
    if let Some(un) = username.map(str::trim).filter(|s| s.len() >= 3)
        && lower.contains(&format!("@{}", un.to_lowercase()))
    {
        return true;
    }
    if let Some(name) = first_name.map(str::trim).filter(|s| s.chars().count() >= 4)
        && lower.contains(&name.to_lowercase())
    {
        return true;
    }
    false
}

fn mask_mentions_for_card(text: &str) -> String {
    text.split_whitespace()
        .map(|word| {
            if word.starts_with('@') && word.len() > 2 {
                "@..."
            } else {
                word
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn user_initials(name: &str) -> String {
    let mut chars = name
        .split_whitespace()
        .filter_map(|part| part.chars().next())
        .take(2)
        .collect::<String>();
    if chars.is_empty() {
        chars.push('?');
    }
    chars.to_uppercase()
}

fn color_index_for_user(user_id: i64) -> u8 {
    (user_id.unsigned_abs() % 7) as u8
}

fn supergroup_message_link(chat_id: i64, message_id: i32) -> Option<String> {
    let raw = chat_id.to_string();
    let internal = raw.strip_prefix("-100")?;
    Some(format!("https://t.me/c/{internal}/{message_id}"))
}

async fn chat_local_date(pool: &sqlx::PgPool, chat_id: i64) -> Result<NaiveDate, ApiError> {
    sqlx::query_scalar(
        r#"
        SELECT (NOW() AT TIME ZONE COALESCE(
            (SELECT p.name
             FROM daily_game_settings d
             JOIN pg_timezone_names p ON p.name = d.timezone
             WHERE d.chat_id = $1),
            'Europe/Moscow'
        ))::DATE
        "#,
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось определить локальную дату чата.",
        )
    })
}

async fn load_user_names(pool: &sqlx::PgPool, user_ids: &[i64]) -> HashMap<i64, String> {
    if user_ids.is_empty() {
        return HashMap::new();
    }
    let rows: Vec<EligibleUserRow> = sqlx::query_as(
        r#"
        SELECT
            user_id,
            COALESCE(NULLIF(TRIM(CONCAT_WS(' ', first_name, last_name)), ''), '@' || username, 'Участник') AS display_name
        FROM users
        WHERE user_id = ANY($1)
        "#,
    )
    .bind(user_ids)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    rows.into_iter()
        .map(|r| (r.user_id, r.display_name))
        .collect()
}

fn format_question_payload(
    session_id: i64,
    index: usize,
    total: usize,
    q: &StoredQuizQuestion,
    names: &HashMap<i64, String>,
) -> serde_json::Value {
    let options = q
        .option_user_ids
        .iter()
        .enumerate()
        .map(|(i, uid)| {
            let name = names
                .get(uid)
                .cloned()
                .unwrap_or_else(|| "Участник".to_owned());
            json!({
                "id": format!("opt_{i}"),
                "name": name,
                "initials": user_initials(&name),
                "color_idx": color_index_for_user(*uid),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "question_index": index,
        "total_questions": total,
        "tier": q.tier,
        "card_url": format!("/api/v1/quiz/card/{session_id}/{index}"),
        "options": options,
    })
}

async fn build_questions(
    pool: &sqlx::PgPool,
    chat_id: i64,
    mode: &str,
    count: usize,
    seed: [u8; 32],
) -> Result<Vec<StoredQuizQuestion>, ApiError> {
    let flags: ChatQuizFlags =
        sqlx::query_as("SELECT archive_texts, quiz_profanity_filter FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_optional(pool)
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
            .unwrap_or(ChatQuizFlags {
                archive_texts: false,
                quiz_profanity_filter: false,
            });

    // Eligible active authors (excluding bots and opted-out users)
    let eligible_users: Vec<EligibleUserRow> = sqlx::query_as(
        r#"
        SELECT
            u.user_id,
            COALESCE(NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''), '@' || u.username, 'Участник') AS display_name
        FROM user_chat_counters c
        JOIN users u ON u.user_id = c.user_id
        WHERE c.chat_id = $1
          AND NOT u.is_bot
          AND NOT EXISTS (
              SELECT 1 FROM quote_game_opt_out o
              WHERE o.chat_id = $1 AND o.user_id = u.user_id
          )
        ORDER BY c.msg_count DESC
        LIMIT 60
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    if eligible_users.len() < 4 {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_enough_players",
            "Для игры нужно минимум 4 активных участника в чате.",
        ));
    }

    let mut raw_candidates: Vec<(u8, CandidateRow)> = Vec::new();

    // Tier 1 (Gold Pool): messages immortalized in chat stickerpacks (works EVEN WHEN archive_texts = FALSE).
    let gold: Vec<CandidateRow> = sqlx::query_as(
        r#"
        SELECT DISTINCT ON (m.message_id)
            m.message_id, m.user_id, m.text, u.first_name, u.username
        FROM sticker_pack_items spi
        JOIN sticker_packs sp ON sp.id = spi.pack_id
        JOIN messages m ON m.chat_id = sp.chat_id AND m.message_id = spi.source_message_id
        JOIN users u ON u.user_id = m.user_id
        WHERE sp.chat_id = $1
          AND m.text IS NOT NULL
          AND m.text_redacted = FALSE
          AND m.user_id IS NOT NULL
          AND NOT u.is_bot
          AND char_length(m.text) BETWEEN 12 AND 260
          AND NOT EXISTS (
              SELECT 1 FROM quote_game_opt_out o
              WHERE o.chat_id = $1 AND o.user_id = m.user_id
          )
        ORDER BY m.message_id DESC
        LIMIT 80
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    for row in gold {
        raw_candidates.push((1, row));
    }

    // Tier 2 & Tier 3 require archive_texts = TRUE (and not party_gold-only mode)
    if flags.archive_texts && mode != "party_gold" {
        // Tier 2 (Silver): messages with positive reputation
        let silver: Vec<CandidateRow> = sqlx::query_as(
            r#"
            SELECT m.message_id, m.user_id, m.text, u.first_name, u.username
            FROM messages m
            JOIN users u ON u.user_id = m.user_id
            JOIN (
                SELECT message_id, SUM(delta) AS score
                FROM rep_ledger
                WHERE chat_id = $1 AND message_id IS NOT NULL
                GROUP BY message_id
                HAVING SUM(delta) > 0
                ORDER BY SUM(delta) DESC
                LIMIT 100
            ) r ON r.message_id = m.message_id
            WHERE m.chat_id = $1
              AND m.text IS NOT NULL
              AND m.text_redacted = FALSE
              AND m.forward_origin IS NULL
              AND m.sender_chat_id IS NULL
              AND m.user_id IS NOT NULL
              AND NOT u.is_bot
              AND char_length(m.text) BETWEEN 20 AND 260
              AND LEFT(LTRIM(m.text), 1) <> '/'
              AND NOT EXISTS (
                  SELECT 1 FROM quote_game_opt_out o
                  WHERE o.chat_id = $1 AND o.user_id = m.user_id
              )
            LIMIT 80
            "#,
        )
        .bind(chat_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for row in silver {
            raw_candidates.push((2, row));
        }

        // Tier 3 (Bronze): archived messages filtered by epoch mode
        let bronze_sql = match mode {
            "party_fresh" => {
                r#"
                SELECT m.message_id, m.user_id, m.text, u.first_name, u.username
                FROM messages m
                JOIN users u ON u.user_id = m.user_id
                WHERE m.chat_id = $1
                  AND m.text IS NOT NULL
                  AND m.text_redacted = FALSE
                  AND m.forward_origin IS NULL
                  AND m.sender_chat_id IS NULL
                  AND m.user_id IS NOT NULL
                  AND NOT u.is_bot
                  AND m.created_at >= NOW() - INTERVAL '30 days'
                  AND char_length(m.text) BETWEEN 20 AND 260
                  AND LEFT(LTRIM(m.text), 1) <> '/'
                  AND NOT EXISTS (
                      SELECT 1 FROM quote_game_opt_out o
                      WHERE o.chat_id = $1 AND o.user_id = m.user_id
                  )
                ORDER BY m.created_at DESC
                LIMIT 200
                "#
            }
            "party_old" => {
                r#"
                SELECT m.message_id, m.user_id, m.text, u.first_name, u.username
                FROM messages m
                JOIN users u ON u.user_id = m.user_id
                WHERE m.chat_id = $1
                  AND m.text IS NOT NULL
                  AND m.text_redacted = FALSE
                  AND m.forward_origin IS NULL
                  AND m.sender_chat_id IS NULL
                  AND m.user_id IS NOT NULL
                  AND NOT u.is_bot
                  AND m.created_at <= NOW() - INTERVAL '90 days'
                  AND char_length(m.text) BETWEEN 20 AND 260
                  AND LEFT(LTRIM(m.text), 1) <> '/'
                  AND NOT EXISTS (
                      SELECT 1 FROM quote_game_opt_out o
                      WHERE o.chat_id = $1 AND o.user_id = m.user_id
                  )
                ORDER BY m.created_at ASC
                LIMIT 200
                "#
            }
            _ => {
                r#"
                SELECT m.message_id, m.user_id, m.text, u.first_name, u.username
                FROM messages m
                JOIN users u ON u.user_id = m.user_id
                WHERE m.chat_id = $1
                  AND m.text IS NOT NULL
                  AND m.text_redacted = FALSE
                  AND m.forward_origin IS NULL
                  AND m.sender_chat_id IS NULL
                  AND m.user_id IS NOT NULL
                  AND NOT u.is_bot
                  AND char_length(m.text) BETWEEN 20 AND 260
                  AND LEFT(LTRIM(m.text), 1) <> '/'
                  AND NOT EXISTS (
                      SELECT 1 FROM quote_game_opt_out o
                      WHERE o.chat_id = $1 AND o.user_id = m.user_id
                  )
                ORDER BY m.created_at DESC
                LIMIT 250
                "#
            }
        };

        let bronze: Vec<CandidateRow> = sqlx::query_as(bronze_sql)
            .bind(chat_id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
        for row in bronze {
            raw_candidates.push((3, row));
        }
    }

    // In Party modes, exclude today's Daily round message IDs so Party never spoils Daily.
    let mut daily_excluded_ids: HashSet<i32> = HashSet::new();
    if mode != "daily"
        && let Ok(today) = chat_local_date(pool, chat_id).await
        && let Ok(Some(round_json)) = sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT questions_json FROM quote_game_daily_rounds WHERE chat_id = $1 AND round_date = $2",
        )
        .bind(chat_id)
        .bind(today)
        .fetch_optional(pool)
        .await
        && let Ok(dqs) = serde_json::from_value::<Vec<StoredQuizQuestion>>(round_json)
    {
        for dq in dqs {
            daily_excluded_ids.insert(dq.message_id);
        }
    }

    // Deduplicate & apply quality/privacy/profanity filters
    let mut seen_msgs = HashSet::new();
    let mut filtered: Vec<(u8, CandidateRow)> = Vec::new();
    for (tier, row) in raw_candidates {
        if daily_excluded_ids.contains(&row.message_id) || !seen_msgs.insert(row.message_id) {
            continue;
        }
        let trimmed = row.text.trim();
        if trimmed.split_whitespace().count() < 3 {
            continue;
        }
        if contains_pii_or_link(trimmed) {
            continue;
        }
        if mentions_self(trimmed, row.first_name.as_deref(), row.username.as_deref()) {
            continue;
        }
        #[cfg(feature = "challenges")]
        if flags.quiz_profanity_filter
            && crate::features::profanity::contains_profanity(trimmed, &[])
        {
            continue;
        }
        filtered.push((tier, row));
    }

    if filtered.len() < DAILY_QUESTIONS {
        let msg = if !flags.archive_texts {
            "Архив текстов в чате выключен, а в стикерпаке пока меньше 5 цитат. Добавьте цитаты через /q или включите архив в /settings."
        } else {
            "В этом режиме пока меньше 5 подходящих цитат. Накопите еще немного сообщений в чате."
        };
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_enough_quotes",
            msg,
        ));
    }

    let mut rng = rand::rngs::StdRng::from_seed(seed);
    let mut tier1: Vec<_> = filtered.iter().filter(|(t, _)| *t == 1).collect();
    let mut tier2: Vec<_> = filtered.iter().filter(|(t, _)| *t == 2).collect();
    let mut tier3: Vec<_> = filtered.iter().filter(|(t, _)| *t == 3).collect();
    tier1.shuffle(&mut rng);
    tier2.shuffle(&mut rng);
    tier3.shuffle(&mut rng);

    // Weighted interleave across tiers so Gold does not starve Silver/Bronze.
    let mut ordered: Vec<&(u8, CandidateRow)> = Vec::with_capacity(filtered.len());
    let (mut i1, mut i2, mut i3) = (0usize, 0usize, 0usize);
    while i1 < tier1.len() || i2 < tier2.len() || i3 < tier3.len() {
        for _ in 0..2 {
            if i1 < tier1.len() {
                ordered.push(tier1[i1]);
                i1 += 1;
            }
        }
        if i2 < tier2.len() {
            ordered.push(tier2[i2]);
            i2 += 1;
        }
        if i3 < tier3.len() {
            ordered.push(tier3[i3]);
            i3 += 1;
        }
    }

    let mut chosen = Vec::with_capacity(count);
    let mut chosen_ids = HashSet::new();
    let mut author_counts: HashMap<i64, usize> = HashMap::new();
    // Pass 1: enforce max 2 quotes per author; Pass 2: relax cap if pool is small.
    for relax_cap in [false, true] {
        for (tier, row) in &ordered {
            if chosen.len() >= count {
                break;
            }
            if chosen_ids.contains(&row.message_id) {
                continue;
            }
            let ac = author_counts.entry(row.user_id).or_insert(0);
            if !relax_cap && *ac >= 2 {
                continue;
            }
            *ac += 1;
            chosen_ids.insert(row.message_id);

            let mut distractors: Vec<i64> = eligible_users
                .iter()
                .map(|u| u.user_id)
                .filter(|&uid| uid != row.user_id)
                .collect();
            distractors.shuffle(&mut rng);
            distractors.truncate(3);
            let mut options = vec![row.user_id];
            options.extend(distractors);
            options.shuffle(&mut rng);

            chosen.push(StoredQuizQuestion {
                message_id: row.message_id,
                tier: *tier,
                correct_user_id: row.user_id,
                option_user_ids: options,
            });
        }
    }

    if chosen.len() < DAILY_QUESTIONS {
        return Err(api_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "not_enough_quotes",
            "Не удалось собрать раунд из цитат чата.",
        ));
    }
    Ok(chosen)
}

async fn start_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<StartRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !valid_mode(&req.mode) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_mode",
            "Неизвестный режим игры.",
        ));
    }
    verify_chat_member(&rt, req.chat_id, user.user.id).await?;
    require_quiz_module(&rt, req.chat_id).await?;
    let pool = rt.state.db.pool();

    let session: SessionRow = if req.mode == "daily" {
        let round_date = chat_local_date(pool, req.chat_id).await?;

        // Check existing daily session for this user & day
        let existing: Option<SessionRow> = sqlx::query_as(
            r#"
            SELECT id, chat_id, user_id, mode, round_date, questions_json, current_index,
                   question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
            FROM quote_game_sessions
            WHERE chat_id = $1 AND user_id = $2 AND mode = 'daily' AND round_date = $3
            "#,
        )
        .bind(req.chat_id)
        .bind(user.user.id)
        .bind(round_date)
        .fetch_optional(pool)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

        if let Some(sess) = existing {
            sess
        } else {
            // Load or lazily create today's shared daily round
            let round_json: Option<serde_json::Value> = sqlx::query_scalar(
                "SELECT questions_json FROM quote_game_daily_rounds WHERE chat_id = $1 AND round_date = $2",
            )
            .bind(req.chat_id)
            .bind(round_date)
            .fetch_optional(pool)
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

            let questions_val = if let Some(v) = round_json {
                v
            } else {
                let seed = hmac_sha256(
                    &rt.signing_secret,
                    format!("daily:{}:{round_date}:v1", req.chat_id).as_bytes(),
                );
                let qs = build_questions(pool, req.chat_id, "daily", DAILY_QUESTIONS, seed).await?;
                let val = serde_json::to_value(&qs).unwrap_or_else(|_| json!([]));
                sqlx::query(
                    r#"
                    INSERT INTO quote_game_daily_rounds (chat_id, round_date, seed_version, questions_json)
                    VALUES ($1, $2, 1, $3)
                    ON CONFLICT (chat_id, round_date) DO NOTHING
                    "#,
                )
                .bind(req.chat_id)
                .bind(round_date)
                .bind(&val)
                .execute(pool)
                .await
                .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
                // Re-read authoritative row in case of race (fail-closed on DB error).
                sqlx::query_scalar(
                    "SELECT questions_json FROM quote_game_daily_rounds WHERE chat_id = $1 AND round_date = $2",
                )
                .bind(req.chat_id)
                .bind(round_date)
                .fetch_one(pool)
                .await
                .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
            };

            sqlx::query_as(
                r#"
                INSERT INTO quote_game_sessions (chat_id, user_id, mode, round_date, questions_json, lives)
                VALUES ($1, $2, 'daily', $3, $4, 99)
                ON CONFLICT (chat_id, user_id, round_date) WHERE mode = 'daily' AND round_date IS NOT NULL
                DO UPDATE SET question_served_at = quote_game_sessions.question_served_at
                RETURNING id, chat_id, user_id, mode, round_date, questions_json, current_index,
                          question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
                "#,
            )
            .bind(req.chat_id)
            .bind(user.user.id)
            .bind(round_date)
            .bind(&questions_val)
            .fetch_one(pool)
            .await
            .map_err(|err| {
                warn!(error = %err, "failed creating daily quiz session");
                api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Не удалось создать раунд.")
            })?
        }
    } else {
        // Fresh Party session
        let mut seed = [0u8; 32];
        rand::rng().fill(&mut seed);
        let qs = build_questions(pool, req.chat_id, &req.mode, PARTY_QUESTIONS, seed).await?;
        let val = serde_json::to_value(&qs).unwrap_or_else(|_| json!([]));
        sqlx::query_as(
            r#"
            INSERT INTO quote_game_sessions (chat_id, user_id, mode, round_date, questions_json, lives)
            VALUES ($1, $2, $3, NULL, $4, $5)
            RETURNING id, chat_id, user_id, mode, round_date, questions_json, current_index,
                      question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
            "#,
        )
        .bind(req.chat_id)
        .bind(user.user.id)
        .bind(&req.mode)
        .bind(&val)
        .bind(PARTY_LIVES)
        .fetch_one(pool)
        .await
        .map_err(|err| {
            warn!(error = %err, "failed creating party quiz session");
            api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Не удалось создать игру.")
        })?
    };

    let questions: Vec<StoredQuizQuestion> =
        serde_json::from_value(session.questions_json.clone()).unwrap_or_default();
    let answers: Vec<StoredAnswer> =
        serde_json::from_value(session.answers_json.clone()).unwrap_or_default();
    let result_grid: String = answers
        .iter()
        .map(|a| if a.correct { '🟩' } else { '🟥' })
        .collect();
    let finished =
        session.finished_at.is_some() || (session.current_index as usize) >= questions.len();

    if finished {
        return Ok(Json(json!({
            "session_id": session.id,
            "mode": session.mode,
            "finished": true,
            "question_index": questions.len(),
            "total_questions": questions.len(),
            "score": session.score,
            "streak": session.streak,
            "lives": session.lives,
            "result_grid": result_grid,
        })));
    }

    let idx = session.current_index as usize;
    let q = &questions[idx];
    let names = load_user_names(pool, &q.option_user_ids).await;
    let mut payload = format_question_payload(session.id, idx, questions.len(), q, &names);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("session_id".to_owned(), json!(session.id));
        obj.insert("mode".to_owned(), json!(session.mode));
        obj.insert("finished".to_owned(), json!(false));
        obj.insert("score".to_owned(), json!(session.score));
        obj.insert("streak".to_owned(), json!(session.streak));
        obj.insert("lives".to_owned(), json!(session.lives));
        obj.insert("result_grid".to_owned(), json!(result_grid));
        obj.insert("hint_used".to_owned(), json!(false));
    }
    Ok(Json(payload))
}

async fn card_handler(
    user: VerifiedWebAppUser,
    Path((session_id, index)): Path<(i64, usize)>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Response, ApiError> {
    let pool = rt.state.db.pool();
    let session: SessionRow = sqlx::query_as(
        r#"
        SELECT id, chat_id, user_id, mode, round_date, questions_json, current_index,
               question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
        FROM quote_game_sessions
        WHERE id = $1 AND user_id = $2
        "#,
    )
    .bind(session_id)
    .bind(user.user.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
    .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Сессия не найдена."))?;

    verify_chat_member(&rt, session.chat_id, user.user.id).await?;
    require_quiz_module(&rt, session.chat_id).await?;
    if index > session.current_index as usize {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "future_question",
            "Этот вопрос еще не открыт.",
        ));
    }

    let questions: Vec<StoredQuizQuestion> =
        serde_json::from_value(session.questions_json).unwrap_or_default();
    let Some(q) = questions.get(index) else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "Вопрос не найден.",
        ));
    };

    // Revalidate opt-out and redaction at render time so opt-out takes effect immediately.
    let author_opted_out: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(session.chat_id)
    .bind(q.correct_user_id)
    .fetch_one(pool)
    .await
    .unwrap_or(false);

    let text: Option<String> = if author_opted_out {
        None
    } else {
        sqlx::query_scalar(
            "SELECT text FROM messages WHERE chat_id = $1 AND message_id = $2 AND text_redacted = FALSE",
        )
        .bind(session.chat_id)
        .bind(q.message_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
    };

    let display_text = text
        .map(|t| mask_mentions_for_card(t.trim()))
        .filter(|t| !t.is_empty() && !contains_pii_or_link(t))
        .unwrap_or_else(|| "Цитата скрыта автором.".to_owned());

    // Start the server question timer when the card for current_index is delivered.
    if index == session.current_index as usize {
        let _ = sqlx::query(
            "UPDATE quote_game_sessions SET question_served_at = NOW() WHERE id = $1 AND current_index = $2",
        )
        .bind(session.id)
        .bind(session.current_index)
        .execute(pool)
        .await;
    }

    let job = QuoteRenderJob {
        messages: vec![QuoteBubbleInput {
            sender_id: 0,
            sender_name: "Кто это сказал?".to_owned(),
            emoji_status: None,
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            text: display_text,
            entities: Vec::new(),
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            media_kind: QuoteMediaKind::Photo,
            album_media: Vec::new(),
            special: None,
            custom_emojis: HashMap::new(),
        }],
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::BackdropPhoto {
            backdrop: QuoteBackdrop::Aurora,
        },
        show_role_badge: false,
        show_topic_badge: false,
        smart_crop: false,
        twemoji_map: HashMap::new(),
    };

    let rendered = {
        let Ok(_permit) = rt.state.renderer.try_admit() else {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "renderer_busy",
                "Рендерер занят, попробуйте через секунду.",
            ));
        };
        rt.state.renderer.render(job).await.map_err(|err| {
            warn!(error = %err, "quiz card render failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "render_error",
                "Не удалось отрендерить карточку вопроса.",
            )
        })?
    };

    let mut resp = (StatusCode::OK, rendered.bytes).into_response();
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
    resp.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    Ok(resp)
}

async fn hint_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<HintRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let pool = rt.state.db.pool();
    let chat_id: i64 = sqlx::query_scalar(
        "SELECT chat_id FROM quote_game_sessions WHERE id = $1 AND user_id = $2",
    )
    .bind(req.session_id)
    .bind(user.user.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
    .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Сессия не найдена."))?;

    verify_chat_member(&rt, chat_id, user.user.id).await?;
    require_quiz_module(&rt, chat_id).await?;

    let mut tx = pool
        .begin()
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    let session: SessionRow = sqlx::query_as(
        r#"
        SELECT id, chat_id, user_id, mode, round_date, questions_json, current_index,
               question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
        FROM quote_game_sessions
        WHERE id = $1 AND user_id = $2
        FOR UPDATE
        "#,
    )
    .bind(req.session_id)
    .bind(user.user.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
    .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Сессия не найдена."))?;

    if session.finished_at.is_some() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "session_finished",
            "Раунд уже завершен.",
        ));
    }
    let idx = session.current_index as usize;
    if req.question_index != idx {
        return Err(api_error(
            StatusCode::CONFLICT,
            "stale_question",
            "Этот вопрос уже сменился. Обновите экран.",
        ));
    }

    let questions: Vec<StoredQuizQuestion> =
        serde_json::from_value(session.questions_json).unwrap_or_default();
    let Some(q) = questions.get(idx) else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "session_finished",
            "Вопросы закончились.",
        ));
    };

    let mut wrong_ids: Vec<String> = q
        .option_user_ids
        .iter()
        .enumerate()
        .filter(|(_, uid)| **uid != q.correct_user_id)
        .map(|(i, _)| format!("opt_{i}"))
        .collect();
    let seed = hmac_sha256(
        &rt.signing_secret,
        format!("hint:{}:{idx}", session.id).as_bytes(),
    );
    let mut rng = rand::rngs::StdRng::from_seed(seed);
    wrong_ids.shuffle(&mut rng);
    wrong_ids.truncate(2);

    if session.hinted_question_index != Some(idx as i16) {
        sqlx::query(
            "UPDATE quote_game_sessions SET hinted_question_index = $2, used_hints = used_hints + 1 WHERE id = $1",
        )
        .bind(session.id)
        .bind(idx as i16)
        .execute(&mut *tx)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    }
    tx.commit()
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    Ok(Json(json!({
        "eliminated_option_ids": wrong_ids,
        "score": session.score,
    })))
}

async fn answer_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<AnswerRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let pool = rt.state.db.pool();
    let chat_id: i64 = sqlx::query_scalar(
        "SELECT chat_id FROM quote_game_sessions WHERE id = $1 AND user_id = $2",
    )
    .bind(req.session_id)
    .bind(user.user.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
    .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Сессия не найдена."))?;

    verify_chat_member(&rt, chat_id, user.user.id).await?;
    require_quiz_module(&rt, chat_id).await?;

    let mut tx = pool
        .begin()
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    let session: SessionRow = sqlx::query_as(
        r#"
        SELECT id, chat_id, user_id, mode, round_date, questions_json, current_index,
               question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
        FROM quote_game_sessions
        WHERE id = $1 AND user_id = $2
        FOR UPDATE
        "#,
    )
    .bind(req.session_id)
    .bind(user.user.id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
    .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Сессия не найдена."))?;

    if session.finished_at.is_some() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "session_finished",
            "Этот раунд уже завершен.",
        ));
    }

    let idx = session.current_index as usize;
    if req.question_index != idx {
        return Err(api_error(
            StatusCode::CONFLICT,
            "stale_question",
            "Ответ уже принят для этого вопроса.",
        ));
    }

    let questions: Vec<StoredQuizQuestion> =
        serde_json::from_value(session.questions_json).unwrap_or_default();
    let Some(q) = questions.get(idx) else {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "session_finished",
            "Вопросы закончились.",
        ));
    };

    let opt_idx: usize = req
        .option_id
        .strip_prefix("opt_")
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "bad_option",
                "Неверный вариант ответа.",
            )
        })?;
    let &chosen_uid = q.option_user_ids.get(opt_idx).ok_or_else(|| {
        api_error(
            StatusCode::BAD_REQUEST,
            "bad_option",
            "Неверный вариант ответа.",
        )
    })?;

    let elapsed_ms = (Utc::now() - session.question_served_at)
        .num_milliseconds()
        .max(0);
    let hint_used = session.hinted_question_index == Some(idx as i16);
    let correct = chosen_uid == q.correct_user_id;
    let mut new_streak = if correct { session.streak + 1 } else { 0 };
    let mut points_earned = 0i32;
    if correct {
        let speed_bonus = if elapsed_ms < 350 {
            0
        } else {
            let secs = (elapsed_ms as f64) / 1000.0;
            ((MAX_SPEED_BONUS as f64) - secs * 4.0).clamp(0.0, MAX_SPEED_BONUS as f64) as i32
        };
        let streak_bonus = i32::from(session.streak) * STREAK_BONUS;
        let penalty = if hint_used { HINT_PENALTY } else { 0 };
        points_earned = (BASE_POINTS + speed_bonus + streak_bonus - penalty).max(0);
    }
    let new_score = session.score + points_earned;
    let is_party = session.mode != "daily";
    let new_lives = if is_party && !correct {
        (session.lives - 1).max(0)
    } else {
        session.lives
    };

    let mut answers: Vec<StoredAnswer> =
        serde_json::from_value(session.answers_json).unwrap_or_default();
    answers.push(StoredAnswer {
        index: idx,
        correct,
        chosen_user_id: chosen_uid,
        points: points_earned,
        elapsed_ms,
        hint_used,
    });

    let next_index = idx + 1;
    let finished = next_index >= questions.len() || (is_party && new_lives == 0);
    let result_grid: String = answers
        .iter()
        .map(|a| if a.correct { '🟩' } else { '🟥' })
        .collect();
    if finished && !correct {
        new_streak = 0;
    }

    let answers_val = serde_json::to_value(&answers).unwrap_or_else(|_| json!([]));
    sqlx::query(
        r#"
        UPDATE quote_game_sessions
        SET current_index = $2,
            question_served_at = NOW(),
            answers_json = $3,
            score = $4,
            streak = $5,
            lives = $6,
            hinted_question_index = NULL,
            finished_at = CASE WHEN $7 THEN NOW() ELSE NULL END
        WHERE id = $1
        "#,
    )
    .bind(session.id)
    .bind(next_index as i16)
    .bind(&answers_val)
    .bind(new_score)
    .bind(new_streak)
    .bind(new_lives)
    .bind(finished)
    .execute(&mut *tx)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    if finished
        && session.mode == "daily"
        && let Some(round_date) = session.round_date
    {
        let correct_count = answers.iter().filter(|a| a.correct).count() as i16;
        let total_ms: i32 = answers
            .iter()
            .map(|a| a.elapsed_ms.min(60_000) as i32)
            .sum();
        sqlx::query(
            r#"
            INSERT INTO quote_game_daily_scores (
                chat_id, user_id, round_date, score, correct_count, total_count, result_grid, duration_ms
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
            ON CONFLICT (chat_id, user_id, round_date) DO NOTHING
            "#,
        )
        .bind(session.chat_id)
        .bind(user.user.id)
        .bind(round_date)
        .bind(new_score)
        .bind(correct_count)
        .bind(questions.len() as i16)
        .bind(&result_grid)
        .bind(total_ms)
        .execute(&mut *tx)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось сохранить результат дня.",
            )
        })?;
    }

    tx.commit()
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    // Reveal metadata (never leak author/link if author opted out or redacted message mid-round).
    let author_opted_out: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(session.chat_id)
    .bind(q.correct_user_id)
    .fetch_one(pool)
    .await
    .unwrap_or(false);
    let msg_row: Option<(DateTime<Utc>, bool)> = sqlx::query_as(
        "SELECT created_at, text_redacted FROM messages WHERE chat_id = $1 AND message_id = $2",
    )
    .bind(session.chat_id)
    .bind(q.message_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();
    let redacted = msg_row.is_none_or(|(_, r)| r) || author_opted_out;
    let names = if redacted {
        HashMap::new()
    } else {
        load_user_names(pool, &[q.correct_user_id]).await
    };
    let author_name = if redacted {
        "Скрытый автор".to_owned()
    } else {
        names
            .get(&q.correct_user_id)
            .cloned()
            .unwrap_or_else(|| "Участник".to_owned())
    };
    let correct_opt_idx = q
        .option_user_ids
        .iter()
        .position(|&uid| uid == q.correct_user_id)
        .unwrap_or(0);
    let message_date = if redacted {
        String::new()
    } else {
        msg_row
            .map(|(dt, _)| dt.format("%d.%m.%Y").to_string())
            .unwrap_or_default()
    };
    let message_link = if redacted {
        None
    } else {
        supergroup_message_link(session.chat_id, q.message_id)
    };

    // Next question payload (if not finished)
    let next_question = if !finished {
        let nq = &questions[next_index];
        let next_names = load_user_names(pool, &nq.option_user_ids).await;
        Some(format_question_payload(
            session.id,
            next_index,
            questions.len(),
            nq,
            &next_names,
        ))
    } else {
        None
    };

    Ok(Json(json!({
        "correct": correct,
        "correct_option_id": format!("opt_{correct_opt_idx}"),
        "author_name": author_name,
        "message_date": message_date,
        "message_link": message_link,
        "points_earned": points_earned,
        "score": new_score,
        "streak": new_streak,
        "lives": new_lives,
        "finished": finished,
        "result_grid": result_grid,
        "next_question": next_question,
    })))
}

async fn share_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<SessionOnlyRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let pool = rt.state.db.pool();
    let session: SessionRow = sqlx::query_as(
        r#"
        SELECT id, chat_id, user_id, mode, round_date, questions_json, current_index,
               question_served_at, answers_json, score, streak, lives, used_hints, hinted_question_index, finished_at
        FROM quote_game_sessions
        WHERE id = $1 AND user_id = $2
        "#,
    )
    .bind(req.session_id)
    .bind(user.user.id)
    .fetch_optional(pool)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
    .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "not_found", "Сессия не найдена."))?;

    verify_chat_member(&rt, session.chat_id, user.user.id).await?;
    require_quiz_module(&rt, session.chat_id).await?;
    let answers: Vec<StoredAnswer> =
        serde_json::from_value(session.answers_json).unwrap_or_default();
    let correct = answers.iter().filter(|a| a.correct).count();
    let total = answers.len().max(1);
    let grid: String = answers
        .iter()
        .map(|a| if a.correct { '🟩' } else { '🟥' })
        .collect();

    let chat_title: String = sqlx::query_scalar("SELECT title FROM chats WHERE chat_id = $1")
        .bind(session.chat_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "Чат".to_owned());

    let mode_label = if session.mode == "daily" {
        "Цитата дня"
    } else {
        "Угадай цитату (Пати)"
    };
    let html = format!(
        "🎯 <b>{mode_label}</b> · «{}»\n\n\
         <b>{}</b>: <b>{correct}/{total}</b> ({} очк.)\n\
         {grid}\n\n\
         Попробуй угадать, кто это написал!",
        escape_html(&chat_title),
        escape_html(&user.user.display_name()),
        session.score,
    );

    let link = build_direct_link(
        &rt.state.bot_username,
        rt.state.cfg.webapp.short_name.trim(),
        &rt.signing_secret,
        session.chat_id,
        LaunchTab::Quiz,
    );
    let mut article = InlineQueryResultArticle::new(
        format!("quiz_{}", session.id),
        format!("{mode_label}: {correct}/{total}"),
        InputMessageContent::Text(InputMessageContentText::new(html).parse_mode(ParseMode::Html)),
    );
    if let Ok(parsed_url) = url::Url::parse(&link) {
        article = article.reply_markup(InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::url("🎮 Сыграть в «Угадай цитату»", parsed_url),
        ]]));
    }

    let uid = u64::try_from(user.user.id)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "bad_user", "Некорректный ID."))?;
    let prepared = rt
        .bot
        .save_prepared_inline_message(UserId(uid), InlineQueryResult::Article(article))
        .allow_group_chats(true)
        .allow_user_chats(true)
        .await
        .map_err(|err| {
            rt.state.metrics.record_telegram_error(&err);
            warn!(error = %err, "savePreparedInlineMessage failed for quiz share");
            api_error(
                StatusCode::BAD_GATEWAY,
                "telegram_error",
                "Telegram не смог подготовить сообщение для отправки.",
            )
        })?;

    Ok(Json(json!({
        "prepared_message_id": prepared.id,
    })))
}

#[derive(Debug, sqlx::FromRow)]
struct LeaderboardRow {
    display_name: String,
    score: i64,
    correct_count: i64,
    total_count: i64,
    games_played: i64,
    result_grid: Option<String>,
}

async fn leaderboard_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<LeaderboardQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    require_quiz_module(&rt, query.chat_id).await?;
    let pool = rt.state.db.pool();
    let period = query.period.as_deref().unwrap_or("day");
    let today = chat_local_date(pool, query.chat_id).await?;

    let rows: Vec<LeaderboardRow> = match period {
        "week" => sqlx::query_as(
            r#"
            SELECT
                COALESCE(NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''), '@' || u.username, 'Участник') AS display_name,
                SUM(s.score)::BIGINT AS score,
                SUM(s.correct_count)::BIGINT AS correct_count,
                SUM(s.total_count)::BIGINT AS total_count,
                COUNT(*)::BIGINT AS games_played,
                NULL::TEXT AS result_grid
            FROM quote_game_daily_scores s
            JOIN users u ON u.user_id = s.user_id
            WHERE s.chat_id = $1 AND s.round_date >= $2 - 6
            GROUP BY s.user_id, u.first_name, u.last_name, u.username
            ORDER BY score DESC, correct_count DESC
            LIMIT 20
            "#,
        )
        .bind(query.chat_id)
        .bind(today)
        .fetch_all(pool)
        .await
        .unwrap_or_default(),
        "all" => sqlx::query_as(
            r#"
            SELECT
                COALESCE(NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''), '@' || u.username, 'Участник') AS display_name,
                SUM(s.score)::BIGINT AS score,
                SUM(s.correct_count)::BIGINT AS correct_count,
                SUM(s.total_count)::BIGINT AS total_count,
                COUNT(*)::BIGINT AS games_played,
                NULL::TEXT AS result_grid
            FROM quote_game_daily_scores s
            JOIN users u ON u.user_id = s.user_id
            WHERE s.chat_id = $1
            GROUP BY s.user_id, u.first_name, u.last_name, u.username
            ORDER BY score DESC, correct_count DESC
            LIMIT 20
            "#,
        )
        .bind(query.chat_id)
        .fetch_all(pool)
        .await
        .unwrap_or_default(),
        _ => sqlx::query_as(
            r#"
            SELECT
                COALESCE(NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''), '@' || u.username, 'Участник') AS display_name,
                s.score::BIGINT AS score,
                s.correct_count::BIGINT AS correct_count,
                s.total_count::BIGINT AS total_count,
                1::BIGINT AS games_played,
                s.result_grid
            FROM quote_game_daily_scores s
            JOIN users u ON u.user_id = s.user_id
            WHERE s.chat_id = $1 AND s.round_date = $2
            ORDER BY s.score DESC, s.duration_ms ASC
            LIMIT 20
            "#,
        )
        .bind(query.chat_id)
        .bind(today)
        .fetch_all(pool)
        .await
        .unwrap_or_default(),
    };

    // Compute current user's consecutive daily streak
    let dates: Vec<NaiveDate> = sqlx::query_scalar(
        "SELECT round_date FROM quote_game_daily_scores WHERE chat_id = $1 AND user_id = $2 ORDER BY round_date DESC LIMIT 365",
    )
    .bind(query.chat_id)
    .bind(user.user.id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();
    let mut my_streak = 0i32;
    let mut expected = today;
    for d in dates {
        if d == expected {
            my_streak += 1;
            expected -= chrono::Duration::days(1);
        } else if my_streak == 0 && d == today - chrono::Duration::days(1) {
            my_streak = 1;
            expected = d - chrono::Duration::days(1);
        } else {
            break;
        }
    }

    Ok(Json(json!({
        "period": period,
        "my_streak": my_streak,
        "rows": rows.into_iter().enumerate().map(|(i, r)| json!({
            "rank": i + 1,
            "name": r.display_name,
            "score": r.score,
            "correct_count": r.correct_count,
            "total_count": r.total_count,
            "games_played": r.games_played,
            "result_grid": r.result_grid,
        })).collect::<Vec<_>>(),
    })))
}

async fn optout_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<OptOutRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, req.chat_id, user.user.id).await?;
    require_quiz_module(&rt, req.chat_id).await?;
    let pool = rt.state.db.pool();
    if req.opted_out {
        sqlx::query(
            "INSERT INTO quote_game_opt_out (chat_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(req.chat_id)
        .bind(user.user.id)
        .execute(pool)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
        let _ = sqlx::query(
            r#"
            DELETE FROM quote_game_daily_rounds r
            WHERE r.chat_id = $1
              AND EXISTS (
                  SELECT 1 FROM jsonb_array_elements(r.questions_json) AS q
                  WHERE (q->>'correct_user_id')::BIGINT = $2
              )
            "#,
        )
        .bind(req.chat_id)
        .bind(user.user.id)
        .execute(pool)
        .await;
    } else {
        sqlx::query("DELETE FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2")
            .bind(req.chat_id)
            .bind(user.user.id)
            .execute(pool)
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    }
    Ok(Json(json!({ "opted_out": req.opted_out })))
}

async fn settings_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<QuizSettingsRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_admin_fresh(&rt, req.chat_id, user.user.id).await?;
    #[cfg(not(feature = "challenges"))]
    if req.quiz_profanity_filter {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "feature_unavailable",
            "Фильтр мата недоступен в этой сборке бота.",
        ));
    }
    sqlx::query(
        "UPDATE chats SET quiz_profanity_filter = $2, updated_at = NOW() WHERE chat_id = $1",
    )
    .bind(req.chat_id)
    .bind(req.quiz_profanity_filter)
    .execute(rt.state.db.pool())
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    Ok(Json(
        json!({ "quiz_profanity_filter": req.quiz_profanity_filter }),
    ))
}
