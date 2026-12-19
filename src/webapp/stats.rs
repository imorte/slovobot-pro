use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::json;
use teloxide::payloads::SavePreparedInlineMessageSetters;
use teloxide::prelude::*;
use teloxide::types::{
    InlineKeyboardButton, InlineKeyboardMarkup, InlineQueryResult, InlineQueryResultArticle,
    InlineQueryResultCachedSticker, InputMessageContent, InputMessageContentText, ParseMode,
    UserId,
};
use tracing::warn;

use crate::bot::avatar::fetch_user_avatar;
use crate::db::stats::{self as db_stats, StatsPeriod};
use crate::features::text::{capitalize_first, escape_html, format_number, plural_ru};
use crate::render::StatCardInput;
use crate::webapp::auth::LaunchTab;
use crate::webapp::build_direct_link;
use crate::webapp::middleware::{
    ApiError, VerifiedWebAppUser, WebAppRuntime, api_error, verify_chat_member,
};

#[derive(Debug, Deserialize)]
pub struct ChatPeriodQuery {
    pub chat_id: i64,
    #[serde(default)]
    pub period: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ChatOnlyQuery {
    pub chat_id: i64,
}

#[derive(Debug, Deserialize)]
pub struct ShareMeRequest {
    pub chat_id: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct RepRankRow {
    display_name: String,
    balance: i64,
}

#[derive(Debug, sqlx::FromRow)]
struct HeatmapCell {
    dow: i32,
    hour: i32,
    cnt: i64,
}

pub fn stats_routes() -> axum::Router<Arc<WebAppRuntime>> {
    axum::Router::new()
        .route("/api/v1/stats/overview", get(overview_handler))
        .route("/api/v1/stats/heatmap", get(heatmap_handler))
        .route("/api/v1/stats/me", get(me_handler))
        .route("/api/v1/stats/me/card", get(me_card_handler))
        .route("/api/v1/stats/me/share", post(me_share_handler))
        .route("/api/v1/stats/categories", get(categories_handler))
        .route("/api/v1/quotes/search", get(quotes_search_handler))
        .route("/api/v1/quotes/share", post(quotes_share_handler))
}

async fn overview_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<ChatPeriodQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    let period = query
        .period
        .as_deref()
        .and_then(StatsPeriod::from_code)
        .unwrap_or(StatsPeriod::Days30);
    let pool = rt.state.db.pool();

    let summary = db_stats::get_chat_stats_for_period(pool, query.chat_id, period, None)
        .await
        .map_err(|err| {
            warn!(chat_id = query.chat_id, error = %err, "webapp stats overview failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось загрузить статистику чата.",
            )
        })?;

    let top_members = db_stats::get_chat_top_members(pool, query.chat_id, period, 15)
        .await
        .unwrap_or_default();
    let top_words = db_stats::get_chat_top_words_for_period(
        pool,
        query.chat_id,
        period,
        rt.state.cfg.analytics.min_word_len,
        20,
    )
    .await
    .unwrap_or_default();
    let rep_top: Vec<RepRankRow> = sqlx::query_as(
        r#"
        SELECT
            COALESCE(NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''), '@' || u.username, 'Участник') AS display_name,
            rb.balance
        FROM rep_balances rb
        JOIN users u ON u.user_id = rb.user_id
        WHERE rb.chat_id = $1 AND rb.balance > 0
        ORDER BY rb.balance DESC, u.updated_at ASC, u.user_id ASC
        LIMIT 10
        "#,
    )
    .bind(query.chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    Ok(Json(json!({
        "period": period.as_code(),
        "summary": {
            "title": summary.title,
            "total_messages": summary.total_messages,
            "stickers": summary.stickers,
            "gifs": summary.gifs,
            "videos": summary.videos,
            "photos": summary.photos,
            "voices": summary.voices,
            "files": summary.files,
            "tracking_days": summary.tracking_days,
        },
        "top_members": top_members.into_iter().enumerate().map(|(i, m)| json!({
            "rank": i + 1,
            "name": m.display_name,
            "messages": m.msg_count,
        })).collect::<Vec<_>>(),
        "top_words": top_words.into_iter().map(|w| json!({
            "word": w.word,
            "count": w.cnt,
        })).collect::<Vec<_>>(),
        "reputation_top": rep_top.into_iter().enumerate().map(|(i, r)| json!({
            "rank": i + 1,
            "name": r.display_name,
            "balance": r.balance,
        })).collect::<Vec<_>>(),
    })))
}

async fn heatmap_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<ChatOnlyQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    if let Some(cached) = rt.heatmap_cache.get(&query.chat_id).await {
        return Ok(Json(cached));
    }
    let pool = rt.state.db.pool();

    let tz: String = sqlx::query_scalar(
        r#"
        SELECT COALESCE(
            (SELECT p.name
             FROM daily_game_settings d
             JOIN pg_timezone_names p ON p.name = d.timezone
             WHERE d.chat_id = $1),
            'Europe/Moscow'
        )
        "#,
    )
    .bind(query.chat_id)
    .fetch_one(pool)
    .await
    .unwrap_or_else(|_| "Europe/Moscow".to_owned());

    let cells: Vec<HeatmapCell> = sqlx::query_as(
        r#"
        SELECT
            ((EXTRACT(ISODOW FROM (created_at AT TIME ZONE $2))::INT) - 1) AS dow,
            EXTRACT(HOUR FROM (created_at AT TIME ZONE $2))::INT AS hour,
            COUNT(*)::BIGINT AS cnt
        FROM messages
        WHERE chat_id = $1
          AND created_at >= NOW() - INTERVAL '90 days'
        GROUP BY 1, 2
        "#,
    )
    .bind(query.chat_id)
    .bind(&tz)
    .fetch_all(pool)
    .await
    .map_err(|err| {
        warn!(chat_id = query.chat_id, error = %err, "webapp heatmap query failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось построить тепловую карту.",
        )
    })?;

    let mut grid = [[0i64; 24]; 7];
    let mut max_val = 0i64;
    for cell in cells {
        if (0..7).contains(&cell.dow) && (0..24).contains(&cell.hour) {
            grid[cell.dow as usize][cell.hour as usize] = cell.cnt;
            if cell.cnt > max_val {
                max_val = cell.cnt;
            }
        }
    }

    let payload = json!({
        "timezone": tz,
        "days_window": 90,
        "max": max_val,
        "grid": grid,
    });
    rt.heatmap_cache
        .insert(query.chat_id, payload.clone())
        .await;
    Ok(Json(payload))
}

async fn me_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<ChatOnlyQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    let pool = rt.state.db.pool();

    let stat = db_stats::get_user_chat_stats(pool, query.chat_id, user.user.id)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось загрузить вашу статистику.",
            )
        })?;
    let rep_balance: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT balance FROM rep_balances WHERE chat_id = $1 AND user_id = $2), 0)",
    )
    .bind(query.chat_id)
    .bind(user.user.id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    let Some(s) = stat else {
        return Ok(Json(json!({
            "has_data": false,
            "reputation": rep_balance,
        })));
    };

    let share_pct = if s.chat_messages > 0 {
        (s.user_messages as f64 / s.chat_messages as f64) * 100.0
    } else {
        0.0
    };

    Ok(Json(json!({
        "has_data": true,
        "messages": s.user_messages,
        "chat_messages": s.chat_messages,
        "share_pct": (share_pct * 10.0).round() / 10.0,
        "lexicon_size": s.lexicon_size,
        "reputation": rep_balance,
        "media": {
            "stickers": s.stickers,
            "photos": s.photos,
            "gifs": s.gifs,
            "videos": s.videos,
            "voices": s.voices,
            "files": s.files,
        },
        "top_words": s.top_words.into_iter().map(|w| json!({
            "word": w.word,
            "count": w.cnt,
        })).collect::<Vec<_>>(),
        "card_url": format!("/api/v1/stats/me/card?chat_id={}", query.chat_id),
    })))
}

async fn me_card_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<ChatOnlyQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Response, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    let pool = rt.state.db.pool();

    let stat = db_stats::get_user_chat_stats(pool, query.chat_id, user.user.id)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось загрузить данные для карточки.",
            )
        })?
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "no_stats",
                "В этом чате пока недостаточно сообщений для карточки.",
            )
        })?;

    let chat_title: String = sqlx::query_scalar("SELECT title FROM chats WHERE chat_id = $1")
        .bind(query.chat_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "Групповой чат".to_owned());

    let avatar = fetch_user_avatar(&rt.bot, &rt.state, user.user.id).await;
    let share_pct = if stat.chat_messages > 0 {
        (stat.user_messages as f64 / stat.chat_messages as f64) * 100.0
    } else {
        0.0
    };
    let top_word = stat
        .top_words
        .first()
        .map(|w| capitalize_first(&w.word))
        .unwrap_or_else(|| "Пока мало данных".to_owned());

    let card_input = StatCardInput {
        display_name: user.user.display_name(),
        user_id: user.user.id,
        subtitle: format!("В чате «{chat_title}»"),
        avatar_rgba: avatar,
        metric_1_label: "Сообщений".to_owned(),
        metric_1_value: format_number(stat.user_messages),
        metric_2_label: "Вклад в чат".to_owned(),
        metric_2_value: format!("{share_pct:.1}%"),
        metric_3_label: "Словарный запас".to_owned(),
        metric_3_value: format!(
            "{} {}",
            format_number(stat.lexicon_size),
            plural_ru(stat.lexicon_size, "слово", "слова", "слов")
        ),
        metric_4_label: "Главное слово".to_owned(),
        metric_4_value: top_word,
        top_words: stat
            .top_words
            .iter()
            .map(|w| capitalize_first(&w.word))
            .collect(),
    };

    let png = {
        let Ok(_permit) = rt.state.renderer.try_admit() else {
            return Err(api_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "renderer_busy",
                "Рендерер занят, попробуйте через пару секунд.",
            ));
        };
        rt.state
            .renderer
            .render_stat_card(card_input)
            .await
            .map_err(|_| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "render_error",
                    "Не удалось собрать PNG-карточку.",
                )
            })?
    };

    let mut resp = (StatusCode::OK, png).into_response();
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("image/png"));
    resp.headers_mut().insert(
        CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=120"),
    );
    Ok(resp)
}

async fn me_share_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<ShareMeRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, req.chat_id, user.user.id).await?;
    let pool = rt.state.db.pool();

    let stat = db_stats::get_user_chat_stats(pool, req.chat_id, user.user.id)
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось загрузить статистику.",
            )
        })?
        .ok_or_else(|| {
            api_error(
                StatusCode::NOT_FOUND,
                "no_stats",
                "Пока недостаточно данных для шаринга.",
            )
        })?;

    let chat_title: String = sqlx::query_scalar("SELECT title FROM chats WHERE chat_id = $1")
        .bind(req.chat_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| "Групповой чат".to_owned());

    let share_pct = if stat.chat_messages > 0 {
        (stat.user_messages as f64 / stat.chat_messages as f64) * 100.0
    } else {
        0.0
    };
    let words = stat
        .top_words
        .iter()
        .take(5)
        .map(|w| escape_html(&capitalize_first(&w.word)).into_owned())
        .collect::<Vec<_>>()
        .join(", ");
    let html = format!(
        "📊 <b>Мой вклад в чате «{}»</b>\n\n\
         • Сообщений: <b>{}</b> ({share_pct:.1}% чата)\n\
         • Словарный запас: <b>{}</b> {}\n\
         • Любимые слова: {}",
        escape_html(&chat_title),
        format_number(stat.user_messages),
        format_number(stat.lexicon_size),
        plural_ru(stat.lexicon_size, "слово", "слова", "слов"),
        if words.is_empty() {
            "пока мало данных".to_owned()
        } else {
            words
        }
    );

    let link = build_direct_link(
        &rt.state.bot_username,
        rt.state.cfg.webapp.short_name.trim(),
        &rt.signing_secret,
        req.chat_id,
        LaunchTab::Stats,
    );
    let mut article = InlineQueryResultArticle::new(
        format!("stat_{}_{}", req.chat_id, user.user.id),
        "Моя статистика чата",
        InputMessageContent::Text(InputMessageContentText::new(html).parse_mode(ParseMode::Html)),
    );
    if let Ok(parsed_url) = url::Url::parse(&link) {
        article = article.reply_markup(InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::url("📊 Открыть статистику чата", parsed_url),
        ]]));
    }

    let uid = u64::try_from(user.user.id).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "bad_user",
            "Некорректный ID пользователя.",
        )
    })?;
    let prepared = rt
        .bot
        .save_prepared_inline_message(UserId(uid), InlineQueryResult::Article(article))
        .allow_group_chats(true)
        .allow_user_chats(true)
        .await
        .map_err(|err| {
            rt.state.metrics.record_telegram_error(&err);
            warn!(error = %err, "savePreparedInlineMessage failed for stats share");
            api_error(
                StatusCode::BAD_GATEWAY,
                "telegram_error",
                "Telegram не смог подготовить карточку для отправки.",
            )
        })?;

    Ok(Json(json!({
        "prepared_message_id": prepared.id,
    })))
}

#[derive(Debug, Deserialize)]
struct CategoriesQuery {
    chat_id: i64,
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    period: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct CategoryLeaderRow {
    first_name: String,
    last_name: Option<String>,
    total: i64,
}

async fn categories_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<CategoriesQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    let cat = match query.category.as_deref().unwrap_or("slang") {
        "mat" => "mat",
        "toxic" => "toxic",
        _ => "slang",
    };
    let days: Option<i64> = match query.period.as_deref().unwrap_or("7d") {
        "7d" => Some(6),
        "30d" => Some(29),
        _ => None,
    };
    let pool = rt.state.db.pool();
    if cat == "mat" {
        let period = match query.period.as_deref().unwrap_or("7d") {
            "7d" => crate::db::stats::StatsPeriod::Days7,
            "30d" => crate::db::stats::StatsPeriod::Days30,
            _ => crate::db::stats::StatsPeriod::All,
        };
        let board = crate::db::profanity::get_chat_profanity_leaderboard(
            pool,
            query.chat_id,
            period,
            crate::db::profanity::ProfanitySort::Pct,
            10,
        )
        .await
        .map_err(|err| {
            warn!(chat_id = query.chat_id, error = %err, "webapp mat stats failed");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось загрузить рейтинг матершинников.",
            )
        })?;
        let leaders: Vec<serde_json::Value> = board
            .rows
            .iter()
            .enumerate()
            .map(|(i, r)| {
                json!({
                    "rank": i + 1,
                    "name": r.display_name,
                    "count": r.swear_count,
                    "words": r.tracked_words,
                    "pct": (r.swear_pct * 10.0).round() / 10.0,
                    "tier": crate::db::profanity::profanity_tier_ru(r.swear_pct),
                })
            })
            .collect();
        return Ok(Json(json!({
            "category": cat,
            "chat_pct": (board.chat_pct * 10.0).round() / 10.0,
            "total_swears": board.total_swears,
            "total_words": board.total_words,
            "leaders": leaders,
        })));
    }

    let rows: Vec<CategoryLeaderRow> = if let Some(d) = days {
        let since = chrono::Utc::now().date_naive() - chrono::Duration::days(d);
        sqlx::query_as(
            r#"
            SELECT u.first_name, u.last_name, SUM(s.cnt)::BIGINT AS total
            FROM word_category_stats s
            JOIN users u ON u.user_id = s.user_id
            WHERE s.chat_id = $1 AND s.category = $2 AND s.day >= $3
            GROUP BY s.user_id, u.first_name, u.last_name
            HAVING SUM(s.cnt) > 0
            ORDER BY total DESC, s.user_id ASC
            LIMIT 10
            "#,
        )
        .bind(query.chat_id)
        .bind(cat)
        .bind(since)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            r#"
            SELECT u.first_name, u.last_name, SUM(s.cnt)::BIGINT AS total
            FROM word_category_stats s
            JOIN users u ON u.user_id = s.user_id
            WHERE s.chat_id = $1 AND s.category = $2
            GROUP BY s.user_id, u.first_name, u.last_name
            HAVING SUM(s.cnt) > 0
            ORDER BY total DESC, s.user_id ASC
            LIMIT 10
            "#,
        )
        .bind(query.chat_id)
        .bind(cat)
        .fetch_all(pool)
        .await
    }
    .map_err(|err| {
        warn!(chat_id = query.chat_id, error = %err, "webapp category stats failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось загрузить рейтинг категорий.",
        )
    })?;

    let leaders: Vec<serde_json::Value> = rows
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let name = match r
                .last_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(l) => format!("{} {l}", r.first_name.trim()),
                None => r.first_name.trim().to_owned(),
            };
            json!({ "rank": i + 1, "name": name, "count": r.total })
        })
        .collect();

    Ok(Json(json!({
        "category": cat,
        "leaders": leaders,
    })))
}

#[derive(Debug, Deserialize)]
struct QuoteSearchQuery {
    chat_id: i64,
    #[serde(default)]
    q: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct GoldPoolQuoteRow {
    sticker_file_id: String,
    emoji: String,
    author_name: String,
    text: String,
}

async fn quotes_search_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<QuoteSearchQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, query.chat_id, user.user.id).await?;
    let term = query.q.as_deref().unwrap_or("").trim();
    if term.chars().count() > 80 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "query_too_long",
            "Поисковый запрос не должен превышать 80 символов.",
        ));
    }
    let pattern = format!(
        "%{}%",
        term.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    );
    let rows: Vec<GoldPoolQuoteRow> = sqlx::query_as(
        r#"
        SELECT
            spi.sticker_file_id,
            spi.emoji,
            COALESCE(NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''), 'Участник') AS author_name,
            COALESCE(m.text, '') AS text
        FROM sticker_pack_items spi
        JOIN sticker_packs sp ON sp.id = spi.pack_id
        LEFT JOIN messages m ON m.chat_id = sp.chat_id AND m.message_id = spi.source_message_id
        LEFT JOIN users u ON u.user_id = m.user_id
        WHERE sp.chat_id = $1
          AND ($2 = '' OR COALESCE(m.text, '') ILIKE $3 ESCAPE '\' OR COALESCE(u.first_name, '') ILIKE $3 ESCAPE '\')
        ORDER BY spi.created_at DESC
        LIMIT 20
        "#,
    )
    .bind(query.chat_id)
    .bind(term)
    .bind(&pattern)
    .fetch_all(rt.state.db.pool())
    .await
    .map_err(|err| {
        warn!(chat_id = query.chat_id, error = %err, "webapp gold pool search failed");
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось выполнить поиск по Золотому фонду.",
        )
    })?;

    let items: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|r| {
            let preview: String = r.text.chars().take(140).collect();
            json!({
                "sticker_file_id": r.sticker_file_id,
                "emoji": r.emoji,
                "author": r.author_name,
                "text": preview,
            })
        })
        .collect();

    Ok(Json(json!({ "items": items })))
}

#[derive(Debug, Deserialize)]
struct QuoteShareRequest {
    chat_id: i64,
    sticker_file_id: String,
}

async fn quotes_share_handler(
    user: VerifiedWebAppUser,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(req): Json<QuoteShareRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    verify_chat_member(&rt, req.chat_id, user.user.id).await?;
    let belongs: Option<(i64,)> = sqlx::query_as(
        r#"
        SELECT spi.id
        FROM sticker_pack_items spi
        JOIN sticker_packs sp ON sp.id = spi.pack_id
        WHERE sp.chat_id = $1 AND spi.sticker_file_id = $2
        LIMIT 1
        "#,
    )
    .bind(req.chat_id)
    .bind(&req.sticker_file_id)
    .fetch_optional(rt.state.db.pool())
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось проверить стикер.",
        )
    })?;
    if belongs.is_none() {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "sticker_not_found",
            "Этот стикер не принадлежит стикерпакам текущего чата.",
        ));
    }

    let uid = u64::try_from(user.user.id).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "bad_user",
            "Некорректный ID пользователя.",
        )
    })?;
    let sticker = InlineQueryResultCachedSticker::new(
        format!("gold_{}_{}", req.chat_id, belongs.map(|b| b.0).unwrap_or(0)),
        teloxide::types::FileId(req.sticker_file_id),
    );
    let prepared = rt
        .bot
        .save_prepared_inline_message(UserId(uid), InlineQueryResult::CachedSticker(sticker))
        .allow_group_chats(true)
        .allow_user_chats(true)
        .await
        .map_err(|err| {
            rt.state.metrics.record_telegram_error(&err);
            warn!(error = %err, "savePreparedInlineMessage failed for gold pool share");
            api_error(
                StatusCode::BAD_GATEWAY,
                "telegram_error",
                "Telegram не смог подготовить стикер для отправки.",
            )
        })?;

    Ok(Json(json!({
        "prepared_message_id": prepared.id,
    })))
}
