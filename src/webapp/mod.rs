pub mod auth;
pub mod hub;
pub mod middleware;
pub mod quiz;
pub mod stats;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tokio::net::TcpListener;
use tracing::info;

use crate::bot::{AppBot, AppState};
use crate::webapp::auth::{LaunchTab, encode_startapp_token, verify_startapp_token};
use crate::webapp::middleware::{
    ApiError, MemberAccess, VerifiedWebAppUser, WebAppRuntime, api_error,
    security_headers_middleware, telemetry_middleware, verify_chat_member,
};

const BODY_LIMIT_BYTES: usize = 64 * 1024;
const INDEX_HTML: &str = include_str!("../../webapp/index.html");
const STYLE_CSS: &str = include_str!("../../webapp/style.css");
const APP_JS: &str = include_str!("../../webapp/app.js");

const ASSET_MASCOT_HERO: &[u8] = include_bytes!("../../webapp/assets/mascot-hero.webp");
const ASSET_BADGE_DAILY: &[u8] = include_bytes!("../../webapp/assets/badge-daily.webp");
const ASSET_BADGE_CROWN: &[u8] = include_bytes!("../../webapp/assets/badge-crown.webp");
const ASSET_BADGE_SHIELD: &[u8] = include_bytes!("../../webapp/assets/badge-shield.webp");
const ASSET_BADGE_QUOTE: &[u8] = include_bytes!("../../webapp/assets/badge-quote.webp");
const ASSET_BADGE_QUIZ: &[u8] = include_bytes!("../../webapp/assets/badge-quiz.webp");
const ASSET_EMPTY_STATE: &[u8] = include_bytes!("../../webapp/assets/empty-state.webp");

#[derive(Debug, Deserialize)]
pub struct BootstrapQuery {
    #[serde(default)]
    pub startapp: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct UserChatSummary {
    chat_id: i64,
    title: Option<String>,
}

#[derive(Debug, sqlx::FromRow)]
struct ChatBootstrapRow {
    title: Option<String>,
    archive_texts: bool,
    quiz_profanity_filter: bool,
}

/// Builds a Direct Link URL (`https://t.me/<bot>/<short_name>?startapp=<signed_token>`)
/// that opens the Mini App directly over a group chat.
pub fn build_direct_link(
    bot_username: &str,
    short_name: &str,
    signing_secret: &[u8],
    chat_id: i64,
    tab: LaunchTab,
) -> String {
    let token = encode_startapp_token(signing_secret, chat_id, tab);
    format!("https://t.me/{bot_username}/{short_name}?startapp={token}")
}

/// Builds the full Mini App router with security headers and strict body limits.
pub type WebhookSender =
    tokio::sync::mpsc::Sender<Result<teloxide::types::Update, std::convert::Infallible>>;

#[derive(Clone)]
struct WebhookEndpointState {
    secret: Arc<Vec<u8>>,
    metrics: Arc<crate::observability::Metrics>,
    tx: WebhookSender,
    seen_updates: moka::sync::Cache<u32, ()>,
}

pub fn build_router(rt: Arc<WebAppRuntime>) -> Router {
    build_router_with_webhook(rt, None)
}

pub fn build_router_with_webhook(
    rt: Arc<WebAppRuntime>,
    webhook: Option<(String, WebhookSender)>,
) -> Router {
    let app = Router::new()
        .route("/", get(index_handler))
        .route("/style.css", get(style_handler))
        .route("/app.js", get(app_js_handler))
        .route("/assets/{name}", get(asset_handler))
        .route("/healthz", get(healthz_handler))
        .route("/api/v1/bootstrap", get(bootstrap_handler))
        .merge(hub::hub_routes())
        .merge(quiz::quiz_routes())
        .merge(stats::stats_routes())
        .layer(DefaultBodyLimit::max(BODY_LIMIT_BYTES))
        .layer(axum::middleware::from_fn_with_state(
            Arc::clone(&rt),
            telemetry_middleware,
        ))
        .layer(axum::middleware::from_fn(security_headers_middleware))
        .with_state(Arc::clone(&rt));

    if let Some((secret, tx)) = webhook {
        let wh_state = WebhookEndpointState {
            secret: Arc::new(secret.into_bytes()),
            metrics: Arc::clone(&rt.state.metrics),
            tx,
            seen_updates: moka::sync::Cache::builder()
                .max_capacity(4096)
                .time_to_live(std::time::Duration::from_secs(600))
                .build(),
        };
        let wh_router = Router::new()
            .route("/telegram/webhook", post(telegram_webhook_handler))
            .layer(DefaultBodyLimit::max(512 * 1024))
            .with_state(wh_state);
        app.merge(wh_router)
    } else {
        app
    }
}

async fn telegram_webhook_handler(
    headers: HeaderMap,
    State(wh): State<WebhookEndpointState>,
    Json(raw_update): Json<serde_json::Value>,
) -> StatusCode {
    let provided = headers
        .get("x-telegram-bot-api-secret-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !auth::ct_eq(provided.as_bytes(), &wh.secret) {
        return StatusCode::FORBIDDEN;
    }
    let mut update = match tg_raw::parse_update_tolerant(raw_update.clone()) {
        Ok(u) => u,
        Err(err) => {
            tracing::warn!(error = %err, "failed to parse incoming Telegram webhook update");
            return StatusCode::OK;
        }
    };
    // `teloxide_core::types::UpdateKind`'s serde impl leaves `UpdateKind::Error` empty
    // (only `getUpdates` fills it); preserve raw JSON so Bot API 10.x updates like `guest_message`
    // work identically over webhooks.
    if let teloxide::types::UpdateKind::Error(ref mut v) = update.kind
        && v.as_object().is_none_or(|m| m.is_empty())
    {
        *v = raw_update;
    }
    if wh.seen_updates.contains_key(&update.id.0) {
        return StatusCode::OK;
    }
    // A busy dispatcher may not poll the stream (and close its receiver) immediately.
    if !wh.metrics.is_ready() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    let id = update.id.0;
    match wh.tx.try_send(Ok(update)) {
        Ok(()) => {
            wh.seen_updates.insert(id, ());
            StatusCode::OK
        }
        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => StatusCode::SERVICE_UNAVAILABLE,
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn index_handler() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn style_handler() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
}

async fn app_js_handler() -> impl IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
}

async fn asset_handler(Path(name): Path<String>) -> impl IntoResponse {
    let bytes: Option<&'static [u8]> = match name.as_str() {
        "mascot-hero.webp" => Some(ASSET_MASCOT_HERO),
        "badge-daily.webp" => Some(ASSET_BADGE_DAILY),
        "badge-crown.webp" => Some(ASSET_BADGE_CROWN),
        "badge-shield.webp" => Some(ASSET_BADGE_SHIELD),
        "badge-quote.webp" => Some(ASSET_BADGE_QUOTE),
        "badge-quiz.webp" => Some(ASSET_BADGE_QUIZ),
        "empty-state.webp" => Some(ASSET_EMPTY_STATE),
        _ => None,
    };
    match bytes {
        Some(data) => (
            StatusCode::OK,
            [
                (axum::http::header::CONTENT_TYPE, "image/webp"),
                (axum::http::header::CACHE_CONTROL, "public, max-age=3600"),
            ],
            data,
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn healthz_handler() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn resolve_migrated_chat_id(pool: &sqlx::PgPool, chat_id: i64) -> i64 {
    sqlx::query_scalar("SELECT new_chat_id FROM chat_migrations WHERE old_chat_id = $1")
        .bind(chat_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .unwrap_or(chat_id)
}

async fn bootstrap_handler(
    user: VerifiedWebAppUser,
    Query(query): Query<BootstrapQuery>,
    State(rt): State<Arc<WebAppRuntime>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let uid = user.user.id;
    let raw_startapp = query
        .startapp
        .filter(|s| !s.trim().is_empty())
        .or_else(|| user.start_param.clone());

    let Some(startapp) = raw_startapp else {
        // Opened from DM or bot profile: return active group chats for this user.
        let rows: Vec<UserChatSummary> = sqlx::query_as(
            r#"
            SELECT c.chat_id, c.title
            FROM user_chat_counters u
            JOIN chats c ON c.chat_id = u.chat_id
            WHERE u.user_id = $1
              AND c.chat_type IN ('group', 'supergroup')
              AND c.bot_status NOT IN ('left', 'kicked')
            ORDER BY u.msg_count DESC
            LIMIT 15
            "#,
        )
        .bind(uid)
        .fetch_all(rt.state.db.pool())
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось загрузить список ваших чатов.",
            )
        })?;

        // Fail-closed: verify live membership before exposing chat titles/tokens.
        let mut chats = Vec::with_capacity(rows.len());
        for row in rows {
            if verify_chat_member(&rt, row.chat_id, uid).await.is_ok() {
                let token = encode_startapp_token(&rt.signing_secret, row.chat_id, LaunchTab::Hub);
                chats.push(json!({
                    "chat_id": row.chat_id,
                    "title": row.title.unwrap_or_else(|| "Групповой чат".to_owned()),
                    "startapp": token,
                }));
            }
        }

        return Ok(Json(json!({
            "user": user.user,
            "chats": chats,
        })));
    };

    let Some((raw_chat_id, tab)) = verify_startapp_token(&rt.signing_secret, &startapp) else {
        return Err(api_error(
            StatusCode::UNAUTHORIZED,
            "bad_startapp",
            "Ссылка Mini App недействительна. Откройте приложение заново через /app в чате.",
        ));
    };

    let chat_id = resolve_migrated_chat_id(rt.state.db.pool(), raw_chat_id).await;
    let access = verify_chat_member(&rt, chat_id, uid).await?;

    let meta: Option<ChatBootstrapRow> = sqlx::query_as(
        "SELECT title, archive_texts, quiz_profanity_filter FROM chats WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_optional(rt.state.db.pool())
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            "Не удалось загрузить данные чата.",
        )
    })?;

    let (chat_title, archive_texts, quiz_profanity_filter) = match meta {
        Some(row) => (
            row.title.unwrap_or_else(|| "Групповой чат".to_owned()),
            row.archive_texts,
            row.quiz_profanity_filter,
        ),
        None => ("Групповой чат".to_owned(), true, false),
    };

    let opted_out: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2)",
    )
    .bind(chat_id)
    .bind(uid)
    .fetch_one(rt.state.db.pool())
    .await
    .unwrap_or(false);

    let modules = rt
        .state
        .chat_settings()
        .chat_modules(chat_id)
        .await
        .unwrap_or_else(|_| crate::bot::modules::ChatModules::all_compiled());

    Ok(Json(json!({
        "user": user.user,
        "chat_id": chat_id,
        "chat_title": chat_title,
        "tab": tab,
        "is_admin": access == MemberAccess::Admin,
        "archive_texts": archive_texts,
        "quiz_profanity_filter": quiz_profanity_filter,
        "quiz_opted_out": opted_out,
        "modules": {
            "stats": modules.stats,
            "reputation": modules.reputation,
            "quotes": modules.quotes,
            "daily": modules.daily,
            "challenges": modules.challenges,
            "fun": modules.fun,
            "miniapp": modules.miniapp,
        },
    })))
}

pub async fn run_webapp_server(bot: AppBot, state: AppState) -> anyhow::Result<()> {
    run_webapp_server_with_webhook(bot, state, None).await
}

pub async fn run_webapp_server_with_webhook(
    bot: AppBot,
    state: AppState,
    webhook: Option<(String, WebhookSender)>,
) -> anyhow::Result<()> {
    let bind = state.cfg.webapp.bind.clone();
    let shutdown = state.shutdown.clone();
    let bot_token = state.cfg.telegram.token.clone();
    let signing_secret = state.cfg.webapp.effective_secret(&bot_token);

    let rt = Arc::new(WebAppRuntime::new(bot, state, bot_token, signing_secret));
    let app = build_router_with_webhook(rt, webhook);

    let listener = TcpListener::bind(&bind).await?;
    let addr = listener.local_addr()?;
    info!(addr = %addr, "webapp HTTP server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await?;

    info!("webapp HTTP server stopped");
    Ok(())
}
