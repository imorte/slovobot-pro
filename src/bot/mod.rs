#[cfg(all(
    feature = "renderer",
    any(feature = "quotes", feature = "daily", feature = "miniapp")
))]
pub(crate) mod avatar;
pub mod button_policy;
pub mod commands;
pub mod cooldowns;
pub mod dm_settings;
mod gif_cleanup;
pub mod handlers;
pub mod inline;
#[cfg(feature = "stats")]
pub mod mat;
pub mod modules;
pub mod outbound;
#[cfg(feature = "quotes")]
pub mod quote_handler;
pub mod releases;
pub mod schedulers;
pub mod services;
#[cfg(feature = "challenges")]
pub mod taboo;
#[cfg(feature = "reputation")]
pub mod tag_votes;
pub mod telegram;

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(feature = "daily")]
use std::time::Duration;
use std::time::Instant;

use dashmap::{DashMap, DashSet};
use moka::sync::Cache as SyncCache;
use teloxide::adaptors::Throttle;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{AppConfig, ChatCooldownSettings};
use crate::db::Database;
use crate::db::rep::ChatRepTriggers;
#[cfg(feature = "fun")]
use crate::features::jokes::AnekSearchEntry;
use crate::observability::{Metrics, RuntimeSnapshot};
#[cfg(feature = "renderer")]
use crate::render::QuoteRenderer;
#[cfg(feature = "renderer")]
use crate::render::assets::AssetCache;
pub use gif_cleanup::GifCleanup;
pub use outbound::{
    DEFAULT_BACKGROUND_TTL, DEFAULT_INTERACTIVE_TTL, OutboundJob, OutboundPriority, OutboundSender,
};

/// Globally rate-limited Telegram Bot API handle (protects against HTTP 429 flood-wait)
/// wrapping [`tg_raw::StyledBot`] for transparent Bot API 10.5 button styling.
pub type AppBot = Throttle<tg_raw::StyledBot>;

struct MetricsRawObserver(Arc<Metrics>);

impl tg_raw::RawObserver for MetricsRawObserver {
    fn on_error(&self, method: &str, err: &teloxide::RequestError) {
        // Best-effort ephemeral cleanup/edit and button styling can return 400 ApiError
        // (e.g. fallback messages or "message is not modified"); do not fire false Zabbix
        // alerts for those, while still recording 429 and Network errors.
        if matches!(
            method,
            "editEphemeralMessageText"
                | "deleteEphemeralMessage"
                | "editMessageReplyMarkup"
                | "sendMessageDraft"
        ) && matches!(err, teloxide::RequestError::Api(_))
        {
            return;
        }
        self.0.record_telegram_error(err);
    }
}

/// Bridges `tg_raw` error notifications into Prometheus/Zabbix `Metrics`.
pub fn metrics_raw_observer(metrics: Arc<Metrics>) -> Arc<dyn tg_raw::RawObserver> {
    Arc::new(MetricsRawObserver(metrics))
}

#[derive(Clone, PartialEq, Eq)]
pub struct ChatMeta {
    pub chat_type: &'static str,
    pub title: Option<String>,
    pub username: Option<String>,
    pub is_forum: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub struct UserMeta {
    pub username: Option<String>,
    pub first_name: String,
    pub last_name: Option<String>,
    pub is_bot: bool,
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<AppConfig>,
    pub db: Database,
    #[cfg(any(feature = "renderer", feature = "fun"))]
    pub http: reqwest::Client,
    #[cfg(feature = "fun")]
    pub llm_http: reqwest::Client,
    #[cfg(feature = "renderer")]
    pub renderer: QuoteRenderer,
    #[cfg(feature = "renderer")]
    pub assets: AssetCache,
    pub metrics: Arc<Metrics>,
    pub outbound: OutboundSender,
    pub bot_username: Arc<String>,
    pub bot_user_id: i64,
    #[cfg(feature = "fun")]
    pub anekdot_base_url: Arc<str>,
    #[cfg(feature = "fun")]
    pub anek_searches: SyncCache<String, Arc<AnekSearchEntry>>,
    #[cfg(feature = "fun")]
    pub llm_cooldowns: SyncCache<i64, Instant>,
    pub ai_cost: Arc<crate::db::llm_cost::LlmCostTracker>,
    pub command_cooldowns: cooldowns::CommandCooldowns,
    #[cfg(feature = "quotes")]
    pub dm_forward_batches: Arc<DashMap<(i64, i64), quote_handler::PendingForwardBatch>>,
    /// Dedicated tracker for offloaded heavy commands so shutdown drains them before `outbound.drain()`.
    pub command_tasks: TaskTracker,
    /// Tracker for shutdown-cancelled background timers (auto-delete, GIF cleanup, release announcer).
    pub tasks: TaskTracker,
    pub shutdown: CancellationToken,
    pub active_nofuck: Arc<DashSet<(i64, i64)>>,
    #[cfg(feature = "daily")]
    pub daily_rolls_in_progress: Arc<DashSet<(i64, &'static str)>>,
    #[cfg(feature = "daily")]
    pub daily_suspense_delay: Duration,
    pub help_debounce: SyncCache<(i64, i32), Instant>,
    pub active_help_hubs: Arc<DashMap<(i64, i32), i32>>,
    pub pending_audits: Arc<dm_settings::PendingAuditState>,
    pub chat_modules: SyncCache<i64, modules::ChatModules>,
    pub delete_trigger_commands: SyncCache<i64, bool>,
    pub synced_chat_commands: SyncCache<i64, modules::ChatModules>,
    pub syncing_chat_commands: Arc<DashSet<i64>>,
    pub admin_status_cache: SyncCache<(i64, u64), bool>,
    pub auto_cleanup_secs: SyncCache<i64, u64>,
    #[cfg(feature = "daily")]
    pub daystats_debounce: SyncCache<(i64, i32, &'static str, &'static str), Instant>,
    pub pending_bot_memberships: Arc<DashMap<i64, handlers::PendingBotMembership>>,
    pub known_chats: SyncCache<i64, ChatMeta>,
    pub known_users: SyncCache<i64, UserMeta>,
    pub archive_texts: SyncCache<i64, bool>,
    pub rep_triggers: SyncCache<i64, Arc<ChatRepTriggers>>,
    pub custom_emoji_aliases: SyncCache<String, Option<String>>,
    pub chat_cooldowns: SyncCache<i64, Arc<ChatCooldownSettings>>,
    pub rating_enabled: SyncCache<i64, bool>,
    pub gif_enabled: SyncCache<i64, bool>,
    pub gif_cleanup: GifCleanup,
    pub toxic_holders: SyncCache<i64, Option<i64>>,
    pub chat_ranks: SyncCache<i64, i64>,
    pub chat_ranks_table: SyncCache<u8, Arc<HashMap<i64, i64>>>,
    pub pack_locks: Arc<DashMap<i64, Arc<Mutex<()>>>>,
    #[cfg(feature = "quotes")]
    pub pending_pack_creations: SyncCache<String, quote_handler::PendingPackCreation>,
    #[cfg(feature = "quotes")]
    pub pending_pack_imports: SyncCache<String, quote_handler::PendingPackImport>,
    pub share_snapshots: SyncCache<String, telegram::ShareSnapshot>,
    pub command_authors: SyncCache<(i64, i32), i64>,
    pub bot_message_owners: SyncCache<(i64, i32), i64>,
    pub bot_message_triggers: SyncCache<(i64, i32), i32>,
    pub bot_reply_groups: SyncCache<(i64, i32), Arc<Vec<i32>>>,
    pub last_user_bot_msg: SyncCache<(i64, i64), i32>,
    pub aggregated_slots: Arc<DashMap<(i64, i32, &'static str), telegram::AggregatedSlotState>>,
    pub openai_oauth: Option<Arc<crate::features::ai_summary::OpenAiOAuthStore>>,
}

pub struct CommandDeliveryProbe {
    command: commands::BotCommand,
    started: Instant,
    recorded: std::sync::atomic::AtomicBool,
}

impl CommandDeliveryProbe {
    pub fn new(command: commands::BotCommand, started: Instant) -> Self {
        Self {
            command,
            started,
            recorded: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn mark_delivered(&self, metrics: &Metrics) {
        use std::sync::atomic::Ordering::{AcqRel, Acquire};

        if self
            .recorded
            .compare_exchange(false, true, AcqRel, Acquire)
            .is_ok()
        {
            metrics.record_command_e2e_duration_for(
                self.command,
                self.started.elapsed().as_millis() as u64,
            );
        }
    }
}

tokio::task_local! {
    pub static ACTIVE_COMMAND_PROBE: Arc<CommandDeliveryProbe>;
}

pub fn current_command_probe() -> Option<Arc<CommandDeliveryProbe>> {
    ACTIVE_COMMAND_PROBE.try_with(Arc::clone).ok()
}

pub fn mark_active_command_delivered(metrics: &Metrics) {
    if let Some(probe) = current_command_probe() {
        probe.mark_delivered(metrics);
    }
}

impl AppState {
    pub fn chat_settings(&self) -> services::ChatSettingsService<'_> {
        services::ChatSettingsService::new(self)
    }

    pub fn analytics(&self) -> services::AnalyticsService<'_> {
        services::AnalyticsService::new(self)
    }

    pub fn quotes(&self) -> services::QuoteService<'_> {
        services::QuoteService::new(self)
    }

    pub fn reputation(&self) -> services::ReputationService<'_> {
        services::ReputationService::new(self)
    }

    pub fn runtime_snapshot(&self) -> RuntimeSnapshot {
        RuntimeSnapshot {
            in_flight_tasks: self.command_tasks.len() + self.tasks.len(),
            outbound_queue_depth: self.outbound.queue_depth(),
            #[cfg(feature = "quotes")]
            dm_batches_pending: self.dm_forward_batches.len(),
            #[cfg(not(feature = "quotes"))]
            dm_batches_pending: 0,
            active_nofuck_participants: self.active_nofuck.len(),
            known_chats: self.known_chats.entry_count() as usize,
            known_users: self.known_users.entry_count() as usize,
            admin_status: self.admin_status_cache.entry_count() as usize,
            rep_triggers: self.rep_triggers.entry_count() as usize,
            chat_cooldowns: self.chat_cooldowns.entry_count() as usize,
            rating_enabled: self.rating_enabled.entry_count() as usize,
            gif_enabled: self.gif_enabled.entry_count() as usize,
            toxic_holders: self.toxic_holders.entry_count() as usize,
            chat_ranks: self.chat_ranks.entry_count() as usize,
            #[cfg(feature = "fun")]
            anek_searches: self.anek_searches.entry_count() as usize,
            #[cfg(not(feature = "fun"))]
            anek_searches: 0,
            #[cfg(feature = "fun")]
            llm_cooldowns: self.llm_cooldowns.entry_count() as usize,
            #[cfg(not(feature = "fun"))]
            llm_cooldowns: 0,
            command_user_cooldowns: self.command_cooldowns.user_entry_count(),
            command_global_cooldowns: self.command_cooldowns.global_entry_count(),
            #[cfg(feature = "quotes")]
            pending_pack_creations: self.pending_pack_creations.entry_count() as usize,
            #[cfg(not(feature = "quotes"))]
            pending_pack_creations: 0,
            #[cfg(feature = "quotes")]
            pending_pack_imports: self.pending_pack_imports.entry_count() as usize,
            #[cfg(not(feature = "quotes"))]
            pending_pack_imports: 0,
            #[cfg(feature = "renderer")]
            ram_images: self.assets.ram_cache_entries(),
            #[cfg(not(feature = "renderer"))]
            ram_images: 0,
            #[cfg(feature = "renderer")]
            ram_image_cache_bytes: self.assets.ram_cache_weighted_bytes(),
            #[cfg(not(feature = "renderer"))]
            ram_image_cache_bytes: 0,
        }
    }
}
