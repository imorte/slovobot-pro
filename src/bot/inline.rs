//! Inline mode (`@slovobot_pro_bot ...`):
//! - Empty query or `gif`: approved GIFs from the global server pool (`media_pool`).
//! - `anek [topic]`: cached jokes from `anek_cache`.
//! - `q <text>`: instant stylized quote message from the caller's own text.
//!
//! Privacy invariant: Telegram `InlineQuery` never provides the active group `chat_id`,
//! so inline mode NEVER exposes private group messages or per-chat stickerpacks
//! (Gold Pool search lives inside `/app` Mini App where `chat_id` is verified live).

use teloxide::payloads::AnswerInlineQuerySetters;
use teloxide::prelude::*;
use teloxide::types::{
    InlineQuery, InlineQueryResult, InlineQueryResultArticle, InlineQueryResultCachedGif,
    InputMessageContent, InputMessageContentText, ParseMode, Update,
};
use tg_raw::BotApi10Ext;
use tracing::{Instrument, field, info_span, warn};

use crate::bot::{AppBot, AppState};
use crate::error::AppResult;
use crate::features::text::escape_html;
use crate::observability::{HandlerKind, UpdateKind};

const INLINE_GIF_LIMIT: i64 = 15;
const INLINE_ANEK_LIMIT: i64 = 8;

/// Top-level teloxide endpoint for `Update::filter_inline_query()`.
pub async fn handle_inline_query(
    bot: AppBot,
    q: InlineQuery,
    state: AppState,
) -> ResponseResult<()> {
    state.metrics.record_poll_ok();
    state.metrics.record_update(UpdateKind::CallbackQuery);
    state.metrics.record_inline_query();
    let raw = q.query.trim();
    let lower = raw.to_lowercase();
    let mode = if raw.starts_with("q ")
        || raw.starts_with("Q ")
        || raw.starts_with("ц ")
        || raw.starts_with("Ц ")
    {
        "quote"
    } else if lower == "anek"
        || lower.starts_with("anek ")
        || lower == "анек"
        || lower.starts_with("анек ")
    {
        "anek"
    } else if lower.is_empty() || lower == "gif" || lower == "гиф" {
        "gif"
    } else {
        "default"
    };
    let span = info_span!(
        "tg.inline_query",
        otel.kind = "server",
        inline.mode = mode,
        inline.results = field::Empty,
        error.kind = field::Empty,
    );
    async {
        if let Err(err) = process_inline_query(&bot, &q, &state).await {
            crate::observability::record_span_error(&err);
            state
                .metrics
                .record_handler_error(HandlerKind::CallbackQuery, &err);
            warn!(error = %err, "error handling inline query");
        }
    }
    .instrument(span)
    .await;
    Ok(())
}

async fn process_inline_query(bot: &AppBot, q: &InlineQuery, state: &AppState) -> AppResult<()> {
    let raw = q.query.trim();
    let lower = raw.to_lowercase();
    let mut results: Vec<InlineQueryResult> = Vec::new();

    if let Some(quote_text) = raw
        .strip_prefix("q ")
        .or_else(|| raw.strip_prefix("Q "))
        .or_else(|| raw.strip_prefix("ц "))
        .or_else(|| raw.strip_prefix("Ц "))
    {
        let clean = quote_text.trim();
        if !clean.is_empty() {
            let full = q.from.full_name();
            let author = escape_html(&full);
            let body: String = clean.chars().take(500).collect();
            let html = format!(
                "<blockquote>«{}»</blockquote>\n<i>© {}</i>",
                escape_html(&body),
                author
            );
            let title: String = body.chars().take(60).collect();
            let article = InlineQueryResultArticle::new(
                format!("q_{}", q.id.0),
                format!("💬 Цитата: {title}"),
                InputMessageContent::Text(
                    InputMessageContentText::new(html).parse_mode(ParseMode::Html),
                ),
            )
            .description(format!("Отправить цитату от имени {}", q.from.full_name()));
            results.push(InlineQueryResult::Article(article));
        }
    } else if lower == "anek"
        || lower == "анек"
        || lower.starts_with("anek ")
        || lower.starts_with("анек ")
    {
        let term = raw
            .split_once(char::is_whitespace)
            .map(|(_, rest)| rest.trim())
            .unwrap_or("");
        append_anek_results(state, term, &mut results).await?;
    } else if lower == "gif" || lower == "гиф" || lower.starts_with("gif ") {
        append_gif_results(state, &mut results).await?;
    } else if raw.is_empty() {
        append_gif_results(state, &mut results).await?;
        append_anek_results(state, "", &mut results).await?;
    } else {
        // Free-text query: offer instant quote + matching jokes from anek_cache.
        let full = q.from.full_name();
        let author = escape_html(&full);
        let body: String = raw.chars().take(500).collect();
        let html = format!(
            "<blockquote>«{}»</blockquote>\n<i>© {}</i>",
            escape_html(&body),
            author
        );
        let title: String = body.chars().take(60).collect();
        let article = InlineQueryResultArticle::new(
            format!("qf_{}", q.id.0),
            format!("💬 Цитата: {title}"),
            InputMessageContent::Text(
                InputMessageContentText::new(html).parse_mode(ParseMode::Html),
            ),
        )
        .description("Отправить как оформленную цитату");
        results.push(InlineQueryResult::Article(article));
        append_anek_results(state, raw, &mut results).await?;
    }

    tracing::Span::current().record("inline.results", results.len() as i64);
    bot.answer_inline_query(q.id.clone(), results)
        .cache_time(15)
        .is_personal(true)
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err))?;

    Ok(())
}

/// Top-level handler for Bot API 10.x updates not yet typed in `teloxide 0.17`
/// (`UpdateKind::Error(raw)`): handles `guest_message` via `answerGuestQuery`
/// using the same stateless content sources as inline mode (no group archive leakage).
pub async fn handle_guest_or_unknown_update(
    bot: AppBot,
    update: Update,
    state: AppState,
) -> ResponseResult<()> {
    let Some(gm) = tg_raw::extract_guest_message(&update) else {
        return Ok(());
    };
    state.metrics.record_poll_ok();
    state.metrics.record_guest_query();

    let bot_tag = format!("@{}", state.bot_username.to_lowercase());
    let cleaned: String = gm
        .query_text()
        .split_whitespace()
        .filter(|tok| tok.to_lowercase() != bot_tag)
        .collect::<Vec<_>>()
        .join(" ");
    let raw = cleaned.trim();
    let lower = raw.to_lowercase();

    let mut results: Vec<InlineQueryResult> = Vec::new();
    let res: AppResult<()> = if let Some(quote_text) = raw
        .strip_prefix("q ")
        .or_else(|| raw.strip_prefix("Q "))
        .or_else(|| raw.strip_prefix("ц "))
        .or_else(|| raw.strip_prefix("Ц "))
    {
        let clean = quote_text.trim();
        if !clean.is_empty() {
            let author = gm
                .from
                .as_ref()
                .map(|u| escape_html(&u.full_name()).into_owned())
                .unwrap_or_else(|| "Гость".to_owned());
            let body: String = clean.chars().take(500).collect();
            let html = format!(
                "<blockquote>«{}»</blockquote>\n<i>© {}</i>",
                escape_html(&body),
                author
            );
            results.push(InlineQueryResult::Article(InlineQueryResultArticle::new(
                format!("gq_{}", gm.guest_query_id),
                "💬 Цитата",
                InputMessageContent::Text(
                    InputMessageContentText::new(html).parse_mode(ParseMode::Html),
                ),
            )));
        }
        Ok(())
    } else if lower == "gif" || lower == "гиф" || lower.starts_with("gif ") {
        append_gif_results(&state, &mut results).await
    } else {
        let term_raw = if lower == "anek" || lower == "анек" {
            ""
        } else if lower.starts_with("anek ") || lower.starts_with("анек ") {
            raw.split_once(char::is_whitespace)
                .map(|(_, rest)| rest.trim())
                .unwrap_or("")
        } else {
            raw
        };
        let bounded_term: String = term_raw.chars().take(64).collect();
        append_anek_results(&state, &bounded_term, &mut results).await
    };

    if let Err(err) = res {
        warn!(error = %err, "failed building guest_message response");
        return Ok(());
    }

    let first = results.into_iter().next().unwrap_or_else(|| {
        InlineQueryResult::Article(InlineQueryResultArticle::new(
            format!("gq_empty_{}", gm.guest_query_id),
            "Ничего не нашлось",
            InputMessageContent::Text(
                InputMessageContentText::new(
                    "Ничего не нашлось. Попробуйте <code>anek</code>, <code>gif</code> или <code>q текст</code>.",
                )
                .parse_mode(ParseMode::Html),
            ),
        ))
    });
    if let Err(err) = bot
        .answer_guest_query(gm.guest_query_id, first)
        .timeout(std::time::Duration::from_secs(5))
        .await
    {
        warn!(error = %err.request_error, "answerGuestQuery failed");
    }
    Ok(())
}

async fn append_gif_results(
    state: &AppState,
    results: &mut Vec<InlineQueryResult>,
) -> AppResult<()> {
    // Privacy invariant: never expose group-scoped GIFs in cross-chat inline / guest mode.
    if !state.cfg.storage.is_global_gif_pool() {
        return Ok(());
    }
    let rows: Vec<(i64, String)> = sqlx::query_as(
        r#"
        SELECT id, file_id
        FROM media_pool
        WHERE pool_kind = 'gif'
          AND status = 'approved'
        ORDER BY rank_score DESC, rand_key ASC
        LIMIT $1
        "#,
    )
    .bind(INLINE_GIF_LIMIT)
    .fetch_all(state.db.pool())
    .await?;

    for (id, file_id) in rows {
        results.push(InlineQueryResult::CachedGif(
            InlineQueryResultCachedGif::new(format!("gif_{id}"), teloxide::types::FileId(file_id)),
        ));
    }
    Ok(())
}

async fn append_anek_results(
    state: &AppState,
    term: &str,
    results: &mut Vec<InlineQueryResult>,
) -> AppResult<()> {
    let rows: Vec<(i64, String)> = if term.is_empty() {
        sqlx::query_as(
            r#"
            SELECT id, text
            FROM anek_cache
            ORDER BY times_shown ASC, id DESC
            LIMIT $1
            "#,
        )
        .bind(INLINE_ANEK_LIMIT)
        .fetch_all(state.db.pool())
        .await?
    } else {
        let escaped = term
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pattern = format!("%{escaped}%");
        sqlx::query_as(
            r#"
            SELECT id, text
            FROM anek_cache
            WHERE text ILIKE $1 ESCAPE '\'
            ORDER BY id DESC
            LIMIT $2
            "#,
        )
        .bind(pattern)
        .bind(INLINE_ANEK_LIMIT)
        .fetch_all(state.db.pool())
        .await?
    };

    for (id, text) in rows {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let title: String = trimmed
            .lines()
            .next()
            .unwrap_or(trimmed)
            .chars()
            .take(64)
            .collect();
        let desc: String = trimmed.chars().take(120).collect();
        let body: String = trimmed.chars().take(3800).collect();
        let article = InlineQueryResultArticle::new(
            format!("anek_{id}"),
            format!("😂 {title}"),
            InputMessageContent::Text(
                InputMessageContentText::new(escape_html(&body)).parse_mode(ParseMode::Html),
            ),
        )
        .description(desc);
        results.push(InlineQueryResult::Article(article));
    }
    Ok(())
}
