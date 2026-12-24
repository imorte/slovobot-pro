use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::RngExt;
use sqlx::{Connection, FromRow, PgConnection, PgPool};
use tracing::warn;

use crate::db::archive::{EditedMessage, NewMessage};
use crate::error::{AppError, AppResult};
use crate::features::text::extract_text_stats;

const PG_RETRY_DELAYS_MS: [u64; 6] = [10, 25, 50, 100, 200, 350];

fn is_retryable_pg_error(err: &AppError) -> bool {
    let AppError::Database(sqlx::Error::Database(db_err)) = err else {
        return false;
    };
    matches!(db_err.code().as_deref(), Some("40P01" | "40001" | "23505"))
}

/// Retries bounded transient PostgreSQL contention errors (`40P01` deadlock,
/// `40001` serialization failure, `23505` concurrent upsert race) with jittered backoff.
pub async fn with_pg_retry<T, F, Fut>(mut op: F) -> AppResult<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = AppResult<T>>,
{
    let mut attempt = 0;
    loop {
        match op().await {
            Ok(val) => return Ok(val),
            Err(err) if wait_for_pg_retry(&err, &mut attempt).await => {}
            Err(err) => return Err(err),
        }
    }
}

pub(super) async fn wait_for_pg_retry(err: &AppError, attempt: &mut usize) -> bool {
    let Some(&base_ms) = PG_RETRY_DELAYS_MS.get(*attempt) else {
        return false;
    };
    if !is_retryable_pg_error(err) {
        return false;
    }
    let jitter_ms = rand::rng().random_range(0..=(base_ms / 2).max(1));
    let delay_ms = base_ms + jitter_ms;
    *attempt += 1;
    warn!(
        attempt = *attempt,
        delay_ms,
        error = %err,
        "retrying transient PostgreSQL contention error"
    );
    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
    true
}

#[derive(Debug, Clone, Default)]
pub struct CounterIncrement {
    pub word_count: i64,
    pub char_count: i64,
    pub emoji_count: i64,
    pub is_command: bool,
    pub media_type: String,
    pub is_reply: bool,
    pub is_forward: bool,
    pub swear_count: i64,
    pub swear_tracked_words: i64,
}

#[derive(Debug, Clone, FromRow)]
pub struct WordCount {
    pub word: String,
    pub cnt: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsPeriod {
    Today,
    Days7,
    Days30,
    All,
}

impl StatsPeriod {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Today => "today",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::All => "all",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "today" => Some(Self::Today),
            "7d" => Some(Self::Days7),
            "30d" => Some(Self::Days30),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Today => "за 24 часа",
            Self::Days7 => "за 7 дней",
            Self::Days30 => "за 30 дней",
            Self::All => "за все время",
        }
    }

    pub fn tab_label(self) -> &'static str {
        match self {
            Self::Today => "Сегодня",
            Self::Days7 => "7д",
            Self::Days30 => "30д",
            Self::All => "Все время",
        }
    }

    pub fn since(self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::Today => Some(now - chrono::Duration::hours(24)),
            Self::Days7 => Some(now - chrono::Duration::days(7)),
            Self::Days30 => Some(now - chrono::Duration::days(30)),
            Self::All => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatStatSummary {
    pub title: String,
    pub total_messages: i64,
    pub stickers: i64,
    pub gifs: i64,
    pub videos: i64,
    pub photos: i64,
    pub voices: i64,
    pub files: i64,
    pub activity_rank: i64,
    pub tracking_days: i64,
    pub first_seen: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, FromRow)]
pub struct ChatTopMember {
    pub user_id: i64,
    pub display_name: String,
    pub msg_count: i64,
}

#[derive(Debug, Clone)]
pub struct UserChatStatSummary {
    pub user_messages: i64,
    pub chat_messages: i64,
    pub stickers: i64,
    pub chat_stickers: i64,
    pub photos: i64,
    pub chat_photos: i64,
    pub gifs: i64,
    pub chat_gifs: i64,
    pub videos: i64,
    pub chat_videos: i64,
    pub voices: i64,
    pub chat_voices: i64,
    pub files: i64,
    pub chat_files: i64,
    pub commands: i64,
    pub chat_commands: i64,
    pub lexicon_size: i64,
    pub top_words: Vec<WordCount>,
}

#[derive(Debug, Clone)]
pub struct UserGlobalStatSummary {
    pub total_messages: i64,
    pub total_words: i64,
    pub total_emojis: i64,
    pub lexicon_size: i64,
    pub common_chats: i64,
    pub top_words: Vec<WordCount>,
}

/// Atomically archives a message and updates analytics counters + word stats in a single
/// multi-CTE statement (optionally preceded by `SET LOCAL synchronous_commit = off` when
/// `synchronous_commit` is disabled).
/// Returns `true` if the message was newly inserted, `false` on redelivery duplicate.
pub async fn ingest_message_and_analytics(
    pool: &PgPool,
    msg: &NewMessage<'_>,
    user_id_for_stats: Option<i64>,
    inc: &CounterIncrement,
    tokens: &BTreeMap<String, i64>,
    synchronous_commit: bool,
) -> AppResult<bool> {
    with_pg_retry(|| {
        ingest_message_and_analytics_once(
            pool,
            msg,
            user_id_for_stats,
            inc,
            tokens,
            synchronous_commit,
        )
    })
    .await
}

async fn ingest_message_and_analytics_once(
    pool: &PgPool,
    msg: &NewMessage<'_>,
    user_id_for_stats: Option<i64>,
    inc: &CounterIncrement,
    tokens: &BTreeMap<String, i64>,
    synchronous_commit: bool,
) -> AppResult<bool> {
    let photo = i64::from(inc.media_type == "photo");
    let video = i64::from(inc.media_type == "video");
    let voice = i64::from(inc.media_type == "voice");
    let video_note = i64::from(inc.media_type == "video_note");
    let sticker = i64::from(inc.media_type == "sticker");
    let gif = i64::from(inc.media_type == "animation");
    let doc = i64::from(inc.media_type == "document" || inc.media_type == "audio");
    let cmd = i64::from(inc.is_command);
    let reply = i64::from(inc.is_reply);
    let forward = i64::from(inc.is_forward);

    // BTreeMap guarantees sorted key order across all concurrent transactions -> prevents PG 40P01 deadlocks.
    let words: Vec<&str> = tokens.keys().map(String::as_str).collect();
    let counts: Vec<i64> = tokens.values().copied().collect();

    let mut tx = pool.begin().await?;
    if !synchronous_commit {
        sqlx::query("SET LOCAL synchronous_commit = off")
            .execute(&mut *tx)
            .await?;
    }

    let text_redacted = msg.text.is_none()
        && (inc.word_count > 0 || inc.char_count > 0 || inc.emoji_count > 0 || inc.is_command);

    let inserted = sqlx::query_scalar::<_, bool>(
        r#"
        WITH ins AS (
            INSERT INTO messages (
                chat_id, message_id, message_thread_id, user_id, sender_chat_id,
                sender_name_cache, reply_to_message_id, forward_origin, text,
                entities, media_type, file_id, file_unique_id, media_group_id,
                special_payload, is_topic_message, created_at, analytics_counted, text_redacted, swear_counted
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $32, $33, $14, $15, $16::BIGINT IS NOT NULL, $34, $16::BIGINT IS NOT NULL)
            ON CONFLICT (chat_id, message_id) DO UPDATE SET
                message_thread_id = EXCLUDED.message_thread_id, user_id = EXCLUDED.user_id,
                sender_chat_id = EXCLUDED.sender_chat_id, sender_name_cache = EXCLUDED.sender_name_cache,
                reply_to_message_id = EXCLUDED.reply_to_message_id, forward_origin = EXCLUDED.forward_origin,
                text = EXCLUDED.text, entities = EXCLUDED.entities, media_type = EXCLUDED.media_type,
                file_id = EXCLUDED.file_id, file_unique_id = EXCLUDED.file_unique_id,
                media_group_id = EXCLUDED.media_group_id, special_payload = EXCLUDED.special_payload,
                is_topic_message = EXCLUDED.is_topic_message, created_at = EXCLUDED.created_at,
                edited_at = NULL, migrated_history = FALSE,
                analytics_counted = EXCLUDED.analytics_counted,
                text_redacted = EXCLUDED.text_redacted,
                swear_counted = EXCLUDED.swear_counted
            WHERE messages.migrated_history
            RETURNING 1
        ),
        ucc AS (
            INSERT INTO user_chat_counters (
                chat_id, user_id, msg_count, word_count, char_count, emoji_count, command_count,
                photo_count, video_count, voice_count, video_note_count, sticker_count, gif_count,
                doc_count, reply_count, forward_count, last_msg_at,
                swear_count, swear_msg_count, swear_tracked_words, max_swear_in_msg, last_swear_at
            )
            SELECT
                $1, $16, 1, $17, $18, $19, $20,
                $21, $22, $23, $24, $25, $26,
                $27, $28, $29, $15,
                $35, CASE WHEN $35 > 0 THEN 1 ELSE 0 END, $36, $35::INT,
                CASE WHEN $35 > 0 THEN $15 ELSE NULL END
            WHERE EXISTS (SELECT 1 FROM ins) AND $16::BIGINT IS NOT NULL
            ON CONFLICT (chat_id, user_id) DO UPDATE SET
                msg_count = user_chat_counters.msg_count + 1,
                word_count = user_chat_counters.word_count + EXCLUDED.word_count,
                char_count = user_chat_counters.char_count + EXCLUDED.char_count,
                emoji_count = user_chat_counters.emoji_count + EXCLUDED.emoji_count,
                command_count = user_chat_counters.command_count + EXCLUDED.command_count,
                photo_count = user_chat_counters.photo_count + EXCLUDED.photo_count,
                video_count = user_chat_counters.video_count + EXCLUDED.video_count,
                voice_count = user_chat_counters.voice_count + EXCLUDED.voice_count,
                video_note_count = user_chat_counters.video_note_count + EXCLUDED.video_note_count,
                sticker_count = user_chat_counters.sticker_count + EXCLUDED.sticker_count,
                gif_count = user_chat_counters.gif_count + EXCLUDED.gif_count,
                doc_count = user_chat_counters.doc_count + EXCLUDED.doc_count,
                reply_count = user_chat_counters.reply_count + EXCLUDED.reply_count,
                forward_count = user_chat_counters.forward_count + EXCLUDED.forward_count,
                last_msg_at = GREATEST(user_chat_counters.last_msg_at, EXCLUDED.last_msg_at),
                swear_count = user_chat_counters.swear_count + EXCLUDED.swear_count,
                swear_msg_count = user_chat_counters.swear_msg_count + EXCLUDED.swear_msg_count,
                swear_tracked_words = user_chat_counters.swear_tracked_words + EXCLUDED.swear_tracked_words,
                max_swear_in_msg = GREATEST(user_chat_counters.max_swear_in_msg, EXCLUDED.max_swear_in_msg),
                last_swear_at = CASE
                    WHEN EXCLUDED.last_swear_at IS NULL THEN user_chat_counters.last_swear_at
                    WHEN user_chat_counters.last_swear_at IS NULL THEN EXCLUDED.last_swear_at
                    ELSE GREATEST(user_chat_counters.last_swear_at, EXCLUDED.last_swear_at)
                END
            RETURNING 1
        ),
        ucds AS (
            INSERT INTO user_chat_daily_stats (
                chat_id, user_id, day, msg_count, word_count, swear_count, swear_msg_count
            )
            SELECT
                $1, $16, ($15 AT TIME ZONE 'UTC')::DATE, 1, $36::INT, $35::INT,
                CASE WHEN $35 > 0 THEN 1 ELSE 0 END
            WHERE EXISTS (SELECT 1 FROM ucc) AND ($36 > 0 OR $35 > 0)
            ON CONFLICT (chat_id, user_id, day) DO UPDATE SET
                msg_count = user_chat_daily_stats.msg_count + EXCLUDED.msg_count,
                word_count = user_chat_daily_stats.word_count + EXCLUDED.word_count,
                swear_count = user_chat_daily_stats.swear_count + EXCLUDED.swear_count,
                swear_msg_count = user_chat_daily_stats.swear_msg_count + EXCLUDED.swear_msg_count
        ),
        ws AS (
            INSERT INTO word_stats (chat_id, user_id, word, cnt, last_used_at)
            SELECT $1, $16, t.w, t.c, $15
            FROM UNNEST($30::text[], $31::bigint[]) AS t(w, c)
            WHERE EXISTS (SELECT 1 FROM ucc)
            ORDER BY t.w
            ON CONFLICT (chat_id, user_id, word) DO UPDATE SET
                cnt = word_stats.cnt + EXCLUDED.cnt,
                last_used_at = GREATEST(word_stats.last_used_at, EXCLUDED.last_used_at)
            RETURNING 1
        ),
        cws AS (
            INSERT INTO chat_word_stats (chat_id, word, cnt)
            SELECT $1, t.w, t.c
            FROM UNNEST($30::text[], $31::bigint[]) AS t(w, c)
            WHERE EXISTS (SELECT 1 FROM ws)
            ORDER BY t.w
            ON CONFLICT (chat_id, word) DO UPDATE SET
                cnt = chat_word_stats.cnt + EXCLUDED.cnt
        )
        SELECT EXISTS (SELECT 1 FROM ins)
        "#,
    )
    .bind(msg.chat_id)
    .bind(msg.message_id)
    .bind(msg.message_thread_id)
    .bind(msg.user_id)
    .bind(msg.sender_chat_id)
    .bind(msg.sender_name_cache)
    .bind(msg.reply_to_message_id)
    .bind(&msg.forward_origin)
    .bind(msg.text)
    .bind(&msg.entities)
    .bind(msg.media_type)
    .bind(msg.file_id)
    .bind(msg.file_unique_id)
    .bind(msg.is_topic_message)
    .bind(msg.created_at)
    .bind(user_id_for_stats)
    .bind(inc.word_count)
    .bind(inc.char_count)
    .bind(inc.emoji_count)
    .bind(cmd)
    .bind(photo)
    .bind(video)
    .bind(voice)
    .bind(video_note)
    .bind(sticker)
    .bind(gif)
    .bind(doc)
    .bind(reply)
    .bind(forward)
    .bind(&words)
    .bind(&counts)
    .bind(msg.media_group_id)
    .bind(&msg.special_payload)
    .bind(text_redacted)
    .bind(inc.swear_count)
    .bind(inc.swear_tracked_words)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(inserted)
}

#[derive(FromRow)]
struct PrevMessageForEdit {
    user_id: Option<i64>,
    forward_origin: Option<serde_json::Value>,
    text: Option<String>,
    entities: Option<serde_json::Value>,
    created_at: DateTime<Utc>,
    edited_at: Option<DateTime<Utc>>,
    migrated_history: bool,
    analytics_counted: bool,
    text_redacted: bool,
    swear_counted: bool,
}

/// Atomically updates an archived message on `edited_message` and reconciles
/// word frequencies and text counters to reflect the latest text without double-counting.
pub async fn apply_edited_message_and_analytics(
    pool: &PgPool,
    edit: &EditedMessage<'_>,
    user_id_for_stats: Option<i64>,
    min_word_len: usize,
    synchronous_commit: bool,
) -> AppResult<()> {
    with_pg_retry(|| {
        apply_edited_message_and_analytics_once(
            pool,
            edit,
            user_id_for_stats,
            min_word_len,
            synchronous_commit,
        )
    })
    .await
}

async fn apply_edited_message_and_analytics_once(
    pool: &PgPool,
    edit: &EditedMessage<'_>,
    user_id_for_stats: Option<i64>,
    min_word_len: usize,
    synchronous_commit: bool,
) -> AppResult<()> {
    let msg = &edit.message;
    let mut tx = pool.begin().await?;
    if !synchronous_commit {
        sqlx::query("SET LOCAL synchronous_commit = off")
            .execute(&mut *tx)
            .await?;
    }

    let prev = sqlx::query_as::<_, PrevMessageForEdit>(
        r#"
        SELECT user_id, forward_origin, text, entities, created_at, edited_at, migrated_history, analytics_counted, text_redacted, swear_counted
        FROM messages
        WHERE chat_id = $1 AND message_id = $2
        FOR UPDATE
        "#,
    )
    .bind(msg.chat_id)
    .bind(msg.message_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(prev) = prev else {
        // Edit arrived for an unarchived message: archive it without inventing counter increments.
        sqlx::query(
            r#"
            INSERT INTO messages (
                chat_id, message_id, message_thread_id, user_id, sender_chat_id,
                sender_name_cache, reply_to_message_id, forward_origin, text,
                entities, media_type, file_id, file_unique_id, media_group_id,
                special_payload, is_topic_message, created_at, edited_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)
            ON CONFLICT (chat_id, message_id) DO NOTHING
            "#,
        )
        .bind(msg.chat_id)
        .bind(msg.message_id)
        .bind(msg.message_thread_id)
        .bind(msg.user_id)
        .bind(msg.sender_chat_id)
        .bind(msg.sender_name_cache)
        .bind(msg.reply_to_message_id)
        .bind(&msg.forward_origin)
        .bind(msg.text)
        .bind(&msg.entities)
        .bind(msg.media_type)
        .bind(msg.file_id)
        .bind(msg.file_unique_id)
        .bind(msg.media_group_id)
        .bind(&msg.special_payload)
        .bind(msg.is_topic_message)
        .bind(msg.created_at)
        .bind(edit.edited_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        return Ok(());
    };

    if !prev.migrated_history && prev.edited_at.is_some_and(|e| e > edit.edited_at) {
        tx.commit().await?;
        return Ok(());
    }

    sqlx::query(
        r#"
        UPDATE messages SET
            text = CASE WHEN text_redacted THEN NULL ELSE $3 END,
            entities = CASE WHEN text_redacted THEN NULL ELSE $4 END,
            media_type = $5,
            file_id = $6,
            file_unique_id = $7,
            special_payload = CASE WHEN text_redacted THEN NULL ELSE $8 END,
            text_redacted = text_redacted OR (
                text IS NOT NULL
                AND $3::TEXT IS NULL
                AND EXISTS (SELECT 1 FROM chats WHERE chat_id = $1 AND archive_texts = FALSE)
            ),
            message_thread_id = CASE WHEN migrated_history THEN $9 ELSE message_thread_id END,
            user_id = CASE WHEN migrated_history THEN $10 ELSE user_id END,
            sender_chat_id = CASE WHEN migrated_history THEN $11 ELSE sender_chat_id END,
            sender_name_cache = CASE WHEN migrated_history THEN $12 ELSE sender_name_cache END,
            reply_to_message_id = CASE WHEN migrated_history THEN $13 ELSE reply_to_message_id END,
            forward_origin = CASE WHEN migrated_history THEN $14 ELSE forward_origin END,
            media_group_id = CASE WHEN migrated_history THEN $15 ELSE media_group_id END,
            is_topic_message = CASE WHEN migrated_history THEN $16 ELSE is_topic_message END,
            created_at = CASE WHEN migrated_history THEN $17 ELSE created_at END,
            edited_at = $18,
            analytics_counted = CASE WHEN migrated_history THEN FALSE ELSE analytics_counted END,
            migrated_history = FALSE
        WHERE chat_id = $1 AND message_id = $2
        "#,
    )
    .bind(msg.chat_id)
    .bind(msg.message_id)
    .bind(msg.text)
    .bind(&msg.entities)
    .bind(msg.media_type)
    .bind(msg.file_id)
    .bind(msg.file_unique_id)
    .bind(&msg.special_payload)
    .bind(msg.message_thread_id)
    .bind(msg.user_id)
    .bind(msg.sender_chat_id)
    .bind(msg.sender_name_cache)
    .bind(msg.reply_to_message_id)
    .bind(&msg.forward_origin)
    .bind(msg.media_group_id)
    .bind(msg.is_topic_message)
    .bind(msg.created_at)
    .bind(edit.edited_at)
    .execute(&mut *tx)
    .await?;

    // Reconcile analytics only for counted non-forwarded group messages from non-bot users
    // whose prior text has not been redacted (editing a redacted or archive-off message cannot
    // compute an accurate word delta without risking double-counting or zeroing).
    if prev.analytics_counted
        && !prev.migrated_history
        && !prev.text_redacted
        && !(prev.text.is_some() && msg.text.is_none())
        && msg.chat_id < 0
        && prev.forward_origin.is_none()
        && msg.forward_origin.is_none()
        && let Some(uid) = user_id_for_stats.filter(|uid| prev.user_id.is_none_or(|p| p == *uid))
    {
        let (old_tokens, old_wc, old_chars, old_emojis, old_cmd) =
            extract_text_stats(prev.text.as_deref(), min_word_len);
        let (new_tokens, new_wc, new_chars, new_emojis, new_cmd) =
            extract_text_stats(msg.text, min_word_len);

        let d_wc = new_wc - old_wc;
        let d_chars = new_chars - old_chars;
        let d_emojis = new_emojis - old_emojis;
        let d_cmd = i64::from(new_cmd) - i64::from(old_cmd);

        let (d_swears, d_swear_msg, d_tracked, new_swears, new_tracked) = if prev.swear_counted {
            let old_entities: Vec<crate::render::QuoteEntity> = prev
                .entities
                .as_ref()
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let new_entities: Vec<crate::render::QuoteEntity> = msg
                .entities
                .as_ref()
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();

            let old_swears = if old_cmd {
                0_i64
            } else {
                prev.text
                    .as_deref()
                    .map(|t| {
                        let skip =
                            crate::bot::telegram::extract_profanity_skip_ranges(t, &old_entities);
                        i64::from(crate::features::profanity::count_profanity(t, &skip))
                    })
                    .unwrap_or(0)
            };
            let new_swears = if new_cmd {
                0_i64
            } else {
                msg.text
                    .map(|t| {
                        let skip =
                            crate::bot::telegram::extract_profanity_skip_ranges(t, &new_entities);
                        i64::from(crate::features::profanity::count_profanity(t, &skip))
                    })
                    .unwrap_or(0)
            };
            let old_tracked = if old_cmd { 0 } else { old_wc.max(old_swears) };
            let new_tracked = if new_cmd { 0 } else { new_wc.max(new_swears) };
            (
                new_swears - old_swears,
                i64::from(new_swears > 0) - i64::from(old_swears > 0),
                new_tracked - old_tracked,
                new_swears,
                new_tracked,
            )
        } else {
            (0, 0, 0, 0, 0)
        };

        if d_wc != 0
            || d_chars != 0
            || d_emojis != 0
            || d_cmd != 0
            || d_swears != 0
            || d_swear_msg != 0
            || d_tracked != 0
        {
            sqlx::query(
                r#"
                UPDATE user_chat_counters
                SET word_count = GREATEST(0, word_count + $3),
                    char_count = GREATEST(0, char_count + $4),
                    emoji_count = GREATEST(0, emoji_count + $5),
                    command_count = GREATEST(0, command_count + $6),
                    swear_count = GREATEST(0, swear_count + $7),
                    swear_msg_count = GREATEST(0, swear_msg_count + $8),
                    swear_tracked_words = GREATEST(0, swear_tracked_words + $9),
                    max_swear_in_msg = GREATEST(max_swear_in_msg, $10),
                    last_swear_at = CASE
                        WHEN $10 > 0 THEN GREATEST(COALESCE(last_swear_at, $11), $11)
                        ELSE last_swear_at
                    END
                WHERE chat_id = $1 AND user_id = $2
                "#,
            )
            .bind(msg.chat_id)
            .bind(uid)
            .bind(d_wc)
            .bind(d_chars)
            .bind(d_emojis)
            .bind(d_cmd)
            .bind(d_swears)
            .bind(d_swear_msg)
            .bind(d_tracked)
            .bind(new_swears as i32)
            .bind(edit.edited_at)
            .execute(&mut *tx)
            .await?;
        }

        if prev.swear_counted && (d_swears != 0 || d_swear_msg != 0 || d_tracked != 0) {
            let orig_day = prev.created_at.date_naive();
            sqlx::query(
                r#"
                INSERT INTO user_chat_daily_stats (
                    chat_id, user_id, day, msg_count, word_count, swear_count, swear_msg_count
                )
                VALUES ($1, $2, $3, 1, $7, $8, $9)
                ON CONFLICT (chat_id, user_id, day) DO UPDATE SET
                    word_count = GREATEST(0, user_chat_daily_stats.word_count + $4),
                    swear_count = GREATEST(0, user_chat_daily_stats.swear_count + $5),
                    swear_msg_count = GREATEST(0, user_chat_daily_stats.swear_msg_count + $6)
                "#,
            )
            .bind(msg.chat_id)
            .bind(uid)
            .bind(orig_day)
            .bind(d_tracked as i32)
            .bind(d_swears as i32)
            .bind(d_swear_msg as i32)
            .bind(new_tracked as i32)
            .bind(new_swears as i32)
            .bind(i32::from(new_swears > 0))
            .execute(&mut *tx)
            .await?;
        }

        let mut deltas: BTreeMap<&str, i64> = BTreeMap::new();
        for (w, &c) in &old_tokens {
            *deltas.entry(w.as_str()).or_insert(0) -= c;
        }
        for (w, &c) in &new_tokens {
            *deltas.entry(w.as_str()).or_insert(0) += c;
        }

        let mut delta_words = Vec::new();
        let mut delta_counts = Vec::new();
        for (w, delta) in deltas {
            if delta != 0 {
                delta_words.push(w);
                delta_counts.push(delta);
            }
        }

        // Apply all positive & negative deltas in strict ascending (table, word) order matching
        // `ingest_message_and_analytics` (`word_stats` -> `chat_word_stats`)
        // to eliminate PostgreSQL 40P01 deadlocks between concurrent edits and ingests.
        if !delta_words.is_empty() {
            sqlx::query(
                r#"
                MERGE INTO word_stats AS ws
                USING (
                    SELECT t.w, t.d
                    FROM UNNEST($4::text[], $5::bigint[]) AS t(w, d)
                    ORDER BY t.w
                ) AS src
                ON ws.chat_id = $1 AND ws.user_id = $2 AND ws.word = src.w
                WHEN MATCHED AND ws.cnt + src.d <= 0 THEN
                    DELETE
                WHEN MATCHED THEN
                    UPDATE SET
                        cnt = ws.cnt + src.d,
                        last_used_at = CASE
                            WHEN src.d > 0 THEN GREATEST(ws.last_used_at, $3)
                            ELSE ws.last_used_at
                        END
                WHEN NOT MATCHED AND src.d > 0 THEN
                    INSERT (chat_id, user_id, word, cnt, last_used_at)
                    VALUES ($1, $2, src.w, src.d, $3)
                "#,
            )
            .bind(msg.chat_id)
            .bind(uid)
            .bind(edit.edited_at)
            .bind(&delta_words)
            .bind(&delta_counts)
            .execute(&mut *tx)
            .await?;

            sqlx::query(
                r#"
                MERGE INTO chat_word_stats AS cws
                USING (
                    SELECT t.w, t.d
                    FROM UNNEST($2::text[], $3::bigint[]) AS t(w, d)
                    ORDER BY t.w
                ) AS src
                ON cws.chat_id = $1 AND cws.word = src.w
                WHEN MATCHED AND cws.cnt + src.d <= 0 THEN
                    DELETE
                WHEN MATCHED THEN
                    UPDATE SET cnt = cws.cnt + src.d
                WHEN NOT MATCHED AND src.d > 0 THEN
                    INSERT (chat_id, word, cnt)
                    VALUES ($1, src.w, src.d)
                "#,
            )
            .bind(msg.chat_id)
            .bind(&delta_words)
            .bind(&delta_counts)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;
    Ok(())
}

const WORD_STATS_BACKFILL_TASK: &str = "word_stats_v1_1_1_backfill";
const WORD_STATS_BACKFILL_LOCK: i64 = 0x534C_4F56_4F57_5331;
const TOKENIZER_VERSION: &str = "v1";

fn backfill_fingerprint(min_word_len: usize) -> String {
    format!("tok={TOKENIZER_VERSION};min_word_len={min_word_len}")
}

#[derive(FromRow)]
struct ArchiveScanRow {
    chat_id: i64,
    message_id: i32,
    user_id: Option<i64>,
    text: Option<String>,
    entities: Option<serde_json::Value>,
    media_type: String,
    reply_to_message_id: Option<i32>,
    created_at: DateTime<Utc>,
    should_count: bool,
    analytics_counted: bool,
    swear_counted: bool,
    sender_chat_id: Option<i64>,
}

#[derive(FromRow)]
struct BackfillProgressRow {
    last_chat_id: i64,
    last_message_id: i32,
    processed_rows: i64,
    fingerprint: String,
    completed: bool,
}

#[derive(Default)]
struct CounterTotals {
    msg_count: i64,
    word_count: i64,
    char_count: i64,
    emoji_count: i64,
    command_count: i64,
    photo_count: i64,
    video_count: i64,
    voice_count: i64,
    video_note_count: i64,
    sticker_count: i64,
    gif_count: i64,
    doc_count: i64,
    reply_count: i64,
    last_msg_at: Option<DateTime<Utc>>,
    swear_count: i64,
    swear_msg_count: i64,
    swear_tracked_words: i64,
    max_swear_in_msg: i32,
    last_swear_at: Option<DateTime<Utc>>,
}

/// Runs a one-time idempotent startup rebuild of word tables and group counters from `messages`
/// using memory-bounded SQL-chunked staging tables with crash-resumable cursor tracking.
pub async fn backfill_word_stats_if_needed(pool: &PgPool, min_word_len: usize) -> AppResult<bool> {
    let already_done = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM schema_maintenance WHERE task_name = $1)",
    )
    .bind(WORD_STATS_BACKFILL_TASK)
    .fetch_one(pool)
    .await?;
    let in_progress = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM backfill_progress WHERE task_name = $1 AND NOT completed)",
    )
    .bind(WORD_STATS_BACKFILL_TASK)
    .fetch_one(pool)
    .await?;
    if already_done && !in_progress {
        return Ok(false);
    }
    Ok(rebuild_word_stats_internal(pool, min_word_len, true)
        .await?
        .is_some())
}

/// Deterministically rebuilds `word_stats`, `chat_word_stats`, and `user_chat_counters`
/// from non-forwarded group messages in `messages` via memory-bounded SQL staging tables.
pub async fn rebuild_word_stats_from_archive(
    pool: &PgPool,
    min_word_len: usize,
) -> AppResult<usize> {
    Ok(rebuild_word_stats_internal(pool, min_word_len, false)
        .await?
        .unwrap_or(0))
}

pub(super) struct AdvisoryLockGuard {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    key: i64,
}

impl AdvisoryLockGuard {
    // Guard the session before sending the lock query: cancellation can happen
    // after PostgreSQL granted the lock but before SQLx received its response.
    pub(super) async fn new(pool: &PgPool, key: i64) -> AppResult<Self> {
        Ok(Self {
            conn: Some(pool.acquire().await?),
            key,
        })
    }

    pub(super) fn connection(&mut self) -> &mut PgConnection {
        self.conn.as_deref_mut().expect("lock connection")
    }

    pub(super) async fn try_lock(&mut self) -> AppResult<bool> {
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(self.key)
            .fetch_one(self.connection())
            .await?;
        if !locked {
            self.conn = None;
        }
        Ok(locked)
    }

    pub(super) async fn unlock(mut self) {
        if let Ok(true) = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(self.key)
            .fetch_one(self.connection())
            .await
        {
            self.conn = None;
        }
    }
}

impl Drop for AdvisoryLockGuard {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            // If the future is cancelled before explicit unlock, detach so this session is closed
            // instead of being returned to the pool while still holding a session-level advisory lock.
            let _ = conn.detach();
        }
    }
}

async fn rebuild_word_stats_internal(
    pool: &PgPool,
    min_word_len: usize,
    only_if_needed: bool,
) -> AppResult<Option<usize>> {
    let mut guard = AdvisoryLockGuard::new(pool, WORD_STATS_BACKFILL_LOCK).await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(WORD_STATS_BACKFILL_LOCK)
        .execute(guard.connection())
        .await?;

    let result = rebuild_word_stats_locked(guard.connection(), min_word_len, only_if_needed).await;
    guard.unlock().await;
    result
}

async fn rebuild_word_stats_locked(
    conn: &mut PgConnection,
    min_word_len: usize,
    only_if_needed: bool,
) -> AppResult<Option<usize>> {
    let has_incomplete_archive = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM chats WHERE archive_texts = FALSE) \
         OR EXISTS(SELECT 1 FROM messages WHERE text_redacted = TRUE)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if has_incomplete_archive {
        tracing::warn!(
            "skipping destructive word_stats rebuild because privacy settings or redactions removed archived message texts"
        );
        return Ok(None);
    }
    let expected_fp = backfill_fingerprint(min_word_len);
    let progress = sqlx::query_as::<_, BackfillProgressRow>(
        r#"
        SELECT last_chat_id, last_message_id, processed_rows, fingerprint, completed
        FROM backfill_progress
        WHERE task_name = $1
        "#,
    )
    .bind(WORD_STATS_BACKFILL_TASK)
    .fetch_optional(&mut *conn)
    .await?;

    if only_if_needed {
        let already_done = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM schema_maintenance WHERE task_name = $1)",
        )
        .bind(WORD_STATS_BACKFILL_TASK)
        .fetch_one(&mut *conn)
        .await?;
        let in_progress = progress.as_ref().is_some_and(|p| !p.completed);
        if already_done && !in_progress {
            return Ok(None);
        }
    }

    // Resume mid-run cursor only if an incomplete run exists with the exact same fingerprint.
    let (mut cursor, mut processed) = match progress {
        Some(p) if only_if_needed && !p.completed && p.fingerprint == expected_fp => (
            Some((p.last_chat_id, p.last_message_id)),
            p.processed_rows.max(0) as usize,
        ),
        _ => {
            let mut tx = conn.begin().await?;
            sqlx::query(
                "TRUNCATE word_stats_staging, chat_word_stats_staging, user_chat_counters_staging",
            )
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                r#"
                INSERT INTO backfill_progress (
                    task_name, last_chat_id, last_message_id, processed_rows, fingerprint, completed, updated_at
                )
                VALUES ($1, $2, $3, 0, $4, FALSE, NOW())
                ON CONFLICT (task_name) DO UPDATE SET
                    last_chat_id = EXCLUDED.last_chat_id,
                    last_message_id = EXCLUDED.last_message_id,
                    processed_rows = 0,
                    fingerprint = EXCLUDED.fingerprint,
                    completed = FALSE,
                    updated_at = NOW()
                "#,
            )
            .bind(WORD_STATS_BACKFILL_TASK)
            .bind(i64::MIN)
            .bind(i32::MIN)
            .bind(&expected_fp)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            (None, 0usize)
        }
    };

    // Stream archive in bounded keyset pages and flush each page directly into SQL staging tables
    // so peak RAM stays O(PAGE_SIZE) instead of O(total unique words in the entire database).
    const PAGE_SIZE: i64 = 2000;
    loop {
        let rows = if let Some((last_chat, last_msg)) = cursor {
            sqlx::query_as::<_, ArchiveScanRow>(
                r#"
                SELECT
                    m.chat_id,
                    m.message_id,
                    m.user_id,
                    m.text,
                    m.entities,
                    m.media_type,
                    m.reply_to_message_id,
                    m.created_at,
                    (
                        m.chat_id < 0
                        AND m.forward_origin IS NULL
                        AND m.user_id IS NOT NULL
                        AND NOT m.migrated_history
                        AND NOT COALESCE(u.is_bot, FALSE)
                    ) AS should_count,
                    m.analytics_counted,
                    m.swear_counted,
                    m.sender_chat_id
                FROM messages m
                LEFT JOIN users u ON u.user_id = m.user_id
                WHERE (m.chat_id, m.message_id) > ($1, $2)
                ORDER BY m.chat_id, m.message_id
                LIMIT $3
                "#,
            )
            .bind(last_chat)
            .bind(last_msg)
            .bind(PAGE_SIZE)
            .fetch_all(&mut *conn)
            .await?
        } else {
            sqlx::query_as::<_, ArchiveScanRow>(
                r#"
                SELECT
                    m.chat_id,
                    m.message_id,
                    m.user_id,
                    m.text,
                    m.entities,
                    m.media_type,
                    m.reply_to_message_id,
                    m.created_at,
                    (
                        m.chat_id < 0
                        AND m.forward_origin IS NULL
                        AND m.user_id IS NOT NULL
                        AND NOT m.migrated_history
                        AND NOT COALESCE(u.is_bot, FALSE)
                    ) AS should_count,
                    m.analytics_counted,
                    m.swear_counted,
                    m.sender_chat_id
                FROM messages m
                LEFT JOIN users u ON u.user_id = m.user_id
                ORDER BY m.chat_id, m.message_id
                LIMIT $1
                "#,
            )
            .bind(PAGE_SIZE)
            .fetch_all(&mut *conn)
            .await?
        };

        if rows.is_empty() {
            break;
        }
        let batch_len = rows.len();
        let last_pos = rows
            .last()
            .map(|r| (r.chat_id, r.message_id))
            .expect("non-empty batch");

        let mut counters: BTreeMap<(i64, i64), CounterTotals> = BTreeMap::new();
        let mut word_stats: BTreeMap<(i64, i64, String), (i64, DateTime<Utc>)> = BTreeMap::new();
        let mut chat_words: BTreeMap<(i64, String), i64> = BTreeMap::new();
        let mut flag_chat_ids: Vec<i64> = Vec::new();
        let mut flag_msg_ids: Vec<i32> = Vec::new();
        let mut flag_values: Vec<bool> = Vec::new();
        let mut page_counted: usize = 0;

        for row in rows {
            if row.analytics_counted != row.should_count {
                flag_chat_ids.push(row.chat_id);
                flag_msg_ids.push(row.message_id);
                flag_values.push(row.should_count);
            }
            if !row.should_count {
                continue;
            }
            let Some(user_id) = row.user_id else {
                continue;
            };
            page_counted += 1;
            let (tokens, wc, chars, emojis, is_cmd) =
                extract_text_stats(row.text.as_deref(), min_word_len);
            let entry = counters.entry((row.chat_id, user_id)).or_default();
            entry.msg_count += 1;
            entry.word_count += wc;
            entry.char_count += chars;
            entry.emoji_count += emojis;
            entry.command_count += i64::from(is_cmd);
            entry.photo_count += i64::from(row.media_type == "photo");
            entry.video_count += i64::from(row.media_type == "video");
            entry.voice_count += i64::from(row.media_type == "voice");
            entry.video_note_count += i64::from(row.media_type == "video_note");
            entry.sticker_count += i64::from(row.media_type == "sticker");
            entry.gif_count += i64::from(row.media_type == "animation");
            entry.doc_count += i64::from(row.media_type == "document" || row.media_type == "audio");
            entry.reply_count += i64::from(row.reply_to_message_id.is_some());
            entry.last_msg_at = Some(
                entry
                    .last_msg_at
                    .map_or(row.created_at, |prev| prev.max(row.created_at)),
            );
            if row.swear_counted
                && row.sender_chat_id.is_none()
                && !matches!(user_id, 777_000 | 1_087_968_824 | 136_817_688)
                && !is_cmd
                && let Some(raw_text) = row.text.as_deref()
            {
                let ents: Vec<crate::render::QuoteEntity> = row
                    .entities
                    .as_ref()
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let skip = crate::bot::telegram::extract_profanity_skip_ranges(raw_text, &ents);
                let swears =
                    i64::from(crate::features::profanity::count_profanity(raw_text, &skip));
                let tracked = wc.max(swears);
                entry.swear_count += swears;
                entry.swear_msg_count += i64::from(swears > 0);
                entry.swear_tracked_words += tracked;
                entry.max_swear_in_msg = entry.max_swear_in_msg.max(swears as i32);
                if swears > 0 {
                    entry.last_swear_at = Some(
                        entry
                            .last_swear_at
                            .map_or(row.created_at, |prev| prev.max(row.created_at)),
                    );
                }
            }

            for (word, cnt) in tokens {
                let ws_entry = word_stats
                    .entry((row.chat_id, user_id, word.clone()))
                    .or_insert((0, row.created_at));
                ws_entry.0 += cnt;
                if row.created_at > ws_entry.1 {
                    ws_entry.1 = row.created_at;
                }
                *chat_words.entry((row.chat_id, word)).or_insert(0) += cnt;
            }
        }

        let mut tx = conn.begin().await?;

        if !flag_chat_ids.is_empty() {
            sqlx::query(
                r#"
                UPDATE messages m
                SET analytics_counted = v.flag
                FROM UNNEST($1::bigint[], $2::integer[], $3::boolean[]) AS v(cid, mid, flag)
                WHERE m.chat_id = v.cid AND m.message_id = v.mid
                "#,
            )
            .bind(&flag_chat_ids)
            .bind(&flag_msg_ids)
            .bind(&flag_values)
            .execute(&mut *tx)
            .await?;
        }

        if !counters.is_empty() {
            let chat_ids: Vec<i64> = counters.keys().map(|(c, _)| *c).collect();
            let user_ids: Vec<i64> = counters.keys().map(|(_, u)| *u).collect();
            let msgs: Vec<i64> = counters.values().map(|t| t.msg_count).collect();
            let words: Vec<i64> = counters.values().map(|t| t.word_count).collect();
            let chars: Vec<i64> = counters.values().map(|t| t.char_count).collect();
            let emojis: Vec<i64> = counters.values().map(|t| t.emoji_count).collect();
            let cmds: Vec<i64> = counters.values().map(|t| t.command_count).collect();
            let photos: Vec<i64> = counters.values().map(|t| t.photo_count).collect();
            let videos: Vec<i64> = counters.values().map(|t| t.video_count).collect();
            let voices: Vec<i64> = counters.values().map(|t| t.voice_count).collect();
            let vnotes: Vec<i64> = counters.values().map(|t| t.video_note_count).collect();
            let stickers: Vec<i64> = counters.values().map(|t| t.sticker_count).collect();
            let gifs: Vec<i64> = counters.values().map(|t| t.gif_count).collect();
            let docs: Vec<i64> = counters.values().map(|t| t.doc_count).collect();
            let replies: Vec<i64> = counters.values().map(|t| t.reply_count).collect();
            let last_at: Vec<Option<DateTime<Utc>>> =
                counters.values().map(|t| t.last_msg_at).collect();
            let swear_counts: Vec<i64> = counters.values().map(|t| t.swear_count).collect();
            let swear_msg_counts: Vec<i64> = counters.values().map(|t| t.swear_msg_count).collect();
            let swear_tracked: Vec<i64> =
                counters.values().map(|t| t.swear_tracked_words).collect();
            let max_swears: Vec<i32> = counters.values().map(|t| t.max_swear_in_msg).collect();
            let last_swear: Vec<Option<DateTime<Utc>>> =
                counters.values().map(|t| t.last_swear_at).collect();
            sqlx::query(
                r#"
                INSERT INTO user_chat_counters_staging (
                    chat_id, user_id, msg_count, word_count, char_count, emoji_count, command_count,
                    photo_count, video_count, voice_count, video_note_count, sticker_count, gif_count,
                    doc_count, reply_count, forward_count, last_msg_at,
                    swear_count, swear_msg_count, swear_tracked_words, max_swear_in_msg, last_swear_at
                )
                SELECT c, u, m, w, ch, e, cmd, ph, v, vo, vn, st, g, d, r, 0, la, sc, smc, stw, msm, lsa
                FROM UNNEST(
                    $1::bigint[], $2::bigint[], $3::bigint[], $4::bigint[], $5::bigint[],
                    $6::bigint[], $7::bigint[], $8::bigint[], $9::bigint[], $10::bigint[],
                    $11::bigint[], $12::bigint[], $13::bigint[], $14::bigint[], $15::bigint[],
                    $16::timestamptz[], $17::bigint[], $18::bigint[], $19::bigint[],
                    $20::integer[], $21::timestamptz[]
                ) AS t(c, u, m, w, ch, e, cmd, ph, v, vo, vn, st, g, d, r, la, sc, smc, stw, msm, lsa)
                ON CONFLICT (chat_id, user_id) DO UPDATE SET
                    msg_count = user_chat_counters_staging.msg_count + EXCLUDED.msg_count,
                    word_count = user_chat_counters_staging.word_count + EXCLUDED.word_count,
                    char_count = user_chat_counters_staging.char_count + EXCLUDED.char_count,
                    emoji_count = user_chat_counters_staging.emoji_count + EXCLUDED.emoji_count,
                    command_count = user_chat_counters_staging.command_count + EXCLUDED.command_count,
                    photo_count = user_chat_counters_staging.photo_count + EXCLUDED.photo_count,
                    video_count = user_chat_counters_staging.video_count + EXCLUDED.video_count,
                    voice_count = user_chat_counters_staging.voice_count + EXCLUDED.voice_count,
                    video_note_count = user_chat_counters_staging.video_note_count + EXCLUDED.video_note_count,
                    sticker_count = user_chat_counters_staging.sticker_count + EXCLUDED.sticker_count,
                    gif_count = user_chat_counters_staging.gif_count + EXCLUDED.gif_count,
                    doc_count = user_chat_counters_staging.doc_count + EXCLUDED.doc_count,
                    reply_count = user_chat_counters_staging.reply_count + EXCLUDED.reply_count,
                    last_msg_at = GREATEST(user_chat_counters_staging.last_msg_at, EXCLUDED.last_msg_at),
                    swear_count = user_chat_counters_staging.swear_count + EXCLUDED.swear_count,
                    swear_msg_count = user_chat_counters_staging.swear_msg_count + EXCLUDED.swear_msg_count,
                    swear_tracked_words = user_chat_counters_staging.swear_tracked_words + EXCLUDED.swear_tracked_words,
                    max_swear_in_msg = GREATEST(user_chat_counters_staging.max_swear_in_msg, EXCLUDED.max_swear_in_msg),
                    last_swear_at = CASE
                        WHEN EXCLUDED.last_swear_at IS NULL THEN user_chat_counters_staging.last_swear_at
                        WHEN user_chat_counters_staging.last_swear_at IS NULL THEN EXCLUDED.last_swear_at
                        ELSE GREATEST(user_chat_counters_staging.last_swear_at, EXCLUDED.last_swear_at)
                    END
                "#,
            )
            .bind(&chat_ids)
            .bind(&user_ids)
            .bind(&msgs)
            .bind(&words)
            .bind(&chars)
            .bind(&emojis)
            .bind(&cmds)
            .bind(&photos)
            .bind(&videos)
            .bind(&voices)
            .bind(&vnotes)
            .bind(&stickers)
            .bind(&gifs)
            .bind(&docs)
            .bind(&replies)
            .bind(&last_at)
            .bind(&swear_counts)
            .bind(&swear_msg_counts)
            .bind(&swear_tracked)
            .bind(&max_swears)
            .bind(&last_swear)
            .execute(&mut *tx)
            .await?;
        }

        if !word_stats.is_empty() {
            const CHUNK: usize = 5000;
            let ws_items: Vec<_> = word_stats.into_iter().collect();
            for chunk in ws_items.chunks(CHUNK) {
                let cids: Vec<i64> = chunk.iter().map(|((c, _, _), _)| *c).collect();
                let uids: Vec<i64> = chunk.iter().map(|((_, u, _), _)| *u).collect();
                let words: Vec<&str> = chunk.iter().map(|((_, _, w), _)| w.as_str()).collect();
                let cnts: Vec<i64> = chunk.iter().map(|(_, (cnt, _))| *cnt).collect();
                let used: Vec<DateTime<Utc>> = chunk.iter().map(|(_, (_, ts))| *ts).collect();
                sqlx::query(
                    r#"
                    INSERT INTO word_stats_staging (chat_id, user_id, word, cnt, last_used_at)
                    SELECT c, u, w, cnt, ts
                    FROM UNNEST($1::bigint[], $2::bigint[], $3::text[], $4::bigint[], $5::timestamptz[])
                         AS t(c, u, w, cnt, ts)
                    ON CONFLICT (chat_id, user_id, word) DO UPDATE SET
                        cnt = word_stats_staging.cnt + EXCLUDED.cnt,
                        last_used_at = GREATEST(word_stats_staging.last_used_at, EXCLUDED.last_used_at)
                    "#,
                )
                .bind(&cids)
                .bind(&uids)
                .bind(&words)
                .bind(&cnts)
                .bind(&used)
                .execute(&mut *tx)
                .await?;
            }
        }

        if !chat_words.is_empty() {
            const CHUNK: usize = 5000;
            let cws_items: Vec<_> = chat_words.into_iter().collect();
            for chunk in cws_items.chunks(CHUNK) {
                let cids: Vec<i64> = chunk.iter().map(|((c, _), _)| *c).collect();
                let words: Vec<&str> = chunk.iter().map(|((_, w), _)| w.as_str()).collect();
                let cnts: Vec<i64> = chunk.iter().map(|(_, cnt)| *cnt).collect();
                sqlx::query(
                    r#"
                    INSERT INTO chat_word_stats_staging (chat_id, word, cnt)
                    SELECT c, w, cnt
                    FROM UNNEST($1::bigint[], $2::text[], $3::bigint[]) AS t(c, w, cnt)
                    ON CONFLICT (chat_id, word) DO UPDATE SET
                        cnt = chat_word_stats_staging.cnt + EXCLUDED.cnt
                    "#,
                )
                .bind(&cids)
                .bind(&words)
                .bind(&cnts)
                .execute(&mut *tx)
                .await?;
            }
        }

        processed += page_counted;
        sqlx::query(
            r#"
            UPDATE backfill_progress
            SET last_chat_id = $1,
                last_message_id = $2,
                processed_rows = $3,
                updated_at = NOW()
            WHERE task_name = $4
            "#,
        )
        .bind(last_pos.0)
        .bind(last_pos.1)
        .bind(processed as i64)
        .bind(WORD_STATS_BACKFILL_TASK)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        cursor = Some(last_pos);

        if (batch_len as i64) < PAGE_SIZE {
            break;
        }
    }

    // Atomic swap from staging tables into live analytics tables in the same table order
    // (`user_chat_counters` -> `word_stats` -> `chat_word_stats`) used by live ingest.
    let mut swap_tx = conn.begin().await?;
    sqlx::query("DELETE FROM user_chat_counters")
        .execute(&mut *swap_tx)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO user_chat_counters (
            chat_id, user_id, msg_count, word_count, char_count, emoji_count, command_count,
            photo_count, video_count, voice_count, video_note_count, sticker_count, gif_count,
            doc_count, reply_count, forward_count, last_msg_at,
            swear_count, swear_msg_count, swear_tracked_words, max_swear_in_msg, last_swear_at
        )
        SELECT
            chat_id, user_id, msg_count, word_count, char_count, emoji_count, command_count,
            photo_count, video_count, voice_count, video_note_count, sticker_count, gif_count,
            doc_count, reply_count, forward_count, last_msg_at,
            swear_count, swear_msg_count, swear_tracked_words, max_swear_in_msg, last_swear_at
        FROM user_chat_counters_staging
        "#,
    )
    .execute(&mut *swap_tx)
    .await?;

    sqlx::query("DELETE FROM word_stats")
        .execute(&mut *swap_tx)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO word_stats (chat_id, user_id, word, cnt, last_used_at)
        SELECT chat_id, user_id, word, cnt, last_used_at
        FROM word_stats_staging
        "#,
    )
    .execute(&mut *swap_tx)
    .await?;

    sqlx::query("DELETE FROM chat_word_stats")
        .execute(&mut *swap_tx)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO chat_word_stats (chat_id, word, cnt)
        SELECT chat_id, word, cnt
        FROM chat_word_stats_staging
        "#,
    )
    .execute(&mut *swap_tx)
    .await?;

    sqlx::query("TRUNCATE word_stats_staging, chat_word_stats_staging, user_chat_counters_staging")
        .execute(&mut *swap_tx)
        .await?;

    sqlx::query(
        "UPDATE backfill_progress SET completed = TRUE, updated_at = NOW() WHERE task_name = $1",
    )
    .bind(WORD_STATS_BACKFILL_TASK)
    .execute(&mut *swap_tx)
    .await?;

    sqlx::query(
        "INSERT INTO schema_maintenance (task_name) VALUES ($1) ON CONFLICT (task_name) DO NOTHING",
    )
    .bind(WORD_STATS_BACKFILL_TASK)
    .execute(&mut *swap_tx)
    .await?;

    swap_tx.commit().await?;
    Ok(Some(processed))
}

#[derive(FromRow)]
struct ChatCombinedRow {
    title: String,
    msgs: i64,
    stickers: i64,
    gifs: i64,
    videos: i64,
    photos: i64,
    voices: i64,
    files: i64,
    first_seen: Option<DateTime<Utc>>,
}

pub async fn get_all_chat_activity_ranks(pool: &PgPool) -> AppResult<HashMap<i64, i64>> {
    let rows = sqlx::query_as::<_, (i64, i64)>(
        r#"
        SELECT chat_id, RANK() OVER (ORDER BY SUM(msg_count) DESC)::BIGINT AS rnk
        FROM user_chat_counters
        WHERE chat_id < 0
        GROUP BY chat_id
        "#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

pub async fn get_chat_activity_rank(pool: &PgPool, chat_id: i64) -> AppResult<i64> {
    let rank = sqlx::query_scalar::<_, i64>(
        r#"
        WITH ranked AS (
            SELECT chat_id, RANK() OVER (ORDER BY SUM(msg_count) DESC)::BIGINT AS rnk
            FROM user_chat_counters
            WHERE chat_id < 0
            GROUP BY chat_id
        )
        SELECT COALESCE((SELECT rnk FROM ranked WHERE chat_id = $1), 1)
        "#,
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await?;
    Ok(rank)
}

pub async fn get_chat_stats(pool: &PgPool, chat_id: i64) -> AppResult<ChatStatSummary> {
    get_chat_stats_with_rank(pool, chat_id, None).await
}

pub async fn get_chat_stats_with_rank(
    pool: &PgPool,
    chat_id: i64,
    precomputed_rank: Option<i64>,
) -> AppResult<ChatStatSummary> {
    let combined_fut = sqlx::query_as::<_, ChatCombinedRow>(
        r#"
        SELECT
            COALESCE((SELECT title FROM chats WHERE chat_id = $1), 'Этот чат') AS title,
            COALESCE(SUM(msg_count), 0)::BIGINT AS msgs,
            COALESCE(SUM(sticker_count), 0)::BIGINT AS stickers,
            COALESCE(SUM(gif_count), 0)::BIGINT AS gifs,
            COALESCE(SUM(video_count + video_note_count), 0)::BIGINT AS videos,
            COALESCE(SUM(photo_count), 0)::BIGINT AS photos,
            COALESCE(SUM(voice_count), 0)::BIGINT AS voices,
            COALESCE(SUM(doc_count), 0)::BIGINT AS files,
            COALESCE(
                (SELECT created_at FROM messages WHERE chat_id = $1 ORDER BY created_at ASC LIMIT 1),
                (SELECT created_at FROM chats WHERE chat_id = $1)
            ) AS first_seen
        FROM user_chat_counters
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .fetch_one(pool);

    let (row, rank) = match precomputed_rank {
        Some(r) => (combined_fut.await?, r),
        None => {
            let (row_res, rank_res) =
                tokio::join!(combined_fut, get_chat_activity_rank(pool, chat_id));
            (row_res?, rank_res?)
        }
    };

    let tracking_days = row
        .first_seen
        .map(|ts| ((Utc::now() - ts).num_days()).max(1))
        .unwrap_or(1);

    Ok(ChatStatSummary {
        title: row.title,
        total_messages: row.msgs,
        stickers: row.stickers,
        gifs: row.gifs,
        videos: row.videos,
        photos: row.photos,
        voices: row.voices,
        files: row.files,
        activity_rank: rank,
        tracking_days,
        first_seen: row.first_seen,
    })
}

pub async fn get_chat_stats_for_period(
    pool: &PgPool,
    chat_id: i64,
    period: StatsPeriod,
    precomputed_rank: Option<i64>,
) -> AppResult<ChatStatSummary> {
    let Some(since) = period.since(Utc::now()) else {
        return get_chat_stats_with_rank(pool, chat_id, precomputed_rank).await;
    };
    let row = sqlx::query_as::<_, ChatCombinedRow>(
        r#"
        SELECT
            COALESCE((SELECT title FROM chats WHERE chat_id = $1), 'Этот чат') AS title,
            COUNT(*)::BIGINT AS msgs,
            COUNT(*) FILTER (WHERE media_type = 'sticker')::BIGINT AS stickers,
            COUNT(*) FILTER (WHERE media_type = 'animation')::BIGINT AS gifs,
            COUNT(*) FILTER (WHERE media_type IN ('video', 'video_note'))::BIGINT AS videos,
            COUNT(*) FILTER (WHERE media_type = 'photo')::BIGINT AS photos,
            COUNT(*) FILTER (WHERE media_type = 'voice')::BIGINT AS voices,
            COUNT(*) FILTER (WHERE media_type IN ('document', 'audio'))::BIGINT AS files,
            COALESCE(
                (SELECT created_at FROM messages WHERE chat_id = $1 ORDER BY created_at ASC LIMIT 1),
                (SELECT created_at FROM chats WHERE chat_id = $1)
            ) AS first_seen
        FROM messages
        WHERE chat_id = $1
          AND created_at >= $2
          AND analytics_counted = TRUE
        "#,
    )
    .bind(chat_id)
    .bind(since)
    .fetch_one(pool)
    .await?;

    let tracking_days = row
        .first_seen
        .map(|ts| ((Utc::now() - ts).num_days()).max(1))
        .unwrap_or(1);

    Ok(ChatStatSummary {
        title: row.title,
        total_messages: row.msgs,
        stickers: row.stickers,
        gifs: row.gifs,
        videos: row.videos,
        photos: row.photos,
        voices: row.voices,
        files: row.files,
        activity_rank: precomputed_rank.unwrap_or(0),
        tracking_days,
        first_seen: row.first_seen,
    })
}

pub async fn get_chat_top_members(
    pool: &PgPool,
    chat_id: i64,
    period: StatsPeriod,
    limit: i64,
) -> AppResult<Vec<ChatTopMember>> {
    let rows = match period.since(Utc::now()) {
        None => {
            sqlx::query_as::<_, ChatTopMember>(
                r#"
                SELECT
                    ucc.user_id,
                    COALESCE(
                        NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                        NULLIF(u.username, ''),
                        'id:' || ucc.user_id::TEXT
                    ) AS display_name,
                    ucc.msg_count
                FROM user_chat_counters ucc
                LEFT JOIN users u ON u.user_id = ucc.user_id
                WHERE ucc.chat_id = $1
                  AND ucc.msg_count > 0
                ORDER BY ucc.msg_count DESC, ucc.user_id ASC
                LIMIT $2
                "#,
            )
            .bind(chat_id)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        Some(since) => {
            sqlx::query_as::<_, ChatTopMember>(
                r#"
                SELECT
                    m.user_id,
                    COALESCE(
                        NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                        NULLIF(u.username, ''),
                        'id:' || m.user_id::TEXT
                    ) AS display_name,
                    COUNT(*)::BIGINT AS msg_count
                FROM messages m
                LEFT JOIN users u ON u.user_id = m.user_id
                WHERE m.chat_id = $1
                  AND m.created_at >= $2
                  AND m.analytics_counted = TRUE
                  AND m.user_id IS NOT NULL
                GROUP BY m.user_id, u.first_name, u.last_name, u.username
                ORDER BY msg_count DESC, m.user_id ASC
                LIMIT $3
                "#,
            )
            .bind(chat_id)
            .bind(since)
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
    };
    Ok(rows)
}

#[derive(FromRow)]
struct UserAndChatTotalsRow {
    user_msgs: i64,
    chat_msgs: i64,
    user_stickers: i64,
    chat_stickers: i64,
    user_gifs: i64,
    chat_gifs: i64,
    user_videos: i64,
    chat_videos: i64,
    user_photos: i64,
    chat_photos: i64,
    user_voices: i64,
    chat_voices: i64,
    user_files: i64,
    chat_files: i64,
    user_commands: i64,
    chat_commands: i64,
}

pub async fn get_user_chat_stats(
    pool: &PgPool,
    chat_id: i64,
    user_id: i64,
) -> AppResult<Option<UserChatStatSummary>> {
    let totals = sqlx::query_as::<_, UserAndChatTotalsRow>(
        r#"
        SELECT
            COALESCE(SUM(msg_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_msgs,
            COALESCE(SUM(msg_count), 0)::BIGINT AS chat_msgs,
            COALESCE(SUM(sticker_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_stickers,
            COALESCE(SUM(sticker_count), 0)::BIGINT AS chat_stickers,
            COALESCE(SUM(gif_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_gifs,
            COALESCE(SUM(gif_count), 0)::BIGINT AS chat_gifs,
            COALESCE(SUM(video_count + video_note_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_videos,
            COALESCE(SUM(video_count + video_note_count), 0)::BIGINT AS chat_videos,
            COALESCE(SUM(photo_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_photos,
            COALESCE(SUM(photo_count), 0)::BIGINT AS chat_photos,
            COALESCE(SUM(voice_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_voices,
            COALESCE(SUM(voice_count), 0)::BIGINT AS chat_voices,
            COALESCE(SUM(doc_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_files,
            COALESCE(SUM(doc_count), 0)::BIGINT AS chat_files,
            COALESCE(SUM(command_count) FILTER (WHERE user_id = $2), 0)::BIGINT AS user_commands,
            COALESCE(SUM(command_count), 0)::BIGINT AS chat_commands
        FROM user_chat_counters
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_one(pool)
    .await?;

    if totals.user_msgs == 0 {
        return Ok(None);
    }

    let lexicon_fut = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)::BIGINT FROM word_stats WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_one(pool);

    let top_words_fut = sqlx::query_as::<_, WordCount>(
        r#"
        SELECT word, cnt
        FROM word_stats
        WHERE chat_id = $1 AND user_id = $2
        ORDER BY cnt DESC, word ASC
        LIMIT 5
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_all(pool);

    let (lexicon_size, top_words) = tokio::try_join!(lexicon_fut, top_words_fut)?;

    Ok(Some(UserChatStatSummary {
        user_messages: totals.user_msgs,
        chat_messages: totals.chat_msgs,
        stickers: totals.user_stickers,
        chat_stickers: totals.chat_stickers,
        photos: totals.user_photos,
        chat_photos: totals.chat_photos,
        gifs: totals.user_gifs,
        chat_gifs: totals.chat_gifs,
        videos: totals.user_videos,
        chat_videos: totals.chat_videos,
        voices: totals.user_voices,
        chat_voices: totals.chat_voices,
        files: totals.user_files,
        chat_files: totals.chat_files,
        commands: totals.user_commands,
        chat_commands: totals.chat_commands,
        lexicon_size,
        top_words,
    }))
}

#[derive(FromRow)]
struct GlobalTotalsRow {
    total_messages: i64,
    total_words: i64,
    total_emojis: i64,
    common_chats: i64,
}

pub async fn get_user_global_stats(
    pool: &PgPool,
    user_id: i64,
) -> AppResult<UserGlobalStatSummary> {
    let totals_fut = sqlx::query_as::<_, GlobalTotalsRow>(
        r#"
        SELECT
            COALESCE(SUM(msg_count), 0)::BIGINT AS total_messages,
            COALESCE(SUM(word_count), 0)::BIGINT AS total_words,
            COALESCE(SUM(emoji_count), 0)::BIGINT AS total_emojis,
            COUNT(*)::BIGINT AS common_chats
        FROM user_chat_counters
        WHERE user_id = $1 AND chat_id < 0
        "#,
    )
    .bind(user_id)
    .fetch_one(pool);

    let lexicon_fut = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(DISTINCT word)::BIGINT FROM word_stats WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_one(pool);

    let top_words_fut = get_user_top_words(pool, user_id, 5);

    let (totals_res, lexicon_res, top_words_res) =
        tokio::join!(totals_fut, lexicon_fut, top_words_fut);

    let totals = totals_res?;
    let lexicon_size = lexicon_res?;
    let top_words = top_words_res?;

    Ok(UserGlobalStatSummary {
        total_messages: totals.total_messages,
        total_words: totals.total_words,
        total_emojis: totals.total_emojis,
        lexicon_size,
        common_chats: totals.common_chats,
        top_words,
    })
}

pub async fn get_user_top_words(
    pool: &PgPool,
    user_id: i64,
    limit: i64,
) -> AppResult<Vec<WordCount>> {
    let rows = sqlx::query_as::<_, WordCount>(
        r#"
        SELECT word, SUM(cnt)::BIGINT AS cnt
        FROM word_stats
        WHERE user_id = $1
        GROUP BY word
        ORDER BY cnt DESC, word ASC
        LIMIT $2
        "#,
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_chat_top_words(
    pool: &PgPool,
    chat_id: i64,
    limit: i64,
) -> AppResult<Vec<WordCount>> {
    let rows = sqlx::query_as::<_, WordCount>(
        r#"
        SELECT word, cnt
        FROM chat_word_stats
        WHERE chat_id = $1
        ORDER BY cnt DESC, word ASC
        LIMIT $2
        "#,
    )
    .bind(chat_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_chat_top_words_for_period(
    pool: &PgPool,
    chat_id: i64,
    period: StatsPeriod,
    min_word_len: usize,
    limit: usize,
) -> AppResult<Vec<WordCount>> {
    let Some(since) = period.since(Utc::now()) else {
        return get_chat_top_words(pool, chat_id, limit as i64).await;
    };
    let texts = sqlx::query_scalar::<_, String>(
        r#"
        SELECT text
        FROM messages
        WHERE chat_id = $1
          AND created_at >= $2
          AND analytics_counted = TRUE
          AND text IS NOT NULL
        ORDER BY created_at DESC
        LIMIT 5000
        "#,
    )
    .bind(chat_id)
    .bind(since)
    .fetch_all(pool)
    .await?;

    let ranked = tokio::task::spawn_blocking(move || {
        let mut counts: HashMap<String, i64> = HashMap::new();
        for text in texts {
            let (tokens, ..) = extract_text_stats(Some(&text), min_word_len);
            for (word, cnt) in tokens {
                *counts.entry(word).or_insert(0) += cnt;
            }
        }
        let mut ranked: Vec<WordCount> = counts
            .into_iter()
            .map(|(word, cnt)| WordCount { word, cnt })
            .collect();
        ranked.sort_by(|a, b| b.cnt.cmp(&a.cnt).then_with(|| a.word.cmp(&b.word)));
        ranked.truncate(limit);
        ranked
    })
    .await
    .map_err(|e| anyhow::anyhow!("top words tokenization task failed: {e}"))?;
    Ok(ranked)
}
