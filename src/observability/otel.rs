use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::SecondsFormat;
use rand::RngExt;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Instrument, Subscriber};
use tracing_subscriber::fmt::FmtContext;
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::LookupSpan;

use super::Metrics;

const MAX_SPAN_QUEUE: usize = 1024;
const BATCH_SIZE: usize = 128;

#[derive(Clone, Debug)]
pub struct OtelConfig {
    endpoint: String,
    service_name: String,
    environment: Option<String>,
}

impl OtelConfig {
    pub fn new(endpoint: String, service_name: String, environment: Option<String>) -> Self {
        Self {
            endpoint,
            service_name,
            environment,
        }
    }

    pub fn from_env() -> Option<Self> {
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| {
                std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            })?;
        let service = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "slovobot-pro".to_owned());
        let environment = std::env::var("OTEL_ENVIRONMENT")
            .ok()
            .filter(|v| !v.is_empty())
            .or_else(|| {
                std::env::var("DEPLOYMENT_ENVIRONMENT")
                    .ok()
                    .filter(|v| !v.is_empty())
            });
        Some(Self::new(endpoint, service, environment))
    }
}

#[derive(Clone, Copy)]
struct SpanTraceIds {
    trace_id: [u8; 16],
    span_id: [u8; 8],
    parent_span_id: Option<[u8; 8]>,
}

struct SpanData {
    ids: SpanTraceIds,
    name: &'static str,
    start: u128,
    fields: BTreeMap<String, Value>,
}

struct Shared {
    queue: Mutex<VecDeque<Value>>,
    notify: Notify,
    stopping: AtomicBool,
    in_flight: AtomicU64,
    metrics: Arc<Metrics>,
}

pub struct OtelLayer {
    shared: Arc<Shared>,
}
pub struct OtelHandle {
    shared: Arc<Shared>,
    task: tokio::task::JoinHandle<()>,
}

impl OtelLayer {
    pub fn new(config: OtelConfig, metrics: Arc<Metrics>) -> anyhow::Result<(Self, OtelHandle)> {
        let endpoint = parse_endpoint(&config.endpoint)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()?;
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            stopping: AtomicBool::new(false),
            in_flight: AtomicU64::new(0),
            metrics,
        });
        let task = tokio::spawn(
            flush_loop(Arc::clone(&shared), client, config, endpoint)
                .instrument(tracing::Span::none()),
        );
        Ok((
            Self {
                shared: Arc::clone(&shared),
            },
            OtelHandle { shared, task },
        ))
    }
}

impl OtelHandle {
    pub async fn shutdown(mut self, timeout: Duration) {
        {
            let _queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            self.shared.stopping.store(true, Ordering::Release);
        }
        self.shared.notify.notify_one();
        if tokio::time::timeout(timeout, &mut self.task).await.is_err() {
            self.task.abort();
            let _ = self.task.await;
            let count = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            self.shared.metrics.record_otel_spans_dropped(
                count as u64 + self.shared.in_flight.swap(0, Ordering::Relaxed),
            );
        }
    }
}

fn parse_endpoint(endpoint: &str) -> anyhow::Result<url::Url> {
    let mut url =
        url::Url::parse(endpoint).map_err(|_| anyhow::anyhow!("invalid OTLP endpoint"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        anyhow::bail!("invalid OTLP endpoint");
    }
    let path = url.path();
    if !path.ends_with("/v1/traces") && !path.ends_with("/v1/traces/") {
        url.set_path(&format!("{}/v1/traces", path.trim_end_matches('/')));
    }
    Ok(url)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}
fn random_id<const N: usize>() -> [u8; N] {
    loop {
        let mut rng = rand::rng();
        let id = std::array::from_fn(|_| rng.random::<u8>());
        if id.iter().any(|b| *b != 0) {
            return id;
        }
    }
}
fn known_span(name: &str) -> bool {
    matches!(
        name,
        "tg.update"
            | "db.ingest"
            | "tg.command"
            | "quote.render"
            | "dm.batch.render"
            | "http.anekdot_ru"
            | "llm.chat_completions"
            | "ai.daily_summary"
            | "webapp.request"
            | "tg.inline_query"
            | "outbound.chat_worker"
            | "scheduler.cleanup"
            | "scheduler.daily_summary"
            | "scheduler.weekly_digest"
            | "scheduler.daily_games"
    )
}
pub(super) fn captures_span(meta: &tracing::Metadata<'_>) -> bool {
    meta.is_span() && meta.target().starts_with("slovobot_pro") && known_span(meta.name())
}

fn allowed_key(span: &str, key: &str) -> bool {
    key == "error.kind"
        || key == "otel.kind"
        || matches!(
            (span, key),
            (
                "tg.update",
                "telegram.update_kind" | "telegram.chat_type" | "telegram.is_forum"
            ) | (
                "db.ingest",
                "db.system" | "db.operation" | "telegram.media_type"
            ) | ("tg.command", "slovobot.command" | "slovobot.offloaded")
                | (
                    "quote.render",
                    "quotly.bubbles"
                        | "quotly.output_format"
                        | "quotly.style"
                        | "quotly.smart_crop"
                )
                | ("dm.batch.render", "quotly.items" | "quotly.bubbles")
                | (
                    "webapp.request",
                    "http.method" | "http.route" | "http.status_code"
                )
                | ("tg.inline_query", "inline.mode" | "inline.results")
                | (
                    "scheduler.cleanup",
                    "cleanup.deleted" | "cleanup.triggers_armed"
                )
                | (
                    "scheduler.daily_summary" | "scheduler.weekly_digest" | "scheduler.daily_games",
                    "scheduler.sent"
                )
                | (
                    "llm.chat_completions" | "ai.daily_summary",
                    "ai.provider" | "ai.status" | "ai.tokens_in" | "ai.tokens_out" | "ai.messages"
                )
        )
}

fn allowed_string(key: &str, value: &str) -> bool {
    match key {
        "otel.kind" => matches!(value, "server" | "client" | "internal"),
        "error.kind" => matches!(
            value,
            "database" | "telegram" | "http" | "render" | "config" | "other"
        ),
        "telegram.update_kind" => matches!(
            value,
            "message"
                | "edited_message"
                | "my_chat_member"
                | "callback_query"
                | "message_reaction"
                | "inline_query"
        ),
        "http.method" => matches!(value, "GET" | "POST" | "PATCH" | "DELETE" | "HEAD"),
        "http.route" => matches!(
            value,
            "bootstrap"
                | "today"
                | "stats"
                | "reputation"
                | "games"
                | "quotes"
                | "quiz"
                | "privacy"
                | "admin_settings"
                | "publish"
                | "static"
                | "healthz"
                | "webhook"
                | "other"
        ),
        "inline.mode" => matches!(value, "gif" | "anek" | "quote" | "default"),
        "telegram.chat_type" => matches!(
            value,
            "private" | "group" | "supergroup" | "channel" | "unknown"
        ),
        "telegram.media_type" => matches!(
            value,
            "text"
                | "photo"
                | "video"
                | "animation"
                | "sticker"
                | "document"
                | "audio"
                | "voice"
                | "video_note"
                | "other"
                | "none"
                | "poll"
                | "contact"
                | "location"
                | "story"
                | "giveaway"
        ),
        "db.system" => value == "postgresql",
        "db.operation" => matches!(value, "insert" | "update"),
        "quotly.output_format" => matches!(value, "webp" | "png" | "img" | "stories"),
        "quotly.style" => matches!(value, "glass" | "classic"),
        "slovobot.command" => crate::bot::commands::BotCommand::ALL
            .iter()
            .any(|command| command.metric_name() == value),
        "ai.provider" => matches!(value, "openai" | "zai" | "gemini" | "custom" | "local"),
        "ai.status" => matches!(
            value,
            "ok" | "fallback_zai"
                | "fallback_local"
                | "quota_exceeded"
                | "failed"
                | "error"
                | "truncated"
                | "too_long"
                | "filtered"
                | "cooldown"
                | "not_configured"
        ),
        _ => false,
    }
}

struct SpanVisitor<'a> {
    name: &'static str,
    fields: &'a mut BTreeMap<String, Value>,
}
impl Visit for SpanVisitor<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if allowed_key(self.name, field.name()) {
            self.record_str(field, &format!("{value:?}"));
        }
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        // Only static, bounded vocabulary may leave the process.
        if allowed_key(self.name, field.name()) && allowed_string(field.name(), value) {
            self.fields
                .insert(field.name().to_owned(), json!({"stringValue": value}));
        }
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        if matches!(
            field.name(),
            "telegram.is_forum" | "slovobot.offloaded" | "quotly.smart_crop"
        ) && allowed_key(self.name, field.name())
        {
            self.fields
                .insert(field.name().to_owned(), json!({"boolValue": value}));
        }
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        if matches!(field.name(), "quotly.items" | "quotly.bubbles")
            && allowed_key(self.name, field.name())
        {
            self.fields.insert(
                field.name().to_owned(),
                json!({"intValue": value.to_string()}),
            );
        }
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        if matches!(field.name(), "quotly.items" | "quotly.bubbles")
            && allowed_key(self.name, field.name())
        {
            self.fields.insert(
                field.name().to_owned(),
                json!({"intValue": value.to_string()}),
            );
        }
    }
}

impl<S> Layer<S> for OtelLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let meta = attrs.metadata();
        if !captures_span(meta) {
            return;
        }
        let Some(span) = ctx.span(id) else {
            return;
        };
        let parent = span.parent().and_then(|p| {
            p.scope()
                .find_map(|s| s.extensions().get::<SpanTraceIds>().copied())
        });
        let ids = SpanTraceIds {
            trace_id: parent.map_or_else(random_id, |p| p.trace_id),
            span_id: random_id(),
            parent_span_id: parent.map(|p| p.span_id),
        };
        let mut data = SpanData {
            ids,
            name: meta.name(),
            start: now_nanos(),
            fields: BTreeMap::new(),
        };
        attrs.record(&mut SpanVisitor {
            name: data.name,
            fields: &mut data.fields,
        });
        let mut ext = span.extensions_mut();
        ext.insert(ids);
        ext.insert(data);
    }
    fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>) {
        if let Some(span) = ctx.span(id)
            && let Some(data) = span.extensions_mut().get_mut::<SpanData>()
        {
            values.record(&mut SpanVisitor {
                name: data.name,
                fields: &mut data.fields,
            });
        }
    }
    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(&id) else {
            return;
        };
        let Some(mut data) = span.extensions_mut().remove::<SpanData>() else {
            return;
        };
        let kind = match data
            .fields
            .remove("otel.kind")
            .and_then(|v| v["stringValue"].as_str().map(str::to_owned))
            .as_deref()
        {
            Some("server") => 2,
            Some("client") => 3,
            _ => 1,
        };
        let status = if data.fields.contains_key("error.kind") {
            2
        } else {
            0
        };
        let attributes: Vec<_> = data
            .fields
            .into_iter()
            .map(|(key, value)| json!({"key": key, "value": value}))
            .collect();
        let mut value = json!({"traceId":hex::encode(data.ids.trace_id),"spanId":hex::encode(data.ids.span_id),"name":data.name,"kind":kind,"startTimeUnixNano":data.start.to_string(),"endTimeUnixNano":now_nanos().max(data.start).to_string(),"attributes":attributes,"status":{"code":status}});
        if let Some(parent) = data.ids.parent_span_id {
            value["parentSpanId"] = json!(hex::encode(parent));
        }
        let mut queue = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.shared.stopping.load(Ordering::Acquire) {
            self.shared.metrics.record_otel_spans_dropped(1);
            return;
        }
        if queue.len() == MAX_SPAN_QUEUE {
            queue.pop_front();
            self.shared.metrics.record_otel_spans_dropped(1);
        }
        queue.push_back(value);
        if queue.len() >= 64 {
            self.shared.notify.notify_one();
        }
    }
}

fn take_batch(queue: &mut VecDeque<Value>, flush_all: bool) -> Vec<Value> {
    if !flush_all && queue.len() < 64 {
        return Vec::new();
    }
    let count = queue.len().min(BATCH_SIZE);
    queue.drain(..count).collect()
}

fn request_body(config: &OtelConfig, batch: Vec<Value>) -> Value {
    let mut resource =
        vec![json!({"key":"service.name","value":{"stringValue":config.service_name}})];
    if let Some(env) = &config.environment {
        resource.push(json!({"key":"deployment.environment.name","value":{"stringValue":env}}));
    }
    json!({"resourceSpans":[{"resource":{"attributes":resource},"scopeSpans":[{"scope":{"name":"slovobot-pro"},"spans":batch}]}]})
}

fn rejected_spans(body: &[u8], attempted: usize) -> Result<u64, ()> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(0);
    }
    let value: Value = serde_json::from_slice(body).map_err(|_| ())?;
    let object = value.as_object().ok_or(())?;
    let Some(partial) = object
        .get("partialSuccess")
        .or_else(|| object.get("partial_success"))
    else {
        return Ok(0);
    };
    let partial = partial.as_object().ok_or(())?;
    let Some(count) = partial
        .get("rejectedSpans")
        .or_else(|| partial.get("rejected_spans"))
    else {
        return Ok(0);
    };
    let count = count
        .as_u64()
        .or_else(|| count.as_str().and_then(|v| v.parse().ok()))
        .ok_or(())?;
    Ok(count.min(attempted as u64))
}

async fn export_batch(
    client: &reqwest::Client,
    endpoint: &url::Url,
    body: &Value,
    attempted: usize,
) -> Result<u64, ()> {
    const MAX_RESPONSE_BYTES: usize = 16 * 1024;
    let mut response = client
        .post(endpoint.clone())
        .json(body)
        .send()
        .await
        .map_err(|_| ())?;
    if !response.status().is_success() {
        return Err(());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if chunk.len() > MAX_RESPONSE_BYTES.saturating_sub(bytes.len()) {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    rejected_spans(&bytes, attempted)
}

async fn flush_loop(
    shared: Arc<Shared>,
    client: reqwest::Client,
    config: OtelConfig,
    endpoint: url::Url,
) {
    let last_warning = AtomicU64::new(0);
    let period = Duration::from_secs(2);
    let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    loop {
        let timed =
            tokio::select! { _ = interval.tick() => true, _ = shared.notify.notified() => false };
        loop {
            let batch: Vec<_> = {
                let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                let stopping = shared.stopping.load(Ordering::Acquire);
                let batch = take_batch(&mut q, timed || stopping);
                if stopping && batch.is_empty() {
                    return;
                }
                batch
            };
            if batch.is_empty() {
                break;
            }
            let count = batch.len();
            shared.in_flight.store(count as u64, Ordering::Relaxed);
            let body = request_body(&config, batch);
            let result = export_batch(&client, &endpoint, &body, count).await;
            shared.in_flight.store(0, Ordering::Relaxed);
            let dropped = result.unwrap_or(count as u64);
            if result.is_err() || dropped > 0 {
                shared.metrics.record_otel_export_error();
                shared.metrics.record_otel_spans_dropped(dropped);
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let previous = last_warning.load(Ordering::Relaxed);
                if now.saturating_sub(previous) >= 60
                    && last_warning
                        .compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    tracing::warn!("OTLP trace export failed");
                }
            }
        }
    }
}

pub struct JsonTraceFormatter;
#[derive(Default)]
struct JsonVisitor(BTreeMap<String, Value>);
impl Visit for JsonVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0
            .insert(field.name().to_owned(), json!(format!("{value:?}")));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), json!(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_owned(), json!(value));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_owned(), json!(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_owned(), json!(value));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.0.insert(field.name().to_owned(), json!(value));
    }
}
impl<S, N> FormatEvent<S, N> for JsonTraceFormatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut visitor = JsonVisitor::default();
        event.record(&mut visitor);
        let meta = event.metadata();
        let mut value = json!({"timestamp":chrono::Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true),"level":meta.level().as_str(),"target":meta.target(),"fields":visitor.0});
        if let Some(ids) = ctx.event_scope().and_then(|mut scope| {
            scope.find_map(|span| span.extensions().get::<SpanTraceIds>().copied())
        }) {
            value["trace_id"] = json!(hex::encode(ids.trace_id));
            value["span_id"] = json!(hex::encode(ids.span_id));
        }
        writeln!(writer, "{value}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn serializes_resource_and_drains_batches_in_order() {
        let config = OtelConfig::new("http://localhost".into(), "bot".into(), Some("test".into()));
        let mut queue: VecDeque<_> = (0..BATCH_SIZE + 1)
            .map(|id| json!({"name": "tg.command", "id": id}))
            .collect();
        let first = take_batch(&mut queue, false);
        assert_eq!(first.len(), BATCH_SIZE);
        assert_eq!(first.first().unwrap()["id"], 0);
        assert_eq!(first.last().unwrap()["id"], BATCH_SIZE - 1);
        assert!(take_batch(&mut queue, false).is_empty());
        let last = take_batch(&mut queue, true);
        assert_eq!(last[0]["id"], BATCH_SIZE);
        let body = request_body(&config, first);
        let json = serde_json::to_string(&body).unwrap();
        let decoded: Value = serde_json::from_str(&json).unwrap();
        let resource = &decoded["resourceSpans"][0];
        assert_eq!(
            resource["resource"]["attributes"][0]["value"]["stringValue"],
            "bot"
        );
        assert_eq!(
            resource["resource"]["attributes"][1]["value"]["stringValue"],
            "test"
        );
        assert_eq!(
            resource["scopeSpans"][0]["spans"].as_array().unwrap().len(),
            BATCH_SIZE
        );
        assert_eq!(resource["scopeSpans"][0]["spans"][0]["name"], "tg.command");
    }

    #[test]
    fn child_trace_ids_and_json_logs_are_correlated() {
        use std::io::Write;
        use tracing_subscriber::EnvFilter;
        use tracing_subscriber::filter::{FilterExt, filter_fn};
        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl Write for Capture {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let output = Capture(Arc::new(Mutex::new(Vec::new())));
        let writer = output.clone();
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            stopping: AtomicBool::new(false),
            in_flight: AtomicU64::new(0),
            metrics: Arc::new(Metrics::default()),
        });
        let subscriber = tracing_subscriber::registry()
            .with(
                OtelLayer {
                    shared: Arc::clone(&shared),
                }
                .with_filter(filter_fn(captures_span)),
            )
            .with(
                tracing_subscriber::fmt::layer()
                    .event_format(JsonTraceFormatter)
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .with_filter(EnvFilter::new("warn").or(filter_fn(captures_span))),
            );
        tracing::subscriber::with_default(subscriber, || {
            let parent = tracing::info_span!(target: "slovobot_pro::test", "tg.command", slovobot.command = "q");
            let _parent = parent.enter();
            let child = tracing::info_span!(target: "slovobot_pro::test", "quote.render", quotly.bubbles = 1);
            let _child = child.enter();
            tracing::info!(target: "slovobot_pro::test", message = "filtered");
            tracing::warn!(target: "slovobot_pro::test", message = "correlated");
        });
        let queue = shared.queue.lock().unwrap();
        let child = &queue[0];
        let parent = &queue[1];
        assert_eq!(child["traceId"], parent["traceId"]);
        assert_eq!(child["parentSpanId"], parent["spanId"]);
        assert_eq!(child["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(child["spanId"].as_str().unwrap().len(), 16);
        let bytes = output.0.lock().unwrap();
        let log: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(log["trace_id"], child["traceId"]);
        assert_eq!(log["span_id"], child["spanId"]);
        assert_eq!(log["fields"]["message"], "correlated");
    }

    #[test]
    fn otlp_partial_success_reports_rejected_spans() {
        assert_eq!(rejected_spans(b"", 10), Ok(0));
        assert_eq!(rejected_spans(b"{}", 10), Ok(0));
        assert_eq!(
            rejected_spans(br#"{"partialSuccess":{"rejectedSpans":"3"}}"#, 10),
            Ok(3)
        );
        assert_eq!(
            rejected_spans(br#"{"partialSuccess":{"rejectedSpans":99}}"#, 10),
            Ok(10)
        );
        assert_eq!(
            rejected_spans(br#"{"partial_success":{"rejected_spans":"2"}}"#, 10),
            Ok(2)
        );
        assert!(rejected_spans(br#"{"partialSuccess":{"rejectedSpans":"bad"}}"#, 10).is_err());
        assert!(rejected_spans(b"broken", 10).is_err());
    }

    #[test]
    fn endpoint_and_attribute_allowlist() {
        let c = OtelConfig::new(
            "http://localhost:4318/v1/traces/".into(),
            "test".into(),
            None,
        );
        assert_eq!(
            parse_endpoint(&c.endpoint).unwrap().as_str(),
            "http://localhost:4318/v1/traces/"
        );
        let c = OtelConfig::new("http://localhost:4318/".into(), "test".into(), None);
        assert_eq!(
            parse_endpoint(&c.endpoint).unwrap().as_str(),
            "http://localhost:4318/v1/traces"
        );
        assert_eq!(
            parse_endpoint("https://example.com/prefix")
                .unwrap()
                .as_str(),
            "https://example.com/prefix/v1/traces"
        );
        for invalid in [
            "ftp://example.com",
            "http://user:pass@example.com",
            "http://example.com/?token=secret",
            "http://example.com/#fragment",
            "not a url",
        ] {
            assert!(parse_endpoint(invalid).is_err());
        }
        assert!(allowed_string("slovobot.command", "ia"));
        assert!(allowed_string("telegram.media_type", "location"));
        assert!(!allowed_string("slovobot.command", "private"));
        assert!(!allowed_key("tg.command", "chat_id"));
    }

    #[tokio::test]
    async fn late_spans_are_counted_and_rejected_fields_are_not_formatted() {
        struct MustNotFormat;
        impl fmt::Debug for MustNotFormat {
            fn fmt(&self, _: &mut fmt::Formatter<'_>) -> fmt::Result {
                panic!("a rejected field must never be formatted")
            }
        }
        let metrics = Arc::new(Metrics::default());
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            stopping: AtomicBool::new(false),
            in_flight: AtomicU64::new(0),
            metrics: Arc::clone(&metrics),
        });
        let subscriber = tracing_subscriber::registry().with(OtelLayer {
            shared: Arc::clone(&shared),
        });
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!(target: "slovobot_pro::test", "tg.command", secret = ?MustNotFormat);
            shared.stopping.store(true, Ordering::Release);
            drop(span);
        });
        assert!(shared.queue.lock().unwrap().is_empty());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://localhost/test")
            .unwrap();
        assert!(
            metrics
                .render_prometheus(&pool)
                .contains("slovobot_otel_spans_dropped_total 1")
        );
    }

    #[tokio::test]
    async fn queue_drops_oldest_and_preserves_latest() {
        let metrics = Arc::new(Metrics::default());
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            stopping: AtomicBool::new(false),
            in_flight: AtomicU64::new(0),
            metrics,
        });
        let subscriber = tracing_subscriber::registry().with(OtelLayer {
            shared: Arc::clone(&shared),
        });
        tracing::subscriber::with_default(subscriber, || {
            for i in 0..=MAX_SPAN_QUEUE {
                let span = tracing::info_span!(target: "slovobot_pro::test", "quote.render", quotly.bubbles = i as u64);
                drop(span);
            }
        });
        let queue = shared.queue.lock().unwrap();
        assert_eq!(queue.len(), MAX_SPAN_QUEUE);
        assert_eq!(
            queue.front().unwrap()["attributes"][0]["value"]["intValue"],
            "1"
        );
        assert_eq!(
            queue.back().unwrap()["attributes"][0]["value"]["intValue"],
            MAX_SPAN_QUEUE.to_string()
        );
    }
}
