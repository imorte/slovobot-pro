use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

pub const MAX_CHAT_USER_COOLDOWN_OVERRIDES: usize = 200;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppConfig {
    #[serde(default)]
    pub telegram: TelegramConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
    #[serde(default)]
    pub observability: ObservabilityConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub llm: LlmConfig,
    #[serde(default)]
    pub summary: SummaryConfig,
    #[serde(default)]
    pub reputation: ReputationConfig,
    #[serde(default)]
    pub toxic: ToxicConfig,
    #[serde(default)]
    pub quotes: QuotesConfig,
    #[serde(default)]
    pub messages: MessageConfig,
    #[serde(default)]
    pub analytics: AnalyticsConfig,
    #[serde(default)]
    pub cooldowns: CooldownsConfig,
    #[serde(default)]
    pub webapp: WebAppConfig,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebAppConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_webapp_bind")]
    pub bind: String,
    #[serde(default)]
    pub public_url: Option<String>,
    #[serde(default = "default_webapp_short_name")]
    pub short_name: String,
    #[serde(default)]
    pub secret: Option<String>,
}

impl Default for WebAppConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: default_webapp_bind(),
            public_url: None,
            short_name: default_webapp_short_name(),
            secret: None,
        }
    }
}

impl fmt::Debug for WebAppConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebAppConfig")
            .field("enabled", &self.enabled)
            .field("bind", &self.bind)
            .field("public_url", &self.public_url)
            .field("short_name", &self.short_name)
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

impl WebAppConfig {
    /// Returns the signing secret bytes for `startapp` tokens and daily round seeds,
    /// falling back to a domain-separated derivation of `bot_token` when `WEBAPP_SECRET` is unset.
    pub fn effective_secret(&self, bot_token: &str) -> Vec<u8> {
        if let Some(secret) = self
            .secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return secret.as_bytes().to_vec();
        }
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(b"slovobot-webapp-signing-v1:");
        h.update(bot_token.as_bytes());
        h.finalize().to_vec()
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelegramConfig {
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub api_url: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub webhook_url: Option<String>,
    #[serde(default)]
    pub webhook_secret: Option<String>,
    #[serde(default)]
    pub owner_user_id: Option<i64>,
    #[serde(default)]
    pub gif_batch_cleanup_secs: u64,
    #[serde(default = "default_auto_cleanup_secs")]
    pub auto_cleanup_secs: u64,
    #[serde(default = "default_admin_cache_ttl_secs")]
    pub admin_cache_ttl_secs: u64,
    #[serde(default = "default_collapse_max_chars")]
    pub collapse_max_chars: usize,
    #[serde(default = "default_collapse_max_lines")]
    pub collapse_max_lines: usize,
    #[serde(default)]
    pub buttons: tg_raw::ButtonTheme,
    /// Opt-in Bot API 10.x `sendRichMessage` structured layouts (tables/accordions).
    /// Falls back automatically to HTML on API errors.
    #[serde(default)]
    pub rich_messages: bool,
}

const fn default_auto_cleanup_secs() -> u64 {
    45
}

const fn default_admin_cache_ttl_secs() -> u64 {
    180
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            api_url: None,
            proxy_url: None,
            webhook_url: None,
            webhook_secret: None,
            owner_user_id: None,
            gif_batch_cleanup_secs: 0,
            auto_cleanup_secs: default_auto_cleanup_secs(),
            admin_cache_ttl_secs: default_admin_cache_ttl_secs(),
            collapse_max_chars: default_collapse_max_chars(),
            collapse_max_lines: default_collapse_max_lines(),
            buttons: tg_raw::ButtonTheme::default(),
            rich_messages: false,
        }
    }
}

impl fmt::Debug for TelegramConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramConfig")
            .field("token", &"[REDACTED]")
            .field("api_url", &self.api_url.as_ref().map(|_| "[CONFIGURED]"))
            .field("proxy_url", &self.proxy_url.as_ref().map(|_| "[REDACTED]"))
            .field(
                "webhook_url",
                &self.webhook_url.as_ref().map(|_| "[CONFIGURED]"),
            )
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("owner_user_id", &self.owner_user_id)
            .field("gif_batch_cleanup_secs", &self.gif_batch_cleanup_secs)
            .field("auto_cleanup_secs", &self.auto_cleanup_secs)
            .field("admin_cache_ttl_secs", &self.admin_cache_ttl_secs)
            .field("collapse_max_chars", &self.collapse_max_chars)
            .field("collapse_max_lines", &self.collapse_max_lines)
            .finish()
    }
}

impl TelegramConfig {
    /// Resolves the Telegram webhook shared secret.
    ///
    /// Prefers an explicit `webhook_secret` when set. Otherwise, when `webhook_url` is
    /// configured, derives the secret deterministically from the bot token via
    /// RFC 2104 HMAC-SHA256 with the domain-separated key
    /// `slovobot-telegram-webhook-secret-v1`. Returns `None` when no webhook is configured.
    pub fn effective_webhook_secret(&self) -> Option<String> {
        if let Some(secret) = self
            .webhook_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(secret.to_owned());
        }
        if !self
            .webhook_url
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            return None;
        }
        Some(Self::hmac_sha256_hex(
            b"slovobot-telegram-webhook-secret-v1",
            self.token.as_bytes(),
        ))
    }

    /// RFC 2104 HMAC-SHA256, hex-encoded. The `hmac` crate is not a dependency, so the
    /// construction is inlined on top of `sha2`.
    fn hmac_sha256_hex(key: &[u8], msg: &[u8]) -> String {
        use sha2::{Digest, Sha256};
        const BLOCK_SIZE: usize = 64;
        let mut key_block = [0u8; BLOCK_SIZE];
        if key.len() > BLOCK_SIZE {
            let hashed = Sha256::digest(key);
            key_block[..hashed.len()].copy_from_slice(&hashed);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0x36u8; BLOCK_SIZE];
        for (b, k) in ipad.iter_mut().zip(key_block.iter()) {
            *b ^= *k;
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        inner.update(msg);
        let inner_digest = inner.finalize();
        let mut opad = [0x5cu8; BLOCK_SIZE];
        for (b, k) in opad.iter_mut().zip(key_block.iter()) {
            *b ^= *k;
        }
        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_digest);
        hex::encode(outer.finalize())
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseConfig {
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    #[serde(default = "default_acquire_timeout_secs")]
    pub acquire_timeout_secs: u64,
}

impl fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("url", &"[REDACTED]")
            .field("max_connections", &self.max_connections)
            .field("acquire_timeout_secs", &self.acquire_timeout_secs)
            .finish()
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            max_connections: default_max_connections(),
            acquire_timeout_secs: default_acquire_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservabilityConfig {
    #[serde(default = "default_log_format")]
    pub log_format: String,
    #[serde(default = "default_metrics_bind")]
    pub metrics_bind: String,
}

impl Default for ObservabilityConfig {
    fn default() -> Self {
        Self {
            log_format: default_log_format(),
            metrics_bind: default_metrics_bind(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageConfig {
    #[serde(default = "default_cache_dir")]
    pub cache_dir: PathBuf,
    #[serde(default = "default_twemoji_base_url")]
    pub twemoji_base_url: String,
    #[serde(default)]
    pub anekdot_base_url: Option<String>,
    #[serde(default = "default_gif_pool_scope")]
    pub gif_pool_scope: String,
    #[serde(default = "default_media_pool_scope")]
    pub media_pool_scope: String,
    #[serde(default = "default_gif_approval_score")]
    pub gif_approval_score: i32,
    /// PostgreSQL `synchronous_commit` for archive/analytics writes (`true` = durable by default).
    #[serde(default = "default_true")]
    pub synchronous_commit: bool,
    /// Optional retention in days for archived `messages.text` and `special_payload` (`0` = keep forever).
    #[serde(default)]
    pub message_text_retention_days: u32,
}

impl fmt::Debug for StorageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageConfig")
            .field("cache_dir", &self.cache_dir)
            .field("twemoji_base_url", &self.twemoji_base_url)
            .field(
                "anekdot_base_url",
                &self.anekdot_base_url.as_ref().map(|_| "[CONFIGURED]"),
            )
            .field("gif_pool_scope", &self.gif_pool_scope)
            .field("media_pool_scope", &self.media_pool_scope)
            .field("gif_approval_score", &self.gif_approval_score)
            .field("synchronous_commit", &self.synchronous_commit)
            .field(
                "message_text_retention_days",
                &self.message_text_retention_days,
            )
            .finish()
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            cache_dir: default_cache_dir(),
            twemoji_base_url: default_twemoji_base_url(),
            anekdot_base_url: None,
            gif_pool_scope: default_gif_pool_scope(),
            media_pool_scope: default_media_pool_scope(),
            gif_approval_score: default_gif_approval_score(),
            synchronous_commit: true,
            message_text_retention_days: 0,
        }
    }
}

impl StorageConfig {
    pub fn is_global_gif_pool(&self) -> bool {
        self.gif_pool_scope.eq_ignore_ascii_case("global")
    }

    pub fn is_global_sticker_pool(&self) -> bool {
        self.media_pool_scope.eq_ignore_ascii_case("global")
    }

    pub fn is_global_media_pool(&self) -> bool {
        self.is_global_sticker_pool()
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LlmConfig {
    #[serde(default = "default_llm_base_url")]
    pub base_url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "default_llm_model")]
    pub model: String,
    #[serde(default = "default_llm_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_llm_cooldown_secs")]
    pub user_cooldown_secs: u64,
    /// Maximum `/ia` LLM calls per chat per UTC day (`0` disables the daily cap).
    #[serde(default = "default_llm_daily_chat_limit")]
    pub daily_chat_limit: u32,
    /// Optional explicit `max_tokens` override for `/ia` chat completions.
    #[serde(default)]
    pub max_tokens: Option<u32>,
    /// Optional explicit `reasoning_effort` override (e.g. `"low"` for Z.AI GLM-5.3).
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Optional HTTP/SOCKS proxy for `/ia` and fallback `[llm]` requests.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Optional global daily metered AI spend cap in USD (`0` disables; env: `AI_DAILY_BUDGET_USD`).
    #[serde(default)]
    pub daily_budget_usd: f64,
}

impl fmt::Debug for LlmConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmConfig")
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                if self.api_key.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("model", &self.model)
            .field("timeout_secs", &self.timeout_secs)
            .field("user_cooldown_secs", &self.user_cooldown_secs)
            .field("daily_chat_limit", &self.daily_chat_limit)
            .field("max_tokens", &self.max_tokens)
            .field("reasoning_effort", &self.reasoning_effort)
            .field("proxy", &self.proxy.as_ref().map(|_| "[REDACTED]"))
            .field("daily_budget_usd", &self.daily_budget_usd)
            .finish()
    }
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: default_llm_base_url(),
            api_key: String::new(),
            model: default_llm_model(),
            timeout_secs: default_llm_timeout_secs(),
            user_cooldown_secs: default_llm_cooldown_secs(),
            daily_chat_limit: default_llm_daily_chat_limit(),
            max_tokens: None,
            reasoning_effort: None,
            proxy: None,
            daily_budget_usd: 0.0,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryConfig {
    /// Enable AI narrative summary inside the 21:55 daily summary message (opt-in).
    #[serde(default)]
    pub enabled: bool,
    /// Allow falling back to the `[llm]` provider (e.g. Z.AI) when OpenAI OAuth is unavailable (opt-in).
    #[serde(default)]
    pub allow_fallback_provider: bool,
    /// Path to Codex/ChatGPT OAuth `auth.json` (mounted rw, 0600, atomically rotated).
    #[serde(default)]
    pub openai_oauth_file: Option<PathBuf>,
    /// Optional HTTP/SOCKS proxy specifically for OpenAI OAuth (`auth.openai.com` / `chatgpt.com`).
    #[serde(default)]
    pub openai_proxy: Option<String>,
    /// Optional HTTP/SOCKS proxy for the OpenAI-compatible primary provider (`SUMMARY_PROXY`).
    /// When unset, Stage 1 connects directly without inheriting ambient `HTTPS_PROXY`/`LLM_PROXY`.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Base URL of an OpenAI-compatible primary provider (e.g. Google Gemini
    /// `https://generativelanguage.googleapis.com/v1beta/openai`). When set together
    /// with a non-empty `api_key`, it replaces the Codex OAuth stage.
    #[serde(default)]
    pub base_url: Option<String>,
    /// API key for the OpenAI-compatible primary provider (`[summary]`).
    #[serde(default)]
    pub api_key: String,
    /// Primary model for daily chat summary.
    #[serde(default = "default_summary_model")]
    pub model: String,
    /// Reasoning effort for OpenAI Responses API (`none` | `minimal` | `low` | `medium`).
    #[serde(default = "default_summary_effort")]
    pub effort: String,
    /// Fallback model on the `[llm]` OpenAI-compatible provider (e.g. Z.AI `glm-5.3`).
    #[serde(default = "default_summary_fallback_model")]
    pub fallback_model: String,
    /// Maximum OpenAI OAuth daily summary calls across all chats per UTC day (`0` = unlimited).
    #[serde(default = "default_summary_daily_openai_limit")]
    pub daily_openai_limit: u32,
    /// Per-chat character cap for the formatted daily transcript sent to the LLM.
    #[serde(default = "default_summary_max_input_chars")]
    pub max_input_chars: usize,
    /// Minimum non-noise text messages in a chat today required to invoke the LLM.
    #[serde(default = "default_summary_min_messages")]
    pub min_messages: usize,
    /// HTTP timeout for daily summary LLM calls in seconds.
    #[serde(default = "default_summary_timeout_secs")]
    pub timeout_secs: u64,
    /// Busy-day model override: used when the day has at least `busy_min_messages` messages.
    #[serde(default)]
    pub busy_model: Option<String>,
    /// Message count at which `busy_model`/`busy_effort` take over for Stage 1.
    #[serde(default = "default_summary_busy_min_messages")]
    pub busy_min_messages: usize,
    /// Busy-day reasoning effort override (falls back to `effort` when empty).
    #[serde(default)]
    pub busy_effort: Option<String>,
}

impl SummaryConfig {
    /// Picks the Stage 1 `(model, effort)` pair for the day: busy-day overrides when a
    /// non-empty `busy_model` is set and the day is busy enough, otherwise the primary pair.
    pub fn select_stage1_model_and_effort(&self, message_count: usize) -> (&str, &str) {
        let busy_model = self
            .busy_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(model) = busy_model
            && message_count >= self.busy_min_messages
        {
            let effort = self
                .busy_effort
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(self.effort.as_str());
            return (model, effort);
        }
        (self.model.as_str(), self.effort.as_str())
    }
}

fn default_summary_model() -> String {
    "gpt-6-luna".to_owned()
}
fn default_summary_effort() -> String {
    "low".to_owned()
}
fn default_summary_fallback_model() -> String {
    "glm-5.3".to_owned()
}
const fn default_summary_daily_openai_limit() -> u32 {
    20
}
const fn default_summary_max_input_chars() -> usize {
    120_000
}
const fn default_summary_min_messages() -> usize {
    15
}
const fn default_summary_busy_min_messages() -> usize {
    200
}
const fn default_summary_timeout_secs() -> u64 {
    120
}

impl Default for SummaryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            allow_fallback_provider: false,
            openai_oauth_file: None,
            openai_proxy: None,
            proxy: None,
            base_url: None,
            api_key: String::new(),
            model: default_summary_model(),
            effort: default_summary_effort(),
            fallback_model: default_summary_fallback_model(),
            daily_openai_limit: default_summary_daily_openai_limit(),
            max_input_chars: default_summary_max_input_chars(),
            min_messages: default_summary_min_messages(),
            timeout_secs: default_summary_timeout_secs(),
            busy_model: None,
            busy_min_messages: default_summary_busy_min_messages(),
            busy_effort: None,
        }
    }
}

impl fmt::Debug for SummaryConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummaryConfig")
            .field("enabled", &self.enabled)
            .field("allow_fallback_provider", &self.allow_fallback_provider)
            .field(
                "openai_oauth_file",
                &self.openai_oauth_file.as_ref().map(|_| "[CONFIGURED]"),
            )
            .field(
                "openai_proxy",
                &self.openai_proxy.as_ref().map(|_| "[REDACTED]"),
            )
            .field("proxy", &self.proxy.as_ref().map(|_| "[REDACTED]"))
            .field("base_url", &self.base_url)
            .field(
                "api_key",
                if self.api_key.is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("fallback_model", &self.fallback_model)
            .field("daily_openai_limit", &self.daily_openai_limit)
            .field("max_input_chars", &self.max_input_chars)
            .field("min_messages", &self.min_messages)
            .field("timeout_secs", &self.timeout_secs)
            .field("busy_model", &self.busy_model)
            .field("busy_min_messages", &self.busy_min_messages)
            .field("busy_effort", &self.busy_effort)
            .finish()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReputationConfig {
    #[serde(default = "default_max_delta")]
    pub max_delta: i32,
    #[serde(default = "default_true")]
    pub allow_negative_self_balance: bool,
    #[serde(default = "default_base_cooldown_secs")]
    pub base_cooldown_secs: u64,
    #[serde(default)]
    pub cooldown_per_target: bool,
}

impl Default for ReputationConfig {
    fn default() -> Self {
        Self {
            max_delta: default_max_delta(),
            allow_negative_self_balance: false,
            base_cooldown_secs: default_base_cooldown_secs(),
            cooldown_per_target: false,
        }
    }
}

impl ReputationConfig {
    pub fn cooldown_for_delta(&self, delta: i32) -> i64 {
        self.base_cooldown_secs.clamp(1, 86_400) as i64 * i64::from(delta.unsigned_abs().max(1))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToxicConfig {
    #[serde(default = "default_backfire_bps")]
    pub backfire_bps: u16,
    #[serde(default = "default_contagion_bps")]
    pub contagion_bps: u16,
    #[serde(default = "default_knockoff_bps")]
    pub knockoff_bps: u16,
    #[serde(default = "default_nomination_cooldown_secs")]
    pub nomination_cooldown_secs: i64,
}

impl Default for ToxicConfig {
    fn default() -> Self {
        Self {
            backfire_bps: default_backfire_bps(),
            contagion_bps: default_contagion_bps(),
            knockoff_bps: default_knockoff_bps(),
            nomination_cooldown_secs: default_nomination_cooldown_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotesConfig {
    #[serde(default = "default_max_quote_messages")]
    pub max_messages: usize,
    #[serde(default = "default_dm_forward_debounce_ms")]
    pub dm_forward_debounce_ms: u64,
    #[serde(default = "default_scale")]
    pub default_scale: f32,
    #[serde(default = "default_render_workers")]
    pub max_render_workers: usize,
}

impl Default for QuotesConfig {
    fn default() -> Self {
        Self {
            max_messages: default_max_quote_messages(),
            dm_forward_debounce_ms: default_dm_forward_debounce_ms(),
            default_scale: default_scale(),
            max_render_workers: default_render_workers(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnalyticsConfig {
    #[serde(default = "default_min_word_len")]
    pub min_word_len: usize,
}

impl Default for AnalyticsConfig {
    fn default() -> Self {
        Self {
            min_word_len: default_min_word_len(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CommandCooldownOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_secs: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UserCooldownOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub commands: HashMap<String, u64>,
}

impl UserCooldownOverride {
    pub fn is_empty(&self) -> bool {
        self.default_secs.is_none() && self.commands.is_empty()
    }
}

/// Per-chat admin cooldown overrides persisted in `chats.command_cooldowns`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ChatCooldownSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub commands: HashMap<String, CommandCooldownOverride>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub users: HashMap<i64, UserCooldownOverride>,
}

impl ChatCooldownSettings {
    pub fn is_empty(&self) -> bool {
        self.user_secs.is_none()
            && self.global_secs.is_none()
            && self.commands.is_empty()
            && self.users.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CooldownsConfig {
    /// Per-user cooldown per command in a chat (seconds; 0 disables). Off by default.
    pub user_secs: u64,
    /// Global (per-chat) cooldown per command across all users (seconds; 0 disables).
    pub global_secs: u64,
    /// Auto-delete delay for in-chat cooldown notices (seconds; 0 keeps notices).
    pub notice_delete_secs: u64,
    /// Optional per-command overrides keyed by canonical command name (aliases normalized on load).
    pub commands: HashMap<String, CommandCooldownOverride>,
}

impl Default for CooldownsConfig {
    fn default() -> Self {
        Self {
            user_secs: default_command_user_cooldown_secs(),
            global_secs: default_command_global_cooldown_secs(),
            notice_delete_secs: default_command_cooldown_notice_delete_secs(),
            commands: HashMap::new(),
        }
    }
}

impl CooldownsConfig {
    pub fn normalize_and_validate(&mut self) -> Result<()> {
        anyhow::ensure!(
            self.user_secs <= 86_400 && self.global_secs <= 86_400,
            "cooldowns.user_secs and cooldowns.global_secs must be in 0..=86400"
        );
        anyhow::ensure!(
            self.notice_delete_secs <= 60,
            "cooldowns.notice_delete_secs must be in 0..=60"
        );
        let mut normalized = HashMap::with_capacity(self.commands.len());
        let mut keys: Vec<String> = self.commands.keys().cloned().collect();
        keys.sort();
        for raw_key in keys {
            let ov = self.commands[&raw_key];
            anyhow::ensure!(
                ov.user_secs.unwrap_or(0) <= 86_400 && ov.global_secs.unwrap_or(0) <= 86_400,
                "cooldown override for {raw_key:?} must be in 0..=86400"
            );
            let canonical_name = canonical_cooldown_command(&raw_key)
                .with_context(|| {
                    format!("unknown or unsupported command {raw_key:?} in [cooldowns.commands]")
                })?
                .to_owned();
            if normalized.insert(canonical_name.clone(), ov).is_some() {
                anyhow::bail!(
                    "duplicate alias in [cooldowns.commands]: {raw_key:?} maps to {canonical_name:?}"
                );
            }
        }
        self.commands = normalized;
        Ok(())
    }

    pub fn effective_defaults(&self, chat: Option<&ChatCooldownSettings>) -> (u64, u64) {
        let user = chat.and_then(|c| c.user_secs).unwrap_or(self.user_secs);
        let global = chat.and_then(|c| c.global_secs).unwrap_or(self.global_secs);
        (user, global)
    }

    /// Resolve effective `(user_secs, global_secs)` for a command identified by its canonical
    /// keys. Kept decoupled from `bot::commands::BotCommand` to avoid a `config -> bot` cycle.
    ///
    /// Semantics for per-user overrides:
    /// - `secs == 0`: explicit exemption from both personal and global cooldowns `(0, 0)`.
    /// - `secs > 0`: sets the personal limit to `secs` without altering the group's global limit.
    pub fn limits_for_keys(
        &self,
        metric_name: &str,
        canonical_key: &str,
        has_default_cooldown: bool,
        is_ai_anek: bool,
        chat: Option<&ChatCooldownSettings>,
        user_id: Option<i64>,
    ) -> (u64, u64) {
        let (default_user, default_global) = self.effective_defaults(chat);
        let (base_user, base_global) = if is_ai_anek {
            // /ia already enforces per-user cooldown via llm.user_cooldown_secs unless
            // explicitly overridden per command or per target user.
            (0, default_global)
        } else if has_default_cooldown {
            (default_user, default_global)
        } else {
            (0, 0)
        };

        fn lookup_cmd<'a>(
            map: &'a HashMap<String, CommandCooldownOverride>,
            metric_name: &str,
            canonical_key: &str,
        ) -> Option<&'a CommandCooldownOverride> {
            map.get(metric_name).or_else(|| {
                (canonical_key != metric_name)
                    .then(|| map.get(canonical_key))
                    .flatten()
            })
        }

        let cfg_ov = lookup_cmd(&self.commands, metric_name, canonical_key);
        let chat_ov = chat.and_then(|c| lookup_cmd(&c.commands, metric_name, canonical_key));

        let mut user = chat_ov
            .and_then(|o| o.user_secs)
            .or_else(|| cfg_ov.and_then(|o| o.user_secs))
            .unwrap_or(base_user);
        let mut global = chat_ov
            .and_then(|o| o.global_secs)
            .or_else(|| cfg_ov.and_then(|o| o.global_secs))
            .unwrap_or(base_global);

        if let Some(uid) = user_id
            && let Some(u_ov) = chat.and_then(|c| c.users.get(&uid))
            && let Some(secs) =
                lookup_user_override(u_ov, metric_name, canonical_key, has_default_cooldown)
        {
            if secs == 0 {
                user = 0;
                global = 0;
            } else {
                user = secs;
            }
        }

        (user, global)
    }

    pub fn max_cooldown_secs(&self) -> u64 {
        let mut max_secs = self.user_secs.max(self.global_secs);
        for ov in self.commands.values() {
            if let Some(u) = ov.user_secs {
                max_secs = max_secs.max(u);
            }
            if let Some(g) = ov.global_secs {
                max_secs = max_secs.max(g);
            }
        }
        max_secs
    }
}

impl AppConfig {
    pub fn load() -> Result<Self> {
        let mut cfg = if let Some(path) = std::env::var_os("CONFIG_PATH").filter(|p| !p.is_empty())
        {
            let content = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read config file {:?}", path))?;
            toml::from_str::<Self>(&content)
                .with_context(|| format!("failed to parse TOML config {:?}", path))?
        } else if std::path::Path::new("config.toml").exists() {
            let content =
                std::fs::read_to_string("config.toml").context("failed to read config.toml")?;
            toml::from_str::<Self>(&content).context("failed to parse config.toml")?
        } else if std::path::Path::new("/etc/slovobot/config.toml").exists() {
            let content = std::fs::read_to_string("/etc/slovobot/config.toml")
                .context("failed to read /etc/slovobot/config.toml")?;
            toml::from_str::<Self>(&content).context("failed to parse /etc/slovobot/config.toml")?
        } else {
            Self::default()
        };

        cfg.apply_env_overrides()?;
        cfg.cooldowns.normalize_and_validate()?;
        Ok(cfg)
    }

    pub fn apply_env_overrides(&mut self) -> Result<()> {
        if let Some(v) =
            non_empty_env("TELOXIDE_TOKEN").or_else(|| non_empty_env("SLOVOBOT_TELEGRAM_TOKEN"))
        {
            self.telegram.token = v;
        }
        if let Some(v) = non_empty_env("TELEGRAM_API_URL") {
            self.telegram.api_url = Some(v);
        }
        if let Some(v) = non_empty_env("TELEGRAM_PROXY") {
            self.telegram.proxy_url = Some(v);
        }
        if let Some(v) = non_empty_env("TELEGRAM_WEBHOOK_URL") {
            self.telegram.webhook_url = Some(v);
        }
        if let Some(v) = non_empty_env("TELEGRAM_WEBHOOK_SECRET") {
            self.telegram.webhook_secret = Some(v);
        }
        if let Some(v) = parse_env::<i64>("BOT_OWNER_USER_ID")? {
            self.telegram.owner_user_id = Some(v);
        }
        if let Some(v) = parse_bool_env("TELEGRAM_RICH_MESSAGES")? {
            self.telegram.rich_messages = v;
        }
        if let Some(v) = parse_env::<u64>("TELEGRAM_ADMIN_CACHE_TTL_SECS")? {
            self.telegram.admin_cache_ttl_secs = v;
        }
        if let Some(v) = non_empty_env("DATABASE_URL") {
            self.database.url = v;
        }
        if let Some(v) = parse_env::<u32>("DB_MAX_CONNECTIONS")? {
            self.database.max_connections = v;
        }
        if let Some(v) = non_empty_env("LOG_FORMAT") {
            self.observability.log_format = v;
        }
        if let Ok(v) = std::env::var("METRICS_BIND") {
            self.observability.metrics_bind = v;
        }
        if let Some(v) = non_empty_env("CACHE_DIR") {
            self.storage.cache_dir = PathBuf::from(v);
        }
        if let Some(v) = non_empty_env("TWEMOJI_BASE_URL") {
            self.storage.twemoji_base_url = v;
        }
        if let Some(v) = non_empty_env("ANEKDOT_BASE_URL") {
            self.storage.anekdot_base_url = Some(v);
        }
        if let Some(v) = non_empty_env("GIF_POOL_SCOPE") {
            self.storage.gif_pool_scope = v;
        }
        if let Some(v) = non_empty_env("MEDIA_POOL_SCOPE") {
            self.storage.media_pool_scope = v;
        }
        if let Some(v) = parse_bool_env("STORAGE_SYNCHRONOUS_COMMIT")? {
            self.storage.synchronous_commit = v;
        }
        if let Some(v) = parse_env::<u32>("MESSAGE_TEXT_RETENTION_DAYS")? {
            self.storage.message_text_retention_days = v;
        }
        if let Some(v) = non_empty_env("LLM_BASE_URL") {
            self.llm.base_url = v;
        }
        if let Some(v) = non_empty_env("LLM_API_KEY") {
            self.llm.api_key = v;
        }
        if let Some(v) = non_empty_env("LLM_MODEL") {
            self.llm.model = v;
        }
        if let Some(v) = parse_env::<u32>("LLM_DAILY_CHAT_LIMIT")? {
            self.llm.daily_chat_limit = v;
        }
        if let Some(v) = parse_env::<u32>("LLM_MAX_TOKENS")? {
            self.llm.max_tokens = Some(v);
        }
        if let Some(v) = non_empty_env("LLM_REASONING_EFFORT") {
            self.llm.reasoning_effort = Some(v);
        }
        if let Some(v) = non_empty_env("LLM_PROXY") {
            self.llm.proxy = Some(v);
        }
        if let Some(v) = parse_env::<f64>("AI_DAILY_BUDGET_USD")? {
            anyhow::ensure!(
                v.is_finite() && v >= 0.0,
                "AI_DAILY_BUDGET_USD must be a non-negative finite number"
            );
            self.llm.daily_budget_usd = v;
        }
        if let Some(v) = parse_bool_env("SUMMARY_ENABLED")? {
            self.summary.enabled = v;
        }
        if let Some(v) = parse_bool_env("SUMMARY_ALLOW_FALLBACK_PROVIDER")? {
            self.summary.allow_fallback_provider = v;
        }
        if let Some(v) = non_empty_env("OPENAI_OAUTH_FILE") {
            self.summary.openai_oauth_file = Some(PathBuf::from(v));
        }
        if let Some(v) = non_empty_env("OPENAI_PROXY") {
            self.summary.openai_proxy = Some(v);
        }
        if let Some(v) = non_empty_env("SUMMARY_PROXY") {
            self.summary.proxy = Some(v);
        }
        if let Some(v) = non_empty_env("SUMMARY_BASE_URL") {
            self.summary.base_url = Some(v);
        }
        if let Some(v) = non_empty_env("SUMMARY_API_KEY") {
            self.summary.api_key = v;
        }
        if let Some(v) = non_empty_env("SUMMARY_MODEL") {
            self.summary.model = v;
        }
        if let Some(v) = non_empty_env("SUMMARY_EFFORT") {
            self.summary.effort = v;
        }
        if let Some(v) = non_empty_env("SUMMARY_FALLBACK_MODEL") {
            self.summary.fallback_model = v;
        }
        if let Some(v) = parse_env::<u32>("SUMMARY_DAILY_OPENAI_LIMIT")? {
            self.summary.daily_openai_limit = v;
        }
        if let Some(v) = parse_env::<usize>("SUMMARY_MAX_INPUT_CHARS")? {
            self.summary.max_input_chars = v.clamp(2_000, 200_000);
        }
        if let Some(v) = parse_env::<usize>("SUMMARY_MIN_MESSAGES")? {
            self.summary.min_messages = v.clamp(1, 500);
        }
        if let Some(v) = non_empty_env("SUMMARY_BUSY_MODEL") {
            self.summary.busy_model = Some(v);
        }
        if let Some(v) = parse_env::<usize>("SUMMARY_BUSY_MIN_MESSAGES")? {
            self.summary.busy_min_messages = v.clamp(1, 100_000);
        }
        if let Some(v) = non_empty_env("SUMMARY_BUSY_EFFORT") {
            self.summary.busy_effort = Some(v);
        }
        if let Some(v) = parse_env::<u64>("SUMMARY_TIMEOUT_SECS")? {
            self.summary.timeout_secs = v.clamp(10, 300);
        }
        if let Some(v) = parse_env::<u64>("COMMAND_USER_COOLDOWN_SECS")? {
            self.cooldowns.user_secs = v;
        }
        if let Some(v) = parse_env::<u64>("COMMAND_GLOBAL_COOLDOWN_SECS")? {
            self.cooldowns.global_secs = v;
        }
        if let Some(v) = parse_env::<u64>("COMMAND_COOLDOWN_NOTICE_DELETE_SECS")? {
            self.cooldowns.notice_delete_secs = v;
        }
        if let Some(v) = parse_env::<usize>("IMAGE_DECODE_SLOTS")? {
            anyhow::ensure!(
                (1..=4).contains(&v),
                "IMAGE_DECODE_SLOTS must be in 1..=4, got {v}"
            );
        }
        if let Some(v) = parse_bool_env("WEBAPP_ENABLED")? {
            self.webapp.enabled = v;
        }
        if let Some(v) = non_empty_env("WEBAPP_BIND") {
            self.webapp.bind = v;
        }
        if let Some(v) = non_empty_env("WEBAPP_PUBLIC_URL") {
            self.webapp.public_url = Some(v);
        }
        if let Some(v) = non_empty_env("WEBAPP_SHORT_NAME") {
            self.webapp.short_name = v;
        }
        if let Some(v) = non_empty_env("WEBAPP_SECRET") {
            self.webapp.secret = Some(v);
        }
        Ok(())
    }

    pub fn validate_for_runtime(&self) -> Result<()> {
        anyhow::ensure!(
            self.telegram.admin_cache_ttl_secs <= 3600,
            "telegram.admin_cache_ttl_secs must be in 0..=3600, got {}",
            self.telegram.admin_cache_ttl_secs
        );
        if let Some(api_url) = self.telegram.api_url.as_deref() {
            validate_http_url("telegram.api_url", api_url)?;
        }
        if let Some(webhook_url) = self.telegram.webhook_url.as_deref() {
            let parsed = url::Url::parse(webhook_url)
                .map_err(|err| anyhow::anyhow!("invalid telegram.webhook_url: {err}"))?;
            anyhow::ensure!(
                parsed.scheme() == "https",
                "telegram.webhook_url must use https://"
            );
            match self.telegram.webhook_secret.as_deref().map(str::trim) {
                Some(secret) if !secret.is_empty() => anyhow::ensure!(
                    (1..=256).contains(&secret.len())
                        && secret
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
                    "TELEGRAM_WEBHOOK_SECRET must be 1..=256 ASCII [A-Za-z0-9_-] chars when TELEGRAM_WEBHOOK_URL is set"
                ),
                _ => anyhow::ensure!(
                    !self.telegram.token.trim().is_empty(),
                    "TELEGRAM_WEBHOOK_SECRET or non-empty telegram token is required when TELEGRAM_WEBHOOK_URL is set"
                ),
            }
        }
        if let Some(anek_url) = self.storage.anekdot_base_url.as_deref() {
            validate_http_url("storage.anekdot_base_url", anek_url)?;
        }
        let summary_base_url = self
            .summary
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let has_summary_key = !self.summary.api_key.trim().is_empty();
        anyhow::ensure!(
            summary_base_url.is_some() == has_summary_key,
            "summary.base_url and summary.api_key must either both be set or both be empty"
        );
        anyhow::ensure!(
            (1..=100_000).contains(&self.summary.busy_min_messages),
            "summary.busy_min_messages must be in 1..=100000"
        );
        if let Some(busy_effort) = self
            .summary
            .busy_effort
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            anyhow::ensure!(
                matches!(
                    busy_effort.to_ascii_lowercase().as_str(),
                    "none" | "minimal" | "low" | "medium" | "high" | "xhigh"
                ),
                "summary.busy_effort must be one of: none, minimal, low, medium, high, xhigh"
            );
        }
        if let Some(summary_url) = summary_base_url {
            validate_http_url("summary.base_url", summary_url)?;
            let parsed = reqwest::Url::parse(summary_url)
                .map_err(|err| anyhow::anyhow!("invalid summary.base_url: {err}"))?;
            anyhow::ensure!(
                parsed.username().is_empty()
                    && parsed.password().is_none()
                    && parsed.query().is_none()
                    && parsed.fragment().is_none(),
                "summary.base_url must not contain credentials, query parameters, or fragments"
            );
            let is_loopback = parsed.host_str().is_some_and(|h| {
                let bare = h.trim_start_matches('[').trim_end_matches(']');
                bare.eq_ignore_ascii_case("localhost")
                    || bare
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            });
            anyhow::ensure!(
                parsed.scheme() == "https" || is_loopback,
                "summary.base_url must use https unless targeting a loopback host"
            );
        }
        anyhow::ensure!(
            self.llm.daily_budget_usd.is_finite() && self.llm.daily_budget_usd >= 0.0,
            "llm.daily_budget_usd must be a non-negative finite number"
        );
        if let Some(proxy_url) = self
            .summary
            .proxy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            reqwest::Proxy::all(proxy_url).map_err(|err| {
                anyhow::anyhow!(
                    "invalid SUMMARY_PROXY / summary.proxy URL: {}",
                    err.without_url()
                )
            })?;
        }
        anyhow::ensure!(
            self.telegram.gif_batch_cleanup_secs < 48 * 60 * 60,
            "telegram.gif_batch_cleanup_secs must be less than 48 hours"
        );
        anyhow::ensure!(
            self.telegram.auto_cleanup_secs == 0
                || (10..=3600).contains(&self.telegram.auto_cleanup_secs),
            "telegram.auto_cleanup_secs must be 0 or in 10..=3600"
        );
        anyhow::ensure!(
            self.telegram.collapse_max_chars <= 10_000,
            "telegram.collapse_max_chars must be <= 10000"
        );
        anyhow::ensure!(
            self.telegram.collapse_max_lines <= 500,
            "telegram.collapse_max_lines must be <= 500"
        );
        anyhow::ensure!(
            !self.telegram.token.trim().is_empty(),
            "TELOXIDE_TOKEN (or telegram.token) must be set"
        );
        anyhow::ensure!(
            !self.database.url.trim().is_empty(),
            "DATABASE_URL (or database.url) must be set"
        );
        anyhow::ensure!(
            self.storage.gif_pool_scope.eq_ignore_ascii_case("global")
                || self.storage.gif_pool_scope.eq_ignore_ascii_case("chat"),
            "storage.gif_pool_scope must be 'global' or 'chat'"
        );
        anyhow::ensure!(
            self.storage.media_pool_scope.eq_ignore_ascii_case("global")
                || self.storage.media_pool_scope.eq_ignore_ascii_case("chat"),
            "storage.media_pool_scope must be 'global' or 'chat'"
        );
        anyhow::ensure!(
            self.storage.gif_approval_score > 0,
            "storage.gif_approval_score must be positive"
        );
        anyhow::ensure!(
            self.reputation.max_delta > 0 && self.reputation.max_delta <= 100,
            "reputation.max_delta must be in 1..=100"
        );
        anyhow::ensure!(
            self.quotes.max_messages > 0 && self.quotes.max_messages <= 20,
            "quotes.max_messages must be in 1..=20"
        );
        anyhow::ensure!(
            self.quotes.default_scale.is_finite()
                && (1.0..=4.0).contains(&self.quotes.default_scale),
            "quotes.default_scale must be in 1.0..=4.0"
        );
        let mut cd_check = self.cooldowns.clone();
        cd_check.normalize_and_validate()?;
        if let Some(public_url) = self.webapp.public_url.as_deref() {
            validate_http_url("webapp.public_url", public_url)?;
        }
        if self.webapp.enabled {
            let short = self.webapp.short_name.trim();
            anyhow::ensure!(
                !short.is_empty()
                    && short.len() <= 32
                    && short.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "webapp.short_name must be 1..=32 ASCII alphanumeric/underscore chars"
            );
        }
        Ok(())
    }
}

fn validate_http_url(field: &str, raw: &str) -> Result<()> {
    let parsed = Url::parse(raw).with_context(|| format!("invalid URL in {field}"))?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "http" | "https") && parsed.has_host(),
        "{field} must use http:// or https:// with a host"
    );
    anyhow::ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "{field} must not contain embedded credentials"
    );
    Ok(())
}

pub fn canonical_cooldown_command(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().trim_start_matches('/').to_lowercase();
    match lower.as_str() {
        "help" | "commands" => Some("help"),
        "settings" | "service" => Some("settings"),
        "changelog" => Some("changelog"),
        "stat" => Some("stat"),
        "me" => Some("me"),
        "top" => Some("top"),
        "toxic" => Some("toxic"),
        "nomat" | "nofuck_challenge" => Some("nomat"),
        "rating" => Some("rating"),
        "rating_commands" => Some("rating_commands"),
        "anek" | "anekdot" | "анек" | "анекдот" => Some("anek"),
        "ia" | "ianek" | "iianek" | "iianekdot" | "иа" | "ианек" | "иианек" | "иианекдот" => {
            Some("ia")
        }
        "gif" | "gfi" => Some("gif"),
        "sticker" | "sfi" | "sif" => Some("sticker"),
        "q" => Some("q"),
        "qtop" | "stickertop" | "top_stickers" => Some("qtop"),
        "pidor" => Some("pidor"),
        "human" => Some("human"),
        "reg" => Some("reg"),
        "day_stats" | "pidor_stats" | "human_stats" => Some("day_stats"),
        "day_settings" => Some("day_settings"),
        "app" => Some("app"),
        "tag" => Some("tag"),
        "untag" => Some("untag"),
        "words_top" => Some("words_top"),
        "words_dict" => Some("words_dict"),
        "taboo" => Some("taboo"),
        "summary" => Some("summary"),
        "mat" | "мат" => Some("mat"),
        _ => None,
    }
}

fn lookup_user_override(
    u_ov: &UserCooldownOverride,
    metric_name: &str,
    canonical_key: &str,
    has_default_cooldown: bool,
) -> Option<u64> {
    u_ov.commands
        .get(metric_name)
        .copied()
        .or_else(|| {
            (canonical_key != metric_name)
                .then(|| u_ov.commands.get(canonical_key).copied())
                .flatten()
        })
        .or_else(|| has_default_cooldown.then_some(u_ov.default_secs).flatten())
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_env<T: FromStr>(key: &str) -> Result<Option<T>>
where
    T::Err: fmt::Display,
{
    match non_empty_env(key) {
        Some(raw) => raw
            .parse::<T>()
            .map(Some)
            .map_err(|err| anyhow::anyhow!("invalid value for {key}={raw:?}: {err}")),
        None => Ok(None),
    }
}

fn parse_bool_env(key: &str) -> Result<Option<bool>> {
    match non_empty_env(key) {
        Some(raw) => match raw.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Some(true)),
            "0" | "false" | "no" | "off" => Ok(Some(false)),
            _ => anyhow::bail!("invalid boolean value for {key}={raw:?} (expected true/false)"),
        },
        None => Ok(None),
    }
}

fn default_max_connections() -> u32 {
    16
}
fn default_acquire_timeout_secs() -> u64 {
    5
}
fn default_log_format() -> String {
    "json".to_owned()
}
fn default_metrics_bind() -> String {
    "127.0.0.1:9095".to_owned()
}
fn default_webapp_bind() -> String {
    "127.0.0.1:8080".to_owned()
}
fn default_webapp_short_name() -> String {
    "app".to_owned()
}
fn default_cache_dir() -> PathBuf {
    PathBuf::from("/var/lib/slovobot/cache")
}
fn default_twemoji_base_url() -> String {
    "https://cdn.jsdelivr.net/gh/jdecked/twemoji@15.1.0/assets/72x72".to_owned()
}
fn default_collapse_max_chars() -> usize {
    800
}
fn default_collapse_max_lines() -> usize {
    15
}
fn default_gif_pool_scope() -> String {
    "global".to_owned()
}

fn default_media_pool_scope() -> String {
    "chat".to_owned()
}
fn default_gif_approval_score() -> i32 {
    1
}
fn default_llm_base_url() -> String {
    "https://api.openai.com/v1".to_owned()
}
fn default_llm_model() -> String {
    "gpt-4o-mini".to_owned()
}
fn default_llm_timeout_secs() -> u64 {
    25
}
fn default_llm_cooldown_secs() -> u64 {
    30
}
fn default_llm_daily_chat_limit() -> u32 {
    50
}
fn default_max_delta() -> i32 {
    10
}
fn default_true() -> bool {
    true
}
fn default_base_cooldown_secs() -> u64 {
    15
}
fn default_backfire_bps() -> u16 {
    1500
}
fn default_contagion_bps() -> u16 {
    1000
}
fn default_knockoff_bps() -> u16 {
    100
}
fn default_nomination_cooldown_secs() -> i64 {
    60
}
fn default_max_quote_messages() -> usize {
    10
}
fn default_dm_forward_debounce_ms() -> u64 {
    650
}
fn default_scale() -> f32 {
    2.0
}
fn default_render_workers() -> usize {
    2
}
fn default_min_word_len() -> usize {
    4
}
fn default_command_user_cooldown_secs() -> u64 {
    0
}
fn default_command_global_cooldown_secs() -> u64 {
    0
}
fn default_command_cooldown_notice_delete_secs() -> u64 {
    5
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MessageConfig {
    pub quote_group_intro: String,
    pub quote_private_intro: String,
    pub quote_examples: String,
    pub group_help: String,
    pub group_welcome: String,
    pub private_help: String,
    pub group_service: String,
    pub private_service: String,
    pub release_group_only: String,
    pub release_enabled: String,
    pub release_disabled: String,
    pub release_admin_only: String,
    pub release_usage: String,
    pub release_subscribed: String,
}

impl MessageConfig {
    pub fn uses_default_group_welcome(&self) -> bool {
        self.group_welcome == include_str!("message_defaults/group_welcome.html")
    }

    pub fn uses_default_group_help(&self) -> bool {
        self.group_help == include_str!("message_defaults/group_help.html")
    }

    pub fn uses_default_group_service(&self) -> bool {
        self.group_service == include_str!("message_defaults/group_service.html")
    }

    pub fn uses_default_private_help(&self) -> bool {
        self.private_help == include_str!("message_defaults/private_help.html")
    }
}

impl Default for MessageConfig {
    fn default() -> Self {
        Self {
            quote_group_intro: include_str!("message_defaults/quote_group_intro.html").to_owned(),
            quote_private_intro: include_str!("message_defaults/quote_private_intro.html")
                .to_owned(),
            quote_examples: include_str!("message_defaults/quote_examples.html").to_owned(),
            group_help: include_str!("message_defaults/group_help.html").to_owned(),
            group_welcome: include_str!("message_defaults/group_welcome.html").to_owned(),
            private_help: include_str!("message_defaults/private_help.html").to_owned(),
            group_service: include_str!("message_defaults/group_service.html").to_owned(),
            private_service: include_str!("message_defaults/private_service.html").to_owned(),
            release_group_only: include_str!("message_defaults/release_group_only.html").to_owned(),
            release_enabled: include_str!("message_defaults/release_enabled.html").to_owned(),
            release_disabled: include_str!("message_defaults/release_disabled.html").to_owned(),
            release_admin_only: include_str!("message_defaults/release_admin_only.html").to_owned(),
            release_usage: include_str!("message_defaults/release_usage.html").to_owned(),
            release_subscribed: include_str!("message_defaults/release_subscribed.html").to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_cooldown_command_aliases_and_rejects_invalid_keys() {
        let mut cd = CooldownsConfig::default();
        cd.commands.insert(
            "gfi".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(30),
                global_secs: Some(10),
            },
        );
        cd.commands.insert(
            "/анек".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(15),
                global_secs: None,
            },
        );
        cd.normalize_and_validate().unwrap();
        assert_eq!(
            cd.limits_for_keys("gif", "gif", true, false, None, None),
            (30, 10)
        );
        assert_eq!(
            cd.limits_for_keys("gfi", "gif", true, false, None, None),
            (30, 10)
        );
        assert_eq!(
            cd.limits_for_keys("anek", "anek", true, false, None, None),
            (15, 0)
        );

        let mut dup = CooldownsConfig::default();
        dup.commands.insert(
            "gif".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(10),
                global_secs: None,
            },
        );
        dup.commands.insert(
            "gfi".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(20),
                global_secs: None,
            },
        );
        assert!(dup.normalize_and_validate().is_err());

        let mut bad = CooldownsConfig::default();
        bad.commands.insert(
            "unknown_cmd".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(10),
                global_secs: None,
            },
        );
        assert!(bad.normalize_and_validate().is_err());

        let mut self_cd = CooldownsConfig::default();
        self_cd.commands.insert(
            "cooldown".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(10),
                global_secs: None,
            },
        );
        assert!(self_cd.normalize_and_validate().is_err());

        let mut admin_cd = CooldownsConfig::default();
        admin_cd.commands.insert(
            "qs".to_owned(),
            CommandCooldownOverride {
                user_secs: Some(10),
                global_secs: None,
            },
        );
        assert!(admin_cd.normalize_and_validate().is_err());
    }

    #[test]
    fn validates_optional_api_and_anekdot_urls() {
        assert!(validate_http_url("telegram.api_url", "http://127.0.0.1:8081").is_ok());
        assert!(validate_http_url("storage.anekdot_base_url", "https://www.anekdot.ru").is_ok());
        assert!(validate_http_url("telegram.api_url", "ftp://example.com").is_err());
        let with_userinfo = format!("http://{}:{}@127.0.0.1:8081", "demo", "value");
        assert!(validate_http_url("telegram.api_url", &with_userinfo).is_err());
        assert!(validate_http_url("telegram.api_url", "not a url").is_err());
    }

    #[test]
    fn telegram_webhook_secret_derives_from_token() {
        let cfg = TelegramConfig {
            token: "123456:AAValidation-token".to_owned(),
            webhook_url: Some("https://bot.example.com/webhook".to_owned()),
            ..TelegramConfig::default()
        };
        let secret = cfg
            .effective_webhook_secret()
            .expect("derived secret when webhook_url is set");
        assert_eq!(secret.len(), 64, "HMAC-SHA256 hex digest is 64 chars");
        assert!(secret.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(secret, cfg.effective_webhook_secret().unwrap());

        let mut other = cfg.clone();
        other.token = "654321:AAOther-token".to_owned();
        assert_ne!(other.effective_webhook_secret().unwrap(), secret);

        let mut no_webhook = cfg.clone();
        no_webhook.webhook_url = None;
        assert!(no_webhook.effective_webhook_secret().is_none());

        let explicit = TelegramConfig {
            token: "123456:AAValidation-token".to_owned(),
            webhook_url: Some("https://bot.example.com/webhook".to_owned()),
            webhook_secret: Some("  manual-secret  ".to_owned()),
            ..TelegramConfig::default()
        };
        assert_eq!(
            explicit.effective_webhook_secret().as_deref(),
            Some("manual-secret")
        );
    }

    #[test]
    fn telegram_webhook_secret_validation() {
        let mut cfg: AppConfig = toml::from_str(include_str!("../config.example.toml")).unwrap();
        cfg.telegram.webhook_url = Some("https://bot.example.com/webhook".to_owned());
        cfg.telegram.token = "123456:AAValidation-token".to_owned();
        cfg.telegram.webhook_secret = None;
        assert!(cfg.validate_for_runtime().is_ok());

        cfg.telegram.token = String::new();
        cfg.telegram.webhook_secret = None;
        assert!(cfg.validate_for_runtime().is_err());

        cfg.telegram.token = "123456:AAValidation-token".to_owned();
        cfg.telegram.webhook_secret = Some("bad secret".to_owned());
        assert!(cfg.validate_for_runtime().is_err());
        cfg.telegram.webhook_secret = Some("bad$secret".to_owned());
        assert!(cfg.validate_for_runtime().is_err());
        cfg.telegram.webhook_secret = Some("ok-secret_1".to_owned());
        assert!(cfg.validate_for_runtime().is_ok());
    }

    #[test]
    fn config_example_toml_parses_cleanly() {
        let raw = include_str!("../config.example.toml");
        let parsed: AppConfig =
            toml::from_str(raw).expect("config.example.toml must parse into AppConfig");
        assert_eq!(parsed.llm.model, "glm-5.3");
        assert!(!parsed.summary.enabled);
        assert_eq!(parsed.summary.fallback_model, "glm-5.3");
        assert!(!parsed.webapp.enabled);
    }

    #[test]
    fn select_stage1_model_and_effort_switches_on_busy_day_threshold() {
        let mut cfg = SummaryConfig {
            busy_model: Some("gemini-4-neon".to_owned()),
            busy_min_messages: 200,
            busy_effort: Some("high".to_owned()),
            ..SummaryConfig::default()
        };

        // Below the threshold: primary model + effort.
        assert_eq!(
            cfg.select_stage1_model_and_effort(199),
            (cfg.model.as_str(), cfg.effort.as_str())
        );

        // At the threshold: busy model + busy effort.
        assert_eq!(
            cfg.select_stage1_model_and_effort(200),
            ("gemini-4-neon", "high")
        );
        // Above the threshold: same busy pair.
        assert_eq!(
            cfg.select_stage1_model_and_effort(1_000),
            ("gemini-4-neon", "high")
        );

        // Empty/whitespace busy_effort falls back to the primary effort.
        cfg.busy_effort = Some("   ".to_owned());
        assert_eq!(
            cfg.select_stage1_model_and_effort(200),
            ("gemini-4-neon", cfg.effort.as_str())
        );
        cfg.busy_effort = None;
        assert_eq!(
            cfg.select_stage1_model_and_effort(500),
            ("gemini-4-neon", cfg.effort.as_str())
        );

        // Empty or whitespace busy_model: always the primary pair, even on busy days.
        for busy in [Some(String::new()), Some("   ".to_owned())] {
            cfg.busy_model = busy;
            assert_eq!(
                cfg.select_stage1_model_and_effort(1_000),
                (cfg.model.as_str(), cfg.effort.as_str())
            );
        }

        // No busy_model at all: always the primary pair.
        cfg.busy_model = None;
        assert_eq!(
            cfg.select_stage1_model_and_effort(10_000),
            (cfg.model.as_str(), cfg.effort.as_str())
        );
    }
}
