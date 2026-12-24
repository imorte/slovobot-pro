use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use dashmap::{DashMap, DashSet};
use moka::sync::Cache as SyncCache;
use teloxide::adaptors::throttle::Limits as ThrottleLimits;
use teloxide::prelude::*;
use teloxide::types::BotCommandScope;
use teloxide::update_listeners::{Polling, UpdateListener};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use slovobot_pro::bot::handlers::{
    handle_callback_query, handle_edited_message, handle_message, handle_message_reaction,
    handle_message_reaction_count, handle_my_chat_member,
};
use slovobot_pro::bot::inline::handle_inline_query;
use slovobot_pro::bot::outbound::OutboundSender;
#[cfg(feature = "quotes")]
use slovobot_pro::bot::quote_handler::flush_all_dm_batches;
use slovobot_pro::bot::{AppBot, AppState, dm_settings, modules, releases};
use slovobot_pro::config::AppConfig;
#[cfg(feature = "fun")]
use slovobot_pro::db::media_pool;
#[cfg(feature = "challenges")]
use slovobot_pro::db::nofuck;
#[cfg(feature = "stats")]
use slovobot_pro::db::stats as db_stats;
use slovobot_pro::db::{Database, archive};
#[cfg(feature = "fun")]
use slovobot_pro::features::jokes::{ANEKDOT_BASE_URL, anek_search_cache};
use slovobot_pro::observability::otel::{OtelConfig, OtelLayer};
use slovobot_pro::observability::{Metrics, init_tracing, run_healthcheck_probe, run_http_server};
#[cfg(feature = "renderer")]
use slovobot_pro::render::QuoteRenderer;
#[cfg(feature = "renderer")]
use slovobot_pro::render::assets::AssetCache;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    RunBot,
    Version,
    Healthcheck,
    RegenerateSummaries {
        target_date: chrono::NaiveDate,
        chat_id: Option<i64>,
    },
}

fn parse_cli_args<I>(args: I) -> Result<CliAction>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let mut healthcheck = false;
    let mut regenerate_summaries: Option<chrono::NaiveDate> = None;
    let mut regenerate_chat_id: Option<i64> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else {
            anyhow::bail!("non-UTF-8 CLI argument");
        };
        if s == "--version" || s == "-V" {
            return Ok(CliAction::Version);
        }
        if s == "--healthcheck" {
            healthcheck = true;
            continue;
        }
        if s == "--regenerate-summaries" {
            let val = iter
                .next()
                .context("--regenerate-summaries requires YYYY-MM-DD date")?;
            let val_str = val
                .to_str()
                .context("--regenerate-summaries date must be valid UTF-8")?;
            regenerate_summaries = Some(
                chrono::NaiveDate::parse_from_str(val_str, "%Y-%m-%d")
                    .context("invalid --regenerate-summaries date (expected YYYY-MM-DD)")?,
            );
            continue;
        }
        if let Some(date_str) = s.strip_prefix("--regenerate-summaries=") {
            regenerate_summaries = Some(
                chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d")
                    .context("invalid --regenerate-summaries date (expected YYYY-MM-DD)")?,
            );
            continue;
        }
        if s == "--chat-id" {
            let val = iter.next().context("--chat-id requires integer chat ID")?;
            let val_str = val.to_str().context("--chat-id must be valid UTF-8")?;
            regenerate_chat_id = Some(val_str.parse::<i64>().context("invalid --chat-id")?);
            continue;
        }
        if let Some(id_str) = s.strip_prefix("--chat-id=") {
            regenerate_chat_id = Some(id_str.parse::<i64>().context("invalid --chat-id")?);
            continue;
        }
        anyhow::bail!("unrecognized CLI argument: {s}");
    }

    if healthcheck && (regenerate_summaries.is_some() || regenerate_chat_id.is_some()) {
        anyhow::bail!("--healthcheck cannot be combined with --regenerate-summaries or --chat-id");
    }
    if regenerate_chat_id.is_some() && regenerate_summaries.is_none() {
        anyhow::bail!("--chat-id requires --regenerate-summaries=YYYY-MM-DD");
    }
    if healthcheck {
        return Ok(CliAction::Healthcheck);
    }
    if let Some(target_date) = regenerate_summaries {
        return Ok(CliAction::RegenerateSummaries {
            target_date,
            chat_id: regenerate_chat_id,
        });
    }
    Ok(CliAction::RunBot)
}

fn main() -> Result<()> {
    std::panic::set_hook(Box::new(|info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("non-string panic payload");
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
        let record = serde_json::json!({
            "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "level": "ERROR",
            "target": "slovobot_pro::panic",
            "panic.location": location,
            "panic.message": message.chars().take(512).collect::<String>(),
        });
        let _ = writeln!(std::io::stderr().lock(), "{record}");
    }));
    // Skip argv[0]. Any unrecognized or malformed argument fails closed before starting the bot.
    // nosemgrep: rust.lang.security.args-os.args-os
    let action = parse_cli_args(std::env::args_os().skip(1))?;
    if action == CliAction::Version {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(2, 4);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .max_blocking_threads(8)
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?;

    rt.block_on(async_main(action))
}

fn build_llm_http_client(llm_cfg: &slovobot_pro::config::LlmConfig) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(10))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(4);
    if let Some(proxy_url) = llm_cfg
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        builder = builder
            .proxy(reqwest::Proxy::all(proxy_url).context("invalid LLM_PROXY / llm.proxy URL")?);
    }
    builder.build().context("failed to build LLM HTTP client")
}

async fn async_main(action: CliAction) -> Result<()> {
    if action == CliAction::Healthcheck {
        let bind = std::env::var("METRICS_BIND").unwrap_or_else(|_| "127.0.0.1:9095".to_owned());
        return run_healthcheck_probe(&bind).await;
    }

    // Install aws-lc-rs as the single deterministic rustls CryptoProvider (PQC-ready 2026 default)
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let cfg = AppConfig::load()?;
    let metrics = Arc::new(Metrics::default());
    let exporter = OtelConfig::from_env()
        .map(|config| OtelLayer::new(config, Arc::clone(&metrics)))
        .transpose();
    let (otel_layer, otel_handle, otel_config_failed) = match exporter {
        Ok(Some((layer, handle))) => (Some(layer), Some(handle), false),
        Ok(None) => (None, None, false),
        Err(_) => (None, None, true),
    };
    init_tracing(&cfg.observability.log_format, otel_layer);
    if otel_config_failed {
        warn!("OTLP configuration is invalid, tracing export is disabled");
    }
    cfg.validate_for_runtime()?;

    let cfg = Arc::new(cfg);

    let db = Database::connect_and_migrate(&cfg.database).await?;

    if let CliAction::RegenerateSummaries {
        target_date,
        chat_id: regenerate_chat_id,
    } = action
    {
        let llm_http = build_llm_http_client(&cfg.llm)?;
        let ai_cost =
            slovobot_pro::db::llm_cost::LlmCostTracker::load(db.pool(), cfg.llm.daily_budget_usd)
                .await;
        let openai_oauth = cfg
            .summary
            .enabled
            .then(|| cfg.summary.openai_oauth_file.clone())
            .flatten()
            .map(|path| {
                slovobot_pro::features::ai_summary::OpenAiOAuthStore::new(
                    path,
                    cfg.summary.openai_proxy.as_deref(),
                )
            });
        let reports = slovobot_pro::bot::schedulers::regenerate_daily_summaries_silent(
            db.pool(),
            &llm_http,
            openai_oauth.as_ref(),
            &ai_cost,
            &cfg,
            target_date,
            regenerate_chat_id,
        )
        .await?;
        for rep in &reports {
            println!("{}", serde_json::to_string(rep)?);
        }
        db.pool().close().await;
        if let Some(handle) = otel_handle {
            handle.shutdown(Duration::from_secs(3)).await;
        }
        return Ok(());
    }

    let db_pool_for_shutdown = db.pool().clone();

    // Bind /livez, /healthz, /readyz, /metrics before one-time startup maintenance
    // so deploy healthchecks see liveness while /readyz remains 503 until fully ready.
    let (http_shutdown_tx, http_shutdown_rx) = watch::channel(false);
    let http_server_task = if !cfg.observability.metrics_bind.trim().is_empty() {
        let bind = cfg.observability.metrics_bind.clone();
        let pool = db.pool().clone();
        let metrics_c = Arc::clone(&metrics);
        Some(tokio::spawn(async move {
            if let Err(err) = run_http_server(bind, pool, metrics_c, http_shutdown_rx).await {
                warn!(error = %err, "observability HTTP server exited");
            }
        }))
    } else {
        None
    };

    #[cfg(feature = "fun")]
    media_pool::reconcile_statuses(
        &mut *db.pool().acquire().await?,
        cfg.storage.gif_approval_score,
    )
    .await?;
    #[cfg(feature = "stats")]
    if db_stats::backfill_word_stats_if_needed(db.pool(), cfg.analytics.min_word_len).await? {
        info!("rebuilt group word statistics from archived messages");
    }

    // Build HTTP/2-capable reqwest client for Telegram (with optional HTTP/HTTPS/SOCKS5 proxy).
    // Shared between the throttled Bot and Bot API 10.x calls via `StyledBot` / `BotApi10Ext`.
    if let Some(proxy_url) = cfg.telegram.proxy_url.as_deref() {
        info!(proxy = %redact_proxy_url(proxy_url), "configuring proxy for Telegram Bot API");
    }
    let tg_client =
        slovobot_pro::bot::telegram::build_telegram_http_client(cfg.telegram.proxy_url.as_deref())?;
    let telegram_http = tg_client.clone();
    let mut raw_bot = Bot::with_client(cfg.telegram.token.clone(), tg_client);
    if let Some(api_url) = cfg.telegram.api_url.as_deref() {
        let parsed = url::Url::parse(api_url).context("invalid TELEGRAM_API_URL")?;
        info!(api_url = %redact_proxy_url(api_url), "configuring custom Telegram Bot API URL");
        raw_bot = raw_bot.set_api_url(parsed);
    }
    let tg_raw = tg_raw::TgRaw::new(
        telegram_http,
        raw_bot.api_url().as_str(),
        cfg.telegram.token.clone(),
        slovobot_pro::bot::metrics_raw_observer(Arc::clone(&metrics)),
    );
    cfg.telegram.buttons.validate_and_warn();
    let button_policy = Arc::new(slovobot_pro::bot::button_policy::SlovobotButtonPolicy::new(
        cfg.telegram.buttons.clone(),
    ));
    let styled_bot = tg_raw::StyledBot::new(raw_bot, tg_raw, button_policy);
    // teloxide's default `messages_per_min_channel_or_supergroup` is 10, half of Telegram's
    // actual 20/min supergroup limit; 19 leaves a margin of one message per minute.
    let bot: AppBot = styled_bot.throttle(ThrottleLimits {
        messages_per_min_channel_or_supergroup: 19,
        ..ThrottleLimits::default()
    });

    // General HTTP client for anekdot.ru and Twemoji PNG fetching (direct by default; respects standard HTTPS_PROXY/NO_PROXY)
    #[cfg(any(feature = "renderer", feature = "fun"))]
    let http = reqwest::Client::builder()
        .tcp_nodelay(true)
        .connect_timeout(Duration::from_secs(5))
        .pool_idle_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(8)
        .build()
        .context("failed to build HTTP client")?;

    // Dedicated LLM client with redirects disabled so Bearer credentials are never forwarded
    #[cfg(feature = "fun")]
    let llm_http = build_llm_http_client(&cfg.llm)?;

    let me = bot
        .get_me()
        .await
        .inspect_err(|err| metrics.record_telegram_error(err))
        .context("failed to authenticate Telegram bot via getMe")?;
    let bot_username = me.username.clone().unwrap_or_default();
    let bot_user_id = me.id.0 as i64;
    info!(bot_username = %bot_username, bot_user_id, "authenticated with Telegram Bot API");

    // Bot API 10.5 startup capability diagnostics (`BotFullInfo`)
    {
        use tg_raw::BotApi10Ext as _;
        match bot.get_me_full_info().timeout(Duration::from_secs(5)).await {
            Ok(full) => {
                metrics.record_bot_capabilities(&full);
                info!(
                    can_read_all_group_messages = full.can_read_all_group_messages,
                    supports_inline_queries = full.supports_inline_queries,
                    supports_guest_queries = full.supports_guest_queries,
                    has_main_web_app = full.has_main_web_app,
                    "loaded BotFullInfo capabilities"
                );
                if !full.can_read_all_group_messages {
                    warn!(
                        "BotFullInfo reports can_read_all_group_messages=false (Group Privacy enabled in @BotFather); group analytics and profanity tracking may miss non-command messages unless bot is admin"
                    );
                }
            }
            Err(err) => {
                warn!(error = %err.request_error, "getMe BotFullInfo probe failed (continuing)");
            }
        }
    }

    register_bot_commands(&bot, &metrics, modules::llm_configured(&cfg.llm)).await;

    #[cfg(feature = "renderer")]
    let assets = AssetCache::new(
        cfg.storage.cache_dir.clone(),
        cfg.storage.twemoji_base_url.clone(),
        http.clone(),
    )
    .with_metrics(&metrics);
    #[cfg(feature = "renderer")]
    if let Err(err) = assets.ensure_dirs() {
        warn!(error = %err, "failed creating cache directories (continuing)");
    }

    let active_nofuck = Arc::new(DashSet::new());
    #[cfg(feature = "challenges")]
    match nofuck::load_active_participants(db.pool()).await {
        Ok(pairs) => {
            let count = pairs.len();
            for pair in pairs {
                active_nofuck.insert(pair);
            }
            info!(
                active_nofuck_participants = count,
                "seeded active nofuck challenge cache"
            );
        }
        Err(err) => {
            warn!(error = %err, "failed seeding active nofuck challenge cache");
        }
    }

    let command_tasks = TaskTracker::new();
    let tasks = TaskTracker::new();
    let shutdown = CancellationToken::new();

    // Fail fast on startup if embedded profanity rules TOML fails to compile.
    #[cfg(feature = "challenges")]
    slovobot_pro::features::profanity::warmup();

    #[cfg(feature = "stats")]
    {
        let bf_pool = db.pool().clone();
        let bf_min_len = cfg.analytics.min_word_len;
        let bf_cancel = shutdown.clone();
        tasks.spawn(async move {
            if let Err(err) = slovobot_pro::db::profanity::run_profanity_backfill_once(
                &bf_pool,
                bf_min_len,
                Some(bf_cancel),
            )
            .await
            {
                warn!(error = %err, "background profanity backfill failed");
            }
        });
    }

    // Lightweight Tokio scheduler saturation probe (250ms tick lag histogram).
    {
        let lag_metrics = Arc::clone(&metrics);
        let lag_cancel = shutdown.clone();
        tasks.spawn(async move {
            const TICK_PERIOD: Duration = Duration::from_millis(250);
            let mut interval = tokio::time::interval(TICK_PERIOD);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Consume initial immediate tick.
            interval.tick().await;
            let mut last_tick = std::time::Instant::now();
            loop {
                tokio::select! {
                    _ = lag_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        let now = std::time::Instant::now();
                        let elapsed = now.saturating_duration_since(last_tick);
                        last_tick = now;
                        let lag_ms = elapsed.saturating_sub(TICK_PERIOD).as_millis() as u64;
                        lag_metrics.record_runtime_tick_lag_ms(lag_ms);
                    }
                }
            }
        });
    }

    // Periodic maintenance GC (runs once at startup, then every 24h until shutdown)
    #[cfg(feature = "renderer")]
    let gc_assets = assets.clone();
    let gc_pool = db.pool().clone();
    let gc_cancel = shutdown.clone();
    let cleanup_bot = bot.clone();
    let cleanup_metrics = Arc::clone(&metrics);
    let cleanup_pool = db.pool().clone();
    let cleanup_cancel = shutdown.clone();
    tasks.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = cleanup_cancel.cancelled() => break,
                _ = interval.tick() => {
                    match slovobot_pro::bot::telegram::delete_event_notices(&cleanup_bot, &cleanup_metrics, &cleanup_pool, None).await {
                        Ok(_) => cleanup_metrics.record_job_success(slovobot_pro::observability::ScheduledJob::Cleanup),
                        Err(error) => {
                            warn!(error_kind = error.kind_str(), "could not process pending bot notice deletions");
                        }
                    }
                }
            }
        }
    });
    tasks.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(24 * 3600));
        loop {
            tokio::select! {
                _ = gc_cancel.cancelled() => break,
                _ = interval.tick() => {
                    #[cfg(feature = "renderer")]
                    gc_assets.prune_stale_disk_files(Duration::from_secs(30 * 86_400)).await;
                    #[cfg(feature = "fun")]
                    match media_pool::prune_old_sent_media(&gc_pool, 14).await {
                        Ok(n) if n > 0 => debug!(pruned_rows = n, "pruned expired bot_sent_media rows"),
                        Ok(_) => {}
                        Err(err) => warn!(error = %err, "failed pruning old bot_sent_media rows"),
                    }
                    #[cfg(feature = "quotes")]
                    match slovobot_pro::db::quotes::prune_expired_quote_contexts(&gc_pool).await {
                        Ok(n) if n > 0 => debug!(pruned_rows = n, "pruned expired quote_sticker_contexts rows"),
                        Ok(_) => {}
                        Err(err) => warn!(error = %err, "failed pruning expired quote_sticker_contexts rows"),
                    }
                    #[cfg(feature = "stats")]
                    match archive::prune_expired_daily_profanity_stats(&gc_pool).await {
                        Ok(n) if n > 0 => debug!(pruned_rows = n, "pruned expired user_chat_daily_stats rows"),
                        Ok(_) => {}
                        Err(err) => warn!(error = %err, "failed pruning expired user_chat_daily_stats rows"),
                    }
                    match slovobot_pro::db::llm_cost::prune_old_quota_and_cost_rows(&gc_pool).await {
                        Ok((q, m)) if q > 0 || m > 0 => {
                            debug!(pruned_quota = q, pruned_monthly_cost = m, "pruned expired AI quota/cost rows");
                        }
                        Ok(_) => {}
                        Err(err) => warn!(error = %err, "failed pruning expired AI quota/cost rows"),
                    }
                    let today_utc = chrono::Utc::now().date_naive();
                    for offset in 1..=3 {
                        let day = today_utc - chrono::Duration::days(offset);
                        if let Err(err) = slovobot_pro::db::llm_cost::refresh_bot_kpi_daily(&gc_pool, day).await {
                            warn!(day = %day, error = %err, "failed refreshing nightly bot_kpi_daily snapshot");
                        }
                    }
                }
            }
        }
    });

    if cfg.storage.message_text_retention_days > 0 {
        let retention_days = cfg.storage.message_text_retention_days;
        let retention_pool = db.pool().clone();
        let retention_cancel = shutdown.clone();
        tasks.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(6 * 3600));
            loop {
                tokio::select! {
                    _ = retention_cancel.cancelled() => break,
                    _ = interval.tick() => {
                        match archive::redact_expired_message_texts_until(&retention_pool, retention_days, Some(&retention_cancel)).await {
                            Ok(n) if n > 0 => info!(redacted_rows = n, retention_days, "redacted expired archived message texts"),
                            Ok(_) => {}
                            Err(err) => warn!(error = %err, retention_days, "failed redacting expired archived message texts"),
                        }
                    }
                }
            }
        });
    }

    // Zero-overhead polling health recovery probe: stays completely idle while polling is healthy,
    // and only calls `getMe` every 10s after a polling error so a quiet bot recovers `/readyz`
    // automatically when Telegram comes back even with zero incoming messages.
    let probe_bot = bot.clone();
    let probe_metrics = Arc::clone(&metrics);
    let probe_cancel = shutdown.clone();
    tasks.spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(10));
        loop {
            tokio::select! {
                _ = probe_cancel.cancelled() => break,
                _ = interval.tick() => {
                    if probe_metrics.poll_error_streak() > 0
                        && !probe_metrics.has_poll_conflict()
                        && probe_bot.get_me().await.is_ok()
                    {
                        probe_metrics.record_poll_probe_ok();
                    }
                }
            }
        }
    });

    #[cfg(feature = "fun")]
    let llm_cooldowns = SyncCache::builder()
        .max_capacity(10_000)
        .time_to_live(Duration::from_secs(cfg.llm.user_cooldown_secs.max(1)))
        .build();
    let ai_cost = Arc::new(
        slovobot_pro::db::llm_cost::LlmCostTracker::load(db.pool(), cfg.llm.daily_budget_usd).await,
    );
    let command_cooldowns = slovobot_pro::bot::cooldowns::CommandCooldowns::new(&cfg.cooldowns);
    let known_chats = SyncCache::builder()
        .max_capacity(2_000)
        .time_to_live(Duration::from_secs(1800))
        .build();
    let known_users = SyncCache::builder()
        .max_capacity(20_000)
        .time_to_live(Duration::from_secs(1800))
        .build();
    let rep_triggers = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(600))
        .build();
    let chat_cooldowns = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(600))
        .build();
    let rating_enabled = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(600))
        .build();
    let gif_enabled = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(600))
        .build();
    let archive_texts = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(600))
        .build();
    let toxic_holders = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(300))
        .build();
    let chat_ranks = SyncCache::builder()
        .max_capacity(1_000)
        .time_to_live(Duration::from_secs(120))
        .build();
    let chat_ranks_table = SyncCache::builder()
        .max_capacity(4)
        .time_to_live(Duration::from_secs(120))
        .build();
    #[cfg(feature = "quotes")]
    let pending_pack_creations = SyncCache::builder()
        .max_capacity(64)
        .time_to_live(Duration::from_secs(900))
        .build();
    #[cfg(feature = "quotes")]
    let pending_pack_imports = SyncCache::builder()
        .max_capacity(32)
        .time_to_live(Duration::from_secs(900))
        .build();
    let outbound = OutboundSender::new(Arc::clone(&metrics), shutdown.clone());

    let state = AppState {
        cfg: Arc::clone(&cfg),
        db,
        #[cfg(any(feature = "renderer", feature = "fun"))]
        http,
        #[cfg(feature = "fun")]
        llm_http,
        #[cfg(feature = "renderer")]
        renderer: QuoteRenderer::new(cfg.quotes.max_render_workers),
        #[cfg(feature = "renderer")]
        assets,
        metrics: Arc::clone(&metrics),
        outbound,
        bot_username: Arc::new(bot_username),
        bot_user_id,
        #[cfg(feature = "fun")]
        anekdot_base_url: cfg
            .storage
            .anekdot_base_url
            .clone()
            .unwrap_or_else(|| ANEKDOT_BASE_URL.to_owned())
            .into(),
        #[cfg(feature = "fun")]
        anek_searches: anek_search_cache(),
        #[cfg(feature = "fun")]
        llm_cooldowns,
        ai_cost,
        command_cooldowns,
        #[cfg(feature = "quotes")]
        dm_forward_batches: Arc::new(DashMap::new()),
        command_tasks: command_tasks.clone(),
        tasks: tasks.clone(),
        shutdown: shutdown.clone(),
        active_nofuck,
        #[cfg(feature = "daily")]
        daily_rolls_in_progress: Arc::new(DashSet::new()),
        #[cfg(feature = "daily")]
        daily_suspense_delay: Duration::from_millis(1500),
        help_debounce: SyncCache::builder()
            .max_capacity(1_000)
            .time_to_live(Duration::from_secs(5))
            .build(),
        active_help_hubs: Arc::new(DashMap::new()),
        pending_audits: Arc::new(dm_settings::PendingAuditState::new()),
        auto_cleanup_secs: SyncCache::new(1_000),
        chat_modules: SyncCache::new(2_000),
        delete_trigger_commands: SyncCache::new(2_000),
        synced_chat_commands: SyncCache::new(2_000),
        syncing_chat_commands: Arc::new(DashSet::new()),
        admin_status_cache: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(
                cfg.telegram.admin_cache_ttl_secs.max(1),
            ))
            .support_invalidation_closures()
            .build(),
        #[cfg(feature = "daily")]
        daystats_debounce: SyncCache::builder()
            .max_capacity(1_000)
            .time_to_live(Duration::from_secs(5))
            .build(),
        pending_bot_memberships: Arc::new(DashMap::new()),
        known_chats,
        known_users,
        rep_triggers,
        custom_emoji_aliases: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(24 * 3600))
            .build(),
        chat_cooldowns,
        rating_enabled,
        gif_enabled,
        archive_texts,
        gif_cleanup: Default::default(),
        toxic_holders,
        chat_ranks,
        chat_ranks_table,
        pack_locks: Arc::new(DashMap::new()),
        #[cfg(feature = "quotes")]
        pending_pack_creations,
        #[cfg(feature = "quotes")]
        pending_pack_imports,
        share_snapshots: SyncCache::builder()
            .max_capacity(4_096)
            .time_to_live(slovobot_pro::bot::telegram::SHARE_SNAPSHOT_TTL)
            .build(),
        command_authors: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(30 * 60))
            .build(),
        bot_message_owners: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(24 * 3600))
            .build(),
        bot_message_triggers: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(24 * 3600))
            .build(),
        bot_reply_groups: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(24 * 3600))
            .build(),
        last_user_bot_msg: SyncCache::builder()
            .max_capacity(10_000)
            .time_to_live(Duration::from_secs(2 * 3600))
            .build(),
        aggregated_slots: Arc::new(DashMap::new()),
        openai_oauth: cfg
            .summary
            .enabled
            .then(|| cfg.summary.openai_oauth_file.clone())
            .flatten()
            .map(|path| {
                Arc::new(slovobot_pro::features::ai_summary::OpenAiOAuthStore::new(
                    path,
                    cfg.summary.openai_proxy.as_deref(),
                ))
            }),
    };
    let bot_for_shutdown = bot.clone();
    let state_for_shutdown = state.clone();
    {
        let snapshot_state = state.clone();
        metrics.set_runtime_probe(Arc::new(move || snapshot_state.runtime_snapshot()));
    }
    slovobot_pro::bot::schedulers::spawn_background_schedulers(
        bot.clone(),
        state.clone(),
        shutdown.clone(),
    );
    {
        let sync_bot = bot.clone();
        let sync_state = state.clone();
        let sync_shutdown = shutdown.clone();
        state.tasks.spawn(async move {
            type StartupChatModulesRow = (i64, bool, bool, bool, bool, bool, bool, bool);
            let rows: Result<Vec<(i64, modules::ChatModules)>, _> = sqlx::query_as(
                "SELECT chat_id, module_stats, module_reputation, module_quotes, module_daily, \
                        module_challenges, module_fun, module_miniapp \
                 FROM chats \
                 WHERE chat_type IN ('group', 'supergroup') \
                   AND bot_status NOT IN ('left', 'kicked') \
                 ORDER BY updated_at DESC \
                 LIMIT 200",
            )
            .fetch_all(sync_state.db.pool())
            .await
            .map(|list: Vec<StartupChatModulesRow>| {
                list.into_iter()
                    .map(|(cid, s, r, q, d, c, f, m)| {
                        (
                            cid,
                            modules::ChatModules {
                                stats: s,
                                reputation: r,
                                quotes: q,
                                daily: d,
                                challenges: c,
                                fun: f,
                                miniapp: m,
                            },
                        )
                    })
                    .collect()
            });
            let chats = match rows {
                Ok(chats) => chats,
                Err(err) => {
                    warn!(error = %err, "startup chat command sync failed loading active chats");
                    return;
                }
            };
            for (chat_id, mods) in chats {
                if sync_shutdown.is_cancelled() {
                    break;
                }
                if let Err(err) =
                    modules::sync_chat_commands(&sync_bot, &sync_state, ChatId(chat_id), mods).await
                {
                    warn!(
                        chat_id,
                        error_kind = err.kind_str(),
                        "startup chat command sync failed"
                    );
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {}
                    _ = sync_shutdown.cancelled() => break,
                }
            }
        });
    }

    #[cfg(feature = "miniapp")]
    let (webhook_rx, webapp_server_task) = {
        let webhook_cfg = match (
            cfg.telegram.webhook_url.as_deref(),
            cfg.telegram.effective_webhook_secret(),
        ) {
            (Some(url), Some(secret)) => Some((url.to_owned(), secret)),
            _ => None,
        };
        let (wh_tx, wh_rx) = if let Some((url, secret)) = webhook_cfg {
            let (tx, rx) = tokio::sync::mpsc::channel(1024);
            (Some((secret.clone(), tx)), Some((url, secret, rx)))
        } else {
            (None, None)
        };
        let task = if cfg.webapp.enabled || wh_tx.is_some() {
            let bot_w = bot.clone();
            let state_w = state.clone();
            Some(tokio::spawn(async move {
                if let Err(err) =
                    slovobot_pro::webapp::run_webapp_server_with_webhook(bot_w, state_w, wh_tx)
                        .await
                {
                    warn!(error = %err, "webapp/webhook HTTP server exited");
                }
            }))
        } else {
            None
        };
        (wh_rx, task)
    };

    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(handle_message))
        .branch(Update::filter_edited_message().endpoint(handle_edited_message))
        .branch(Update::filter_message_reaction_updated().endpoint(handle_message_reaction))
        .branch(Update::filter_my_chat_member().endpoint(handle_my_chat_member))
        .branch(Update::filter_callback_query().endpoint(handle_callback_query))
        .branch(Update::filter_inline_query().endpoint(handle_inline_query))
        .branch(
            dptree::filter(|u: Update| matches!(u.kind, teloxide::types::UpdateKind::Error(_)))
                .endpoint(slovobot_pro::bot::inline::handle_guest_or_unknown_update),
        );
    let handler = if cfg.telegram.gif_batch_cleanup_secs > 0 {
        handler.branch(
            Update::filter_message_reaction_count_updated().endpoint(handle_message_reaction_count),
        )
    } else {
        handler
    };

    let mut dispatcher = Dispatcher::builder(bot.clone(), handler)
        .dependencies(dptree::deps![state])
        .build();
    let shutdown_metrics = Arc::clone(&metrics);
    metrics.set_ready(true);
    let notification_bot = bot_for_shutdown.clone();
    let notification_state = state_for_shutdown.clone();
    tasks.spawn(async move {
        loop {
            match releases::announce_releases(&notification_bot, &notification_state).await {
                Ok(false) => break,
                Ok(true) => {}
                Err(error) => warn!(error = %error, "could not process release notifications"),
            }
            tokio::select! {
                _ = notification_state.shutdown.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
            }
        }
    });
    let shutdown_for_drain = shutdown.clone();
    let polling_metrics = Arc::clone(&metrics);
    let gif_cleanup = state_for_shutdown.gif_cleanup.clone();

    #[cfg(feature = "miniapp")]
    let dispatch_result: Result<(), teloxide::RequestError> = if let Some((
        webhook_url,
        webhook_secret,
        rx,
    )) = webhook_rx
    {
        use teloxide::payloads::SetWebhookSetters;
        use teloxide::types::AllowedUpdate;
        let parsed_url = url::Url::parse(&webhook_url).context("invalid TELEGRAM_WEBHOOK_URL")?;
        let allowed = vec![
            AllowedUpdate::Message,
            AllowedUpdate::EditedMessage,
            AllowedUpdate::CallbackQuery,
            AllowedUpdate::InlineQuery,
            AllowedUpdate::MyChatMember,
            AllowedUpdate::MessageReaction,
            AllowedUpdate::MessageReactionCount,
        ];
        bot.set_webhook(parsed_url)
            .secret_token(webhook_secret)
            .allowed_updates(allowed)
            .await
            .context("failed to register Telegram webhook")?;
        info!(webhook_url = %webhook_url, "starting slovobot-pro webhook dispatcher");

        let (stop_token, stop_flag) = teloxide::stop::mk_stop_token();
        let stop_token_for_sig = stop_token.clone();
        let shutdown_task = tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            shutdown_metrics.mark_shutting_down();
            info!(
                "shutdown signal received; draining Telegram webhook dispatcher, outbound queue, tasks, and HTTP server"
            );
            stop_token_for_sig.stop();
        });
        let stream = webhook_update_stream(rx, stop_flag);
        fn stream_ref(
            state: &mut (WebhookStream, teloxide::stop::StopToken),
        ) -> &mut WebhookStream {
            &mut state.0
        }
        fn stop_ref(
            state: &mut (WebhookStream, teloxide::stop::StopToken),
        ) -> teloxide::stop::StopToken {
            state.1.clone()
        }
        let listener = teloxide::update_listeners::StatefulListener::new(
            (stream, stop_token),
            stream_ref,
            stop_ref,
        );
        let res = dispatcher
            .try_dispatch_with_listener(
                listener,
                Arc::new(|err: std::convert::Infallible| async move { match err {} }),
            )
            .await;
        shutdown_task.abort();
        res
    } else {
        match bot.get_webhook_info().await {
            Ok(webhook) if webhook.url.is_some() => {
                if let Err(err) = bot.delete_webhook().await {
                    metrics.record_telegram_error(&err);
                    warn!(error = %err, "failed to delete Telegram webhook");
                }
            }
            Ok(_) => {}
            Err(err) => {
                metrics.record_telegram_error(&err);
                warn!(error = %err, "failed to get Telegram webhook info");
            }
        }
        let mut listener = TolerantUpdateListener(
            Polling::builder(bot)
                .timeout(Duration::from_secs(10))
                .build(),
        );
        let stop_polling = listener.stop_token();
        let shutdown_task = tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            shutdown_metrics.mark_shutting_down();
            info!(
                "shutdown signal received; draining Telegram dispatcher, outbound queue, tasks, and HTTP server"
            );
            stop_polling.stop();
        });
        info!("starting slovobot-pro long-polling dispatcher");
        let res = dispatcher
            .try_dispatch_with_listener(
                listener,
                Arc::new(move |err: teloxide::RequestError| {
                    polling_metrics.record_telegram_error(&err);
                    if matches!(
                        err,
                        teloxide::RequestError::Api(
                            teloxide::ApiError::TerminatedByOtherGetUpdates
                        )
                    ) {
                        polling_metrics.record_poll_conflict();
                    } else {
                        polling_metrics.record_poll_error();
                    }
                    gif_cleanup.cancel_all();
                    async move { warn!(error = %err, "Telegram polling error") }
                }),
            )
            .await;
        shutdown_task.abort();
        res
    };

    #[cfg(not(feature = "miniapp"))]
    let dispatch_result = {
        match bot.get_webhook_info().await {
            Ok(webhook) if webhook.url.is_some() => {
                if let Err(err) = bot.delete_webhook().await {
                    metrics.record_telegram_error(&err);
                    warn!(error = %err, "failed to delete Telegram webhook");
                }
            }
            Ok(_) => {}
            Err(err) => {
                metrics.record_telegram_error(&err);
                warn!(error = %err, "failed to get Telegram webhook info");
            }
        }
        let mut listener = TolerantUpdateListener(
            Polling::builder(bot)
                .timeout(Duration::from_secs(10))
                .build(),
        );
        let stop_polling = listener.stop_token();
        let shutdown_task = tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            shutdown_metrics.mark_shutting_down();
            info!(
                "shutdown signal received; draining Telegram dispatcher, outbound queue, tasks, and HTTP server"
            );
            stop_polling.stop();
        });
        info!("starting slovobot-pro long-polling dispatcher");
        let res = dispatcher
            .try_dispatch_with_listener(
                listener,
                Arc::new(move |err: teloxide::RequestError| {
                    polling_metrics.record_telegram_error(&err);
                    if matches!(
                        err,
                        teloxide::RequestError::Api(
                            teloxide::ApiError::TerminatedByOtherGetUpdates
                        )
                    ) {
                        polling_metrics.record_poll_conflict();
                    } else {
                        polling_metrics.record_poll_error();
                    }
                    gif_cleanup.cancel_all();
                    async move { warn!(error = %err, "Telegram polling error") }
                }),
            )
            .await;
        shutdown_task.abort();
        res
    };
    metrics.mark_shutting_down();
    state_for_shutdown.gif_cleanup.cancel_all();
    if let Err(err) = &dispatch_result {
        metrics.record_telegram_error(err);
    }
    #[cfg(feature = "miniapp")]
    if let Some(handle) = webapp_server_task {
        let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
    }

    // 1. Flush pending DM forwarded quote batches and let in-flight offloaded commands finish
    //    producing outbound replies BEFORE draining the outbound queue and cancelling timers.
    //    Total bounded shutdown budget: 6 + 10 + 12 + 4 + 2 + 2 + 4 = 40s (<= 50s stop_grace_period).
    #[cfg(feature = "quotes")]
    let _ = tokio::time::timeout(
        Duration::from_secs(6),
        flush_all_dm_batches(&bot_for_shutdown, &state_for_shutdown),
    )
    .await;
    let _ = tokio::time::timeout(
        Duration::from_secs(3),
        dm_settings::flush_all_audit_notices(&bot_for_shutdown, &state_for_shutdown),
    )
    .await;
    command_tasks.close();
    if tokio::time::timeout(Duration::from_secs(10), command_tasks.wait())
        .await
        .is_err()
    {
        warn!("timed out waiting for offloaded command tasks to finish during shutdown");
    }
    if tokio::time::timeout(Duration::from_secs(12), state_for_shutdown.outbound.drain())
        .await
        .is_err()
    {
        warn!("timed out waiting for outbound message queue to drain during shutdown");
    }
    // 2. Now cancel shutdown so long-lived timers (auto-delete, GIF cleanup, release announcer,
    //    retention sweeper, poll probe) exit promptly before closing the PostgreSQL pool.
    shutdown_for_drain.cancel();
    tasks.close();
    if tokio::time::timeout(Duration::from_secs(4), tasks.wait())
        .await
        .is_err()
    {
        warn!("timed out waiting for background timer tasks to finish during shutdown");
    }

    if let Some(handle) = otel_handle {
        handle.shutdown(Duration::from_secs(2)).await;
    }

    let _ = http_shutdown_tx.send(true);
    if let Some(task) = http_server_task {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(4), db_pool_for_shutdown.close()).await;

    info!("slovobot-pro shut down cleanly");
    dispatch_result.context("failed to initialize Telegram dispatcher")
}

#[cfg(feature = "miniapp")]
type WebhookUpdate = Result<teloxide::types::Update, std::convert::Infallible>;

#[cfg(feature = "miniapp")]
type WebhookStream = std::pin::Pin<Box<dyn futures_util::Stream<Item = WebhookUpdate> + Send>>;

#[cfg(feature = "miniapp")]
fn webhook_update_stream(
    rx: tokio::sync::mpsc::Receiver<WebhookUpdate>,
    stop_flag: teloxide::stop::StopFlag,
) -> WebhookStream {
    Box::pin(futures_util::stream::unfold(
        (rx, stop_flag),
        |(mut rx, mut stop_flag)| async move {
            if !rx.is_closed() {
                tokio::select! {
                    biased;
                    // Reject new deliveries without discarding updates already acknowledged.
                    _ = &mut stop_flag => rx.close(),
                    item = rx.recv() => return item.map(|update| (update, (rx, stop_flag))),
                }
            }
            rx.recv().await.map(|update| (update, (rx, stop_flag)))
        },
    ))
}

#[cfg(all(test, feature = "miniapp"))]
#[tokio::test]
async fn webhook_shutdown_drains_acknowledged_updates() {
    use futures_util::StreamExt as _;
    use teloxide::types::{Update, UpdateId, UpdateKind};

    let update = |id| {
        Ok(Update {
            id: UpdateId(id),
            kind: UpdateKind::Error(serde_json::Value::Null),
        })
    };
    let (tx, rx) = tokio::sync::mpsc::channel(3);
    tx.try_send(update(1)).unwrap();
    tx.try_send(update(2)).unwrap();

    let (stop, flag) = teloxide::stop::mk_stop_token();
    let mut stream = webhook_update_stream(rx, flag);
    stop.stop();

    assert_eq!(stream.next().await.unwrap().unwrap().id, UpdateId(1));
    assert!(matches!(
        tx.try_send(update(3)),
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_))
    ));
    assert_eq!(stream.next().await.unwrap().unwrap().id, UpdateId(2));
    assert!(stream.next().await.is_none());
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn register_bot_commands(bot: &AppBot, metrics: &Metrics, llm_configured: bool) {
    use tg_raw::BotApi10Ext as _;
    use tg_raw::payloads::SetMyCommandsExtSetters as _;

    let (group, admin, private) = modules::scoped_commands(llm_configured);
    for (scope, commands, is_group_scope) in [
        (BotCommandScope::AllGroupChats, group, true),
        (BotCommandScope::AllChatAdministrators, admin, true),
        (BotCommandScope::AllPrivateChats, private, false),
    ] {
        if let Err(err) = bot
            .set_my_commands_ext(modules::to_bot_commands_ext(commands, is_group_scope))
            .scope(scope)
            .send_with_ephemeral_fallback()
            .await
        {
            metrics.record_telegram_error(&err.request_error);
            warn!(error = %err.request_error, "failed registering scoped bot commands");
        }
    }
}

struct TolerantUpdateListener<L>(L);

impl<'a, L> teloxide::update_listeners::AsUpdateStream<'a> for TolerantUpdateListener<L>
where
    L: teloxide::update_listeners::UpdateListener + 'static,
    L::Err: Send,
{
    type StreamErr = L::Err;
    type Stream = futures_util::stream::Map<
        <L as teloxide::update_listeners::AsUpdateStream<'a>>::Stream,
        fn(Result<teloxide::types::Update, L::Err>) -> Result<teloxide::types::Update, L::Err>,
    >;

    fn as_stream(&'a mut self) -> Self::Stream {
        use futures_util::StreamExt as _;
        self.0
            .as_stream()
            .map(|res| res.map(tg_raw::recover_update))
    }
}

impl<L> UpdateListener for TolerantUpdateListener<L>
where
    L: UpdateListener + 'static,
    L::Err: Send,
{
    type Err = L::Err;

    fn stop_token(&mut self) -> teloxide::stop::StopToken {
        self.0.stop_token()
    }
}

fn redact_proxy_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("***");
                let _ = u.set_password(Some("***"));
            }
            u.to_string()
        }
        Err(_) => "<redacted-proxy>".to_owned(),
    }
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use std::ffi::OsString;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn parse_cli_args_accepts_known_switches_and_rejects_typos() {
        assert_eq!(parse_cli_args(os(&[])).unwrap(), CliAction::RunBot);
        assert_eq!(
            parse_cli_args(os(&["--version"])).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_cli_args(os(&["--healthcheck"])).unwrap(),
            CliAction::Healthcheck
        );
        assert_eq!(
            parse_cli_args(os(&["--regenerate-summaries=2026-12-19"])).unwrap(),
            CliAction::RegenerateSummaries {
                target_date: chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
                chat_id: None,
            }
        );
        assert_eq!(
            parse_cli_args(os(&[
                "--regenerate-summaries",
                "2026-12-19",
                "--chat-id=-10012345"
            ]))
            .unwrap(),
            CliAction::RegenerateSummaries {
                target_date: chrono::NaiveDate::from_ymd_opt(2026, 12, 19).unwrap(),
                chat_id: Some(-10_012_345),
            }
        );

        // Fail-closed on typos, unknown flags, standalone --chat-id, and conflicting switches.
        assert!(parse_cli_args(os(&["--regenerate-summary=2026-12-19"])).is_err());
        assert!(parse_cli_args(os(&["--unknown-flag"])).is_err());
        assert!(parse_cli_args(os(&["--chat-id=-10012345"])).is_err());
        assert!(
            parse_cli_args(os(&["--healthcheck", "--regenerate-summaries=2026-12-19"])).is_err()
        );
        assert!(parse_cli_args(os(&["--regenerate-summaries=not-a-date"])).is_err());
    }
}
