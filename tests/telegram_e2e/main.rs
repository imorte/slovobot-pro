#[path = "../common/anek_mock.rs"]
pub(crate) mod anek_mock;
#[path = "../common/telegram_mock.rs"]
pub(crate) mod telegram_mock;

pub(crate) use std::sync::Arc;
pub(crate) use std::sync::atomic::Ordering;
pub(crate) use std::time::Duration;

pub(crate) use chrono::Utc;
pub(crate) use moka::sync::Cache;
pub(crate) use reqwest::Method;
pub(crate) use serde_json::{Value, json};
pub(crate) use sqlx::{PgPool, postgres::PgPoolOptions};
pub(crate) use teloxide::adaptors::throttle::Limits;
pub(crate) use teloxide::prelude::*;
pub(crate) use teloxide::types::MessageId;
pub(crate) use tokio::net::{TcpListener, TcpStream};
pub(crate) use tokio::sync::watch;

pub(crate) use slovobot_pro::bot::handlers::{
    handle_callback_query, handle_edited_message, handle_message, handle_message_reaction,
    handle_message_reaction_count, handle_my_chat_member,
};
pub(crate) use slovobot_pro::bot::outbound::{OutboundJob, OutboundPriority};
pub(crate) use slovobot_pro::bot::telegram::{CollapseThresholds, EventNotice, send_event_notice};
pub(crate) use slovobot_pro::bot::{AppBot, AppState};
pub(crate) use slovobot_pro::config::AppConfig;
pub(crate) use slovobot_pro::db::Database;
pub(crate) use slovobot_pro::observability::{Metrics, run_http_server};
pub(crate) use slovobot_pro::render::{QuoteRenderer, assets::AssetCache};

pub(crate) use telegram_mock::{CapturedRequest, MockTelegram};

pub(crate) const BOT_ID: i64 = 880099;

pub(crate) struct TestContext {
    pub(crate) mock: MockTelegram,
    pub(crate) bot: AppBot,
    pub(crate) state: AppState,
}

impl TestContext {
    pub(crate) async fn new(chats: &[i64], users: &[i64]) -> Option<Self> {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("DATABASE_URL not set; skipping Telegram E2E test");
            return None;
        };
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect to test PostgreSQL");
        let db = Database::from_pool(pool);
        db.migrate().await.expect("run migrations");
        clean_rows(db.pool(), chats, users).await;

        let mock = MockTelegram::start().await;
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let raw_bot = Bot::with_client("test-token", http.clone()).set_api_url(mock.url());
        let metrics = Arc::new(Metrics::default());
        let tg_raw = tg_raw::TgRaw::new(
            http.clone(),
            raw_bot.api_url().as_str(),
            "test-token",
            slovobot_pro::bot::metrics_raw_observer(Arc::clone(&metrics)),
        );
        let button_policy = Arc::new(slovobot_pro::bot::button_policy::SlovobotButtonPolicy::new(
            tg_raw::ButtonTheme::default(),
        ));
        let bot = tg_raw::StyledBot::new(raw_bot, tg_raw, button_policy).throttle(Limits {
            messages_per_sec_chat: 100,
            messages_per_min_chat: 100,
            messages_per_min_channel_or_supergroup: 100,
            messages_per_sec_overall: 100,
        });

        let mut cfg = AppConfig::default();
        cfg.quotes.dm_forward_debounce_ms = 60_000;
        cfg.telegram.auto_cleanup_secs = 0;
        cfg.telegram.admin_cache_ttl_secs = 0;
        cfg.storage.gif_pool_scope = "chat".to_owned();
        cfg.storage.cache_dir = std::env::temp_dir().join(format!(
            "slovobot-test-{}-{}",
            std::process::id(),
            mock.url().port().unwrap()
        ));
        cfg.storage.twemoji_base_url = mock.url().join("twemoji").unwrap().to_string();

        let shutdown = tokio_util::sync::CancellationToken::new();
        let outbound = slovobot_pro::bot::outbound::OutboundSender::new(
            Arc::clone(&metrics),
            shutdown.clone(),
        );
        let command_cooldowns = slovobot_pro::bot::cooldowns::CommandCooldowns::new(&cfg.cooldowns);
        let state = AppState {
            assets: AssetCache::new(
                cfg.storage.cache_dir.clone(),
                cfg.storage.twemoji_base_url.clone(),
                http.clone(),
            )
            .with_metrics(&metrics),
            cfg: Arc::new(cfg),
            db,
            llm_http: http.clone(),
            http,
            renderer: QuoteRenderer::new(1),
            metrics,
            outbound,
            bot_username: Arc::new("e2etestbot".to_owned()),
            bot_user_id: BOT_ID,
            anekdot_base_url: mock.url().to_string().into(),
            anek_searches: slovobot_pro::features::jokes::anek_search_cache(),
            llm_cooldowns: Cache::new(100),
            ai_cost: Arc::new(slovobot_pro::db::llm_cost::LlmCostTracker::in_memory(0.0)),
            command_cooldowns,
            dm_forward_batches: Default::default(),
            command_tasks: Default::default(),
            tasks: Default::default(),
            shutdown,
            active_nofuck: Default::default(),
            daily_rolls_in_progress: Default::default(),
            daily_suspense_delay: std::time::Duration::ZERO,
            daystats_debounce: Cache::new(100),
            pending_bot_memberships: Default::default(),
            known_chats: Cache::new(100),
            known_users: Cache::new(100),
            rep_triggers: Cache::new(100),
            custom_emoji_aliases: Cache::new(100),
            chat_cooldowns: Cache::new(100),
            auto_cleanup_secs: Cache::new(100),
            chat_modules: Cache::new(100),
            delete_trigger_commands: Cache::new(100),
            synced_chat_commands: Cache::new(100),
            syncing_chat_commands: Default::default(),
            admin_status_cache: Cache::builder()
                .max_capacity(100)
                .support_invalidation_closures()
                .build(),
            help_debounce: Cache::new(100),
            active_help_hubs: Default::default(),
            pending_audits: Arc::new(slovobot_pro::bot::dm_settings::PendingAuditState::new()),
            rating_enabled: Cache::new(100),
            gif_enabled: Cache::new(100),
            archive_texts: Cache::new(100),
            gif_cleanup: Default::default(),
            toxic_holders: Cache::new(100),
            chat_ranks: Cache::new(100),
            chat_ranks_table: Cache::new(4),
            pack_locks: Default::default(),
            pending_pack_creations: Cache::new(100),
            pending_pack_imports: Cache::new(100),
            share_snapshots: Cache::new(100),
            command_authors: Cache::new(100),
            bot_message_owners: Cache::new(100),
            bot_message_triggers: Cache::new(100),
            bot_reply_groups: Cache::new(100),
            last_user_bot_msg: Cache::new(100),
            aggregated_slots: Default::default(),
            openai_oauth: None,
        };
        Some(Self { mock, bot, state })
    }

    pub(crate) fn pool(&self) -> &PgPool {
        self.state.db.pool()
    }

    pub(crate) async fn send(&self, raw: Value) -> Message {
        let msg = self.send_nowait(raw).await;
        self.drain_commands().await;
        msg
    }

    pub(crate) async fn send_nowait(&self, raw: Value) -> Message {
        let msg: Message = serde_json::from_value(raw).expect("deserialize Telegram message");
        handle_message(self.bot.clone(), msg.clone(), self.state.clone())
            .await
            .unwrap();
        msg
    }

    pub(crate) async fn edit(&self, raw: Value) -> Message {
        let msg: Message =
            serde_json::from_value(raw).expect("deserialize Telegram edited message");
        handle_edited_message(self.bot.clone(), msg.clone(), self.state.clone())
            .await
            .unwrap();
        self.state.outbound.drain().await;
        msg
    }

    pub(crate) async fn callback(&self, id: &str, from: i64, data: &str, panel: Value) {
        let query = serde_json::from_value(json!({
            "id": id, "from": user(from), "data": data, "message": panel, "chat_instance": "test"
        }))
        .expect("deserialize Telegram callback query");
        handle_callback_query(self.bot.clone(), query, self.state.clone())
            .await
            .unwrap();
        self.state.outbound.drain().await;
    }

    pub(crate) async fn drain(&self) {
        loop {
            self.drain_commands().await;
            self.state.tasks.close();
            tokio::time::timeout(Duration::from_secs(20), self.state.tasks.wait())
                .await
                .expect("background timer tasks finished");
            self.state.tasks.reopen();
            if self.state.command_tasks.is_empty()
                && self.state.tasks.is_empty()
                && self.state.outbound.active_workers() == 0
            {
                break;
            }
        }
    }

    pub(crate) async fn drain_commands(&self) {
        self.state.command_tasks.close();
        tokio::time::timeout(Duration::from_secs(20), self.state.command_tasks.wait())
            .await
            .expect("offloaded Telegram commands finished");
        self.state.command_tasks.reopen();
        self.state.outbound.drain().await;
    }

    pub(crate) async fn enable_all_modules(&self, chats: &[i64]) {
        for &chat_id in chats {
            sqlx::query(
                "INSERT INTO chats (chat_id, chat_type, title, module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp)
                 VALUES ($1, 'supergroup', 'Test Group', TRUE, TRUE, TRUE, TRUE, TRUE, TRUE, TRUE)
                 ON CONFLICT (chat_id) DO UPDATE SET
                     module_stats = TRUE,
                     module_reputation = TRUE,
                     module_quotes = TRUE,
                     module_daily = TRUE,
                     module_challenges = TRUE,
                     module_fun = TRUE,
                     module_miniapp = TRUE,
                     updated_at = NOW()",
            )
            .bind(chat_id)
            .execute(self.pool())
            .await
            .unwrap();
            self.state.chat_modules.invalidate(&chat_id);
        }
    }
}

pub(crate) async fn clean_rows(pool: &PgPool, chats: &[i64], users: &[i64]) {
    let mut tx = pool.begin().await.unwrap();
    for statement in [
        "DELETE FROM messages WHERE chat_id = ANY($1)",
        "DELETE FROM word_stats WHERE chat_id = ANY($1)",
        "DELETE FROM chat_word_stats WHERE chat_id = ANY($1)",
        "DELETE FROM user_chat_counters WHERE chat_id = ANY($1)",
        "DELETE FROM rep_balances WHERE chat_id = ANY($1)",
        "DELETE FROM rep_cooldowns WHERE chat_id = ANY($1)",
        "DELETE FROM rep_triggers WHERE chat_id = ANY($1)",
        "DELETE FROM rep_ledger WHERE chat_id = ANY($1)",
        "DELETE FROM rep_reaction_votes WHERE chat_id = ANY($1)",
        "DELETE FROM toxic_state WHERE chat_id = ANY($1)",
        "DELETE FROM toxic_user_stats WHERE chat_id = ANY($1)",
        "DELETE FROM toxic_events WHERE chat_id = ANY($1)",
        "DELETE FROM nofuck_challenges WHERE chat_id = ANY($1)",
        "DELETE FROM sticker_packs WHERE chat_id = ANY($1)",
        "DELETE FROM sticker_usage WHERE chat_id = ANY($1)",
        "DELETE FROM bot_sent_media WHERE chat_id = ANY($1)",
        "DELETE FROM chats WHERE chat_id = ANY($1)",
        "DELETE FROM quote_settings WHERE scope_id = ANY($1)",
        "DELETE FROM media_pool WHERE source_chat_id = ANY($1)",
    ] {
        sqlx::query(statement)
            .bind(chats)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    for statement in ["DELETE FROM users WHERE user_id = ANY($1)"] {
        sqlx::query(statement)
            .bind(users)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

pub(crate) fn user(id: i64) -> Value {
    if id == BOT_ID {
        json!({"id": id, "is_bot": true, "first_name": "Quote bot", "username": "e2etestbot"})
    } else {
        json!({"id": id, "is_bot": false, "first_name": format!("Tester {id}")})
    }
}

pub(crate) fn chat(id: i64) -> Value {
    if id < 0 {
        json!({"id": id, "type": "supergroup", "title": "Telegram E2E"})
    } else {
        json!({"id": id, "type": "private", "first_name": "Tester"})
    }
}

pub(crate) fn message_with_markup(
    chat_id: i64,
    id: i32,
    from: i64,
    text: &str,
    reply_markup: Value,
) -> Value {
    let mut msg = message(chat_id, id, from, text);
    msg["reply_markup"] = reply_markup;
    msg
}

pub(crate) fn message(chat_id: i64, id: i32, from: i64, text: &str) -> Value {
    json!({
        "message_id": id, "date": 1_767_225_600, "chat": chat(chat_id),
        "from": user(from), "text": text,
    })
}

pub(crate) fn reply(mut request: Value, target: Value) -> Value {
    request["reply_to_message"] = target;
    request
}

pub(crate) fn member(id: i64, status: &str) -> Value {
    match status {
        "member" | "left" => json!({"status": status, "user": user(id)}),
        "kicked" => json!({"status": status, "user": user(id), "until_date": 0}),
        "administrator" => json!({
            "status": status, "user": user(id), "is_anonymous": false, "can_be_edited": true,
            "can_manage_chat": true, "can_change_info": true, "can_delete_messages": true,
            "can_manage_video_chats": false, "can_invite_users": true, "can_restrict_members": true,
            "can_promote_members": false
        }),
        _ => panic!("unsupported fixture membership {status}"),
    }
}

pub(crate) fn only_request(mock: &MockTelegram, method: &str) -> CapturedRequest {
    let [request]: [CapturedRequest; 1] = mock.requests(method).try_into().unwrap();
    request
}

pub(crate) fn assert_membership_lookup(mock: &MockTelegram, chat_id: i64, user_id: i64) {
    let request = only_request(mock, "getChatMember");
    assert_eq!(request.fields["chat_id"], chat_id);
    assert_eq!(request.fields["user_id"], user_id);
}

pub(crate) async fn chat_settings(pool: &PgPool, chat_id: i64) -> (bool, bool, bool, bool, bool) {
    sqlx::query_as(
        "SELECT rating_enabled, gif_enabled, custom_rep_triggers, include_reply, include_media \
         FROM chats JOIN quote_settings ON chat_id = scope_id WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

mod admin_privacy;
mod fun_observability;
mod miniapp_summary;
mod quotes_packs;
mod reputation_challenges;
mod stats_daily;

pub(crate) use admin_privacy::{album_photo, cleanup_ttl, is_webp, sent_quote_sticker};
pub(crate) use quotes_packs::sticker;
pub(crate) use reputation_challenges::bot_animation;
