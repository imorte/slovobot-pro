use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use dashmap::DashMap;
use sqlx::PgPool;
use teloxide::RequestError;

use crate::bot::commands::BotCommand;
use crate::error::AppError;

const QUOTE_BOUNDS: [u64; 10] = [25, 50, 100, 150, 250, 400, 600, 1000, 2000, 5000];
const COMMAND_BOUNDS: [u64; 12] = [5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 10000, 30000];
const COMMAND_BY_NAME_BOUNDS: [u64; 6] = [50, 250, 1000, 2500, 5000, 10000];
const DB_BOUNDS: [u64; 11] = [1, 2, 5, 10, 25, 50, 100, 250, 500, 1000, 5000];
const UPDATE_LAG_BOUNDS: [u64; 7] = [0, 1, 2, 5, 10, 30, 60];
const OUTBOUND_WAIT_BOUNDS: [u64; 7] = [1, 5, 25, 100, 500, 2000, 10000];
const TG_SEND_BOUNDS: [u64; 8] = [25, 100, 250, 500, 1000, 2500, 5000, 10000];
const IMAGE_DECODE_WAIT_BOUNDS: [u64; 6] = [1, 5, 25, 100, 500, 2000];
const AI_REQUEST_BOUNDS: [u64; 9] = [250, 500, 1000, 2000, 4000, 8000, 15000, 30000, 60000];
const RUNTIME_TICK_LAG_BOUNDS: [u64; 8] = [1, 5, 10, 25, 50, 100, 250, 1000];
const ERROR_KINDS: [&str; 6] = ["database", "telegram", "http", "render", "config", "other"];

macro_rules! labels {
    ($name:ident { $($variant:ident => $label:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug)]
        #[repr(usize)]
        pub enum $name { $($variant),+ }
        impl $name {
            const LABELS: &'static [&'static str] = &[$($label),+];
        }
    };
}
labels!(UpdateKind { Message => "message", EditedMessage => "edited_message", MessageReaction => "message_reaction", MyChatMember => "my_chat_member", CallbackQuery => "callback_query" });
labels!(HandlerKind { Message => "message", EditedMessage => "edited_message", MessageReaction => "message_reaction", MyChatMember => "my_chat_member", CallbackQuery => "callback_query", OffloadedCommand => "offloaded_command", DmBatch => "dm_batch" });
labels!(TwemojiOutcome { RamHit => "ram_hit", DiskHit => "disk_hit", NetworkOk => "network_ok", NotFound => "not_found", Error => "error", OfflineSkip => "offline_skip" });
labels!(AnekdotOutcome { Ok => "ok", Empty => "empty", Error => "error" });
labels!(AnekdotSource { Db => "db", Remote => "remote" });
labels!(OutboundDropReason { Full => "full", Expired => "expired", Closed => "closed" });
labels!(StickerPackOp { Create => "create", Add => "add", Delete => "delete", Reorder => "reorder", Rename => "rename", Link => "link", Import => "import" });
labels!(StickerPackOutcome { Ok => "ok", PackFull => "pack_full", NeedsStart => "needs_start", Error => "error" });
labels!(AiProvider { OpenAi => "openai", Zai => "zai", Gemini => "gemini", Custom => "custom" });
labels!(AiResult { Ok => "ok", Error => "error", Ratelimit => "ratelimit", Timeout => "timeout" });
labels!(AiFeature { Ia => "ia", Summary => "summary" });
labels!(AiFeatureOutcome { Ok => "ok", Fallback => "fallback", Quota => "quota", Error => "error" });
labels!(HandlerOp { Update => "update", Command => "command", Ia => "ia", Summary => "summary", Db => "db" });
labels!(ScheduledJob { Cleanup => "cleanup", DailySummary => "daily_summary", WeeklyDigest => "weekly_digest", DailyGames => "daily_games", WeeklyMatQuiz => "weekly_mat_quiz" });

#[derive(Default)]
pub struct RuntimeSnapshot {
    pub in_flight_tasks: usize,
    pub outbound_queue_depth: usize,
    pub dm_batches_pending: usize,
    pub active_nofuck_participants: usize,
    pub known_chats: usize,
    pub known_users: usize,
    pub admin_status: usize,
    pub rep_triggers: usize,
    pub chat_cooldowns: usize,
    pub rating_enabled: usize,
    pub gif_enabled: usize,
    pub toxic_holders: usize,
    pub chat_ranks: usize,
    pub anek_searches: usize,
    pub llm_cooldowns: usize,
    pub command_user_cooldowns: usize,
    pub command_global_cooldowns: usize,
    pub pending_pack_creations: usize,
    pub pending_pack_imports: usize,
    pub ram_images: usize,
    pub ram_image_cache_bytes: u64,
}

struct FixedHistogram<const N: usize> {
    buckets: [AtomicU64; N],
    overflow: AtomicU64,
    sum: AtomicU64,
}
impl<const N: usize> Default for FixedHistogram<N> {
    fn default() -> Self {
        Self {
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
            overflow: AtomicU64::new(0),
            sum: AtomicU64::new(0),
        }
    }
}
impl<const N: usize> FixedHistogram<N> {
    fn record(&self, bounds: &[u64; N], value: u64) {
        let index = bounds.partition_point(|&bound| bound < value);
        self.buckets
            .get(index)
            .unwrap_or(&self.overflow)
            .fetch_add(1, Ordering::Relaxed);
        self.sum.fetch_add(value, Ordering::Relaxed);
    }
    fn render(&self, output: &mut String, name: &str, bounds: &[u64; N]) {
        writeln!(output, "# TYPE {name} histogram").unwrap();
        let mut count = 0;
        for (bound, bucket) in bounds.iter().zip(&self.buckets) {
            count += bucket.load(Ordering::Relaxed);
            writeln!(output, "{name}_bucket{{le=\"{bound}\"}} {count}").unwrap();
        }
        count += self.overflow.load(Ordering::Relaxed);
        writeln!(
            output,
            "{name}_bucket{{le=\"+Inf\"}} {count}\n{name}_sum {}\n{name}_count {count}",
            self.sum.load(Ordering::Relaxed)
        )
        .unwrap();
    }
}

const WEBAPP_BOUNDS: [u64; 8] = [5, 15, 30, 75, 150, 300, 750, 2000];

pub struct Metrics {
    pub updates_total: AtomicU64,
    pub commands_total: AtomicU64,
    pub messages_archived_total: AtomicU64,
    pub rep_changes_total: AtomicU64,
    pub toxic_events_total: AtomicU64,
    pub nofuck_violations_total: AtomicU64,
    pub quotes_rendered_total: AtomicU64,
    pub quotes_failed_total: AtomicU64,
    pub telegram_api_errors_total: AtomicU64,
    pub telegram_api_429_total: AtomicU64,
    pub telegram_api_network_errors_total: AtomicU64,
    pub llm_requests_total: AtomicU64,
    pub llm_errors_total: AtomicU64,
    pub bot_group_joins_total: AtomicU64,
    pub bot_dm_settings_opens_total: AtomicU64,
    pub bot_digest_sent_total: AtomicU64,
    pub bot_autodraw_sent_total: AtomicU64,
    pub bot_quote_pack_votes_total: AtomicU64,
    pub bot_daily_summary_sent_total: AtomicU64,
    pub webapp_requests_total: AtomicU64,
    pub webapp_errors_total: AtomicU64,
    pub cleanup_deleted_total: AtomicU64,
    pub cleanup_cancelled_total: AtomicU64,
    pub inline_queries_total: AtomicU64,
    pub guest_queries_total: AtomicU64,
    pub profanity_words_detected_total: AtomicU64,
    pub rich_message_fallbacks_total: AtomicU64,
    bot_can_read_all_group_messages: AtomicBool,
    bot_supports_inline_queries: AtomicBool,
    bot_supports_guest_queries: AtomicBool,
    bot_capabilities_recorded: AtomicBool,
    ready: AtomicBool,
    started: Instant,
    runtime_probe: OnceLock<Arc<dyn Fn() -> RuntimeSnapshot + Send + Sync>>,
    quote_duration: FixedHistogram<10>,
    command_duration: FixedHistogram<12>,
    command_duration_by_name: [FixedHistogram<6>; BotCommand::ALL.len()],
    db_duration: FixedHistogram<11>,
    webapp_duration: FixedHistogram<8>,
    update_lag_secs: FixedHistogram<7>,
    outbound_queue_wait_ms: FixedHistogram<7>,
    telegram_send_duration_ms: FixedHistogram<8>,
    image_decode_wait_ms: FixedHistogram<6>,
    command_e2e_duration: FixedHistogram<12>,
    command_e2e_duration_by_name: [FixedHistogram<6>; BotCommand::ALL.len()],
    updates: [AtomicU64; UpdateKind::LABELS.len()],
    commands: [AtomicU64; BotCommand::ALL.len()],
    handler_errors: [[AtomicU64; ERROR_KINDS.len()]; HandlerKind::LABELS.len()],
    twemoji: [AtomicU64; 6],
    anekdot: [AtomicU64; 3],
    anekdot_served: [AtomicU64; 2],
    anekdot_cache_age_secs: AtomicU64,
    outbound_dropped: [AtomicU64; 3],
    last_poll_ok_unix: AtomicU64,
    poll_error_streak: AtomicU64,
    poll_conflict: AtomicBool,
    shutting_down: AtomicBool,
    profanity_matches: DashMap<&'static str, u64>,
    sticker_ops: [[AtomicU64; 4]; 7],
    otel_dropped: AtomicU64,
    otel_errors: AtomicU64,
    ai_requests: [[AtomicU64; AiResult::LABELS.len()]; AiProvider::LABELS.len()],
    ai_request_duration_ms: [FixedHistogram<9>; AiProvider::LABELS.len()],
    ai_tokens: [[AtomicU64; 2]; AiProvider::LABELS.len()],
    ai_feature_runs: [[AtomicU64; 4]; 2],
    ai_oauth_ok: AtomicU64,
    ai_oauth_expires_in_secs: AtomicI64,
    ai_oauth_expiry_unix: AtomicU64,
    summary_last_run_unix: AtomicU64,
    summary_last_status: AtomicU64,
    job_last_success_unix: [AtomicU64; ScheduledJob::LABELS.len()],
    runtime_tick_lag_ms: FixedHistogram<8>,
    handler_duration_ms_sum: [AtomicU64; 5],
    handler_duration_ms_count: [AtomicU64; 5],
    handler_slow_total: [AtomicU64; 5],
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            updates_total: AtomicU64::new(0),
            commands_total: AtomicU64::new(0),
            messages_archived_total: AtomicU64::new(0),
            rep_changes_total: AtomicU64::new(0),
            toxic_events_total: AtomicU64::new(0),
            nofuck_violations_total: AtomicU64::new(0),
            quotes_rendered_total: AtomicU64::new(0),
            quotes_failed_total: AtomicU64::new(0),
            telegram_api_errors_total: AtomicU64::new(0),
            telegram_api_429_total: AtomicU64::new(0),
            telegram_api_network_errors_total: AtomicU64::new(0),
            llm_requests_total: AtomicU64::new(0),
            llm_errors_total: AtomicU64::new(0),
            bot_group_joins_total: AtomicU64::new(0),
            bot_dm_settings_opens_total: AtomicU64::new(0),
            bot_digest_sent_total: AtomicU64::new(0),
            bot_autodraw_sent_total: AtomicU64::new(0),
            bot_quote_pack_votes_total: AtomicU64::new(0),
            bot_daily_summary_sent_total: AtomicU64::new(0),
            webapp_requests_total: AtomicU64::new(0),
            webapp_errors_total: AtomicU64::new(0),
            cleanup_deleted_total: AtomicU64::new(0),
            cleanup_cancelled_total: AtomicU64::new(0),
            inline_queries_total: AtomicU64::new(0),
            guest_queries_total: AtomicU64::new(0),
            profanity_words_detected_total: AtomicU64::new(0),
            rich_message_fallbacks_total: AtomicU64::new(0),
            bot_can_read_all_group_messages: AtomicBool::new(false),
            bot_supports_inline_queries: AtomicBool::new(false),
            bot_supports_guest_queries: AtomicBool::new(false),
            bot_capabilities_recorded: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            started: Instant::now(),
            runtime_probe: OnceLock::new(),
            quote_duration: FixedHistogram::default(),
            command_duration: FixedHistogram::default(),
            command_duration_by_name: std::array::from_fn(|_| FixedHistogram::default()),
            db_duration: FixedHistogram::default(),
            webapp_duration: FixedHistogram::default(),
            update_lag_secs: FixedHistogram::default(),
            outbound_queue_wait_ms: FixedHistogram::default(),
            telegram_send_duration_ms: FixedHistogram::default(),
            image_decode_wait_ms: FixedHistogram::default(),
            updates: std::array::from_fn(|_| AtomicU64::new(0)),
            commands: std::array::from_fn(|_| AtomicU64::new(0)),
            handler_errors: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            twemoji: std::array::from_fn(|_| AtomicU64::new(0)),
            anekdot: std::array::from_fn(|_| AtomicU64::new(0)),
            anekdot_served: std::array::from_fn(|_| AtomicU64::new(0)),
            anekdot_cache_age_secs: AtomicU64::new(0),
            outbound_dropped: std::array::from_fn(|_| AtomicU64::new(0)),
            last_poll_ok_unix: AtomicU64::new(0),
            poll_error_streak: AtomicU64::new(0),
            poll_conflict: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            profanity_matches: DashMap::new(),
            sticker_ops: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            otel_dropped: AtomicU64::new(0),
            otel_errors: AtomicU64::new(0),
            ai_requests: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            ai_request_duration_ms: std::array::from_fn(|_| FixedHistogram::default()),
            ai_tokens: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            ai_feature_runs: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            ai_oauth_ok: AtomicU64::new(0),
            ai_oauth_expires_in_secs: AtomicI64::new(0),
            ai_oauth_expiry_unix: AtomicU64::new(0),
            summary_last_run_unix: AtomicU64::new(0),
            summary_last_status: AtomicU64::new(0),
            job_last_success_unix: std::array::from_fn(|_| AtomicU64::new(0)),
            runtime_tick_lag_ms: FixedHistogram::default(),
            command_e2e_duration: FixedHistogram::default(),
            command_e2e_duration_by_name: std::array::from_fn(|_| FixedHistogram::default()),
            handler_duration_ms_sum: std::array::from_fn(|_| AtomicU64::new(0)),
            handler_duration_ms_count: std::array::from_fn(|_| AtomicU64::new(0)),
            handler_slow_total: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}
impl Metrics {
    pub fn record_update(&self, kind: UpdateKind) -> u64 {
        self.updates[kind as usize].fetch_add(1, Ordering::Relaxed);
        self.updates_total.fetch_add(1, Ordering::Relaxed)
    }
    pub fn record_command(&self, command: &BotCommand) {
        self.commands[*command as usize].fetch_add(1, Ordering::Relaxed);
        self.commands_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_guest_query(&self) {
        self.guest_queries_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_profanity_words(&self, count: u64) {
        if count > 0 {
            self.profanity_words_detected_total
                .fetch_add(count, Ordering::Relaxed);
        }
    }
    pub fn record_rich_message_fallback(&self) {
        self.rich_message_fallbacks_total
            .fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_bot_capabilities(&self, info: &tg_raw::BotFullInfo) {
        self.bot_can_read_all_group_messages
            .store(info.can_read_all_group_messages, Ordering::Relaxed);
        self.bot_supports_inline_queries
            .store(info.supports_inline_queries, Ordering::Relaxed);
        self.bot_supports_guest_queries
            .store(info.supports_guest_queries, Ordering::Relaxed);
        self.bot_capabilities_recorded
            .store(true, Ordering::Relaxed);
    }
    pub fn record_handler_error(&self, handler: HandlerKind, error: &AppError) {
        let kind = ERROR_KINDS
            .iter()
            .position(|&s| s == error.kind_str())
            .unwrap_or(ERROR_KINDS.len() - 1);
        self.handler_errors[handler as usize][kind].fetch_add(1, Ordering::Relaxed);
        self.record_app_error(error);
    }
    pub fn record_twemoji_fetch(&self, outcome: TwemojiOutcome) {
        self.twemoji[outcome as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_anekdot_fetch(&self, outcome: AnekdotOutcome) {
        self.anekdot[outcome as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_anekdot_served(&self, source: AnekdotSource) {
        self.anekdot_served[source as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn set_anekdot_cache_age_secs(&self, age_secs: u64) {
        self.anekdot_cache_age_secs
            .store(age_secs, Ordering::Relaxed);
    }
    pub fn record_outbound_drop(&self, reason: OutboundDropReason) {
        self.outbound_dropped[reason as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_outbound_queue_wait_ms(&self, ms: u64) {
        self.outbound_queue_wait_ms
            .record(&OUTBOUND_WAIT_BOUNDS, ms);
    }
    pub fn record_telegram_send_duration_ms(&self, ms: u64) {
        self.telegram_send_duration_ms.record(&TG_SEND_BOUNDS, ms);
    }
    pub fn record_update_lag_secs(&self, secs: u64) {
        self.update_lag_secs.record(&UPDATE_LAG_BOUNDS, secs);
    }
    pub fn record_image_decode_wait_ms(&self, ms: u64) {
        self.image_decode_wait_ms
            .record(&IMAGE_DECODE_WAIT_BOUNDS, ms);
    }
    pub fn record_profanity_rule(&self, rule_id: &'static str) {
        self.profanity_matches
            .entry(rule_id)
            .and_modify(|count| *count += 1)
            .or_insert(1);
    }
    pub fn mark_shutting_down(&self) {
        self.shutting_down.store(true, Ordering::Release);
        self.ready.store(false, Ordering::Release);
    }
    pub fn poll_error_streak(&self) -> u64 {
        self.poll_error_streak.load(Ordering::Relaxed)
    }
    pub fn has_poll_conflict(&self) -> bool {
        self.poll_conflict.load(Ordering::Acquire)
    }
    pub fn record_poll_ok(&self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.last_poll_ok_unix.store(now, Ordering::Relaxed);
        let had_conflict = self.poll_conflict.swap(false, Ordering::AcqRel);
        let prev_streak = self.poll_error_streak.swap(0, Ordering::Relaxed);
        if (prev_streak >= 3 || had_conflict) && !self.shutting_down.load(Ordering::Acquire) {
            self.ready.store(true, Ordering::Relaxed);
        }
    }
    /// Called by the background `getMe` recovery probe when polling has experienced transient
    /// network errors. Never clears a `409 Conflict` (`TerminatedByOtherGetUpdates`) so a
    /// conflicting second poller can never be masked by a healthy `getMe` response.
    pub fn record_poll_probe_ok(&self) {
        if self.poll_conflict.load(Ordering::Acquire) || self.shutting_down.load(Ordering::Acquire)
        {
            return;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.last_poll_ok_unix.store(now, Ordering::Relaxed);
        if self.poll_error_streak.swap(0, Ordering::Relaxed) >= 3 {
            self.ready.store(true, Ordering::Relaxed);
        }
    }
    pub fn record_poll_conflict(&self) {
        self.poll_conflict.store(true, Ordering::Release);
        self.poll_error_streak.fetch_add(1, Ordering::Relaxed);
        self.ready.store(false, Ordering::Release);
    }
    pub fn record_poll_error(&self) {
        let streak = self.poll_error_streak.fetch_add(1, Ordering::Relaxed) + 1;
        if streak >= 3 {
            self.ready.store(false, Ordering::Relaxed);
        }
    }
    pub fn record_command_duration_for(&self, command: BotCommand, ms: u64) {
        self.command_duration.record(&COMMAND_BOUNDS, ms);
        self.command_duration_by_name[command as usize].record(&COMMAND_BY_NAME_BOUNDS, ms);
    }
    pub fn record_command_e2e_duration_for(&self, command: BotCommand, ms: u64) {
        self.command_e2e_duration.record(&COMMAND_BOUNDS, ms);
        self.command_e2e_duration_by_name[command as usize].record(&COMMAND_BY_NAME_BOUNDS, ms);
    }
    pub fn record_sticker_pack_op(&self, op: StickerPackOp, outcome: StickerPackOutcome) {
        self.sticker_ops[op as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_otel_spans_dropped(&self, count: u64) {
        self.otel_dropped.fetch_add(count, Ordering::Relaxed);
    }
    pub fn record_otel_export_error(&self) {
        self.otel_errors.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_webapp_request(&self, ms: u64, status_code: u16) {
        self.webapp_requests_total.fetch_add(1, Ordering::Relaxed);
        if status_code >= 400 {
            self.webapp_errors_total.fetch_add(1, Ordering::Relaxed);
        }
        self.webapp_duration.record(&WEBAPP_BOUNDS, ms);
    }
    pub fn record_cleanup_deleted(&self, count: u64) {
        self.cleanup_deleted_total
            .fetch_add(count, Ordering::Relaxed);
    }
    pub fn record_cleanup_cancelled(&self) {
        self.cleanup_cancelled_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_daily_summary_sent(&self) {
        self.bot_daily_summary_sent_total
            .fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_ai_request(&self, provider: AiProvider, result: AiResult) {
        self.ai_requests[provider as usize][result as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_ai_request_duration_ms(&self, provider: AiProvider, ms: u64) {
        self.ai_request_duration_ms[provider as usize].record(&AI_REQUEST_BOUNDS, ms);
    }
    pub fn record_job_success(&self, job: ScheduledJob) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.job_last_success_unix[job as usize].store(now, Ordering::Relaxed);
    }
    pub fn record_runtime_tick_lag_ms(&self, ms: u64) {
        self.runtime_tick_lag_ms
            .record(&RUNTIME_TICK_LAG_BOUNDS, ms);
    }
    pub fn record_ai_tokens(&self, provider: AiProvider, tokens_in: u64, tokens_out: u64) {
        if tokens_in > 0 {
            self.ai_tokens[provider as usize][0].fetch_add(tokens_in, Ordering::Relaxed);
        }
        if tokens_out > 0 {
            self.ai_tokens[provider as usize][1].fetch_add(tokens_out, Ordering::Relaxed);
        }
    }
    pub fn record_ai_feature_run(&self, feature: AiFeature, outcome: AiFeatureOutcome) {
        self.ai_feature_runs[feature as usize][outcome as usize].fetch_add(1, Ordering::Relaxed);
    }
    pub fn set_ai_oauth_status(&self, ok: bool, expires_in_secs: i64) {
        self.ai_oauth_ok.store(u64::from(ok), Ordering::Relaxed);
        self.ai_oauth_expires_in_secs
            .store(expires_in_secs, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let expiry = if ok && expires_in_secs > 0 {
            now.saturating_add(expires_in_secs as u64)
        } else {
            0
        };
        self.ai_oauth_expiry_unix.store(expiry, Ordering::Relaxed);
    }
    pub fn record_summary_run_status(&self, status_code: u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.summary_last_run_unix.store(now, Ordering::Relaxed);
        self.summary_last_status
            .store(status_code, Ordering::Relaxed);
    }
    pub fn record_handler_op_ms(&self, op: HandlerOp, ms: u64) {
        let idx = op as usize;
        self.handler_duration_ms_sum[idx].fetch_add(ms, Ordering::Relaxed);
        self.handler_duration_ms_count[idx].fetch_add(1, Ordering::Relaxed);
        if ms >= 2000 {
            self.handler_slow_total[idx].fetch_add(1, Ordering::Relaxed);
        }
    }
    pub fn record_inline_query(&self) {
        self.inline_queries_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_command_duration_ms(&self, ms: u64) {
        self.command_duration.record(&COMMAND_BOUNDS, ms);
    }
    pub fn record_db_ingest_duration_ms(&self, ms: u64) {
        self.db_duration.record(&DB_BOUNDS, ms);
    }
    pub fn record_quote_render_ms(&self, ms: u64) {
        self.quote_duration.record(&QUOTE_BOUNDS, ms);
        self.quotes_rendered_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_quote_render_failure(&self) {
        self.quotes_failed_total.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_telegram_error(&self, err: &RequestError) {
        self.telegram_api_errors_total
            .fetch_add(1, Ordering::Relaxed);
        match err {
            RequestError::RetryAfter(_) => &self.telegram_api_429_total,
            RequestError::Network(_) => &self.telegram_api_network_errors_total,
            _ => return,
        }
        .fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_app_error(&self, err: &AppError) {
        if let AppError::Telegram(err) = err {
            self.record_telegram_error(err);
        }
    }
    pub fn set_ready(&self, ready: bool) {
        self.ready.store(ready, Ordering::Relaxed);
    }
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }
    pub fn set_runtime_probe(&self, probe: Arc<dyn Fn() -> RuntimeSnapshot + Send + Sync>) {
        let _ = self.runtime_probe.set(probe);
    }
    pub fn render_prometheus(&self, pool: &PgPool) -> String {
        let pool_size = pool.size();
        let pool_idle = pool.num_idle();
        let mut output = format!(
            concat!(
                "# TYPE slovobot_updates_total counter\n",
                "slovobot_updates_total {}\n",
                "# TYPE slovobot_commands_total counter\n",
                "slovobot_commands_total {}\n",
                "# TYPE slovobot_messages_archived_total counter\n",
                "slovobot_messages_archived_total {}\n",
                "# TYPE slovobot_rep_changes_total counter\n",
                "slovobot_rep_changes_total {}\n",
                "# TYPE slovobot_toxic_events_total counter\n",
                "slovobot_toxic_events_total {}\n",
                "# TYPE slovobot_nofuck_violations_total counter\n",
                "slovobot_nofuck_violations_total {}\n",
                "# TYPE slovobot_quotes_rendered_total counter\n",
                "slovobot_quotes_rendered_total {}\n",
                "# TYPE slovobot_quotes_failed_total counter\n",
                "slovobot_quotes_failed_total {}\n",
                "# TYPE slovobot_telegram_api_errors_total counter\n",
                "slovobot_telegram_api_errors_total {}\n",
                "# TYPE slovobot_telegram_api_429_total counter\n",
                "slovobot_telegram_api_429_total {}\n",
                "# TYPE slovobot_telegram_api_network_errors_total counter\n",
                "slovobot_telegram_api_network_errors_total {}\n",
                "# TYPE slovobot_ready gauge\n",
                "slovobot_ready {}\n",
                "# TYPE slovobot_llm_requests_total counter\n",
                "slovobot_llm_requests_total {}\n",
                "# TYPE slovobot_llm_errors_total counter\n",
                "slovobot_llm_errors_total {}\n",
                "# TYPE slovobot_db_pool_connections gauge\n",
                "slovobot_db_pool_connections {}\n",
                "# TYPE slovobot_db_pool_idle gauge\n",
                "slovobot_db_pool_idle {}\n",
            ),
            self.updates_total.load(Ordering::Relaxed),
            self.commands_total.load(Ordering::Relaxed),
            self.messages_archived_total.load(Ordering::Relaxed),
            self.rep_changes_total.load(Ordering::Relaxed),
            self.toxic_events_total.load(Ordering::Relaxed),
            self.nofuck_violations_total.load(Ordering::Relaxed),
            self.quotes_rendered_total.load(Ordering::Relaxed),
            self.quotes_failed_total.load(Ordering::Relaxed),
            self.telegram_api_errors_total.load(Ordering::Relaxed),
            self.telegram_api_429_total.load(Ordering::Relaxed),
            self.telegram_api_network_errors_total
                .load(Ordering::Relaxed),
            u8::from(self.is_ready()),
            self.llm_requests_total.load(Ordering::Relaxed),
            self.llm_errors_total.load(Ordering::Relaxed),
            pool_size,
            pool_idle,
        );
        self.quote_duration.render(
            &mut output,
            "slovobot_quote_render_duration_ms",
            &QUOTE_BOUNDS,
        );
        self.command_duration
            .render(&mut output, "slovobot_command_duration_ms", &COMMAND_BOUNDS);
        self.db_duration
            .render(&mut output, "slovobot_db_ingest_duration_ms", &DB_BOUNDS);
        self.webapp_duration.render(
            &mut output,
            "slovobot_webapp_request_duration_ms",
            &WEBAPP_BOUNDS,
        );
        for (name, value) in [
            (
                "slovobot_webapp_requests_total",
                self.webapp_requests_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_webapp_errors_total",
                self.webapp_errors_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_cleanup_deleted_total",
                self.cleanup_deleted_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_cleanup_cancelled_total",
                self.cleanup_cancelled_total.load(Ordering::Relaxed),
            ),
            (
                "bot_daily_summary_sent_total",
                self.bot_daily_summary_sent_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_guest_queries_total",
                self.guest_queries_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_profanity_words_detected_total",
                self.profanity_words_detected_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_rich_message_fallbacks_total",
                self.rich_message_fallbacks_total.load(Ordering::Relaxed),
            ),
            (
                "slovobot_inline_queries_total",
                self.inline_queries_total.load(Ordering::Relaxed),
            ),
        ] {
            writeln!(output, "# TYPE {name} counter\n{name} {value}").unwrap();
        }
        self.update_lag_secs.render(
            &mut output,
            "slovobot_update_lag_seconds",
            &UPDATE_LAG_BOUNDS,
        );
        self.outbound_queue_wait_ms.render(
            &mut output,
            "slovobot_outbound_queue_wait_ms",
            &OUTBOUND_WAIT_BOUNDS,
        );
        self.telegram_send_duration_ms.render(
            &mut output,
            "slovobot_telegram_send_duration_ms",
            &TG_SEND_BOUNDS,
        );
        self.image_decode_wait_ms.render(
            &mut output,
            "slovobot_image_decode_wait_ms",
            &IMAGE_DECODE_WAIT_BOUNDS,
        );
        self.command_e2e_duration.render(
            &mut output,
            "slovobot_command_e2e_duration_ms",
            &COMMAND_BOUNDS,
        );
        for (metric, histograms) in [
            (
                "slovobot_command_duration_by_name_ms",
                &self.command_duration_by_name,
            ),
            (
                "slovobot_command_e2e_duration_by_name_ms",
                &self.command_e2e_duration_by_name,
            ),
        ] {
            writeln!(output, "# TYPE {metric} histogram").unwrap();
            for command in BotCommand::ALL {
                let hist = &histograms[command as usize];
                let total: u64 = hist
                    .buckets
                    .iter()
                    .map(|b| b.load(Ordering::Relaxed))
                    .sum::<u64>()
                    + hist.overflow.load(Ordering::Relaxed);
                if total == 0 {
                    continue;
                }
                let mut count = 0u64;
                let name = command.metric_name();
                for (bound, bucket) in COMMAND_BY_NAME_BOUNDS.iter().zip(&hist.buckets) {
                    count += bucket.load(Ordering::Relaxed);
                    writeln!(
                        output,
                        "{metric}_bucket{{command=\"{name}\",le=\"{bound}\"}} {count}"
                    )
                    .unwrap();
                }
                count += hist.overflow.load(Ordering::Relaxed);
                writeln!(
                    output,
                    "{metric}_bucket{{command=\"{name}\",le=\"+Inf\"}} {count}\n{metric}_sum{{command=\"{name}\"}} {}\n{metric}_count{{command=\"{name}\"}} {count}",
                    hist.sum.load(Ordering::Relaxed)
                )
                .unwrap();
            }
        }
        for (name, value) in [
            ("slovobot_uptime_seconds", self.started.elapsed().as_secs()),
            (
                "slovobot_last_poll_ok_timestamp_seconds",
                self.last_poll_ok_unix.load(Ordering::Relaxed),
            ),
            (
                "slovobot_anekdot_cache_age_seconds",
                self.anekdot_cache_age_secs.load(Ordering::Relaxed),
            ),
            (
                "slovobot_process_resident_memory_bytes",
                resident_memory_bytes(),
            ),
            (
                "slovobot_db_pool_acquired",
                (pool_size as usize).saturating_sub(pool_idle) as u64,
            ),
            (
                "slovobot_db_pool_max",
                u64::from(pool.options().get_max_connections()),
            ),
            (
                "slovobot_ai_oauth_expiry_timestamp_seconds",
                self.ai_oauth_expiry_unix.load(Ordering::Relaxed),
            ),
        ] {
            gauge(&mut output, name, value);
        }
        self.runtime_tick_lag_ms.render(
            &mut output,
            "slovobot_runtime_tick_lag_ms",
            &RUNTIME_TICK_LAG_BOUNDS,
        );
        output.push_str("# TYPE slovobot_ai_request_duration_ms histogram\n");
        for (provider, hist) in AiProvider::LABELS.iter().zip(&self.ai_request_duration_ms) {
            let mut count = 0u64;
            for (bound, bucket) in AI_REQUEST_BOUNDS.iter().zip(&hist.buckets) {
                count += bucket.load(Ordering::Relaxed);
                writeln!(
                    output,
                    "slovobot_ai_request_duration_ms_bucket{{provider=\"{provider}\",le=\"{bound}\"}} {count}"
                )
                .unwrap();
            }
            count += hist.overflow.load(Ordering::Relaxed);
            writeln!(
                output,
                "slovobot_ai_request_duration_ms_bucket{{provider=\"{provider}\",le=\"+Inf\"}} {count}\n\
                 slovobot_ai_request_duration_ms_sum{{provider=\"{provider}\"}} {}\n\
                 slovobot_ai_request_duration_ms_count{{provider=\"{provider}\"}} {count}",
                hist.sum.load(Ordering::Relaxed)
            )
            .unwrap();
        }
        output.push_str("# TYPE slovobot_job_last_success_timestamp_seconds gauge\n");
        for (job, ts) in ScheduledJob::LABELS.iter().zip(&self.job_last_success_unix) {
            writeln!(
                output,
                "slovobot_job_last_success_timestamp_seconds{{job=\"{job}\"}} {}",
                ts.load(Ordering::Relaxed)
            )
            .unwrap();
        }
        if self.bot_capabilities_recorded.load(Ordering::Relaxed) {
            let read_all = u8::from(self.bot_can_read_all_group_messages.load(Ordering::Relaxed));
            let inline = u8::from(self.bot_supports_inline_queries.load(Ordering::Relaxed));
            let guest = u8::from(self.bot_supports_guest_queries.load(Ordering::Relaxed));
            writeln!(
                output,
                "# TYPE slovobot_bot_capabilities_info gauge\nslovobot_bot_capabilities_info{{can_read_all_group_messages=\"{read_all}\",supports_inline_queries=\"{inline}\",supports_guest_queries=\"{guest}\"}} 1"
            )
            .unwrap();
        }
        let snapshot = self
            .runtime_probe
            .get()
            .map(|probe| probe())
            .unwrap_or_default();
        for (name, value) in [
            ("slovobot_in_flight_tasks", snapshot.in_flight_tasks as u64),
            (
                "slovobot_outbound_queue_depth",
                snapshot.outbound_queue_depth as u64,
            ),
            (
                "slovobot_dm_batches_pending",
                snapshot.dm_batches_pending as u64,
            ),
            (
                "slovobot_active_nofuck_participants",
                snapshot.active_nofuck_participants as u64,
            ),
            (
                "slovobot_ram_image_cache_bytes",
                snapshot.ram_image_cache_bytes,
            ),
        ] {
            gauge(&mut output, name, value);
        }
        output.push_str("# TYPE slovobot_cache_entries gauge\n");
        for (name, value) in [
            ("known_chats", snapshot.known_chats),
            ("known_users", snapshot.known_users),
            ("admin_status", snapshot.admin_status),
            ("rep_triggers", snapshot.rep_triggers),
            ("chat_cooldowns", snapshot.chat_cooldowns),
            ("rating_enabled", snapshot.rating_enabled),
            ("gif_enabled", snapshot.gif_enabled),
            ("toxic_holders", snapshot.toxic_holders),
            ("chat_ranks", snapshot.chat_ranks),
            ("anek_searches", snapshot.anek_searches),
            ("llm_cooldowns", snapshot.llm_cooldowns),
            ("command_user_cooldowns", snapshot.command_user_cooldowns),
            (
                "command_global_cooldowns",
                snapshot.command_global_cooldowns,
            ),
            ("pending_pack_creations", snapshot.pending_pack_creations),
            ("pending_pack_imports", snapshot.pending_pack_imports),
            ("ram_images", snapshot.ram_images),
        ] {
            writeln!(output, "slovobot_cache_entries{{cache=\"{name}\"}} {value}").unwrap();
        }
        writeln!(
            output,
            "# TYPE slovobot_build_info gauge\nslovobot_build_info{{version=\"{}\"}} 1",
            env!("CARGO_PKG_VERSION")
        )
        .unwrap();
        labelled(
            &mut output,
            "slovobot_updates_by_kind_total",
            "kind",
            UpdateKind::LABELS,
            &self.updates,
        );
        output.push_str("# TYPE slovobot_commands_by_name_total counter\n");
        for command in BotCommand::ALL {
            writeln!(
                output,
                "slovobot_commands_by_name_total{{command=\"{}\"}} {}",
                command.metric_name(),
                self.commands[command as usize].load(Ordering::Relaxed)
            )
            .unwrap();
        }
        output.push_str("# TYPE slovobot_handler_errors_total counter\n");
        for (handler, counts) in HandlerKind::LABELS.iter().zip(&self.handler_errors) {
            for (kind, count) in ERROR_KINDS.iter().zip(counts) {
                writeln!(
                    output,
                    "slovobot_handler_errors_total{{handler=\"{handler}\",kind=\"{kind}\"}} {}",
                    count.load(Ordering::Relaxed)
                )
                .unwrap();
            }
        }
        labelled(
            &mut output,
            "slovobot_twemoji_fetches_total",
            "outcome",
            TwemojiOutcome::LABELS,
            &self.twemoji,
        );
        labelled(
            &mut output,
            "slovobot_anekdot_fetches_total",
            "outcome",
            AnekdotOutcome::LABELS,
            &self.anekdot,
        );
        labelled(
            &mut output,
            "slovobot_anekdot_served_total",
            "source",
            AnekdotSource::LABELS,
            &self.anekdot_served,
        );
        labelled(
            &mut output,
            "slovobot_outbound_dropped_total",
            "reason",
            OutboundDropReason::LABELS,
            &self.outbound_dropped,
        );
        output.push_str("# TYPE slovobot_ai_requests_total counter\n");
        for (provider, counts) in AiProvider::LABELS.iter().zip(&self.ai_requests) {
            for (result, count) in AiResult::LABELS.iter().zip(counts) {
                writeln!(
                    output,
                    "slovobot_ai_requests_total{{provider=\"{provider}\",result=\"{result}\"}} {}",
                    count.load(Ordering::Relaxed)
                )
                .unwrap();
            }
        }
        output.push_str("# TYPE slovobot_ai_tokens_total counter\n");
        for (provider, counts) in AiProvider::LABELS.iter().zip(&self.ai_tokens) {
            writeln!(
                output,
                "slovobot_ai_tokens_total{{provider=\"{provider}\",dir=\"in\"}} {}\nslovobot_ai_tokens_total{{provider=\"{provider}\",dir=\"out\"}} {}",
                counts[0].load(Ordering::Relaxed),
                counts[1].load(Ordering::Relaxed),
            )
            .unwrap();
        }
        output.push_str("# TYPE slovobot_ai_feature_runs_total counter\n");
        for (feature, counts) in AiFeature::LABELS.iter().zip(&self.ai_feature_runs) {
            for (outcome, count) in AiFeatureOutcome::LABELS.iter().zip(counts) {
                writeln!(
                    output,
                    "slovobot_ai_feature_runs_total{{feature=\"{feature}\",outcome=\"{outcome}\"}} {}",
                    count.load(Ordering::Relaxed)
                )
                .unwrap();
            }
        }
        gauge(
            &mut output,
            "slovobot_ai_oauth_ok",
            self.ai_oauth_ok.load(Ordering::Relaxed),
        );
        writeln!(
            output,
            "# TYPE slovobot_ai_oauth_expires_in_seconds gauge\nslovobot_ai_oauth_expires_in_seconds {}",
            self.ai_oauth_expires_in_secs.load(Ordering::Relaxed)
        )
        .unwrap();
        gauge(
            &mut output,
            "slovobot_summary_last_run_timestamp_seconds",
            self.summary_last_run_unix.load(Ordering::Relaxed),
        );
        gauge(
            &mut output,
            "slovobot_summary_last_status",
            self.summary_last_status.load(Ordering::Relaxed),
        );
        labelled(
            &mut output,
            "slovobot_handler_duration_ms_sum",
            "op",
            HandlerOp::LABELS,
            &self.handler_duration_ms_sum,
        );
        labelled(
            &mut output,
            "slovobot_handler_duration_ms_count",
            "op",
            HandlerOp::LABELS,
            &self.handler_duration_ms_count,
        );
        labelled(
            &mut output,
            "slovobot_handler_slow_total",
            "op",
            HandlerOp::LABELS,
            &self.handler_slow_total,
        );
        if !self.profanity_matches.is_empty() {
            output.push_str("# TYPE slovobot_profanity_matches_total counter\n");
            let mut rules: Vec<(&'static str, u64)> = self
                .profanity_matches
                .iter()
                .map(|entry| (*entry.key(), *entry.value()))
                .collect();
            rules.sort_unstable_by_key(|(rule_id, _)| *rule_id);
            for (rule_id, count) in rules {
                writeln!(
                    output,
                    "slovobot_profanity_matches_total{{rule_id=\"{rule_id}\"}} {count}"
                )
                .unwrap();
            }
        }
        output.push_str("# TYPE slovobot_sticker_pack_ops_total counter\n");
        for (op, counts) in StickerPackOp::LABELS.iter().zip(&self.sticker_ops) {
            for (outcome, count) in StickerPackOutcome::LABELS.iter().zip(counts) {
                writeln!(
                    output,
                    "slovobot_sticker_pack_ops_total{{op=\"{op}\",outcome=\"{outcome}\"}} {}",
                    count.load(Ordering::Relaxed)
                )
                .unwrap();
            }
        }
        for (name, count) in [
            ("slovobot_otel_spans_dropped_total", &self.otel_dropped),
            ("slovobot_otel_export_errors_total", &self.otel_errors),
            ("bot_group_joins_total", &self.bot_group_joins_total),
            (
                "bot_dm_settings_opens_total",
                &self.bot_dm_settings_opens_total,
            ),
            ("bot_digest_sent_total", &self.bot_digest_sent_total),
            ("bot_autodraw_sent_total", &self.bot_autodraw_sent_total),
            (
                "bot_quote_pack_votes_total",
                &self.bot_quote_pack_votes_total,
            ),
        ] {
            writeln!(
                output,
                "# TYPE {name} counter\n{name} {}",
                count.load(Ordering::Relaxed)
            )
            .unwrap();
        }
        output
    }
}
fn gauge(output: &mut String, name: &str, value: u64) {
    writeln!(output, "# TYPE {name} gauge\n{name} {value}").unwrap();
}
fn labelled(output: &mut String, name: &str, label: &str, labels: &[&str], counts: &[AtomicU64]) {
    writeln!(output, "# TYPE {name} counter").unwrap();
    for (value, count) in labels.iter().zip(counts) {
        writeln!(
            output,
            "{name}{{{label}=\"{value}\"}} {}",
            count.load(Ordering::Relaxed)
        )
        .unwrap();
    }
}
#[cfg(target_os = "linux")]
fn resident_memory_bytes() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    static PAGE_SIZE: OnceLock<u64> = OnceLock::new();
    let page_size = *PAGE_SIZE.get_or_init(|| {
        let auxv = std::fs::read("/proc/self/auxv").unwrap_or_default();
        parse_auxv_page_size(&auxv)
    });
    parse_resident_memory(&statm, page_size)
}
#[cfg(any(target_os = "linux", test))]
fn parse_auxv_page_size(auxv: &[u8]) -> u64 {
    const ENTRY_SIZE: usize = 2 * std::mem::size_of::<usize>();
    auxv.as_chunks::<ENTRY_SIZE>()
        .0
        .iter()
        .find_map(|entry| {
            let (key, value) = entry.split_at(std::mem::size_of::<usize>());
            let key = usize::from_ne_bytes(key.try_into().ok()?);
            let value = usize::from_ne_bytes(value.try_into().ok()?);
            (key == 6 && value != 0).then_some(value as u64)
        })
        .unwrap_or(4096)
}
#[cfg(any(target_os = "linux", test))]
fn parse_resident_memory(statm: &str, page_size: u64) -> u64 {
    statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
        .saturating_mul(page_size)
}
#[cfg(not(target_os = "linux"))]
fn resident_memory_bytes() -> u64 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::postgres::PgPoolOptions;
    use teloxide::{RequestError, types::Seconds};

    #[tokio::test]
    async fn histograms_and_labelled_counters_are_rendered() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://unused@localhost/unused")
            .unwrap();
        let metrics = Metrics::default();
        metrics.record_quote_render_ms(26);
        metrics.record_quote_render_ms(5001);
        metrics.record_command_duration_ms(5);
        metrics.record_command_duration_ms(30001);
        metrics.record_command_e2e_duration_for(BotCommand::ALL[0], 120);
        metrics.record_db_ingest_duration_ms(2);
        metrics.record_db_ingest_duration_ms(5001);
        assert_eq!(metrics.record_update(UpdateKind::Message), 0);
        metrics.record_command(&BotCommand::ALL[0]);
        metrics.record_handler_error(
            HandlerKind::DmBatch,
            &AppError::Telegram(RequestError::RetryAfter(Seconds::from_seconds(1))),
        );
        metrics.record_twemoji_fetch(TwemojiOutcome::DiskHit);
        metrics.record_anekdot_fetch(AnekdotOutcome::Empty);
        metrics.record_sticker_pack_op(StickerPackOp::Import, StickerPackOutcome::NeedsStart);
        metrics.record_otel_spans_dropped(2);
        metrics.record_otel_export_error();
        metrics.set_runtime_probe(Arc::new(|| RuntimeSnapshot {
            in_flight_tasks: 3,
            known_chats: 4,
            admin_status: 2,
            ram_image_cache_bytes: 5,
            ..RuntimeSnapshot::default()
        }));
        let output = metrics.render_prometheus(&pool);
        let command_e2e_by_name = format!(
            "slovobot_command_e2e_duration_by_name_ms_bucket{{command=\"{}\",le=\"250\"}} 1",
            BotCommand::ALL[0].metric_name()
        );
        for expected in [
            "slovobot_command_e2e_duration_ms_bucket{le=\"250\"} 1",
            command_e2e_by_name.as_str(),
            "slovobot_cache_entries{cache=\"admin_status\"} 2",
            "slovobot_quote_render_duration_ms_bucket{le=\"25\"} 0",
            "slovobot_quote_render_duration_ms_bucket{le=\"50\"} 1",
            "slovobot_quote_render_duration_ms_bucket{le=\"+Inf\"} 2",
            "slovobot_quote_render_duration_ms_sum 5027",
            "slovobot_command_duration_ms_bucket{le=\"5\"} 1",
            "slovobot_command_duration_ms_bucket{le=\"+Inf\"} 2",
            "slovobot_db_ingest_duration_ms_bucket{le=\"1\"} 0",
            "slovobot_db_ingest_duration_ms_bucket{le=\"2\"} 1",
            "slovobot_db_ingest_duration_ms_bucket{le=\"+Inf\"} 2",
            "slovobot_updates_by_kind_total{kind=\"message\"} 1",
            "slovobot_handler_errors_total{handler=\"dm_batch\",kind=\"telegram\"} 1",
            "slovobot_telegram_api_429_total 1",
            "slovobot_twemoji_fetches_total{outcome=\"disk_hit\"} 1",
            "slovobot_anekdot_fetches_total{outcome=\"empty\"} 1",
            "slovobot_sticker_pack_ops_total{op=\"import\",outcome=\"needs_start\"} 1",
            "slovobot_otel_spans_dropped_total 2",
            "slovobot_otel_export_errors_total 1",
            "slovobot_in_flight_tasks 3",
            "slovobot_cache_entries{cache=\"known_chats\"} 4",
            "slovobot_ram_image_cache_bytes 5",
        ] {
            assert!(
                output.lines().any(|line| line == expected),
                "missing {expected}"
            );
        }
        assert!(output.contains(&format!(
            "slovobot_commands_by_name_total{{command=\"{}\"}} 1\n",
            BotCommand::ALL[0].metric_name()
        )));
    }

    #[test]
    fn statm_uses_resident_pages() {
        assert_eq!(parse_resident_memory("100 7 3", 4096), 28672);
        assert_eq!(parse_resident_memory("invalid", 4096), 0);

        let mut auxv = Vec::new();
        auxv.extend_from_slice(&1usize.to_ne_bytes());
        auxv.extend_from_slice(&999usize.to_ne_bytes());
        auxv.extend_from_slice(&6usize.to_ne_bytes());
        auxv.extend_from_slice(&16384usize.to_ne_bytes());
        assert_eq!(parse_auxv_page_size(&auxv), 16384);
        assert_eq!(parse_auxv_page_size(&[]), 4096);
    }

    #[test]
    fn poll_health_recovers_until_shutdown_pins_unready() {
        let metrics = Metrics::default();
        metrics.set_ready(true);
        assert!(metrics.is_ready());

        metrics.record_poll_error();
        metrics.record_poll_error();
        assert!(metrics.is_ready());
        metrics.record_poll_error();
        assert!(!metrics.is_ready());
        assert_eq!(metrics.poll_error_streak(), 3);

        metrics.record_poll_probe_ok();
        assert!(metrics.is_ready());
        assert_eq!(metrics.poll_error_streak(), 0);

        // 409 Conflict drops readiness immediately and cannot be masked by getMe probe.
        metrics.record_poll_conflict();
        assert!(!metrics.is_ready());
        assert!(metrics.has_poll_conflict());
        metrics.record_poll_probe_ok();
        assert!(!metrics.is_ready());
        // Only actual update flow clears poll conflict.
        metrics.record_poll_ok();
        assert!(metrics.is_ready());
        assert!(!metrics.has_poll_conflict());

        metrics.record_poll_error();
        metrics.record_poll_error();
        metrics.record_poll_error();
        assert!(!metrics.is_ready());

        // Once shutdown starts, late update handlers calling record_poll_ok must NEVER restore ready.
        metrics.mark_shutting_down();
        metrics.record_poll_ok();
        assert!(!metrics.is_ready());
    }
}
