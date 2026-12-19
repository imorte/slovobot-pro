use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::{FromRequestParts, Request};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL};
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use moka::future::Cache as MokaFutureCache;
use moka::sync::Cache as MokaSyncCache;
use serde_json::json;
use teloxide::prelude::*;
use teloxide::types::{ChatId, ChatMemberKind, UserId};
use tracing::warn;

use crate::bot::{AppBot, AppState};
use crate::webapp::auth::{InitDataUser, verify_init_data};

const INIT_DATA_MAX_AGE_SECS: i64 = 86_400;
const RATE_LIMIT_CAPACITY: f64 = 30.0;
const RATE_LIMIT_REFILL_PER_SEC: f64 = 3.0;
const MEMBER_CACHE_MAX_CAPACITY: u64 = 20_000;
const MEMBER_CACHE_TTL_SECS: u64 = 90;
const RATE_LIMITER_MAX_CAPACITY: u64 = 10_000;

const CSP_VALUE: &str = "default-src 'self'; script-src 'self' https://telegram.org; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; connect-src 'self'; \
     frame-ancestors https://web.telegram.org https://*.telegram.org;";

const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberAccess {
    Member,
    Admin,
}

impl MemberAccess {
    pub fn is_admin(self) -> bool {
        matches!(self, Self::Admin)
    }
}

pub struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new() -> Self {
        Self {
            tokens: RATE_LIMIT_CAPACITY,
            last_refill: Instant::now(),
        }
    }

    fn try_take(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * RATE_LIMIT_REFILL_PER_SEC).min(RATE_LIMIT_CAPACITY);
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Shared runtime for all Mini App HTTP handlers and middleware.
pub struct WebAppRuntime {
    pub bot: AppBot,
    pub state: AppState,
    pub bot_token: String,
    pub signing_secret: Vec<u8>,
    /// Positive-only membership cache (`Denied` and Telegram errors are NEVER cached).
    pub member_cache: MokaFutureCache<(i64, i64), MemberAccess>,
    pub rate_limiter: MokaSyncCache<i64, Arc<Mutex<TokenBucket>>>,
    /// Short-TTL cache for 90-day 7x24 activity heatmaps (keyed by `chat_id`).
    pub heatmap_cache: MokaFutureCache<i64, serde_json::Value>,
}

impl WebAppRuntime {
    pub fn new(bot: AppBot, state: AppState, bot_token: String, signing_secret: Vec<u8>) -> Self {
        let member_cache = MokaFutureCache::builder()
            .time_to_live(Duration::from_secs(MEMBER_CACHE_TTL_SECS))
            .max_capacity(MEMBER_CACHE_MAX_CAPACITY)
            .build();
        let rate_limiter = MokaSyncCache::builder()
            .max_capacity(RATE_LIMITER_MAX_CAPACITY)
            .build();
        let heatmap_cache = MokaFutureCache::builder()
            .time_to_live(Duration::from_secs(60))
            .max_capacity(1_000)
            .build();
        Self {
            bot,
            state,
            bot_token,
            signing_secret,
            member_cache,
            rate_limiter,
            heatmap_cache,
        }
    }

    fn check_rate_limit(&self, user_id: i64) -> bool {
        let bucket = self
            .rate_limiter
            .get_with(user_id, || Arc::new(Mutex::new(TokenBucket::new())));
        match bucket.lock() {
            Ok(mut guard) => guard.try_take(),
            Err(_) => false,
        }
    }
}

fn normalize_webapp_route(path: &str) -> &'static str {
    if path == "/healthz" {
        return "healthz";
    }
    if path == "/telegram/webhook" {
        return "webhook";
    }
    if path == "/" || path == "/style.css" || path == "/app.js" || path.starts_with("/assets/") {
        return "static";
    }
    if path == "/api/v1/bootstrap" {
        return "bootstrap";
    }
    if path.starts_with("/api/v1/quiz/") {
        return "quiz";
    }
    if path.starts_with("/api/v1/stats/") {
        return "stats";
    }
    if path.starts_with("/api/v1/quotes/") {
        return "quotes";
    }
    if path.starts_with("/api/v1/chats/") {
        if path.ends_with("/today") {
            return "today";
        }
        if path.ends_with("/reputation") {
            return "reputation";
        }
        if path.contains("/games") {
            return "games";
        }
        if path.contains("/quotes") {
            return "quotes";
        }
        if path.contains("/privacy") {
            return "privacy";
        }
        if path.ends_with("/admin/settings") {
            return "admin_settings";
        }
        if path.ends_with("/publish") {
            return "publish";
        }
    }
    "other"
}

pub async fn telemetry_middleware(
    axum::extract::State(rt): axum::extract::State<Arc<WebAppRuntime>>,
    req: Request,
    next: Next,
) -> Response {
    use tracing::Instrument;
    let method = req.method().as_str().to_owned();
    let route = normalize_webapp_route(req.uri().path());
    let span = tracing::info_span!(
        "webapp.request",
        otel.kind = "server",
        http.method = method.as_str(),
        http.route = route,
        http.status_code = tracing::field::Empty,
        error.kind = tracing::field::Empty,
    );
    let started = Instant::now();
    let resp = next.run(req).instrument(span.clone()).await;
    let status = resp.status().as_u16();
    span.record("http.status_code", status as i64);
    if status >= 500 {
        span.record("error.kind", "http");
    }
    if route != "healthz" {
        let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        rt.state.metrics.record_webapp_request(elapsed_ms, status);
    }
    resp
}

pub async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();
    headers.insert(
        axum::http::header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP_VALUE),
    );
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if is_api {
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    } else if !headers.contains_key(CACHE_CONTROL) {
        headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
        );
    }
    resp
}

#[derive(Debug, Clone)]
pub struct VerifiedWebAppUser {
    pub user: InitDataUser,
    pub auth_date: i64,
    pub start_param: Option<String>,
}

pub type ApiError = (StatusCode, Json<serde_json::Value>);

pub fn api_error(status: StatusCode, code: &str, message: &str) -> ApiError {
    (
        status,
        Json(json!({
            "error": code,
            "message": message,
        })),
    )
}

impl FromRequestParts<Arc<WebAppRuntime>> for VerifiedWebAppUser {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &Arc<WebAppRuntime>,
    ) -> Result<Self, Self::Rejection> {
        let raw_header = parts
            .headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let Some(raw_init_data) = raw_header.strip_prefix("tma ") else {
            return Err(api_error(
                StatusCode::UNAUTHORIZED,
                "missing_init_data",
                "Откройте приложение из Telegram.",
            )
            .into_response());
        };

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let verified = verify_init_data(
            raw_init_data,
            &state.bot_token,
            INIT_DATA_MAX_AGE_SECS,
            now_unix,
        )
        .map_err(|_| {
            api_error(
                StatusCode::UNAUTHORIZED,
                "invalid_init_data",
                "Сессия Telegram устарела или недействительна. Переоткройте приложение.",
            )
            .into_response()
        })?;

        if !state.check_rate_limit(verified.user.id) {
            return Err(api_error(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "Слишком много запросов. Подождите пару секунд.",
            )
            .into_response());
        }

        Ok(Self {
            user: verified.user,
            auth_date: verified.auth_date,
            start_param: verified.start_param,
        })
    }
}

/// Fail-closed check that `chat_id` is a group/supergroup and `user_id` is currently a member.
/// Individual feature modules (such as `module_miniapp` for the quiz, `module_stats`, etc.)
/// are enforced by their respective endpoints so the Mini App shell, privacy, and admin
/// settings remain accessible even when optional modules are turned off.
pub async fn verify_chat_member(
    rt: &WebAppRuntime,
    chat_id: i64,
    user_id: i64,
) -> Result<MemberAccess, ApiError> {
    verify_chat_access(rt, chat_id, user_id, true).await
}

/// Fail-closed check that the Quiz («Угадай цитату», `module_miniapp`) is enabled in `chat_id`.
pub async fn require_quiz_module(rt: &WebAppRuntime, chat_id: i64) -> Result<(), ApiError> {
    let modules = rt
        .state
        .chat_settings()
        .chat_modules(chat_id)
        .await
        .map_err(|err| {
            warn!(chat_id, error = %err, "webapp failed loading chat modules");
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                "Не удалось проверить настройки чата.",
            )
        })?;
    if !modules.miniapp {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "module_disabled",
            "Викторина «Угадай цитату» отключена в этом чате. Админ может включить ее в настройках.",
        ));
    }
    Ok(())
}

/// Fresh (uncached) fail-closed check for privileged admin mutations.
pub async fn verify_chat_admin_fresh(
    rt: &WebAppRuntime,
    chat_id: i64,
    user_id: i64,
) -> Result<(), ApiError> {
    let access = verify_chat_access(rt, chat_id, user_id, false).await?;
    if !access.is_admin() {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "admin_only",
            "Менять настройки викторины могут только администраторы чата.",
        ));
    }
    Ok(())
}

async fn verify_chat_access(
    rt: &WebAppRuntime,
    chat_id: i64,
    user_id: i64,
    allow_cache: bool,
) -> Result<MemberAccess, ApiError> {
    let chat_type: Option<String> =
        sqlx::query_scalar("SELECT chat_type FROM chats WHERE chat_id = $1")
            .bind(chat_id)
            .fetch_optional(rt.state.db.pool())
            .await
            .map_err(|err| {
                warn!(chat_id, error = %err, "webapp failed loading chat_type");
                api_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "db_error",
                    "Не удалось проверить чат.",
                )
            })?;
    if !matches!(chat_type.as_deref(), Some("group" | "supergroup")) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "unsupported_chat",
            "Mini App доступен только для групповых чатов.",
        ));
    }

    if allow_cache && let Some(cached) = rt.member_cache.get(&(chat_id, user_id)).await {
        return Ok(cached);
    }

    let Ok(uid) = u64::try_from(user_id) else {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Нет доступа к этому чату.",
        ));
    };

    let member = rt
        .bot
        .get_chat_member(ChatId(chat_id), UserId(uid))
        .await
        .map_err(|err| {
            rt.state.metrics.record_telegram_error(&err);
            match err {
                teloxide::RequestError::Network(_) | teloxide::RequestError::RetryAfter(_) => {
                    api_error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "telegram_unavailable",
                        "Telegram временно не ответил. Попробуйте через пару секунд.",
                    )
                }
                _ => api_error(
                    StatusCode::FORBIDDEN,
                    "not_member",
                    "Нет доступа к этому чату (убедитесь, что вы участник и бот есть в группе).",
                ),
            }
        })?;

    let access = match member.kind {
        ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_) => MemberAccess::Admin,
        ChatMemberKind::Member(_) => MemberAccess::Member,
        ChatMemberKind::Restricted(r) if r.is_member => MemberAccess::Member,
        _ => {
            rt.member_cache.invalidate(&(chat_id, user_id)).await;
            return Err(api_error(
                StatusCode::FORBIDDEN,
                "not_member",
                "Вы не являетесь участником этого чата.",
            ));
        }
    };

    rt.member_cache.insert((chat_id, user_id), access).await;
    Ok(access)
}
