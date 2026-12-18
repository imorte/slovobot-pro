//! Thin raw client for Telegram Bot API 9.2-10.5 features that `teloxide 0.17.0`
//! does not cover yet (ephemeral messages, styled inline buttons, member tags).
//!
//! Reusable across Rust bots (`slovobot-pro`, `dndbot`): zero dependencies on DB,
//! `AppState`, or user-facing strings.

#![forbid(unsafe_code)]

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use reqwest::redirect::Policy;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use teloxide::types::{ChatId, InlineKeyboardButton, InlineKeyboardMarkup, Seconds};
use teloxide::{ApiError, RequestError};

/// Builds the shared `reqwest::ClientBuilder` for Telegram Bot API calls:
/// redirects disabled (bot tokens in URLs are never forwarded), TCP nodelay,
/// bounded connection pool, HTTP/2 keep-alive pings, and an optional proxy.
pub fn telegram_http_client_builder(
    proxy_url: Option<&str>,
) -> anyhow::Result<reqwest::ClientBuilder> {
    let mut builder = teloxide::net::default_reqwest_settings()
        .redirect(Policy::none())
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(8)
        .http2_keep_alive_interval(Some(Duration::from_secs(30)))
        .http2_keep_alive_while_idle(true);

    if let Some(proxy_url) = proxy_url {
        builder = builder.proxy(reqwest::Proxy::all(proxy_url).context("invalid proxy URL")?);
    }

    Ok(builder)
}

/// Ready-to-use HTTP client for Telegram Bot API calls.
pub fn build_telegram_http_client(proxy_url: Option<&str>) -> anyhow::Result<reqwest::Client> {
    telegram_http_client_builder(proxy_url)?
        .build()
        .context("failed to build Telegram HTTP client")
}

/// Bot API token wrapper that never leaks through `Debug` or `Display`.
#[derive(Clone)]
pub struct RedactedToken(Arc<str>);

impl fmt::Debug for RedactedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for RedactedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl RedactedToken {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Hook for metrics/logging observers that want to record every failed raw Bot API call.
pub trait RawObserver: Send + Sync {
    fn on_error(&self, method: &str, err: &RequestError);
}

/// Default no-op observer (for tests or bots without custom metrics).
#[derive(Debug, Default)]
pub struct NoopObserver;

impl RawObserver for NoopObserver {
    fn on_error(&self, _method: &str, _err: &RequestError) {}
}

/// Failure of a raw Bot API call: HTTP status (when a response was received) plus
/// the matching [`teloxide::RequestError`] with all URLs stripped.
#[derive(Debug)]
pub struct RawTelegramError {
    pub http_status: Option<u16>,
    pub request_error: RequestError,
}

impl fmt::Display for RawTelegramError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "telegram raw call failed (status={:?}): {}",
            self.http_status, self.request_error
        )
    }
}

impl std::error::Error for RawTelegramError {}

impl RawTelegramError {
    /// True for transient failures (429, network/IO, 5xx) that are safe to retry later;
    /// permanent 4xx and JSON decode failures return `false`.
    pub fn is_retryable(&self) -> bool {
        matches!(
            &self.request_error,
            RequestError::RetryAfter(_) | RequestError::Network(_) | RequestError::Io(_)
        ) || self.http_status.is_some_and(|status| status >= 500)
    }

    /// True when Telegram rejected a 400 request specifically because ephemeral messages
    /// are not supported (excluding entity-parsing errors).
    pub fn is_unsupported_ephemeral(&self) -> bool {
        if self.http_status != Some(400) {
            return false;
        }
        let RequestError::Api(ApiError::Unknown(desc)) = &self.request_error else {
            return false;
        };
        let lower = desc.to_ascii_lowercase();
        !lower.contains("parse entities")
            && (lower.contains("ephemeral") || lower.contains("not supported"))
    }

    /// True when Telegram rejected a request because the Bot API method does not exist
    /// (HTTP 404 or an explicit "method not found" / "unknown method" error; never matches
    /// unrelated 400 errors like "chat not found" or "message thread not found").
    pub fn is_unsupported_method(&self) -> bool {
        if self.http_status == Some(404) {
            return true;
        }
        let RequestError::Api(ApiError::Unknown(desc)) = &self.request_error else {
            return false;
        };
        let lower = desc.to_ascii_lowercase();
        lower.contains("method not found") || lower.contains("unknown method")
    }
}

/// Bot API 10.x inline keyboard button style (`primary` | `success` | `danger`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ButtonStyle {
    Primary,
    Success,
    Danger,
}

/// Serializes a `teloxide` [`InlineKeyboardMarkup`] to JSON and attaches `"style"`
/// to every button for which `rule` returns `Some(ButtonStyle)`.
pub fn style_keyboard(
    kb: &InlineKeyboardMarkup,
    rule: impl Fn(&InlineKeyboardButton) -> Option<ButtonStyle>,
) -> Value {
    let rows: Vec<Vec<Value>> = kb
        .inline_keyboard
        .iter()
        .map(|row| {
            row.iter()
                .map(|button| {
                    let mut val = serde_json::to_value(button)
                        .expect("InlineKeyboardButton always serializes");
                    if let Some(style) = rule(button)
                        && let Some(obj) = val.as_object_mut()
                    {
                        obj.insert(
                            "style".to_owned(),
                            serde_json::to_value(style).expect("ButtonStyle always serializes"),
                        );
                    }
                    val
                })
                .collect()
        })
        .collect();
    json!({ "inline_keyboard": rows })
}

/// Bot API 10.5 `EphemeralMessageParameters` for `sendMessage`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EphemeralMessageParameters {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receiver_user_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_query_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replace_callback_query_message: Option<bool>,
}

/// Bot API 10.5 `sendMessageDraft` payload (private chats only).
///
/// Passing `text: Some(String::new())` serializes `"text": ""`, which tells Telegram to display
/// its native `"Thinking..."` placeholder until replaced or persisted via `sendMessage`.
#[derive(Debug, Clone, Serialize)]
pub struct SendMessageDraft {
    pub chat_id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_thread_id: Option<i32>,
    pub draft_id: std::num::NonZeroI64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parse_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub can_stop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_on_stop: Option<bool>,
}

/// Minimal `Message` projection returned by raw `sendMessage`.
#[derive(Debug, Deserialize)]
pub struct SentRawMessage {
    pub message_id: i32,
    #[serde(default)]
    pub is_ephemeral: bool,
}

/// Normalized `getChatMember` answer including Bot API 9.5+ `tag` and `can_manage_tags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawChatMemberInfo {
    pub status: String,
    pub tag: Option<String>,
    pub can_manage_tags: bool,
}

#[derive(Deserialize)]
struct RawChatMemberWire {
    status: String,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    can_manage_tags: Option<bool>,
}

impl From<RawChatMemberWire> for RawChatMemberInfo {
    fn from(member: RawChatMemberWire) -> Self {
        let clean_tag = member
            .tag
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
        Self {
            can_manage_tags: member.status == "creator" || member.can_manage_tags.unwrap_or(false),
            status: member.status,
            tag: clean_tag,
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawTelegramEnvelope<R> {
    ok: bool,
    result: Option<R>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    parameters: Option<RawTelegramErrorParameters>,
}

#[derive(Debug, Deserialize)]
struct RawTelegramErrorParameters {
    #[serde(default)]
    retry_after: Option<u32>,
    #[serde(default)]
    migrate_to_chat_id: Option<i64>,
}

fn body_snippet(bytes: &[u8]) -> Box<str> {
    let end = bytes.len().min(256);
    String::from_utf8_lossy(&bytes[..end])
        .into_owned()
        .into_boxed_str()
}

/// Thin raw Bot API client sharing the bot's HTTP/2 + proxy pool.
#[derive(Clone)]
pub struct TgRaw {
    http: reqwest::Client,
    api_base: Arc<str>,
    token: RedactedToken,
    obs: Arc<dyn RawObserver>,
}

impl fmt::Debug for TgRaw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TgRaw")
            .field("api_base", &self.api_base)
            .field("token", &self.token)
            .finish()
    }
}

impl TgRaw {
    pub fn new(
        http: reqwest::Client,
        api_base: impl Into<String>,
        token: impl Into<String>,
        obs: Arc<dyn RawObserver>,
    ) -> Self {
        let base = api_base.into();
        let trimmed = base.trim_end_matches('/');
        Self {
            http,
            api_base: Arc::from(trimmed),
            token: RedactedToken(Arc::from(token.into())),
            obs,
        }
    }

    fn record_error(
        &self,
        method: &str,
        http_status: Option<u16>,
        request_error: RequestError,
    ) -> RawTelegramError {
        self.obs.on_error(method, &request_error);
        RawTelegramError {
            http_status,
            request_error,
        }
    }

    /// Calls `<api_base>/bot<token>/<method>` with JSON body and per-request timeout.
    ///
    /// - Transport errors -> `RequestError::Network` (URL stripped via `without_url()`).
    /// - Non-JSON responses -> `RequestError::InvalidJson` (<=256-byte snippet, no URL).
    /// - HTTP 429 / `parameters.retry_after` -> `RequestError::RetryAfter` (defaults to 5s).
    /// - `parameters.migrate_to_chat_id` -> `RequestError::MigrateToChatId`.
    /// - Other failures -> `RequestError::Api(ApiError::Unknown(description))`.
    pub async fn call<P, R>(
        &self,
        method: &str,
        payload: &P,
        timeout: Duration,
    ) -> Result<R, RawTelegramError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let url = format!("{}/bot{}/{method}", self.api_base, self.token.as_str());
        let resp = match self
            .http
            .post(&url)
            .timeout(timeout)
            .json(payload)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                return Err(self.record_error(
                    method,
                    None,
                    RequestError::Network(Arc::new(err.without_url())),
                ));
            }
        };

        let status = resp.status();
        let http_status = status.as_u16();
        let raw_bytes = match resp.bytes().await {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(self.record_error(
                    method,
                    Some(http_status),
                    RequestError::Network(Arc::new(err.without_url())),
                ));
            }
        };

        let body = match serde_json::from_slice::<RawTelegramEnvelope<R>>(&raw_bytes) {
            Ok(body) => body,
            Err(source) => {
                return Err(self.record_error(
                    method,
                    Some(http_status),
                    RequestError::InvalidJson {
                        source: Arc::new(source),
                        raw: body_snippet(&raw_bytes),
                    },
                ));
            }
        };

        if body.ok && status.is_success() {
            if let Some(result) = body.result {
                return Ok(result);
            }
            let desc = body
                .description
                .unwrap_or_else(|| "Telegram returned ok=true without a result".to_owned());
            return Err(self.record_error(
                method,
                Some(http_status),
                RequestError::Api(ApiError::Unknown(desc)),
            ));
        }

        let retry_after = body.parameters.as_ref().and_then(|p| p.retry_after);
        let request_error = if retry_after.is_some() || http_status == 429 {
            RequestError::RetryAfter(Seconds::from_seconds(retry_after.unwrap_or(5)))
        } else if let Some(chat_id) = body.parameters.as_ref().and_then(|p| p.migrate_to_chat_id) {
            RequestError::MigrateToChatId(ChatId(chat_id))
        } else {
            let desc = body.description.unwrap_or_else(|| {
                format!("Telegram API rejected the request (HTTP {http_status})")
            });
            RequestError::Api(ApiError::Unknown(desc))
        };

        Err(self.record_error(method, Some(http_status), request_error))
    }

    /// Raw `sendMessage` with HTML parse mode, disabled link preview, optional forum topic,
    /// reply parameters, styled `reply_markup`, and Bot API 10.2+ `ephemeral_message_parameters`.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_message_html(
        &self,
        chat_id: i64,
        thread_id: Option<i32>,
        html: &str,
        reply_markup: Option<Value>,
        reply_to_message_id: Option<i32>,
        ephemeral: Option<EphemeralMessageParameters>,
        timeout: Duration,
    ) -> Result<SentRawMessage, RawTelegramError> {
        let mut payload = json!({
            "chat_id": chat_id,
            "text": html,
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        if let Some(tid) = thread_id {
            payload["message_thread_id"] = json!(tid);
        }
        if let Some(kb) = reply_markup {
            payload["reply_markup"] = kb;
        }
        if let Some(reply_id) = reply_to_message_id {
            payload["reply_parameters"] = json!({
                "message_id": reply_id,
                "allow_sending_without_reply": true,
            });
        }
        if let Some(eph) = ephemeral {
            payload["ephemeral_message_parameters"] = json!(eph);
        }
        self.call("sendMessage", &payload, timeout).await
    }

    /// Raw `editMessageReplyMarkup` (preserves Bot API 10.x button `style` fields).
    pub async fn edit_message_reply_markup(
        &self,
        chat_id: i64,
        message_id: i32,
        reply_markup: Value,
        timeout: Duration,
    ) -> Result<Value, RawTelegramError> {
        let payload = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "reply_markup": reply_markup,
        });
        self.call("editMessageReplyMarkup", &payload, timeout).await
    }

    /// Bot API 10.5 `editEphemeralMessageText`.
    pub async fn edit_ephemeral_message_text(
        &self,
        chat_id: i64,
        receiver_user_id: u64,
        ephemeral_message_id: i32,
        html: &str,
        reply_markup: Option<Value>,
        timeout: Duration,
    ) -> Result<bool, RawTelegramError> {
        let mut payload = json!({
            "chat_id": chat_id,
            "receiver_user_id": receiver_user_id,
            "ephemeral_message_id": ephemeral_message_id,
            "text": html,
            "parse_mode": "HTML",
            "link_preview_options": { "is_disabled": true },
        });
        if let Some(kb) = reply_markup {
            payload["reply_markup"] = kb;
        }
        self.call("editEphemeralMessageText", &payload, timeout)
            .await
    }

    /// Bot API 10.5 `deleteEphemeralMessage`.
    pub async fn delete_ephemeral_message(
        &self,
        chat_id: i64,
        receiver_user_id: u64,
        ephemeral_message_id: i32,
        timeout: Duration,
    ) -> Result<bool, RawTelegramError> {
        let payload = json!({
            "chat_id": chat_id,
            "receiver_user_id": receiver_user_id,
            "ephemeral_message_id": ephemeral_message_id,
        });
        self.call("deleteEphemeralMessage", &payload, timeout).await
    }

    /// Raw `getChatMember` including `tag` and `can_manage_tags` (Bot API 9.5+).
    pub async fn get_chat_member(
        &self,
        chat_id: i64,
        user_id: u64,
        timeout: Duration,
    ) -> Result<RawChatMemberInfo, RawTelegramError> {
        let payload = json!({
            "chat_id": chat_id,
            "user_id": user_id,
        });
        let wire: RawChatMemberWire = self.call("getChatMember", &payload, timeout).await?;
        Ok(wire.into())
    }

    /// Bot API 10.5 `sendMessageDraft` (private chats only; 30s ephemeral preview).
    pub async fn send_message_draft(
        &self,
        params: &SendMessageDraft,
        timeout: Duration,
    ) -> Result<bool, RawTelegramError> {
        self.call("sendMessageDraft", params, timeout).await
    }

    /// Bot API 9.5+ `setChatMemberTag` (empty string clears the tag).
    pub async fn set_chat_member_tag(
        &self,
        chat_id: i64,
        user_id: u64,
        tag: &str,
        timeout: Duration,
    ) -> Result<(), RawTelegramError> {
        let payload = json!({
            "chat_id": chat_id,
            "user_id": user_id,
            "tag": tag,
        });
        let _: Value = self.call("setChatMemberTag", &payload, timeout).await?;
        Ok(())
    }
}

const KNOWN_TELOXIDE_017_ENTITY_TYPES: &[&str] = &[
    "mention",
    "hashtag",
    "cashtag",
    "bot_command",
    "url",
    "email",
    "phone_number",
    "bold",
    "italic",
    "underline",
    "strikethrough",
    "spoiler",
    "blockquote",
    "expandable_blockquote",
    "code",
    "pre",
    "text_link",
    "text_mention",
    "custom_emoji",
];

/// Recursively sanitizes raw Telegram update JSON so `teloxide 0.17.0` does not drop
/// entire updates when Telegram sends newer Bot API 9.2+ entities (`bank_card_number`,
/// `ton_address`, `date_time`) or omits optional `mime_type` on media objects (#1490).
pub fn sanitize_update_json(val: &mut Value) {
    sanitize_update_json_inner(val, 0);
}

fn sanitize_update_json_inner(val: &mut Value, depth: usize) {
    if depth >= 32 {
        return;
    }
    match val {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if matches!(
                    k.as_str(),
                    "entities"
                        | "caption_entities"
                        | "question_entities"
                        | "explanation_entities"
                        | "text_entities"
                ) && let Value::Array(items) = v
                {
                    items.retain(|item| {
                        item.get("type")
                            .and_then(Value::as_str)
                            .is_some_and(|t| KNOWN_TELOXIDE_017_ENTITY_TYPES.contains(&t))
                    });
                }
                if matches!(k.as_str(), "video" | "animation" | "audio" | "voice")
                    && let Value::Object(media) = v
                    && !media.contains_key("mime_type")
                {
                    media.insert("mime_type".to_owned(), Value::Null);
                }
                sanitize_update_json_inner(v, depth + 1);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                sanitize_update_json_inner(item, depth + 1);
            }
        }
        _ => {}
    }
}

fn deserialize_update_value(val: &Value) -> Result<teloxide::types::Update, serde_json::Error> {
    let bytes = serde_json::to_vec(val)?;
    serde_json::from_slice(&bytes)
}

/// Parses a raw Telegram webhook JSON payload into [`teloxide::types::Update`],
/// sanitizing unknown Bot API 9.2+ entities and omitted optional `mime_type` fields
/// so `teloxide 0.17` never drops messages into `UpdateKind::Error` or `MessageKind::Empty`.
pub fn parse_update_tolerant(mut raw: Value) -> Result<teloxide::types::Update, serde_json::Error> {
    sanitize_update_json(&mut raw);
    deserialize_update_value(&raw)
}

/// Attempts to recover a `teloxide 0.17` [`teloxide::types::Update`] that fell into
/// [`teloxide::types::UpdateKind::Error`] during polling due to newer Bot API 9.2+ fields.
pub fn recover_update(update: teloxide::types::Update) -> teloxide::types::Update {
    let teloxide::types::UpdateKind::Error(raw) = update.kind else {
        return update;
    };
    if !raw.is_object() || raw.as_object().is_none_or(|m| m.is_empty()) {
        return teloxide::types::Update {
            id: update.id,
            kind: teloxide::types::UpdateKind::Error(raw),
        };
    }
    let mut sanitized = raw.clone();
    if let Some(obj) = sanitized.as_object_mut() {
        obj.entry("update_id").or_insert_with(|| json!(update.id.0));
    }
    sanitize_update_json(&mut sanitized);
    match deserialize_update_value(&sanitized) {
        Ok(recovered) if !matches!(recovered.kind, teloxide::types::UpdateKind::Error(_)) => {
            recovered
        }
        _ => teloxide::types::Update {
            id: update.id,
            kind: teloxide::types::UpdateKind::Error(raw),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TOKEN: &str = "123456789:AAH-test-token-SECRET";

    #[derive(Default)]
    struct RecordingObserver {
        hits: AtomicUsize,
        last_method: Mutex<Option<String>>,
    }

    impl RawObserver for RecordingObserver {
        fn on_error(&self, method: &str, _err: &RequestError) {
            self.hits.fetch_add(1, Ordering::SeqCst);
            *self.last_method.lock().unwrap() = Some(method.to_owned());
        }
    }

    fn http_response(status_line: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        )
    }

    async fn spawn_mock_server(response: String) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut req_buf = Vec::with_capacity(1024);
                let mut tmp = [0u8; 1024];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    match stream.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            req_buf.extend_from_slice(&tmp[..n]);
                            if header_end.is_none()
                                && let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n")
                            {
                                header_end = Some(pos + 4);
                                let headers = String::from_utf8_lossy(&req_buf[..pos]);
                                for line in headers.lines() {
                                    if let Some((k, v)) = line.split_once(':')
                                        && k.trim().eq_ignore_ascii_case("content-length")
                                    {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                            if let Some(end) = header_end
                                && req_buf.len() >= end + content_len
                            {
                                break;
                            }
                        }
                    }
                }
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        (format!("http://{addr}"), hits)
    }

    fn test_http_client() -> reqwest::Client {
        telegram_http_client_builder(None)
            .unwrap()
            .no_proxy()
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn retry_after_429_is_retryable_observed_and_redacted() {
        let body = r#"{"ok":false,"error_code":429,"description":"Too Many Requests: retry after 12","parameters":{"retry_after":12}}"#;
        let (base_url, _hits) =
            spawn_mock_server(http_response("HTTP/1.1 429 Too Many Requests", "", body)).await;
        let observer = Arc::new(RecordingObserver::default());
        let tg = TgRaw::new(test_http_client(), base_url, TOKEN, observer.clone());

        let err = tg
            .call::<_, Value>(
                "sendMessage",
                &json!({ "chat_id": -1001, "text": "hi" }),
                Duration::from_secs(2),
            )
            .await
            .expect_err("expected 429 error");

        assert_eq!(err.http_status, Some(429));
        assert!(matches!(
            err.request_error,
            RequestError::RetryAfter(secs) if secs.seconds() == 12
        ));
        assert!(err.is_retryable());
        assert_eq!(observer.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            observer.last_method.lock().unwrap().as_deref(),
            Some("sendMessage")
        );
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(TOKEN), "token leaked: {shown}");
    }

    #[tokio::test]
    async fn redirect_is_not_followed_and_maps_to_non_retryable_invalid_json() {
        let resp = http_response(
            "HTTP/1.1 302 Found",
            "Location: /leaked\r\n",
            "Redirecting to /leaked",
        );
        let (base_url, hits) = spawn_mock_server(resp).await;
        let tg = TgRaw::new(test_http_client(), base_url, TOKEN, Arc::new(NoopObserver));

        let err = tg
            .call::<_, Value>(
                "sendMessage",
                &json!({ "chat_id": -1001, "text": "hi" }),
                Duration::from_secs(2),
            )
            .await
            .expect_err("302 must fail without following redirect");

        assert_eq!(err.http_status, Some(302));
        assert!(matches!(
            err.request_error,
            RequestError::InvalidJson { .. }
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!err.is_retryable());
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(TOKEN), "token leaked: {shown}");
    }

    #[tokio::test]
    async fn connection_refused_maps_to_network_error_and_redacts_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);
        let tg = TgRaw::new(
            test_http_client(),
            format!("http://{closed_addr}"),
            TOKEN,
            Arc::new(NoopObserver),
        );

        let err = tg
            .call::<_, Value>("getMe", &json!({}), Duration::from_secs(2))
            .await
            .expect_err("closed port must fail");

        assert_eq!(err.http_status, None);
        assert!(matches!(err.request_error, RequestError::Network(_)));
        assert!(err.is_retryable());
        let shown = format!("{err} {err:?}");
        assert!(!shown.contains(TOKEN), "token leaked: {shown}");
    }

    #[test]
    fn style_keyboard_styles_only_matched_buttons() {
        let markup = InlineKeyboardMarkup::new(vec![
            vec![
                InlineKeyboardButton::callback("За", "tagv:1:yes"),
                InlineKeyboardButton::callback("Против", "tagv:1:no"),
            ],
            vec![
                InlineKeyboardButton::callback("Показать", "sh:abcd1234"),
                InlineKeyboardButton::callback("Обычная", "noop:1"),
            ],
        ]);

        let value = style_keyboard(&markup, |btn| {
            let data = match &btn.kind {
                teloxide::types::InlineKeyboardButtonKind::CallbackData(d) => d.as_str(),
                _ => return None,
            };
            if data.ends_with(":yes") {
                Some(ButtonStyle::Success)
            } else if data.ends_with(":no") {
                Some(ButtonStyle::Danger)
            } else if data.starts_with("sh:") {
                Some(ButtonStyle::Primary)
            } else {
                None
            }
        });

        let rows = value["inline_keyboard"].as_array().expect("rows");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0]["style"].as_str(), Some("success"));
        assert_eq!(rows[0][1]["style"].as_str(), Some("danger"));
        assert_eq!(rows[1][0]["style"].as_str(), Some("primary"));
        assert!(rows[1][1].get("style").is_none());
    }

    #[test]
    fn tolerant_update_parser_recovers_unknown_10x_entities_and_omitted_mime_type() {
        let raw_entity = json!({
            "update_id": 1001,
            "message": {
                "message_id": 42,
                "date": 1795500000,
                "chat": { "id": -1001234567890_i64, "type": "supergroup", "title": "Test" },
                "text": "490154203237518 hi",
                "entities": [
                    { "offset": 0, "length": 15, "type": "bank_card_number" },
                    { "offset": 16, "length": 2, "type": "bold" }
                ]
            }
        });
        let parsed = parse_update_tolerant(raw_entity).expect("must recover bank_card_number");
        match parsed.kind {
            teloxide::types::UpdateKind::Message(msg) => {
                assert_eq!(msg.text(), Some("490154203237518 hi"));
                assert_eq!(msg.entities().unwrap().len(), 1);
            }
            other => panic!("expected Message, got {other:?}"),
        }

        let raw_video = json!({
            "update_id": 1002,
            "message": {
                "message_id": 43,
                "date": 1795500001,
                "chat": { "id": -1001234567890_i64, "type": "supergroup", "title": "Test" },
                "video": {
                    "file_id": "vid123",
                    "file_unique_id": "u123",
                    "width": 640,
                    "height": 480,
                    "duration": 5
                }
            }
        });
        let parsed_vid = parse_update_tolerant(raw_video).expect("must recover omitted mime_type");
        assert!(matches!(
            parsed_vid.kind,
            teloxide::types::UpdateKind::Message(_)
        ));

        let error_update = teloxide::types::Update {
            id: teloxide::types::UpdateId(2002),
            kind: teloxide::types::UpdateKind::Error(json!({
                "message": {
                    "message_id": 44,
                    "date": 1795500002,
                    "chat": { "id": -1001234567890_i64, "type": "supergroup", "title": "Test" },
                    "text": "490154203237518",
                    "entities": [
                        { "offset": 0, "length": 15, "type": "bank_card_number" }
                    ]
                }
            })),
        };
        let recovered = recover_update(error_update);
        assert_eq!(recovered.id.0, 2002);
        assert!(matches!(
            recovered.kind,
            teloxide::types::UpdateKind::Message(_)
        ));
    }

    #[tokio::test]
    async fn send_message_draft_serializes_empty_placeholder_and_omits_none_fields() {
        let params = SendMessageDraft {
            chat_id: 123456,
            message_thread_id: None,
            draft_id: std::num::NonZeroI64::new(42).unwrap(),
            text: Some(String::new()),
            parse_mode: None,
            can_stop: None,
            keep_on_stop: None,
        };
        let serialized = serde_json::to_value(&params).unwrap();
        assert_eq!(serialized["chat_id"], 123456);
        assert_eq!(serialized["draft_id"], 42);
        assert_eq!(serialized["text"], "");
        assert!(serialized.get("message_thread_id").is_none());
        assert!(serialized.get("parse_mode").is_none());
        assert!(serialized.get("can_stop").is_none());
        assert!(serialized.get("keep_on_stop").is_none());

        let (base_url, hits) = spawn_mock_server(http_response(
            "HTTP/1.1 200 OK",
            "",
            r#"{"ok":true,"result":true}"#,
        ))
        .await;
        let raw = TgRaw::new(
            test_http_client(),
            base_url,
            "123456:FAKE_TOKEN".to_owned(),
            Arc::new(NoopObserver),
        );
        let ok = raw
            .send_message_draft(&params, Duration::from_secs(5))
            .await
            .expect("send_message_draft should succeed");
        assert!(ok);
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }
}
