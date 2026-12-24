use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use sqlx::FromRow;
use teloxide::types::{ChatId, MessageId, ThreadId};

use crate::bot::commands::BotCommand;
use crate::bot::modules::{ChatModules, FeatureModule, sync_chat_commands};
use crate::bot::telegram::send_content_html_keep_parent;
use crate::db::daily_games::CallerParticipation;
use crate::features::text::escape_html;
use crate::webapp::middleware::{
    ApiError, VerifiedWebAppUser, WebAppRuntime, api_error, verify_chat_member,
};

async fn require_module(
    rt: &WebAppRuntime,
    chat_id: i64,
    module: FeatureModule,
) -> Result<ChatModules, ApiError> {
    let mods = rt
        .state
        .chat_settings()
        .chat_modules(chat_id)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    if !mods.is_enabled(module) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "module_disabled",
            "Этот модуль отключен в настройках чата.",
        ));
    }
    Ok(mods)
}

pub fn hub_routes() -> Router<Arc<WebAppRuntime>> {
    Router::new()
        .route("/api/v1/chats/{chat_id}/today", get(today_handler))
        .route(
            "/api/v1/chats/{chat_id}/reputation",
            get(reputation_handler),
        )
        .route("/api/v1/chats/{chat_id}/games", get(games_handler))
        .route(
            "/api/v1/chats/{chat_id}/games/reg",
            post(toggle_reg_handler),
        )
        .route("/api/v1/chats/{chat_id}/games/nomat", post(nomat_handler))
        .route("/api/v1/chats/{chat_id}/publish", post(publish_handler))
        .route("/api/v1/chats/{chat_id}/quotes", get(quotes_handler))
        .route("/api/v1/chats/{chat_id}/privacy", get(privacy_handler))
        .route(
            "/api/v1/chats/{chat_id}/privacy/quiz-opt-out",
            post(toggle_quiz_opt_out_handler),
        )
        .route(
            "/api/v1/chats/{chat_id}/privacy/forget-me",
            post(forget_me_handler),
        )
        .route(
            "/api/v1/chats/{chat_id}/admin/settings",
            get(get_admin_settings_handler).patch(patch_admin_settings_handler),
        )
}

#[derive(FromRow)]
struct NamedValue {
    display_name: String,
    val: i64,
}

#[derive(FromRow)]
struct DailyWinnerRow {
    game_kind: String,
    display_name: String,
}

#[derive(FromRow)]
struct PackRow {
    id: i64,
    pack_name: String,
    pack_title: String,
    sticker_count: i32,
    is_active: bool,
}

#[derive(FromRow)]
struct AdminSettingsRow {
    module_stats: bool,
    module_reputation: bool,
    module_quotes: bool,
    module_daily: bool,
    module_challenges: bool,
    module_fun: bool,
    module_miniapp: bool,
    archive_texts: bool,
    delete_archive_on_leave: bool,
    auto_cleanup_secs: Option<i32>,
    delete_trigger_commands: bool,
    weekly_digest_enabled: bool,
    daily_summary_enabled: bool,
    rating_enabled: bool,
    nofuck_hardcore: bool,
    release_notifications: bool,
    quiz_profanity_filter: bool,
}

async fn today_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    let pool = rt.state.db.pool();

    let msgs_today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM messages
         WHERE chat_id = $1
           AND created_at >= (date_trunc('day', NOW() AT TIME ZONE 'Europe/Moscow') AT TIME ZONE 'Europe/Moscow')
           AND analytics_counted = TRUE",
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    let winners: Vec<DailyWinnerRow> = sqlx::query_as(
        r#"
        SELECT
            r.game_kind,
            COALESCE(
                NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                NULLIF(u.username, ''),
                'id:' || r.winner_user_id::TEXT
            ) AS display_name
        FROM daily_game_rolls r
        LEFT JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1
          AND r.revealed = TRUE
          AND r.roll_date = (NOW() AT TIME ZONE 'Europe/Moscow')::date
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let human_today = winners
        .iter()
        .find(|w| w.game_kind == "human")
        .map(|w| w.display_name.clone());
    let pidor_today = winners
        .iter()
        .find(|w| w.game_kind == "pidor")
        .map(|w| w.display_name.clone());

    let toxic_holder: Option<String> = sqlx::query_scalar(
        r#"
        SELECT COALESCE(
            NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
            NULLIF(u.username, ''),
            'id:' || t.current_user_id::TEXT
        )
        FROM toxic_state t
        LEFT JOIN users u ON u.user_id = t.current_user_id
        WHERE t.chat_id = $1 AND t.current_user_id IS NOT NULL
        "#,
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let active_nomat: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM nofuck_challenges WHERE chat_id = $1 AND active = TRUE",
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    let packs_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*)::BIGINT FROM sticker_packs WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_one(pool)
            .await
            .unwrap_or(0);

    Ok(Json(json!({
        "messages_today": msgs_today,
        "human_today": human_today,
        "pidor_today": pidor_today,
        "toxic_holder": toxic_holder,
        "active_nomat": active_nomat,
        "packs_count": packs_count,
    })))
}

async fn reputation_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    require_module(&rt, chat_id, FeatureModule::Reputation).await?;
    let pool = rt.state.db.pool();

    let leaders: Vec<NamedValue> = sqlx::query_as(
        r#"
        SELECT
            COALESCE(
                NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                NULLIF(u.username, ''),
                'id:' || rb.user_id::TEXT
            ) AS display_name,
            rb.balance AS val
        FROM rep_balances rb
        LEFT JOIN users u ON u.user_id = rb.user_id
        WHERE rb.chat_id = $1
        ORDER BY rb.balance DESC, rb.user_id ASC
        LIMIT 15
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let items: Vec<serde_json::Value> = leaders
        .into_iter()
        .map(|r| json!({ "name": r.display_name, "balance": r.val }))
        .collect();

    Ok(Json(json!({ "leaders": items })))
}

async fn games_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    let mods = rt
        .state
        .chat_settings()
        .chat_modules(chat_id)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    if !mods.is_enabled(FeatureModule::Daily) && !mods.is_enabled(FeatureModule::Challenges) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "module_disabled",
            "Игры дня и челленджи отключены в этом чате.",
        ));
    }
    let pool = rt.state.db.pool();
    let uid = user.user.id;

    let settings = crate::db::daily_games::get_settings(pool, chat_id)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    let participation = crate::db::daily_games::get_caller_participation(pool, chat_id, uid)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
    let count = crate::db::daily_games::count_registered(pool, chat_id)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    let nomat_active: bool = sqlx::query_scalar(
        "SELECT COALESCE(active, FALSE) FROM nofuck_challenges WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(chat_id)
    .bind(uid)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(false);

    let nomat_top: Vec<NamedValue> = sqlx::query_as(
        r#"
        SELECT
            COALESCE(
                NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                NULLIF(u.username, ''),
                'id:' || nc.user_id::TEXT
            ) AS display_name,
            EXTRACT(EPOCH FROM (NOW() - COALESCE(nc.started_at, NOW())))::BIGINT AS val
        FROM nofuck_challenges nc
        LEFT JOIN users u ON u.user_id = nc.user_id
        WHERE nc.chat_id = $1 AND nc.active = TRUE
        ORDER BY val DESC
        LIMIT 10
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let daily_top: Vec<NamedValue> = sqlx::query_as(
        r#"
        SELECT
            COALESCE(
                NULLIF(TRIM(CONCAT_WS(' ', u.first_name, u.last_name)), ''),
                NULLIF(u.username, ''),
                'id:' || r.winner_user_id::TEXT
            ) AS display_name,
            COUNT(*)::BIGINT AS val
        FROM daily_game_rolls r
        LEFT JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1 AND r.revealed = TRUE
        GROUP BY r.winner_user_id, u.first_name, u.last_name, u.username
        ORDER BY val DESC
        LIMIT 10
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    Ok(Json(json!({
        "daily_enabled": mods.is_enabled(FeatureModule::Daily),
        "daily_pool_mode": settings.pool_mode.as_db(),
        "daily_registered": participation == CallerParticipation::Registered,
        "daily_opted_out": participation == CallerParticipation::OptedOut,
        "daily_participants_count": count,
        "nomat_active": nomat_active,
        "nomat_top": nomat_top.into_iter().map(|r| json!({ "name": r.display_name, "secs": r.val.max(0) })).collect::<Vec<_>>(),
        "daily_top": daily_top.into_iter().map(|r| json!({ "name": r.display_name, "wins": r.val })).collect::<Vec<_>>(),
    })))
}

/// Optional explicit target state for the daily registration toggle. Without a body (or
/// without the `registered` field) the handler flips the caller's current state.
#[derive(Debug, Default, Deserialize)]
struct RegTogglePayload {
    #[serde(default)]
    registered: Option<bool>,
}

async fn toggle_reg_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
    payload: Option<Json<RegTogglePayload>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    require_module(&rt, chat_id, FeatureModule::Daily).await?;
    let pool = rt.state.db.pool();
    let uid = user.user.id;

    crate::db::archive::upsert_user(
        pool,
        uid,
        user.user.username.as_deref(),
        &user.user.first_name,
        user.user.last_name.as_deref(),
        false,
    )
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    let participation = crate::db::daily_games::get_caller_participation(pool, chat_id, uid)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    let want_registered = payload
        .and_then(|Json(p)| p.registered)
        .unwrap_or(participation != CallerParticipation::Registered);
    let new_registered = if want_registered {
        crate::db::daily_games::register_participant(pool, chat_id, uid)
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
        true
    } else {
        crate::db::daily_games::unregister_participant(pool, chat_id, uid)
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
        false
    };

    let count = crate::db::daily_games::count_registered(pool, chat_id)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    Ok(Json(json!({
        "daily_registered": new_registered,
        "daily_opted_out": !new_registered,
        "daily_participants_count": count,
    })))
}

async fn nomat_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    require_module(&rt, chat_id, FeatureModule::Challenges).await?;
    let pool = rt.state.db.pool();
    let uid = user.user.id;

    sqlx::query(
        r#"
        INSERT INTO nofuck_challenges (chat_id, user_id, active, started_at, attempts, updated_at)
        VALUES ($1, $2, TRUE, NOW(), 1, NOW())
        ON CONFLICT (chat_id, user_id) DO UPDATE SET
            active = TRUE,
            started_at = CASE WHEN nofuck_challenges.active THEN nofuck_challenges.started_at ELSE NOW() END,
            attempts = CASE WHEN nofuck_challenges.active THEN nofuck_challenges.attempts ELSE nofuck_challenges.attempts + 1 END,
            updated_at = NOW()
        "#,
    )
    .bind(chat_id)
    .bind(uid)
    .execute(pool)
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    rt.state.active_nofuck.insert((chat_id, uid));
    Ok(Json(json!({ "nomat_active": true })))
}

#[derive(Deserialize)]
struct PublishPayload {
    action: String,
}

async fn publish_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(body): Json<PublishPayload>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    let (required_mod, cooldown_cmd) = match body.action.as_str() {
        "human" => (FeatureModule::Daily, BotCommand::Human),
        "pidor" => (FeatureModule::Daily, BotCommand::Pidor),
        "anek" => (FeatureModule::Fun, BotCommand::Anek),
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "unknown_action",
                "Неизвестное действие.",
            ));
        }
    };
    require_module(&rt, chat_id, required_mod).await?;

    let chat_cd = rt.state.chat_settings().chat_cooldowns(chat_id).await.ok();
    if let Err(rej) = rt.state.command_cooldowns.check_and_record(
        &rt.state.cfg.cooldowns,
        chat_cd.as_deref(),
        chat_id,
        user.user.id,
        cooldown_cmd,
    ) {
        let secs = match rej.hit {
            crate::bot::cooldowns::CooldownHit::User { remaining_secs }
            | crate::bot::cooldowns::CooldownHit::Global { remaining_secs } => {
                remaining_secs.max(1)
            }
        };
        return Err(api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "cooldown",
            &format!("Подождите {secs} сек. перед повторным запуском."),
        ));
    }

    let author_name = user.user.display_name();
    let author = escape_html(&author_name);
    let home_thread_id: Option<i64> =
        sqlx::query_scalar("SELECT home_thread_id FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_optional(rt.state.db.pool())
            .await
            .ok()
            .flatten()
            .flatten();
    let tid = home_thread_id
        .and_then(|v| i32::try_from(v).ok())
        .filter(|v| *v > 0)
        .map(|v| ThreadId(MessageId(v)));

    match body.action.as_str() {
        #[cfg(feature = "daily")]
        "human" | "pidor" => {
            let kind = if body.action == "human" {
                crate::features::daily_games::DailyGameKind::Human
            } else {
                crate::features::daily_games::DailyGameKind::Pidor
            };
            let ran = crate::bot::handlers::daily_games::run_scheduled_daily_roll(
                &rt.bot,
                &rt.state,
                ChatId(chat_id),
                tid,
                kind,
                chrono::Utc::now(),
            )
            .await
            .map_err(|_| {
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "roll_error",
                    "Не удалось провести розыгрыш.",
                )
            })?;
            Ok(Json(json!({
                "ok": true,
                "published": ran,
                "message": if ran { "Розыгрыш опубликован в чат." } else { "Сегодня этот розыгрыш уже проведен." }
            })))
        }
        "anek" => {
            let joke = crate::db::anek::pop_lru_joke(rt.state.db.pool(), "random")
                .await
                .map_err(|_| {
                    api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД.")
                })?;
            let Some(joke) = joke else {
                return Err(api_error(
                    StatusCode::NOT_FOUND,
                    "empty_cache",
                    "В кэше пока нет анекдотов. Попробуйте /anek в чате.",
                ));
            };
            let html = format!(
                "😂 {}\n\n<i>По запросу {author}</i>",
                escape_html(&joke.body)
            );
            send_content_html_keep_parent(&rt.bot, &rt.state, ChatId(chat_id), tid, None, &html)
                .await
                .map_err(|_| {
                    api_error(
                        StatusCode::BAD_GATEWAY,
                        "send_failed",
                        "Не удалось отправить сообщение в чат.",
                    )
                })?;
            Ok(Json(json!({
                "ok": true,
                "published": true,
                "message": "Анекдот опубликован в чат."
            })))
        }
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "unknown_action",
            "Неизвестное действие.",
        )),
    }
}

async fn quotes_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    require_module(&rt, chat_id, FeatureModule::Quotes).await?;
    let pool = rt.state.db.pool();

    let packs: Vec<PackRow> = sqlx::query_as(
        "SELECT id, pack_name, pack_title, sticker_count, is_active
         FROM sticker_packs
         WHERE chat_id = $1
         ORDER BY is_active DESC, id ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let total_stickers: i64 = packs.iter().map(|p| i64::from(p.sticker_count)).sum();
    let pack_items: Vec<serde_json::Value> = packs
        .into_iter()
        .map(|p| {
            json!({
                "id": p.id,
                "pack_name": p.pack_name,
                "pack_title": p.pack_title,
                "sticker_count": p.sticker_count,
                "is_active": p.is_active,
                "url": format!("https://t.me/addstickers/{}", p.pack_name),
            })
        })
        .collect();

    Ok(Json(json!({
        "packs": pack_items,
        "total_stickers": total_stickers,
    })))
}

async fn privacy_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    let pool = rt.state.db.pool();
    let uid = user.user.id;

    let archive_texts: bool =
        sqlx::query_scalar("SELECT archive_texts FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .unwrap_or(true);

    let quiz_opted_out: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(chat_id)
    .bind(uid)
    .fetch_one(pool)
    .await
    .unwrap_or(false);

    let archived_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*)::BIGINT FROM messages WHERE chat_id = $1 AND user_id = $2 AND text IS NOT NULL",
    )
    .bind(chat_id)
    .bind(uid)
    .fetch_one(pool)
    .await
    .unwrap_or(0);

    Ok(Json(json!({
        "archive_texts": archive_texts,
        "quiz_opted_out": quiz_opted_out,
        "archived_text_messages": archived_count,
    })))
}

async fn toggle_quiz_opt_out_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    let pool = rt.state.db.pool();
    let uid = user.user.id;

    let removed = sqlx::query("DELETE FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2")
        .bind(chat_id)
        .bind(uid)
        .execute(pool)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?
        .rows_affected();

    let opted_out = if removed > 0 {
        false
    } else {
        sqlx::query(
            "INSERT INTO quote_game_opt_out (chat_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(chat_id)
        .bind(uid)
        .execute(pool)
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;
        true
    };

    Ok(Json(json!({ "quiz_opted_out": opted_out })))
}

async fn forget_me_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    let redacted =
        crate::db::archive::redact_user_texts_in_chat(rt.state.db.pool(), chat_id, user.user.id)
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "db_error", "Ошибка БД."))?;

    Ok(Json(json!({ "ok": true, "redacted": redacted })))
}

async fn get_admin_settings_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    if !access.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "admin_only",
            "Настройки доступны только администраторам чата.",
        ));
    }
    let row: AdminSettingsRow = sqlx::query_as(
        "SELECT module_stats, module_reputation, module_quotes, module_daily,
                module_challenges, module_fun, module_miniapp,
                archive_texts, delete_archive_on_leave, auto_cleanup_secs,
                delete_trigger_commands, weekly_digest_enabled, daily_summary_enabled,
                rating_enabled, nofuck_hardcore, release_notifications,
                quiz_profanity_filter
         FROM chats WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_one(rt.state.db.pool())
    .await
    .map_err(|_| api_error(StatusCode::NOT_FOUND, "not_found", "Чат не найден."))?;

    let effective_cleanup = row
        .auto_cleanup_secs
        .map(|v| v.max(0) as u64)
        .unwrap_or(rt.state.cfg.telegram.auto_cleanup_secs);

    Ok(Json(json!({
        "module_stats": row.module_stats,
        "module_reputation": row.module_reputation,
        "module_quotes": row.module_quotes,
        "module_daily": row.module_daily,
        "module_challenges": row.module_challenges,
        "module_fun": row.module_fun,
        "module_miniapp": row.module_miniapp,
        "archive_texts": row.archive_texts,
        "delete_archive_on_leave": row.delete_archive_on_leave,
        "auto_cleanup_secs": effective_cleanup,
        "delete_trigger_commands": row.delete_trigger_commands,
        "weekly_digest_enabled": row.weekly_digest_enabled,
        "daily_summary_enabled": row.daily_summary_enabled,
        "rating_enabled": row.rating_enabled,
        "nofuck_hardcore": row.nofuck_hardcore,
        "release_notifications": row.release_notifications,
        "quiz_profanity_filter": row.quiz_profanity_filter,
    })))
}

#[derive(Deserialize)]
struct PatchAdminSettings {
    module_stats: Option<bool>,
    module_reputation: Option<bool>,
    module_quotes: Option<bool>,
    module_daily: Option<bool>,
    module_challenges: Option<bool>,
    module_fun: Option<bool>,
    module_miniapp: Option<bool>,
    archive_texts: Option<bool>,
    delete_archive_on_leave: Option<bool>,
    auto_cleanup_secs: Option<i32>,
    delete_trigger_commands: Option<bool>,
    weekly_digest_enabled: Option<bool>,
    daily_summary_enabled: Option<bool>,
    rating_enabled: Option<bool>,
    nofuck_hardcore: Option<bool>,
    release_notifications: Option<bool>,
    quiz_profanity_filter: Option<bool>,
}

async fn patch_admin_settings_handler(
    user: VerifiedWebAppUser,
    Path(chat_id): Path<i64>,
    State(rt): State<Arc<WebAppRuntime>>,
    Json(body): Json<PatchAdminSettings>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let access = verify_chat_member(&rt, chat_id, user.user.id).await?;
    if !access.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "admin_only",
            "Настройки доступны только администраторам чата.",
        ));
    }
    if let Some(secs) = body.auto_cleanup_secs
        && secs != 0
        && !(10..=3600).contains(&secs)
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_cleanup",
            "Интервал очистки должен быть 0 или от 10 до 3600 секунд.",
        ));
    }

    let updated: AdminSettingsRow = sqlx::query_as(
        "UPDATE chats SET
            module_stats = COALESCE($2, module_stats),
            module_reputation = COALESCE($3, module_reputation),
            module_quotes = COALESCE($4, module_quotes),
            module_daily = COALESCE($5, module_daily),
            module_challenges = COALESCE($6, module_challenges),
            module_fun = COALESCE($7, module_fun),
            module_miniapp = COALESCE($8, module_miniapp),
            archive_texts = COALESCE($9, archive_texts),
            delete_archive_on_leave = COALESCE($10, delete_archive_on_leave),
            auto_cleanup_secs = COALESCE($11, auto_cleanup_secs),
            delete_trigger_commands = COALESCE($12, delete_trigger_commands),
            weekly_digest_enabled = COALESCE($13, weekly_digest_enabled),
            daily_summary_enabled = COALESCE($14, daily_summary_enabled),
            rating_enabled = COALESCE($15, rating_enabled),
            nofuck_hardcore = COALESCE($16, nofuck_hardcore),
            release_notifications = COALESCE($17, release_notifications),
            quiz_profanity_filter = COALESCE($18, quiz_profanity_filter),
            updated_at = NOW()
         WHERE chat_id = $1
         RETURNING module_stats, module_reputation, module_quotes, module_daily,
                   module_challenges, module_fun, module_miniapp,
                   archive_texts, delete_archive_on_leave, auto_cleanup_secs,
                   delete_trigger_commands, weekly_digest_enabled, daily_summary_enabled,
                   rating_enabled, nofuck_hardcore, release_notifications,
                   quiz_profanity_filter",
    )
    .bind(chat_id)
    .bind(body.module_stats)
    .bind(body.module_reputation)
    .bind(body.module_quotes)
    .bind(body.module_daily)
    .bind(body.module_challenges)
    .bind(body.module_fun)
    .bind(body.module_miniapp)
    .bind(body.archive_texts)
    .bind(body.delete_archive_on_leave)
    .bind(body.auto_cleanup_secs)
    .bind(body.delete_trigger_commands)
    .bind(body.weekly_digest_enabled)
    .bind(body.daily_summary_enabled)
    .bind(body.rating_enabled)
    .bind(body.nofuck_hardcore)
    .bind(body.release_notifications)
    .bind(body.quiz_profanity_filter)
    .fetch_one(rt.state.db.pool())
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось сохранить настройки.",
        )
    })?;

    rt.state.chat_settings().invalidate_chat(chat_id);

    let modules_changed = body.module_stats.is_some()
        || body.module_reputation.is_some()
        || body.module_quotes.is_some()
        || body.module_daily.is_some()
        || body.module_challenges.is_some()
        || body.module_fun.is_some()
        || body.module_miniapp.is_some();
    if modules_changed {
        let new_mods = ChatModules {
            stats: updated.module_stats,
            reputation: updated.module_reputation,
            quotes: updated.module_quotes,
            daily: updated.module_daily,
            challenges: updated.module_challenges,
            fun: updated.module_fun,
            miniapp: updated.module_miniapp,
        };
        let _ = sync_chat_commands(&rt.bot, &rt.state, ChatId(chat_id), new_mods).await;
    }

    // Record exact human-readable changes into the shared 15s debounced audit queue
    // so rapid toggles coalesce into one single grouped chat notice.
    let on_off = |v: bool| {
        if v {
            "включен"
        } else {
            "выключен"
        }
    };
    let on_off_f = |v: bool| {
        if v {
            "включена"
        } else {
            "выключена"
        }
    };
    let on_off_n = |v: bool| {
        if v {
            "включено"
        } else {
            "выключено"
        }
    };
    let on_off_p = |v: bool| {
        if v {
            "включены"
        } else {
            "выключены"
        }
    };

    let mut audit_entries: Vec<(bool, String)> = Vec::new();
    if let Some(v) = body.module_stats {
        audit_entries.push((true, format!("Модуль «Статистика»: {}", on_off(v))));
    }
    if let Some(v) = body.module_reputation {
        audit_entries.push((true, format!("Модуль «Репутация»: {}", on_off(v))));
    }
    if let Some(v) = body.module_quotes {
        audit_entries.push((true, format!("Модуль «Цитаты»: {}", on_off(v))));
    }
    if let Some(v) = body.module_daily {
        audit_entries.push((true, format!("Модуль «Игры дня»: {}", on_off(v))));
    }
    if let Some(v) = body.module_challenges {
        audit_entries.push((true, format!("Модуль «Токсик и челленджи»: {}", on_off(v))));
    }
    if let Some(v) = body.module_fun {
        audit_entries.push((true, format!("Модуль «Анекдоты и медиа»: {}", on_off(v))));
    }
    if let Some(v) = body.module_miniapp {
        audit_entries.push((true, format!("Викторина «Угадай цитату»: {}", on_off_f(v))));
    }
    if let Some(v) = body.archive_texts {
        audit_entries.push((true, format!("Архив текстов: {}", on_off(v))));
    }
    if let Some(v) = body.delete_archive_on_leave {
        audit_entries.push((
            false,
            format!("Очистка архива при выходе бота: {}", on_off_f(v)),
        ));
    }
    if let Some(v) = body.auto_cleanup_secs {
        let label = if v <= 0 {
            "выключено".to_owned()
        } else {
            format!("{v} сек")
        };
        audit_entries.push((false, format!("Автоудаление ответов: {label}")));
    }
    if let Some(v) = body.delete_trigger_commands {
        audit_entries.push((false, format!("Удаление команд-триггеров: {}", on_off_n(v))));
    }
    if let Some(v) = body.weekly_digest_enabled {
        audit_entries.push((false, format!("Воскресный дайджест: {}", on_off(v))));
    }
    if let Some(v) = body.daily_summary_enabled {
        audit_entries.push((
            false,
            format!("Ежедневное саммари в 21:55: {}", on_off_n(v)),
        ));
    }
    if let Some(v) = body.rating_enabled {
        audit_entries.push((false, format!("Уведомления о репутации: {}", on_off_p(v))));
    }
    if let Some(v) = body.nofuck_hardcore {
        audit_entries.push((true, format!("Хардкор «Без мата»: {}", on_off(v))));
    }
    if let Some(v) = body.release_notifications {
        audit_entries.push((false, format!("Уведомления о релизах: {}", on_off_p(v))));
    }
    if let Some(v) = body.quiz_profanity_filter {
        audit_entries.push((false, format!("Фильтр мата в викторине: {}", on_off(v))));
    }

    for (major, line) in audit_entries {
        crate::bot::dm_settings::record_audit_change(&rt.bot, &rt.state, chat_id, major, line)
            .await;
    }

    Ok(Json(json!({ "ok": true })))
}
