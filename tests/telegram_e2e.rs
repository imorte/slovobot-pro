#[path = "common/anek_mock.rs"]
mod anek_mock;
#[path = "common/telegram_mock.rs"]
mod telegram_mock;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::Utc;
use moka::sync::Cache;
use reqwest::Method;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use teloxide::adaptors::throttle::Limits;
use teloxide::prelude::*;
use teloxide::types::MessageId;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use slovobot_pro::bot::handlers::{
    handle_callback_query, handle_edited_message, handle_message, handle_message_reaction,
    handle_message_reaction_count, handle_my_chat_member,
};
use slovobot_pro::bot::outbound::{OutboundJob, OutboundPriority};
use slovobot_pro::bot::telegram::{CollapseThresholds, EventNotice, send_event_notice};
use slovobot_pro::bot::{AppBot, AppState};
use slovobot_pro::config::AppConfig;
use slovobot_pro::db::Database;
use slovobot_pro::observability::{Metrics, run_http_server};
use slovobot_pro::render::{QuoteRenderer, assets::AssetCache};

use telegram_mock::{CapturedRequest, MockTelegram};

const BOT_ID: i64 = 880099;

struct TestContext {
    mock: MockTelegram,
    bot: AppBot,
    state: AppState,
}

impl TestContext {
    async fn new(chats: &[i64], users: &[i64]) -> Option<Self> {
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

    fn pool(&self) -> &PgPool {
        self.state.db.pool()
    }

    async fn send(&self, raw: Value) -> Message {
        let msg = self.send_nowait(raw).await;
        self.drain_commands().await;
        msg
    }

    async fn send_nowait(&self, raw: Value) -> Message {
        let msg: Message = serde_json::from_value(raw).expect("deserialize Telegram message");
        handle_message(self.bot.clone(), msg.clone(), self.state.clone())
            .await
            .unwrap();
        msg
    }

    async fn edit(&self, raw: Value) -> Message {
        let msg: Message =
            serde_json::from_value(raw).expect("deserialize Telegram edited message");
        handle_edited_message(self.bot.clone(), msg.clone(), self.state.clone())
            .await
            .unwrap();
        self.state.outbound.drain().await;
        msg
    }

    async fn callback(&self, id: &str, from: i64, data: &str, panel: Value) {
        let query = serde_json::from_value(json!({
            "id": id, "from": user(from), "data": data, "message": panel, "chat_instance": "test"
        }))
        .expect("deserialize Telegram callback query");
        handle_callback_query(self.bot.clone(), query, self.state.clone())
            .await
            .unwrap();
        self.state.outbound.drain().await;
    }

    async fn drain(&self) {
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

    async fn drain_commands(&self) {
        self.state.command_tasks.close();
        tokio::time::timeout(Duration::from_secs(20), self.state.command_tasks.wait())
            .await
            .expect("offloaded Telegram commands finished");
        self.state.command_tasks.reopen();
        self.state.outbound.drain().await;
    }

    async fn enable_all_modules(&self, chats: &[i64]) {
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

async fn clean_rows(pool: &PgPool, chats: &[i64], users: &[i64]) {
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

fn user(id: i64) -> Value {
    if id == BOT_ID {
        json!({"id": id, "is_bot": true, "first_name": "Quote bot", "username": "e2etestbot"})
    } else {
        json!({"id": id, "is_bot": false, "first_name": format!("Tester {id}")})
    }
}

fn chat(id: i64) -> Value {
    if id < 0 {
        json!({"id": id, "type": "supergroup", "title": "Telegram E2E"})
    } else {
        json!({"id": id, "type": "private", "first_name": "Tester"})
    }
}

fn message_with_markup(chat_id: i64, id: i32, from: i64, text: &str, reply_markup: Value) -> Value {
    let mut msg = message(chat_id, id, from, text);
    msg["reply_markup"] = reply_markup;
    msg
}

fn message(chat_id: i64, id: i32, from: i64, text: &str) -> Value {
    json!({
        "message_id": id, "date": 1_767_225_600, "chat": chat(chat_id),
        "from": user(from), "text": text,
    })
}

fn reply(mut request: Value, target: Value) -> Value {
    request["reply_to_message"] = target;
    request
}

fn member(id: i64, status: &str) -> Value {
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

fn only_request(mock: &MockTelegram, method: &str) -> CapturedRequest {
    let [request]: [CapturedRequest; 1] = mock.requests(method).try_into().unwrap();
    request
}

fn assert_membership_lookup(mock: &MockTelegram, chat_id: i64, user_id: i64) {
    let request = only_request(mock, "getChatMember");
    assert_eq!(request.fields["chat_id"], chat_id);
    assert_eq!(request.fields["user_id"], user_id);
}

async fn chat_settings(pool: &PgPool, chat_id: i64) -> (bool, bool, bool, bool, bool) {
    sqlx::query_as(
        "SELECT rating_enabled, gif_enabled, custom_rep_triggers, include_reply, include_media \
         FROM chats JOIN quote_settings ON chat_id = scope_id WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn anek_dispatches_periods_rotates_search_and_reports_empty_results() {
    const USER: i64 = 880073;
    const ARCHIVE: &str =
        r#"<div class="topicbox" data-id="550010"><div class="text">Анекдот из архива</div></div>"#;
    const SEARCH: &str = r#"
        <div class="topicbox" data-t="s" data-id="550013"><div class="text">История из поиска</div></div>
        <div class="topicbox" data-t="j" data-id="550011"><div class="text">Первый анекдот про кота</div></div>
        <div class="topicbox" data-t="j" data-id="550012"><div class="text">Второй анекдот про кота</div></div>
    "#;
    let Some(mut ctx) = TestContext::new(&[USER], &[USER]).await else {
        return;
    };
    let source = anek_mock::AnekMock::start(&[
        ("/release/anekdot/year/2004/", 200, ARCHIVE),
        ("/release/anekdot/month/", 200, ARCHIVE),
        ("/release/anekdot/year/", 200, ARCHIVE),
        ("/search/?query=cat+test", 200, SEARCH),
        ("/search/?query=missing", 200, ""),
        ("/search/?query=missing", 200, ""),
    ])
    .await;
    ctx.state.anekdot_base_url = source.base_url.clone().into();
    let long = format!("/anek {}", "а".repeat(121));
    for (i, (command, expected)) in [
        ("/anek 2004", "Анекдот из архива"),
        ("/anek месяц", "Анекдот из архива"),
        ("/anek year", "Анекдот из архива"),
        ("/anek поиск cat  test", "Первый анекдот про кота"),
        ("/anek cat test", "Второй анекдот про кота"),
        ("/anek search cat test", "Первый анекдот про кота"),
        ("/anek missing", "По этой теме анекдотов не нашлось."),
        ("/anek missing", "По этой теме анекдотов не нашлось."),
        (&long, "Введите тему длиной до 120 символов."),
    ]
    .into_iter()
    .enumerate()
    {
        ctx.mock.take_requests();
        ctx.send(message(USER, i as i32 + 1, USER, command)).await;
        ctx.drain().await;
        let reply = only_request(&ctx.mock, "sendMessage");
        assert!(
            reply.fields["text"].as_str().unwrap().starts_with(expected),
            "{command}"
        );
    }
    source.finish().await;
}

#[tokio::test]
async fn group_anek_collapses_long_jokes_and_cleans_up_errors() {
    const GROUP: i64 = -100_880_946;
    const USER: i64 = 880_946;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    let cooldowns = &mut Arc::make_mut(&mut ctx.state.cfg).cooldowns;
    cooldowns.user_secs = 0;
    cooldowns.global_secs = 0;
    ctx.state.auto_cleanup_secs.insert(GROUP, 45);
    let archive = format!(
        r#"<div class="topicbox" data-id="550010"><div class="text">Длинный анекдот {}</div></div>"#,
        "а".repeat(801)
    );
    let source = anek_mock::AnekMock::start(&[
        ("/release/anekdot/year/2004/", 200, &archive),
        ("/search/?query=missing", 200, ""),
    ])
    .await;
    ctx.state.anekdot_base_url = source.base_url.clone().into();
    for (id, command, expected) in [
        (901, "/anek 2004", "Длинный анекдот"),
        (902, "/anek missing", "По этой теме анекдотов не нашлось."),
    ] {
        ctx.mock.take_requests();
        ctx.mock
            .set_response("sendMessage", message(GROUP, id, BOT_ID, "Reply"));
        ctx.send(message(GROUP, id - 900, USER, command)).await;
        ctx.drain_commands().await;
        let reply = only_request(&ctx.mock, "sendMessage");
        let text = reply.fields["text"].as_str().unwrap();
        assert!(text.contains(expected), "{text}");
        assert_eq!(text.contains("<blockquote expandable>"), id == 901);
        assert_eq!(
            cleanup_ttl(ctx.pool(), GROUP, id).await,
            Some(if id == 901 { 420 } else { 120 })
        );
    }
    source.finish().await;
    ctx.state.shutdown.cancel();
}

#[tokio::test]
async fn observability_http_reports_liveness_and_readiness() {
    const USER: i64 = 880072;
    let Some(ctx) = TestContext::new(&[USER], &[USER]).await else {
        return;
    };
    let reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reservation.local_addr().unwrap();
    drop(reservation);
    let metrics = Arc::clone(&ctx.state.metrics);
    let known_chats = ctx.state.known_chats.clone();
    metrics.set_runtime_probe(Arc::new(move || {
        slovobot_pro::observability::RuntimeSnapshot {
            known_chats: known_chats.entry_count() as usize,
            anek_searches: 2,
            ..Default::default()
        }
    }));
    ctx.send(message(USER, 1, USER, "/help")).await;
    let mut edited = message(USER, 1, USER, "edited");
    edited["edit_date"] = json!(1_767_225_601);
    ctx.edit(edited).await;
    ctx.state.known_chats.run_pending_tasks();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server = tokio::spawn(run_http_server(
        address.to_string(),
        ctx.pool().clone(),
        Arc::clone(&metrics),
        shutdown_rx,
    ));
    tokio::time::timeout(Duration::from_secs(5), async {
        while TcpStream::connect(address).await.is_err() {
            assert!(
                !server.is_finished(),
                "observability server exited before listening"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("observability server started");

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let request = async |method, path| {
        let response = client
            .request(method, format!("http://{address}{path}"))
            .send()
            .await
            .unwrap();
        let headers = response.headers();
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["cache-control"], "no-store");
        let content_type = headers["content-type"].to_str().unwrap().to_owned();
        let status = response.status().as_u16();
        (status, content_type, response.text().await.unwrap())
    };
    let assert_json = |(status, content_type, body): (u16, String, String), code, expected| {
        assert_eq!(status, code);
        assert_eq!(content_type, "application/json");
        assert_eq!(body, expected);
    };

    assert_json(
        request(Method::GET, "/livez").await,
        200,
        "{\"status\":\"alive\"}\n",
    );
    assert_json(
        request(Method::GET, "/readyz").await,
        503,
        "{\"status\":\"not_ready\",\"telegram_ready\":false,\"db_ok\":true}\n",
    );
    assert_json(
        request(Method::GET, "/healthz").await,
        200,
        "{\"status\":\"ok\"}\n",
    );
    metrics.set_ready(true);
    for path in ["/readyz", "/readyz?check=1"] {
        assert_json(
            request(Method::GET, path).await,
            200,
            "{\"status\":\"ready\"}\n",
        );
    }

    let (status, content_type, output) = request(Method::GET, "/metrics").await;
    assert_eq!(status, 200);
    assert_eq!(content_type, "text/plain; version=0.0.4; charset=utf-8");
    for line in [
        "# TYPE slovobot_quote_render_duration_ms histogram",
        "slovobot_quote_render_duration_ms_bucket{le=\"+Inf\"} 0",
        "slovobot_quote_render_duration_ms_sum 0",
        "slovobot_quote_render_duration_ms_count 0",
        "slovobot_telegram_api_errors_total 0",
        "slovobot_telegram_api_429_total 0",
        "slovobot_telegram_api_network_errors_total 0",
        "slovobot_ready 1",
        "slovobot_command_duration_ms_bucket{le=\"+Inf\"} 1",
        "slovobot_db_ingest_duration_ms_bucket{le=\"+Inf\"} 2",
        "slovobot_updates_by_kind_total{kind=\"message\"} 1",
        "slovobot_updates_by_kind_total{kind=\"edited_message\"} 1",
        "slovobot_commands_by_name_total{command=\"help\"} 1",
        "slovobot_cache_entries{cache=\"known_chats\"} 1",
        "slovobot_cache_entries{cache=\"anek_searches\"} 2",
    ] {
        assert!(
            output.lines().any(|sample| sample == line),
            "missing {line}"
        );
    }
    for family in [
        "slovobot_uptime_seconds ",
        "slovobot_build_info{version=",
        "slovobot_db_pool_acquired ",
    ] {
        assert!(
            output.lines().any(|sample| sample.starts_with(family)),
            "missing {family}"
        );
    }
    assert_eq!(request(Method::POST, "/livez").await.0, 405);
    assert_eq!(request(Method::GET, "/unknown").await.0, 404);

    metrics.set_ready(false);
    assert_json(
        request(Method::GET, "/readyz").await,
        503,
        "{\"status\":\"not_ready\",\"telegram_ready\":false,\"db_ok\":true}\n",
    );
    metrics.set_ready(true);

    ctx.pool().close().await;
    assert_json(
        request(Method::GET, "/livez").await,
        200,
        "{\"status\":\"alive\"}\n",
    );
    assert_json(
        request(Method::GET, "/readyz").await,
        503,
        "{\"status\":\"not_ready\",\"telegram_ready\":true,\"db_ok\":false}\n",
    );
    assert_json(
        request(Method::GET, "/healthz").await,
        503,
        "{\"status\":\"degraded\"}\n",
    );

    shutdown_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("observability server shut down")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn admin_commands_fail_closed_and_callbacks_are_chat_bound() {
    const GROUP: i64 = -1008880111;
    const OTHER_GROUP: i64 = -1008880112;
    const ADMIN: i64 = 880011;
    const NON_ADMIN: i64 = 880012;
    let Some(ctx) = TestContext::new(&[GROUP, OTHER_GROUP], &[ADMIN, NON_ADMIN]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, OTHER_GROUP]).await;
    let source = message(GROUP, 1, NON_ADMIN, "Sample message");
    ctx.send(source.clone()).await;
    sqlx::query("INSERT INTO quote_settings (scope_id) VALUES ($1)")
        .bind(GROUP)
        .execute(ctx.pool())
        .await
        .unwrap();

    let original = (true, true, false, true, true);
    assert_eq!(chat_settings(ctx.pool(), GROUP).await, original);
    ctx.mock
        .set_response("getChatMember", member(NON_ADMIN, "member"));
    for (i, (command, denial)) in [
        (
            "/rating_switch",
            "Переключать уведомления о репутации могут только администраторы чата.",
        ),
        (
            "/rating_commands + add foo",
            "Менять команды и эмодзи рейтинга могут только администраторы чата.",
        ),
        (
            "/gif_off",
            "Управлять гифками могут только администраторы чата.",
        ),
        (
            "/qsettings",
            "Менять настройки цитат в группе могут только администраторы.",
        ),
        (
            "/qs",
            "Сохранять стикеры в стикерпак чата могут только администраторы группы.",
        ),
        (
            "/qd",
            "Удалять стикеры из пака чата могут только администраторы.",
        ),
        (
            "/nofuck_hardcore",
            "Переключать хардкор-режим «Без мата» могут только администраторы чата.",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let command_message = message(GROUP, 2 + i as i32, NON_ADMIN, command);
        ctx.send(reply(command_message, source.clone())).await;
        ctx.drain().await;
        ctx.drain().await;
        assert_membership_lookup(&ctx.mock, GROUP, NON_ADMIN);
        let notice = only_request(&ctx.mock, "sendMessage");
        assert_eq!(notice.fields["chat_id"], GROUP);
        assert_eq!(notice.fields["text"], denial);
        assert_eq!(chat_settings(ctx.pool(), GROUP).await, original);
        assert!(ctx.mock.requests("createNewStickerSet").is_empty());
        assert!(ctx.mock.requests("deleteStickerFromSet").is_empty());
        ctx.mock.take_requests();
    }
    let custom_triggers: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM rep_triggers WHERE chat_id = $1")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(custom_triggers, 0);

    ctx.mock.enqueue_error(
        "getChatMember",
        500,
        "Internal Server Error: injected failure",
    );
    ctx.send(message(GROUP, 10, ADMIN, "/rating_switch")).await;
    assert_membership_lookup(&ctx.mock, GROUP, ADMIN);
    assert_eq!(
        only_request(&ctx.mock, "sendMessage").fields["text"],
        "Переключать уведомления о репутации могут только администраторы чата."
    );
    assert_eq!(chat_settings(ctx.pool(), GROUP).await, original);
    let metrics = ctx.state.metrics.render_prometheus(ctx.pool());
    assert!(metrics.contains("slovobot_telegram_api_errors_total 1\n"));
    assert!(metrics.contains("slovobot_telegram_api_429_total 0\n"));
    ctx.mock.take_requests();

    ctx.mock.enqueue(
        "getChatMember",
        429,
        json!({
            "ok": false,
            "error_code": 429,
            "description": "Too Many Requests: retry after 1",
            "parameters": {"retry_after": 1}
        }),
    );
    ctx.send(message(GROUP, 41, ADMIN, "/rating_switch")).await;
    assert_membership_lookup(&ctx.mock, GROUP, ADMIN);
    assert_eq!(chat_settings(ctx.pool(), GROUP).await, original);
    let metrics = ctx.state.metrics.render_prometheus(ctx.pool());
    assert!(metrics.contains("slovobot_telegram_api_errors_total 2\n"));
    assert!(metrics.contains("slovobot_telegram_api_429_total 1\n"));
    ctx.mock.take_requests();

    let data = format!("qset:{GROUP}:reply");
    ctx.callback(
        "non-admin",
        NON_ADMIN,
        &data,
        message(GROUP, 40, BOT_ID, "Настройки цитат"),
    )
    .await;
    assert_membership_lookup(&ctx.mock, GROUP, NON_ADMIN);
    let answer = only_request(&ctx.mock, "answerCallbackQuery");
    assert_eq!(answer.fields["callback_query_id"], "non-admin");
    assert_eq!(answer.fields["show_alert"], true);
    assert_eq!(
        answer.fields["text"],
        "Менять настройки цитат могут только администраторы чата."
    );
    assert!(ctx.mock.requests("editMessageText").is_empty());
    assert_eq!(chat_settings(ctx.pool(), GROUP).await, original);
    ctx.mock.take_requests();

    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    let mut forwarded_panel = message(OTHER_GROUP, 40, ADMIN, "Пересланные настройки");
    forwarded_panel["forward_origin"] = json!({
        "type": "user", "sender_user": user(BOT_ID), "date": 1_767_225_600,
    });
    ctx.callback("forwarded", ADMIN, &data, forwarded_panel)
        .await;
    let answer = only_request(&ctx.mock, "answerCallbackQuery");
    assert_eq!(answer.fields["callback_query_id"], "forwarded");
    assert_eq!(answer.fields["show_alert"], true);
    assert_eq!(
        answer.fields["text"],
        "Эта панель настроек относится к другому чату."
    );
    assert!(ctx.mock.requests("getChatMember").is_empty());
    assert!(ctx.mock.requests("editMessageText").is_empty());
    assert_eq!(chat_settings(ctx.pool(), GROUP).await, original);
    let other_settings: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM quote_settings WHERE scope_id = $1)")
            .bind(OTHER_GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert!(!other_settings);
    ctx.mock.take_requests();

    ctx.send(message(GROUP, 11, ADMIN, "/rating_switch")).await;
    assert_membership_lookup(&ctx.mock, GROUP, ADMIN);
    assert_eq!(
        chat_settings(ctx.pool(), GROUP).await,
        (false, true, false, true, true)
    );
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("выключены")
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 12, ADMIN, "/gif_off")).await;
    assert_membership_lookup(&ctx.mock, GROUP, ADMIN);
    assert_eq!(
        chat_settings(ctx.pool(), GROUP).await,
        (false, false, false, true, true)
    );
    assert_eq!(
        only_request(&ctx.mock, "sendMessage").fields["text"],
        "Гифки в этом чате отключены 🚫"
    );
    ctx.mock.take_requests();

    ctx.mock
        .enqueue_ok("sendMessage", message(GROUP, 40, BOT_ID, "Настройки цитат"));
    ctx.send(message(GROUP, 13, ADMIN, "/qsettings")).await;
    ctx.drain().await;
    assert_membership_lookup(&ctx.mock, GROUP, ADMIN);
    let panel = only_request(&ctx.mock, "sendMessage");
    let button = panel.fields["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .find_map(|button| {
            let value = button["callback_data"].as_str()?;
            (value == data).then_some(value)
        })
        .expect("panel contains the quote reply toggle");
    ctx.mock.take_requests();
    ctx.callback(
        "admin",
        ADMIN,
        button,
        message(GROUP, 40, BOT_ID, panel.fields["text"].as_str().unwrap()),
    )
    .await;
    assert_membership_lookup(&ctx.mock, GROUP, ADMIN);
    let edit = only_request(&ctx.mock, "editMessageText");
    assert_eq!(edit.fields["chat_id"], GROUP);
    assert_eq!(edit.fields["message_id"], 40);
    let answer = only_request(&ctx.mock, "answerCallbackQuery");
    assert_eq!(answer.fields["callback_query_id"], "admin");
    assert_eq!(answer.fields["text"], "Сохранено");
    assert_eq!(
        chat_settings(ctx.pool(), GROUP).await,
        (false, false, false, false, true)
    );
}

#[tokio::test]
async fn quote_settings_menu_and_pack_emoji() {
    const GROUP: i64 = -1008880161;
    const FORUM: i64 = -1008880162;
    const ADMIN: i64 = 880061;
    let Some(ctx) = TestContext::new(&[GROUP, FORUM, ADMIN], &[ADMIN]).await else {
        return;
    };
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));

    for scope in [ADMIN, GROUP, FORUM] {
        let with_forum = |mut msg: Value| {
            if scope == FORUM {
                msg["chat"]["is_forum"] = json!(true);
            }
            msg
        };
        let panel = with_forum(message(scope, 40, BOT_ID, "Настройки цитат"));
        ctx.mock.enqueue_ok("sendMessage", panel.clone());
        ctx.send(with_forum(message(scope, 1, ADMIN, "/qsettings")))
            .await;
        ctx.drain().await;
        assert_quote_settings_buttons(
            &only_request(&ctx.mock, "sendMessage"),
            scope,
            scope == FORUM,
        );
        ctx.mock.take_requests();

        ctx.callback(
            "toggle",
            ADMIN,
            &format!("qset:{scope}:media"),
            panel.clone(),
        )
        .await;
        assert_quote_settings_buttons(
            &only_request(&ctx.mock, "editMessageText"),
            scope,
            scope == FORUM,
        );
        ctx.mock.take_requests();

        ctx.callback("stale", ADMIN, &format!("qset:{scope}:scale"), panel)
            .await;
        let answer = only_request(&ctx.mock, "answerCallbackQuery");
        assert_eq!(answer.fields["text"], "Настройка масштаба отключена");
        assert_eq!(answer.fields["show_alert"], true);
        assert!(ctx.mock.requests("editMessageText").is_empty());
        ctx.mock.take_requests();
    }

    let panel = message(GROUP, 41, BOT_ID, "Стикерпаки");
    ctx.mock.enqueue_ok("sendMessage", panel.clone());
    ctx.send(message(GROUP, 2, ADMIN, "/qpack")).await;
    ctx.drain().await;
    let data = format!("qpack:emoji:{GROUP}");
    let button =
        &only_request(&ctx.mock, "sendMessage").fields["reply_markup"]["inline_keyboard"][0][0];
    assert_eq!(button["callback_data"], data);
    assert_eq!(button["text"], "💟 Эмодзи пака (/qs): 💜");
    ctx.mock.take_requests();

    ctx.callback(
        "wrong-chat",
        ADMIN,
        &format!("qpack:emoji:{FORUM}"),
        panel.clone(),
    )
    .await;
    assert_eq!(
        only_request(&ctx.mock, "answerCallbackQuery").fields["show_alert"],
        true
    );
    assert!(ctx.mock.requests("editMessageText").is_empty());
    ctx.mock.take_requests();

    ctx.callback("emoji", ADMIN, &data, panel).await;
    let button =
        &only_request(&ctx.mock, "editMessageText").fields["reply_markup"]["inline_keyboard"][0][0];
    assert_eq!(button["text"], "💟 Эмодзи пака (/qs): 💬");
    assert_eq!(
        only_request(&ctx.mock, "answerCallbackQuery").fields["text"],
        "Сохранено"
    );
    let emoji: String =
        sqlx::query_scalar("SELECT sticker_emoji FROM quote_settings WHERE scope_id = $1")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(emoji, "💬");
}

fn assert_quote_settings_buttons(request: &CapturedRequest, scope: i64, is_forum: bool) {
    let mut expected = vec![
        "fmt", "style", "bg", "partial", "reply", "media", "crop", "reset",
    ];
    if scope < 0 {
        expected.push("role");
        expected.push("close");
    }
    if is_forum {
        expected.push("topic");
    }
    let prefix = format!("qset:{scope}:");
    let mut actual: Vec<_> = request.fields["reply_markup"]["inline_keyboard"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|row| row.as_array().unwrap())
        .map(|button| {
            button["callback_data"]
                .as_str()
                .unwrap()
                .strip_prefix(&prefix)
                .unwrap()
        })
        .collect();
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn bot_membership_evicts_and_reloads_active_challenges() {
    const GROUP: i64 = -1008880151;
    const ADMIN: i64 = 880053;
    let Some(ctx) = TestContext::new(&[GROUP], &[ADMIN]).await else {
        return;
    };

    let mut previous = "left";
    for (index, (next, admin, active)) in [
        ("member", false, false),
        ("administrator", true, true),
        ("kicked", false, false),
        ("member", false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let update = serde_json::from_value(json!({
            "chat": chat(GROUP),
            "from": user(ADMIN),
            "date": 1_767_225_600 + index,
            "old_chat_member": member(BOT_ID, previous),
            "new_chat_member": member(BOT_ID, next)
        }))
        .expect("deserialize Telegram bot membership update");
        handle_my_chat_member(ctx.bot.clone(), update, ctx.state.clone())
            .await
            .unwrap();

        let stored: (String, bool) =
            sqlx::query_as("SELECT bot_status, bot_is_admin FROM chats WHERE chat_id = $1")
                .bind(GROUP)
                .fetch_one(ctx.pool())
                .await
                .unwrap();
        assert_eq!(stored, (next.to_owned(), admin));
        assert_eq!(ctx.state.active_nofuck.contains(&(GROUP, ADMIN)), active);

        if index == 0 {
            ctx.enable_all_modules(&[GROUP]).await;
            ctx.send(message(GROUP, 1, ADMIN, "/nomat")).await;
            assert!(ctx.state.active_nofuck.contains(&(GROUP, ADMIN)));
        }
        previous = next;
    }

    // The bot introduces itself exactly when it (re)joins: left->member and kicked->member,
    // but never on member->administrator promotion or on leaving.
    ctx.drain().await;
    let welcomes: Vec<_> = ctx
        .mock
        .take_requests()
        .into_iter()
        .filter(|r| {
            r.method.eq_ignore_ascii_case("sendMessage")
                && r.fields["chat_id"].as_i64() == Some(GROUP)
                && r.fields["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Я Словобот!"))
        })
        .collect();
    assert_eq!(welcomes.len(), 2, "welcome must be sent on each join only");
    let text = welcomes[0].fields["text"].as_str().unwrap();
    assert!(text.contains("/q"));
    assert!(text.contains("⚠️ Выдайте право «Удалять сообщения»"));
    assert!(welcomes[0].fields["reply_markup"]["inline_keyboard"].is_array());
    assert!(!text.contains('\u{0451}') && !text.contains('\u{2014}'));
}

fn is_webp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

fn sent_quote_sticker(mock: &MockTelegram, chat_id: i64) -> Vec<u8> {
    let request = only_request(mock, "sendSticker");
    assert_eq!(request.fields["chat_id"], chat_id);
    let [file] = request.files.as_slice() else {
        panic!("expected one sticker upload, got {:?}", request.fields);
    };
    assert_eq!(file.filename, "quote.webp");
    assert!(
        file.field == "sticker" || request.fields["sticker"] == format!("attach://{}", file.field)
    );
    assert!(is_webp(&file.bytes), "quote sticker must be WebP");
    request.files.into_iter().next().unwrap().bytes
}

fn album_photo(chat_id: i64, id: i32, from: i64, album: &str) -> Value {
    let mut msg = message(chat_id, id, from, "");
    msg.as_object_mut().unwrap().remove("text");
    msg["media_group_id"] = json!(album);
    msg["photo"] = json!([{
        "file_id": format!("photo_{id}"),
        "file_unique_id": format!("unique_{id}"),
        "width": 100,
        "height": 100
    }]);
    msg["caption"] = json!("Album caption");
    msg
}

#[tokio::test]
async fn multi_point_reputation_charges_the_giver_and_replaces_notices_in_its_topic() {
    const GROUP: i64 = -1008880147;
    const TARGET: i64 = 880050;
    const VOTER: i64 = 880051;
    let Some(ctx) = TestContext::new(&[GROUP], &[TARGET, VOTER]).await else {
        return;
    };
    let in_topic = |mut message: Value, thread: i32| {
        message["chat"]["is_forum"] = json!(true);
        message["message_thread_id"] = json!(thread);
        message["is_topic_message"] = json!(true);
        message
    };
    for (id, thread) in [(1, 21), (2, 22)] {
        ctx.send(in_topic(
            message(GROUP, id, TARGET, "Сообщение для оценки"),
            thread,
        ))
        .await;
    }
    sqlx::query(
        "INSERT INTO rep_balances (chat_id, user_id, balance) VALUES ($1, $2, 20), ($1, $3, 10)",
    )
    .bind(GROUP)
    .bind(VOTER)
    .bind(TARGET)
    .execute(ctx.pool())
    .await
    .unwrap();
    let read_balance = |user| {
        sqlx::query_scalar::<_, i64>(
            "SELECT balance FROM rep_balances WHERE chat_id = $1 AND user_id = $2",
        )
        .bind(GROUP)
        .bind(user)
        .fetch_one(ctx.pool())
    };
    for (offset, (input, thread, points, giver, target)) in [
        ("3/10", 21, 3, 17, 13),
        ("-2/10", 22, 2, 15, 11),
        ("-10/10", 21, 10, 5, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let notice_id = 900 + offset as i32;
        ctx.mock.set_response(
            "sendMessage",
            in_topic(message(GROUP, notice_id, BOT_ID, "Notice"), thread),
        );
        ctx.mock.set_response("deleteMessage", json!(true));
        if offset == 2 {
            ctx.mock
                .enqueue_error("deleteMessage", 500, "Internal Server Error: try again");
        }
        let target_id = 1 + offset as i32;
        if offset == 2 {
            // Backdate slot sent_at past min_visible_secs so replacement deletes 900 immediately.
            sqlx::query("UPDATE bot_event_notices SET sent_at = NOW() - INTERVAL '30 seconds' WHERE chat_id = $1 AND message_id = 900")
                .bind(GROUP)
                .execute(ctx.pool())
                .await
                .unwrap();
            ctx.state.aggregated_slots.clear();
        }
        ctx.send(reply(
            in_topic(message(GROUP, 10 + offset as i32, VOTER, input), thread),
            in_topic(
                message(GROUP, target_id, TARGET, "Сообщение для оценки"),
                thread,
            ),
        ))
        .await;
        let post = only_request(&ctx.mock, "sendMessage");
        assert!(
            post.fields["text"]
                .as_str()
                .unwrap()
                .contains(&format!("Списано {points}"))
        );
        if offset == 2 {
            let deletion = only_request(&ctx.mock, "deleteMessage");
            assert_eq!(deletion.fields["chat_id"], GROUP);
            assert_eq!(deletion.fields["message_id"], 900);
            let pending = sqlx::query("UPDATE bot_event_notice_deletions SET next_attempt_at = NOW() WHERE chat_id = $1 AND message_id = 900")
                .bind(GROUP).execute(ctx.pool()).await.unwrap();
            assert_eq!(pending.rows_affected(), 1);
            ctx.mock.take_requests();
            slovobot_pro::bot::telegram::delete_event_notices(
                &ctx.bot,
                &ctx.state.metrics,
                ctx.pool(),
                Some(ChatId(GROUP)),
            )
            .await
            .unwrap();
            assert_eq!(
                only_request(&ctx.mock, "deleteMessage").fields["message_id"],
                900
            );
        } else {
            assert!(ctx.mock.requests("deleteMessage").is_empty());
        }
        assert_eq!(read_balance(VOTER).await.unwrap(), giver);
        assert_eq!(read_balance(TARGET).await.unwrap(), target);
        let cooldown: i64 = sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM (cooldown_until - updated_at))::BIGINT FROM rep_cooldowns WHERE chat_id = $1 AND giver_id = $2")
            .bind(GROUP).bind(VOTER).fetch_one(ctx.pool()).await.unwrap();
        assert_eq!(
            cooldown,
            points * i64::try_from(ctx.state.cfg.reputation.base_cooldown_secs).unwrap()
        );
        sqlx::query("UPDATE rep_cooldowns SET cooldown_until = NOW() - INTERVAL '1 second' WHERE chat_id = $1")
            .bind(GROUP).execute(ctx.pool()).await.unwrap();
        ctx.mock.take_requests();
    }

    // A bare number is ordinary chat text (silent), while a vote that would take the target
    // below zero explains why via an ephemeral notice without charging or setting a cooldown.
    ctx.send(reply(
        in_topic(message(GROUP, 30, VOTER, "5"), 21),
        in_topic(message(GROUP, 1, TARGET, "Сообщение для оценки"), 21),
    ))
    .await;
    assert!(ctx.mock.requests("sendMessage").is_empty());
    assert_eq!(read_balance(TARGET).await.unwrap(), 1);
    assert_eq!(read_balance(VOTER).await.unwrap(), 5);

    ctx.mock.take_requests();
    ctx.send(reply(
        in_topic(message(GROUP, 31, VOTER, "-2/10"), 21),
        in_topic(message(GROUP, 4, TARGET, "Сообщение для оценки"), 21),
    ))
    .await;
    let below_zero = only_request(&ctx.mock, "sendMessage");
    assert!(
        below_zero.fields["text"]
            .as_str()
            .unwrap()
            .contains("в минус увести нельзя"),
        "{:?}",
        below_zero.fields["text"]
    );
    assert_eq!(read_balance(TARGET).await.unwrap(), 1);
    assert_eq!(read_balance(VOTER).await.unwrap(), 5);
}

#[tokio::test]
async fn successful_votes_quote_or_link_the_rated_post_without_pinging_the_voter() {
    const GROUP: i64 = -1001234567183;
    const TARGET: i64 = 880083;
    const VOTER: i64 = 880084;
    let Some(ctx) = TestContext::new(&[GROUP], &[TARGET, VOTER]).await else {
        return;
    };
    let text = message(
        GROUP,
        101,
        TARGET,
        "Привет, @voter_name!\n<b>Тест</b> & текст",
    );
    let photo = |id| {
        let mut msg = message(GROUP, id, TARGET, "");
        msg.as_object_mut().unwrap().remove("text");
        msg["photo"] =
            json!([{"file_id": "file", "file_unique_id": "unique", "width": 100, "height": 100}]);
        msg
    };
    let mut captioned = photo(102);
    captioned["caption"] = json!("Подпись <фото>");
    let mut sticker_post = message(GROUP, 104, TARGET, "");
    sticker_post.as_object_mut().unwrap().remove("text");
    sticker_post["sticker"] = sticker("rated-sticker", None);
    for (id, mut target, input, expected) in [
        (
            201,
            text,
            "+",
            "<blockquote>Привет, ＠voter_name!\n&lt;b&gt;Тест&lt;/b&gt; &amp; текст</blockquote>\n<a href=\"https://t.me/c/1234567183/101\">к сообщению</a>",
        ),
        (
            202,
            captioned,
            "-",
            "<blockquote>Подпись &lt;фото&gt;</blockquote>\n<a href=\"https://t.me/c/1234567183/102\">к сообщению</a>",
        ),
        (
            203,
            photo(103),
            "+",
            "<a href=\"https://t.me/c/1234567183/103\">к сообщению</a>",
        ),
        (
            204,
            sticker_post,
            "-",
            "<a href=\"https://t.me/c/1234567183/104\">к сообщению</a>",
        ),
    ] {
        target["from"]["username"] = json!("recipient_name");
        target["from"]["first_name"] = json!("Мария @recipient_name");
        target["chat"]["is_forum"] = json!(true);
        target["message_thread_id"] = json!(21);
        target["is_topic_message"] = json!(true);
        ctx.send(target.clone()).await;
        sqlx::query("DELETE FROM rep_cooldowns WHERE chat_id = $1")
            .bind(GROUP)
            .execute(ctx.pool())
            .await
            .unwrap();
        let mut vote = message(GROUP, id, VOTER, input);
        vote["from"]["username"] = json!("voter_name");
        vote["from"]["first_name"] = json!("Иван <А> @voter_name");
        vote["chat"]["is_forum"] = json!(true);
        vote["message_thread_id"] = json!(21);
        vote["is_topic_message"] = json!(true);
        ctx.mock.take_requests();
        ctx.send(reply(vote, target.clone())).await;
        let post = only_request(&ctx.mock, "sendMessage");
        let text = post.fields["text"].as_str().unwrap();
        assert!(text.contains("Иван &lt;А&gt;"));
        assert!(text.contains("Мария ＠recipient_name"));
        assert!(!text.contains("@voter_name") && !text.contains("@recipient_name"));
        assert!(!text.contains("tg://user"));
        assert_eq!(text.split_once('\n').unwrap().1, expected);
        assert_eq!(post.fields["chat_id"], GROUP);
        assert_eq!(post.fields["parse_mode"], "HTML");
        assert_eq!(post.fields["link_preview_options"]["is_disabled"], true);
        assert!(post.fields.get("reply_parameters").is_none());
        assert_eq!(post.fields["message_thread_id"], 21);
    }
}

#[tokio::test]
async fn votes_for_the_same_post_share_one_notice_and_quote() {
    const GROUP: i64 = -1001234567184;
    const TARGET: i64 = 880085;
    const VOTERS: [i64; 3] = [880086, 880087, 880088];
    let Some(ctx) = TestContext::new(&[GROUP], &[TARGET, VOTERS[0], VOTERS[1], VOTERS[2]]).await
    else {
        return;
    };
    let first = message(GROUP, 1, TARGET, "Первый пост");
    let second = message(GROUP, 2, TARGET, "Второй пост");
    ctx.send(first.clone()).await;
    ctx.send(second.clone()).await;
    ctx.mock.take_requests();
    ctx.mock
        .enqueue_ok("sendMessage", message(GROUP, 12, TARGET, "notice"));
    // The vote for another post in between must not split the votes for the first one.
    for (id, voter, post) in [(10, VOTERS[0], &first), (11, VOTERS[1], &second)] {
        ctx.send(reply(message(GROUP, id, voter, "+"), post.clone()))
            .await;
    }
    // Without an archived text the reaction brings no quote and must keep the existing one.
    sqlx::query("UPDATE messages SET text = NULL WHERE chat_id = $1")
        .bind(GROUP)
        .execute(ctx.pool())
        .await
        .unwrap();
    let update: Update = serde_json::from_str(
        &json!({"update_id": 1, "message_reaction": {
            "chat": first["chat"], "message_id": 1, "user": user(VOTERS[2]), "date": 1_767_100_000,
            "old_reaction": [], "new_reaction": [{"type": "emoji", "emoji": "👍"}]
        }})
        .to_string(),
    )
    .unwrap();
    let teloxide::types::UpdateKind::MessageReaction(reaction) = update.kind else {
        panic!("expected a reaction");
    };
    handle_message_reaction(ctx.bot.clone(), reaction, ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    assert_eq!(ctx.mock.requests("sendMessage").len(), 1);
    let edits = ctx.mock.requests("editMessageText");
    let text = edits.last().unwrap().fields["text"].as_str().unwrap();
    assert_eq!(text.matches("Первый пост").count(), 1, "{text}");
    assert_eq!(text.matches("Второй пост").count(), 1, "{text}");
    assert_eq!(text.matches("повысили репутацию").count(), 1, "{text}");
}

#[tokio::test]
async fn native_reactions_apply_configured_reputation_only_once() {
    const GROUP: i64 = -1008880146;
    const AUTHOR: i64 = 880048;
    const VOTER: i64 = 880049;
    let Some(ctx) = TestContext::new(&[GROUP], &[AUTHOR, VOTER]).await else {
        return;
    };
    let mut source = message(GROUP, 1, AUTHOR, "Сообщение для реакции");
    source["chat"]["is_forum"] = json!(true);
    source["message_thread_id"] = json!(77);
    source["is_topic_message"] = json!(true);
    ctx.send(source.clone()).await;
    ctx.mock
        .set_response("getChatMember", member(AUTHOR, "administrator"));
    ctx.send(message(GROUP, 2, AUTHOR, "/rating_commands emoji + add ❤️"))
        .await;
    ctx.mock.take_requests();
    let make_reaction = |voter, old: &[&str], new: &[&str]| {
        let emoji = |values: &[&str]| {
            values
                .iter()
                .map(|value| json!({"type": "emoji", "emoji": value}))
                .collect::<Vec<_>>()
        };
        let payload = json!({
            "chat": source["chat"], "message_id": 1, "user": user(voter), "date": 1_767_100_000,
            "old_reaction": emoji(old), "new_reaction": emoji(new)
        });
        let update: Update = serde_json::from_str(&format!(
            r#"{{"update_id":1,"message_reaction":{payload}}}"#
        ))
        .unwrap();
        let teloxide::types::UpdateKind::MessageReaction(reaction) = update.kind else {
            panic!(
                "expected a reaction: {:?}",
                serde_json::from_value::<teloxide::types::MessageReactionUpdated>(payload)
            );
        };
        reaction
    };
    for (voter, old, new) in [
        (AUTHOR, Vec::new(), vec!["❤"]),
        (VOTER, Vec::new(), vec!["🔥"]),
    ] {
        handle_message_reaction(
            ctx.bot.clone(),
            make_reaction(voter, &old, &new),
            ctx.state.clone(),
        )
        .await
        .unwrap();
    }
    assert!(ctx.mock.take_requests().is_empty());

    let valid = make_reaction(VOTER, &[], &["❤"]);
    handle_message_reaction(ctx.bot.clone(), valid.clone(), ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    let reply = only_request(&ctx.mock, "sendMessage");
    assert!(reply.fields.get("reply_parameters").is_none());
    assert_eq!(reply.fields["message_thread_id"], 77);
    assert!(
        reply.fields["text"]
            .as_str()
            .unwrap()
            .ends_with("<blockquote>Сообщение для реакции</blockquote>")
    );
    assert!(
        reply.fields["text"]
            .as_str()
            .unwrap()
            .contains("повысил репутацию")
    );
    ctx.mock.take_requests();
    sqlx::query(
        "UPDATE rep_cooldowns SET cooldown_until = NOW() - INTERVAL '1 second' WHERE chat_id = $1",
    )
    .bind(GROUP)
    .execute(ctx.pool())
    .await
    .unwrap();
    for reaction in [make_reaction(VOTER, &["❤"], &[]), valid.clone(), valid] {
        handle_message_reaction(ctx.bot.clone(), reaction, ctx.state.clone())
            .await
            .unwrap();
    }
    ctx.state.outbound.drain().await;
    assert!(ctx.mock.take_requests().is_empty());
    let balance: i64 =
        sqlx::query_scalar("SELECT balance FROM rep_balances WHERE chat_id = $1 AND user_id = $2")
            .bind(GROUP)
            .bind(AUTHOR)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(balance, 1);
}

#[tokio::test]
async fn changelog_returns_two_releases_without_appearing_in_help() {
    const GROUP: i64 = -1008880143;
    const USER: i64 = 880045;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.send(message(GROUP, 1, USER, "/changelog")).await;
    let reply = only_request(&ctx.mock, "sendMessage");
    let text = reply.fields["text"].as_str().unwrap();
    assert_eq!(text.matches("<b>v").count(), 2);
    assert!(text.contains("https://github.com/websanya/slovobot-pro/blob/main/CHANGELOG.md"));
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 2, USER, "/help")).await;
    let commands = only_request(&ctx.mock, "sendMessage");
    let normal = commands.fields["text"].as_str().unwrap();
    assert!(normal.contains("Возможности чата"));
    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(USER, "administrator"));
    ctx.send(message(GROUP, 3, USER, "/settings")).await;
    let service = only_request(&ctx.mock, "sendMessage");
    let service_text = service.fields["text"].as_str().unwrap();
    assert!(service_text.contains("Настройки чата"));
    assert!(
        service.fields["reply_markup"]
            .to_string()
            .contains(&format!("start=cfg_{GROUP}"))
    );
    for cmd in ["changelog_post", "qsettings", "qpack"] {
        assert!(!normal.contains(&format!("/{cmd} ")), "{cmd}");
    }
}

#[tokio::test]
async fn release_announcements_respect_opt_in_and_concurrent_startup() {
    use slovobot_pro::bot::releases::announce_releases;

    const GROUP: i64 = -1008880144;
    const OTHER_GROUP: i64 = -1008880145;
    const ADMIN: i64 = 880046;
    const USER: i64 = 880047;
    let Some(ctx) = TestContext::new(&[GROUP, OTHER_GROUP], &[ADMIN, USER]).await else {
        return;
    };
    ctx.mock
        .set_response("getChatMember", member(USER, "member"));
    ctx.send(message(OTHER_GROUP, 1, USER, "/changelog_post"))
        .await;
    let response = only_request(&ctx.mock, "sendMessage");
    assert!(
        response.fields["text"]
            .as_str()
            .unwrap()
            .contains("Только администраторы")
    );

    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 1, USER, "/changelog_status")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("выключена")
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 2, ADMIN, "/changelog_post")).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 2, ADMIN, "/changelog_post")).await;
    assert!(
        ctx.mock.requests("sendMessage").is_empty(),
        "replayed command must not toggle again"
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 3, USER, "/changelog_status")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("включена")
    );
    ctx.mock.take_requests();
    announce_releases(&ctx.bot, &ctx.state).await.unwrap();
    assert!(
        ctx.mock.take_requests().is_empty(),
        "opt-in starts at the installed release"
    );

    // Simulate the checkpoint retained from the previous public deployment.
    let public_versions: Vec<&str> = include_str!("../CHANGELOG.md")
        .split("\n## [")
        .skip(1)
        .filter_map(|section| {
            let (heading, notes) = section.split_once('\n')?;
            let (version, _) = heading.split_once(']')?;
            if !version.starts_with(|c: char| c.is_ascii_digit()) {
                return None;
            }
            let is_shadow = notes
                .lines()
                .take_while(|line| !line.trim().starts_with("### "))
                .any(|line| line.trim() == "<!-- shadow -->");
            (!is_shadow).then_some(version)
        })
        .collect();
    let latest_public = public_versions[0];
    let previous: Vec<i32> = public_versions[1]
        .split('.')
        .map(|part| part.parse().unwrap())
        .collect();
    sqlx::query("UPDATE chats SET release_notification_version = $1, bot_status = 'administrator' WHERE chat_id = $2")
        .bind(&previous).bind(GROUP).execute(ctx.pool()).await.unwrap();
    sqlx::query("UPDATE chats SET release_notification_version = $1 WHERE chat_id = $2")
        .bind(&previous)
        .bind(OTHER_GROUP)
        .execute(ctx.pool())
        .await
        .unwrap();

    let (a, b) = tokio::join!(
        announce_releases(&ctx.bot, &ctx.state),
        announce_releases(&ctx.bot, &ctx.state)
    );
    a.unwrap();
    b.unwrap();
    let post = only_request(&ctx.mock, "sendMessage");
    assert_eq!(post.fields["chat_id"].as_i64(), Some(GROUP));
    assert!(
        post.fields["text"]
            .as_str()
            .unwrap()
            .contains(&format!("<b>Словобот v{latest_public}</b>"))
    );
    assert!(
        post.fields["text"]
            .as_str()
            .unwrap()
            .contains("/releases/tag/v")
    );

    ctx.mock.take_requests();
    // Re-running announce_releases must send nothing (including when current is a shadow release).
    announce_releases(&ctx.bot, &ctx.state).await.unwrap();
    assert!(
        ctx.mock.take_requests().is_empty(),
        "already-announced or shadow releases must not send another post"
    );

    ctx.send(message(GROUP, 4, ADMIN, "/changelog_post")).await;
    let response = only_request(&ctx.mock, "sendMessage");
    assert!(
        response.fields["text"]
            .as_str()
            .unwrap()
            .contains("выключена")
    );
    ctx.mock.take_requests();
    announce_releases(&ctx.bot, &ctx.state).await.unwrap();
    assert!(ctx.mock.take_requests().is_empty());
    let enabled: bool =
        sqlx::query_scalar("SELECT release_notifications FROM chats WHERE chat_id = $1")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert!(!enabled);

    // MigrateToChatId during release announcement must migrate the chat, preserve the
    // subscription, roll back the undelivered version, and deliver to the new supergroup.
    const OLD_BASIC_GROUP: i64 = -8880244;
    const NEW_SUPERGROUP: i64 = -1008880244;
    let Some(mig_ctx) = TestContext::new(&[OLD_BASIC_GROUP, NEW_SUPERGROUP], &[ADMIN]).await else {
        return;
    };
    sqlx::query(
        "INSERT INTO chats (chat_id, chat_type, bot_status, release_notifications, release_notification_version)
         VALUES ($1, 'group', 'administrator', TRUE, $2)
         ON CONFLICT (chat_id) DO UPDATE SET
             bot_status = 'administrator',
             release_notifications = TRUE,
             release_notification_version = EXCLUDED.release_notification_version",
    )
    .bind(OLD_BASIC_GROUP)
    .bind(&previous)
    .execute(mig_ctx.pool())
    .await
    .unwrap();
    mig_ctx.mock.enqueue(
        "sendMessage",
        400,
        json!({
            "ok": false,
            "error_code": 400,
            "description": "Bad Request: group chat was upgraded to a supergroup chat",
            "parameters": {"migrate_to_chat_id": NEW_SUPERGROUP}
        }),
    );
    let needs_retry = announce_releases(&mig_ctx.bot, &mig_ctx.state)
        .await
        .unwrap();
    assert!(needs_retry);
    let old_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM chats WHERE chat_id = $1)")
            .bind(OLD_BASIC_GROUP)
            .fetch_one(mig_ctx.pool())
            .await
            .unwrap();
    assert!(!old_exists);
    mig_ctx.mock.take_requests();
    let second_retry = announce_releases(&mig_ctx.bot, &mig_ctx.state)
        .await
        .unwrap();
    assert!(!second_retry);
    let migrated_post = only_request(&mig_ctx.mock, "sendMessage");
    assert_eq!(
        migrated_post.fields["chat_id"].as_i64(),
        Some(NEW_SUPERGROUP)
    );
    let still_subscribed: bool =
        sqlx::query_scalar("SELECT release_notifications FROM chats WHERE chat_id = $1")
            .bind(NEW_SUPERGROUP)
            .fetch_one(mig_ctx.pool())
            .await
            .unwrap();
    assert!(still_subscribed);
}

#[tokio::test]
async fn quoting_documents_renders_a_card_without_fetching_the_file() {
    const GROUP: i64 = -1008880154;
    const USER: i64 = 880054;
    let Some(ctx) = TestContext::new(&[GROUP, USER], &[USER]).await else {
        return;
    };
    let mut document = message(GROUP, 1, USER, "");
    document.as_object_mut().unwrap().remove("text");
    document["document"] = json!({
        "file_id": "quote_document",
        "file_unique_id": "unique_quote_document",
        "file_name": "example.pdf",
        "mime_type": "application/pdf",
        "file_size": 1024
    });
    ctx.send(document.clone()).await;
    sqlx::query("UPDATE messages SET special_payload = NULL WHERE chat_id = $1 AND message_id = 1")
        .bind(GROUP)
        .execute(ctx.pool())
        .await
        .unwrap();
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 2, USER, "/q"), document.clone()))
        .await;
    ctx.drain().await;
    let original_card = sent_quote_sticker(&ctx.mock, GROUP);
    assert!(
        !ctx.mock
            .requests("getFile")
            .iter()
            .any(|request| { request.fields.get("file_id") == Some(&json!("quote_document")) })
    );
    ctx.mock.take_requests();
    document["document"]["file_name"] = json!("renamed.pdf");
    ctx.send(reply(message(GROUP, 3, USER, "/q"), document))
        .await;
    ctx.drain().await;
    assert_ne!(original_card, sent_quote_sticker(&ctx.mock, GROUP));
    assert!(
        !ctx.mock
            .requests("getFile")
            .iter()
            .any(|request| { request.fields.get("file_id") == Some(&json!("quote_document")) })
    );
}

#[tokio::test]
async fn quote_rendering_and_forward_batch() {
    const GROUP: i64 = -1008880131;
    const USER: i64 = 880031;
    let Some(mut ctx) = TestContext::new(&[GROUP, USER], &[USER]).await else {
        return;
    };

    let original = message(GROUP, 1, USER, "Original message");
    ctx.send(original.clone()).await;
    ctx.send(reply(message(GROUP, 2, USER, "/q"), original.clone()))
        .await;
    ctx.drain().await;
    let before_edit = sent_quote_sticker(&ctx.mock, GROUP);
    let metrics = ctx.state.metrics.render_prometheus(ctx.pool());
    assert!(metrics.contains("slovobot_command_duration_ms_count 1\n"));
    assert!(metrics.contains("slovobot_commands_by_name_total{command=\"q\"} 1\n"));
    assert!(metrics.contains("slovobot_quote_render_duration_ms_bucket{le=\"+Inf\"} 1\n"));
    assert!(metrics.contains("slovobot_quote_render_duration_ms_count 1\n"));
    assert!(metrics.lines().any(|line| {
        line.strip_prefix("slovobot_quote_render_duration_ms_sum ")
            .is_some_and(|sum| sum.parse::<u64>().is_ok())
    }));
    ctx.mock.take_requests();

    let mut edited = message(GROUP, 1, USER, "Edited message");
    edited["edit_date"] = json!(edited["date"].as_i64().unwrap() + 1);
    ctx.edit(edited).await;
    let archived: String =
        sqlx::query_scalar("SELECT text FROM messages WHERE chat_id = $1 AND message_id = 1")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(archived, "Edited message");

    ctx.send(reply(message(GROUP, 3, USER, "/q"), original.clone()))
        .await;
    ctx.drain().await;
    assert_ne!(
        sent_quote_sticker(&ctx.mock, GROUP),
        before_edit,
        "rendering the same reply must use the edited archive text"
    );
    ctx.mock.take_requests();

    ctx.send(reply(message(GROUP, 4, USER, "/q i"), original))
        .await;
    ctx.drain().await;
    let images = ctx.mock.requests("sendPhoto");
    assert_eq!(images.len(), 1);
    assert_eq!(images[0].fields["chat_id"], GROUP);
    assert!(
        images[0].files.iter().any(|file| {
            let bytes = &file.bytes;
            bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR"
        }),
        "backdrop quote must be a valid PNG photo"
    );
    ctx.mock.take_requests();

    let first = message(GROUP, 10, USER, "Before the album");
    let last = message(GROUP, 14, USER, "After the album");
    ctx.send(first.clone()).await;
    for id in 11..=13 {
        ctx.send(album_photo(GROUP, id, USER, "group-album")).await;
    }
    ctx.send(last.clone()).await;
    ctx.send(message(GROUP, 15, USER, "Outside the quote"))
        .await;
    ctx.send(reply(message(GROUP, 50, USER, "/q 3 t"), first.clone()))
        .await;
    ctx.drain().await;
    let forward = sent_quote_sticker(&ctx.mock, GROUP);
    ctx.mock.take_requests();

    ctx.send(reply(message(GROUP, 51, USER, "/q -3 t"), last))
        .await;
    ctx.drain().await;
    assert_eq!(sent_quote_sticker(&ctx.mock, GROUP), forward);
    ctx.mock.take_requests();

    sqlx::query("DELETE FROM messages WHERE chat_id = $1 AND message_id = 10")
        .bind(GROUP)
        .execute(ctx.pool())
        .await
        .unwrap();
    ctx.send(reply(message(GROUP, 52, USER, "/q 3 t"), first))
        .await;
    ctx.drain().await;
    assert_eq!(sent_quote_sticker(&ctx.mock, GROUP), forward);
    ctx.mock.take_requests();

    Arc::make_mut(&mut ctx.state.cfg).quotes.max_messages = 2;
    sqlx::query("INSERT INTO quote_settings (scope_id, include_media) VALUES ($1, FALSE)")
        .bind(USER)
        .execute(ctx.pool())
        .await
        .unwrap();
    let forward_origin = json!({
        "type": "user", "date": 1_700_000_000, "sender_user": user(USER)
    });
    for id in 20..=22 {
        let mut photo = album_photo(USER, id, USER, "dm-album");
        photo["forward_origin"] = forward_origin.clone();
        ctx.send(photo).await;
    }
    assert!(ctx.mock.requests("sendSticker").is_empty());
    assert_eq!(
        ctx.state
            .dm_forward_batches
            .get(&(USER, USER))
            .unwrap()
            .items
            .len(),
        3
    );
    let mut video_note = message(USER, 23, USER, "");
    video_note.as_object_mut().unwrap().remove("text");
    video_note["video_note"] = json!({
        "file_id": "video-note",
        "file_unique_id": "unique-video-note",
        "length": 100,
        "duration": 3,
        "thumbnail": {
            "file_id": "video-note-preview",
            "file_unique_id": "unique-video-note-preview",
            "width": 100,
            "height": 100
        }
    });
    video_note["forward_origin"] = forward_origin;
    ctx.send(video_note).await;

    let mut interleaved = album_photo(USER, 24, USER, "dm-album");
    interleaved["forward_origin"] = json!({
        "type": "user", "date": 1_700_000_000, "sender_user": user(USER)
    });
    ctx.send(interleaved).await;
    assert_eq!(
        ctx.state
            .dm_forward_batches
            .get(&(USER, USER))
            .unwrap()
            .items
            .len(),
        5
    );
    // The timer takes the batch out of the queue before rendering the sticker.
    // Check that deadline independently of rendering speed.
    tokio::time::timeout(Duration::from_secs(8), async {
        while ctx.state.dm_forward_batches.contains_key(&(USER, USER)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("DM batch must flush at the six-second ceiling despite the longer debounce");
    ctx.drain().await;
    sent_quote_sticker(&ctx.mock, USER);
    assert!(ctx.mock.requests("getFile").is_empty());
    assert!(ctx.state.dm_forward_batches.is_empty());
}

fn sticker(file_id: &str, set_name: Option<&str>) -> Value {
    json!({
        "file_id": file_id, "file_unique_id": format!("{file_id}-unique"),
        "type": "regular", "width": 512, "height": 512, "is_animated": false, "is_video": false,
        "set_name": set_name, "emoji": "😀"
    })
}

fn sticker_set(name: &str, title: &str, stickers: &[Value]) -> Value {
    json!({"name": name, "title": title, "sticker_type": "regular", "stickers": stickers})
}

#[tokio::test]
async fn group_sticker_pack_lifecycle() {
    const GROUP: i64 = -1008880141;
    const ADMIN: i64 = 880041;
    const USER: i64 = 880052;
    const PACK: &str = "g1008880141_p1_by_e2etestbot";
    let Some(ctx) = TestContext::new(&[GROUP], &[ADMIN, USER]).await else {
        return;
    };
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));

    let stickers = (1..=120)
        .map(|index| sticker(&format!("pack-sticker-{index}"), Some(PACK)))
        .collect::<Vec<_>>();
    ctx.mock.enqueue_ok(
        "getStickerSet",
        sticker_set(PACK, "Test pack", &stickers[..1]),
    );
    let source = message(GROUP, 1, USER, "A quote for the pack");
    ctx.send(source.clone()).await;
    ctx.send(reply(message(GROUP, 2, ADMIN, "/qs"), source.clone()))
        .await;
    ctx.drain().await;
    let create = only_request(&ctx.mock, "createNewStickerSet");
    assert_eq!(create.fields["user_id"], ADMIN);
    assert_eq!(create.fields["name"], PACK);
    assert_eq!(create.files.len(), 1);
    assert_eq!(create.files[0].filename, "quote.webp");
    assert_eq!(
        create.fields["stickers"][0]["sticker"],
        format!("attach://{}", create.files[0].field)
    );
    assert!(is_webp(&create.files[0].bytes));
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("(1/120)")
    );
    ctx.mock.take_requests();

    ctx.mock.enqueue_ok(
        "getStickerSet",
        sticker_set(PACK, "Test pack", &stickers[..2]),
    );
    ctx.send(reply(message(GROUP, 3, ADMIN, "/qs"), source.clone()))
        .await;
    ctx.drain().await;
    let add = only_request(&ctx.mock, "addStickerToSet");
    assert_eq!(add.fields["user_id"], ADMIN);
    assert_eq!(add.fields["name"], PACK);
    assert_eq!(add.files.len(), 1);
    assert_eq!(
        add.fields["sticker"]["sticker"],
        format!("attach://{}", add.files[0].field)
    );
    assert!(is_webp(&add.files[0].bytes));
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("(2/120)")
    );
    ctx.mock.take_requests();
    ctx.state.auto_cleanup_secs.insert(GROUP, 45);
    ctx.mock
        .set_response("sendMessage", message(GROUP, 901, BOT_ID, "Pack reply"));

    sqlx::query(
        "UPDATE sticker_packs SET sticker_count = 118 WHERE chat_id = $1 AND pack_index = 1",
    )
    .bind(GROUP)
    .execute(ctx.pool())
    .await
    .unwrap();
    ctx.mock
        .enqueue_ok("getStickerSet", sticker_set(PACK, "Test pack", &stickers));
    ctx.send(reply(message(GROUP, 4, ADMIN, "/qs"), source))
        .await;
    ctx.drain_commands().await;
    assert_eq!(
        only_request(&ctx.mock, "getStickerSet").fields["name"],
        PACK
    );
    assert!(ctx.mock.requests("createNewStickerSet").is_empty());
    assert!(ctx.mock.requests("addStickerToSet").is_empty());
    let overflow = only_request(&ctx.mock, "sendMessage");
    assert!(
        overflow.fields["text"]
            .as_str()
            .unwrap()
            .contains("заполнен (120/120)")
    );
    let markup = &overflow.fields["reply_markup"];
    let callback_data = markup["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap();
    assert!(callback_data.starts_with("qpack:new:"));
    assert_eq!(cleanup_ttl(ctx.pool(), GROUP, 901).await, Some(120));
    let mut panel = message(GROUP, 901, BOT_ID, "Full pack");
    panel["reply_markup"] = markup.clone();
    ctx.mock.take_requests();

    ctx.callback("create-next-pack", ADMIN, callback_data, panel)
        .await;
    let edit = only_request(&ctx.mock, "editMessageText");
    assert!(
        edit.fields["text"]
            .as_str()
            .unwrap()
            .contains("Создан стикерпак #2")
    );
    assert_eq!(cleanup_ttl(ctx.pool(), GROUP, 901).await, None);
    ctx.state.auto_cleanup_secs.insert(GROUP, 0);
    ctx.mock.take_requests();

    ctx.send(message(GROUP, 5, ADMIN, "/qpack rename #1 Новое название"))
        .await;
    ctx.drain().await;
    let rename = only_request(&ctx.mock, "setStickerSetTitle");
    assert_eq!(rename.fields["name"], PACK);
    assert_eq!(rename.fields["title"], "Новое название");
    ctx.mock.take_requests();

    let mut sticker_message = message(GROUP, 6, USER, "");
    sticker_message.as_object_mut().unwrap().remove("text");
    sticker_message["sticker"] = stickers[0].clone();
    ctx.send(sticker_message.clone()).await;
    ctx.mock.enqueue_ok(
        "getStickerSet",
        sticker_set(PACK, "Новое название", &stickers[1..]),
    );
    ctx.send(reply(message(GROUP, 7, ADMIN, "/qd"), sticker_message))
        .await;
    ctx.drain().await;
    assert_eq!(
        only_request(&ctx.mock, "deleteStickerFromSet").fields["sticker"],
        "pack-sticker-1"
    );
    let (title, count): (String, i32) = sqlx::query_as(
        "SELECT pack_title, sticker_count FROM sticker_packs WHERE chat_id = $1 AND pack_index = 1",
    )
    .bind(GROUP)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!((title.as_str(), count), ("Новое название", 119));
    ctx.mock.take_requests();

    ctx.send(message(GROUP, 8, USER, "/qtop")).await;
    ctx.drain().await;
    let top = only_request(&ctx.mock, "sendMessage");
    assert!(top.fields["text"].as_str().unwrap().contains("1 раз"));
    assert!(top.fields["reply_markup"]["inline_keyboard"].is_array());
}

async fn reputation_balance(pool: &PgPool, chat_id: i64, user_id: i64) -> i64 {
    sqlx::query_scalar("SELECT COALESCE((SELECT balance FROM rep_balances WHERE chat_id = $1 AND user_id = $2), 0)")
        .bind(chat_id)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn passive_toxic_roll_requires_an_applied_reputation_decrease() {
    const CHAT: i64 = -1008880142;
    const ALICE: i64 = 880042;
    const BOB: i64 = 880043;
    const CAROL: i64 = 880044;
    let Some(mut ctx) = TestContext::new(&[CHAT], &[ALICE, BOB, CAROL]).await else {
        return;
    };
    ctx.enable_all_modules(&[CHAT]).await;
    let cfg = Arc::make_mut(&mut ctx.state.cfg);
    cfg.reputation.allow_negative_self_balance = false;
    cfg.toxic.backfire_bps = 0;
    cfg.toxic.contagion_bps = 10_000;
    cfg.toxic.knockoff_bps = 0;
    let original = message(CHAT, 1, ALICE, "Привет");
    ctx.send(original.clone()).await;
    ctx.send(reply(message(CHAT, 2, BOB, "Токсик"), original.clone()))
        .await;
    for (id, actor, text, holder) in [
        (3, BOB, "обычный ответ", ALICE),
        (4, BOB, "+", ALICE),
        (5, BOB, "-", ALICE),
        (6, CAROL, "-", CAROL),
    ] {
        ctx.send(reply(message(CHAT, id, actor, text), original.clone()))
            .await;
        let actual: Option<i64> =
            sqlx::query_scalar("SELECT current_user_id FROM toxic_state WHERE chat_id = $1")
                .bind(CHAT)
                .fetch_one(ctx.pool())
                .await
                .unwrap();
        assert_eq!(actual, Some(holder), "reply {text:?} from {actor}");
    }
    assert_eq!(reputation_balance(ctx.pool(), CHAT, CAROL).await, 0);
    assert_eq!(reputation_balance(ctx.pool(), CHAT, ALICE).await, 0);
    let notice = ctx
        .mock
        .requests("sendMessage")
        .into_iter()
        .chain(ctx.mock.requests("editMessageText"))
        .find(|r| {
            r.fields["text"]
                .as_str()
                .is_some_and(|text| text.contains("снял 1 очко"))
        })
        .expect("bot confirms the single-point decrease");
    assert!(!notice.fields["text"].as_str().unwrap().contains("Списано"));
}

fn bot_animation(group: i64, id: i32) -> Value {
    json!({
        "chat": chat(group), "message_id": id, "date": 1_767_225_600, "from": user(BOT_ID),
        "animation": {"file_id": format!("file_{id}"), "file_unique_id": format!("uid_{id}"),
                      "duration": 1, "width": 200, "height": 200, "mime_type": "video/mp4", "file_size": 256}
    })
}

async fn seed_gif_batch(ctx: &TestContext, group: i64, status: &str) {
    sqlx::query(
        "INSERT INTO media_pool (pool_kind, file_unique_id, file_id, source_chat_id, status)
        SELECT 'gif', 'uid_' || n, 'file_' || n, $1, $2 FROM generate_series(1, 5) n",
    )
    .bind(group)
    .bind(status)
    .execute(ctx.pool())
    .await
    .unwrap();
    ctx.mock
        .set_response("getChatMember", member(BOT_ID, "administrator"));
    ctx.mock.set_response("deleteMessages", json!(true));
}

async fn wait_for_animations(ctx: &TestContext, count: usize) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while ctx.mock.requests("sendAnimation").len() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn gif_cleanup_keeps_replies_and_reactions_in_the_right_chat() {
    const GROUP: i64 = -1008880193;
    const OTHER: i64 = -1008880194;
    const USER: i64 = 880093;
    let Some(mut ctx) = TestContext::new(&[GROUP, OTHER], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, OTHER]).await;
    Arc::make_mut(&mut ctx.state.cfg)
        .telegram
        .gif_batch_cleanup_secs = 1;
    seed_gif_batch(&ctx, GROUP, "unreviewed").await;
    for id in 101..=105 {
        ctx.mock
            .enqueue_ok("sendAnimation", bot_animation(GROUP, id));
    }
    ctx.send(message(GROUP, 1, USER, "/gif new 5")).await;
    wait_for_animations(&ctx, 4).await;
    let reaction = serde_json::from_value(json!({
        "chat": chat(GROUP), "message_id": 102, "user": user(USER), "date": 1_767_225_600,
        "old_reaction": [], "new_reaction": [{"type": "emoji", "emoji": "🔥"}]
    }))
    .unwrap();
    let anonymous = serde_json::from_value(json!({
        "chat": chat(GROUP), "message_id": 103, "date": 1_767_225_600,
        "reactions": [{"type": {"type": "emoji", "emoji": "❤"}, "total_count": 1}]
    }))
    .unwrap();
    let (reacted, counted, _, _) = tokio::join!(
        handle_message_reaction(ctx.bot.clone(), reaction, ctx.state.clone()),
        handle_message_reaction_count(anonymous, ctx.state.clone()),
        ctx.send(reply(
            message(GROUP, 200, USER, "Смешно"),
            bot_animation(GROUP, 101)
        )),
        ctx.send(reply(
            message(OTHER, 201, USER, "Другая группа"),
            bot_animation(OTHER, 104)
        )),
    );
    reacted.unwrap();
    counted.unwrap();
    ctx.drain().await;
    assert_eq!(ctx.mock.requests("sendAnimation").len(), 5);
    assert_membership_lookup(&ctx.mock, GROUP, BOT_ID);
    let deletion = only_request(&ctx.mock, "deleteMessages");
    assert_eq!(deletion.fields["chat_id"], GROUP);
    assert_eq!(deletion.fields["message_ids"], json!([104, 105]));
    assert!(ctx.mock.requests("deleteMessage").is_empty());
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_pool WHERE source_chat_id = $1")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(count, 5);
}

#[tokio::test]
async fn gif_cleanup_skips_disabled_single_and_unobservable_batches() {
    const GROUP: i64 = -1008880195;
    const USER: i64 = 880095;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    seed_gif_batch(&ctx, GROUP, "approved").await;
    assert_eq!(ctx.state.cfg.telegram.gif_batch_cleanup_secs, 0);
    for (id, command, count, delay, admin) in [
        (1, "/gif 2", 2, 0, true),
        (2, "/gif", 1, 1, true),
        (3, "/gif 2", 2, 1, false),
        (4, "/gif 2", 2, 1, true),
    ] {
        ctx.mock.take_requests();
        Arc::make_mut(&mut ctx.state.cfg)
            .telegram
            .gif_batch_cleanup_secs = delay;
        if !admin {
            ctx.mock
                .enqueue_ok("getChatMember", member(BOT_ID, "member"));
        }
        for offset in 0..count {
            ctx.mock
                .enqueue_ok("sendAnimation", bot_animation(GROUP, id * 100 + offset));
        }
        ctx.send(message(GROUP, id, USER, command)).await;
        ctx.drain().await;
        assert_eq!(ctx.mock.requests("sendAnimation").len(), count as usize);
        if delay > 0 && count > 1 && admin {
            assert_eq!(
                only_request(&ctx.mock, "deleteMessages").fields["message_ids"],
                json!([400, 401])
            );
        } else {
            assert!(ctx.mock.requests("deleteMessages").is_empty());
        }
    }
}

#[tokio::test]
async fn gif_cleanup_aborts_when_updates_stop_or_the_bot_shuts_down() {
    const GROUP: i64 = -1008880196;
    const USER: i64 = 880096;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    Arc::make_mut(&mut ctx.state.cfg)
        .telegram
        .gif_batch_cleanup_secs = 60;
    seed_gif_batch(&ctx, GROUP, "approved").await;
    for id in [1, 2] {
        ctx.mock.take_requests();
        for offset in 1..=2 {
            ctx.mock
                .enqueue_ok("sendAnimation", bot_animation(GROUP, id * 100 + offset));
        }
        ctx.send(message(GROUP, id, USER, "/gif 2")).await;
        wait_for_animations(&ctx, 2).await;
        if id == 1 {
            ctx.state.gif_cleanup.cancel_all();
        } else {
            ctx.state.shutdown.cancel();
        }
        tokio::time::timeout(Duration::from_secs(5), ctx.drain())
            .await
            .unwrap();
        assert!(ctx.mock.requests("deleteMessages").is_empty());
    }
}

#[tokio::test]
async fn reputation_media_toxic_and_edited_nofuck() {
    const CHAT: i64 = -1008880121;
    const ALICE: i64 = 880021;
    const BOB: i64 = 880022;
    const ADMIN: i64 = 880023;
    let Some(mut ctx) = TestContext::new(&[CHAT], &[ALICE, BOB, ADMIN]).await else {
        return;
    };
    ctx.enable_all_modules(&[CHAT]).await;
    let cfg = Arc::make_mut(&mut ctx.state.cfg);
    cfg.toxic.backfire_bps = 0;
    cfg.toxic.contagion_bps = 0;
    cfg.toxic.knockoff_bps = 0;

    let alice_message = |id, text| {
        let mut msg = message(CHAT, id, ALICE, text);
        msg["from"]["first_name"] = json!("Алиса");
        msg
    };
    let original = alice_message(1, "Привет");
    ctx.send(original.clone()).await;
    for (id, input) in [(31, "молодец"), (32, "🦄"), (33, "кринж")] {
        ctx.send(reply(message(CHAT, id, BOB, input), original.clone()))
            .await;
    }
    assert!(ctx.mock.requests("sendMessage").is_empty());
    assert_eq!(reputation_balance(ctx.pool(), CHAT, ALICE).await, 0);
    ctx.send(reply(message(CHAT, 2, BOB, "+"), original.clone()))
        .await;
    let notification = only_request(&ctx.mock, "sendMessage");
    assert_eq!(notification.fields["chat_id"], CHAT);
    assert!(
        notification.fields["text"]
            .as_str()
            .unwrap()
            .contains("повысил репутацию Алиса (1)")
    );
    assert_eq!(reputation_balance(ctx.pool(), CHAT, ALICE).await, 1);

    ctx.mock.take_requests();
    ctx.send(reply(alice_message(3, "+"), original.clone()))
        .await;
    assert!(ctx.mock.requests("sendMessage").is_empty());
    assert_eq!(reputation_balance(ctx.pool(), CHAT, ALICE).await, 1);

    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.send(message(CHAT, 4, ADMIN, "/rating_commands + add годнейше"))
        .await;
    let custom: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM rep_triggers WHERE chat_id = $1 AND trigger_text = 'годнейше' AND delta = 1)",
    )
    .bind(CHAT)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert!(custom);
    sqlx::query("UPDATE rep_cooldowns SET cooldown_until = NOW() - INTERVAL '1 second' WHERE chat_id = $1 AND giver_id = $2")
        .bind(CHAT)
        .bind(BOB)
        .execute(ctx.pool())
        .await
        .unwrap();
    let second_post = alice_message(40, "Второе сообщение");
    ctx.send(second_post.clone()).await;
    ctx.state.aggregated_slots.clear();
    ctx.mock.take_requests();
    ctx.send(reply(message(CHAT, 5, BOB, "годнейше"), second_post))
        .await;
    assert_eq!(reputation_balance(ctx.pool(), CHAT, ALICE).await, 2);
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("повысил репутацию Алиса (2)")
    );
    ctx.mock.take_requests();
    ctx.send(message(CHAT, 6, BOB, "/rating")).await;
    let leaderboard = only_request(&ctx.mock, "sendMessage");
    let text = leaderboard.fields["text"].as_str().unwrap();
    assert!(text.contains("Рейтинг") && text.contains("1. Алиса: 2"));

    for (n, kind, vote, status, expected, score) in [
        (
            10,
            "gif",
            "+",
            "approved",
            "Гифка одобрена ✅ (рейтинг: 1)",
            1,
        ),
        (
            11,
            "sticker",
            "+",
            "approved",
            "Стикер одобрен ✅ (рейтинг: 1)",
            1,
        ),
        (
            12,
            "sticker",
            "-",
            "banned",
            "Стикер скрыт из пула 🚫 (рейтинг: -1)",
            -1,
        ),
    ] {
        let file_id = format!("stage2-media-{n}");
        let unique_id = format!("{file_id}-unique");
        let media_id: i64 = sqlx::query_scalar(
            "INSERT INTO media_pool (pool_kind, file_unique_id, file_id, source_chat_id) VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(kind)
        .bind(&unique_id)
        .bind(&file_id)
        .bind(CHAT)
        .fetch_one(ctx.pool())
        .await
        .unwrap();
        slovobot_pro::db::media_pool::record_bot_sent_media(ctx.pool(), CHAT, n, media_id)
            .await
            .unwrap();
        let mut sent = message(CHAT, n, BOT_ID, "");
        sent.as_object_mut().unwrap().remove("text");
        if kind == "gif" {
            sent["animation"] = json!({
                "file_id": file_id, "file_unique_id": unique_id,
                "duration": 1, "width": 200, "height": 200,
            });
        } else {
            sent["sticker"] = sticker(&file_id, None);
        }
        ctx.mock.take_requests();
        ctx.send(reply(message(CHAT, n + 20, BOB, vote), sent))
            .await;
        let response = only_request(&ctx.mock, "sendMessage");
        assert_eq!(response.fields["chat_id"], CHAT);
        assert_eq!(response.fields["text"], expected);
        let actual: (String, i32) =
            sqlx::query_as("SELECT status, score FROM media_pool WHERE id = $1")
                .bind(media_id)
                .fetch_one(ctx.pool())
                .await
                .unwrap();
        assert_eq!(actual, (status.to_owned(), score));
    }

    ctx.mock.take_requests();
    ctx.send(message(CHAT, 40, BOB, "/toxic")).await;
    assert!(ctx.mock.requests("sendMessage").iter().any(|r| {
        r.fields["text"]
            .as_str()
            .is_some_and(|s| s.contains("Ответьте словом «Токсик»"))
    }));
    ctx.mock.take_requests();
    let mut bob_toxic = message(CHAT, 41, BOB, "Токсик");
    bob_toxic["from"]["username"] = json!("bob_toxic_user");
    let mut original_with_username = original;
    original_with_username["from"]["username"] = json!("alice_toxic_user");
    ctx.send(reply(bob_toxic, original_with_username)).await;
    let toxic: Option<i64> =
        sqlx::query_scalar("SELECT current_user_id FROM toxic_state WHERE chat_id = $1")
            .bind(CHAT)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(toxic, Some(ALICE));
    let toxic_notices = ctx.mock.requests("sendMessage");
    assert!(!toxic_notices.is_empty());
    let toxic_text = toxic_notices[0].fields["text"].as_str().unwrap();
    assert!(
        !toxic_text.contains('@'),
        "toxic notice must not ping usernames: {toxic_text}"
    );

    ctx.send(alice_message(50, "/nomat")).await;
    assert!(ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
    ctx.mock.take_requests();
    let now = chrono::Utc::now().timestamp();
    let mut forwarded = alice_message(51, "блять");
    forwarded["date"] = json!(now);
    forwarded["forward_origin"] = json!({
        "type": "hidden_user", "sender_user_name": "Someone", "date": now - 60
    });
    ctx.send(forwarded).await;
    let mut delayed = alice_message(49, "блять");
    delayed["date"] = json!(now - 60);
    ctx.send(delayed.clone()).await;
    delayed["edit_date"] = json!(now);
    ctx.edit(delayed).await;
    assert!(ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
    assert!(ctx.mock.requests("sendMessage").is_empty());

    let mut clean = alice_message(52, "Добрый день");
    clean["from"]["username"] = json!("alice_nofuck_user");
    clean["date"] = json!(now);
    ctx.send(clean.clone()).await;
    let before = ctx
        .state
        .metrics
        .nofuck_violations_total
        .load(Ordering::Relaxed);
    ctx.mock.take_requests();
    let mut edited = clean;
    edited["text"] = json!("блять");
    edited["edit_date"] = json!(edited["date"].as_i64().unwrap() + 1);
    ctx.edit(edited).await;
    let responses = ctx.mock.requests("sendMessage");
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].fields["chat_id"], CHAT);
    let nofuck_text = responses[0].fields["text"].as_str().unwrap();
    assert!(nofuck_text.contains("нарушил условия вызова"));
    assert!(
        !nofuck_text.contains('@'),
        "nofuck violation notice must not ping usernames: {nofuck_text}"
    );
    let dm_count = responses
        .iter()
        .filter(|r| r.fields["chat_id"] == ALICE)
        .count();
    assert_eq!(dm_count, 0);
    assert_eq!(
        ctx.state
            .metrics
            .nofuck_violations_total
            .load(Ordering::Relaxed),
        before + 1
    );
    let challenge: (bool, i32) = sqlx::query_as(
        "SELECT active, violations FROM nofuck_challenges WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(CHAT)
    .bind(ALICE)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(challenge, (false, 1));
}

#[tokio::test]
async fn nofuck_hardcore_counts_edits_of_older_messages() {
    const CHAT: i64 = -1008880181;
    const ALICE: i64 = 880081;
    const ADMIN: i64 = 880082;
    let Some(ctx) = TestContext::new(&[CHAT], &[ALICE, ADMIN]).await else {
        return;
    };
    ctx.enable_all_modules(&[CHAT]).await;
    ctx.send(message(CHAT, 1, ALICE, "Привет")).await;
    ctx.send(message(CHAT, 2, ALICE, "/nomat")).await;
    assert!(ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
    let now = chrono::Utc::now().timestamp();
    let mut older = message(CHAT, 3, ALICE, "Добрый вечер");
    older["date"] = json!(now - 60);
    ctx.send(older.clone()).await;
    older["text"] = json!("блять");
    older["edit_date"] = json!(now);
    ctx.mock.take_requests();
    ctx.edit(older.clone()).await;
    assert!(
        ctx.state.active_nofuck.contains(&(CHAT, ALICE)),
        "an edit of an older message is ignored by default"
    );
    assert!(ctx.mock.requests("sendMessage").is_empty());

    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.send(message(CHAT, 4, ADMIN, "/nofuck_hardcore")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .starts_with("Хардкор-режим «Без мата» включен")
    );
    ctx.mock.take_requests();
    older["edit_date"] = json!(now + 1);
    ctx.edit(older).await;
    assert!(!ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
    assert!(ctx.mock.requests("sendMessage").iter().any(|r| {
        r.fields["text"]
            .as_str()
            .is_some_and(|text| text.contains("нарушил условия вызова"))
    }));
}

#[tokio::test]
async fn rating_old_profane_message_preserves_archive_and_nofuck_streak() {
    const CHAT: i64 = -1008880225;
    const ALICE: i64 = 880225;
    const BOB: i64 = 880226;
    let Some(ctx) = TestContext::new(&[CHAT], &[ALICE, BOB]).await else {
        return;
    };
    ctx.enable_all_modules(&[CHAT]).await;

    let now = chrono::Utc::now().timestamp();
    let mut old_profane = message(CHAT, 10, ALICE, "ну и пиздец");
    old_profane["date"] = json!(now - 300);
    old_profane["from"]["username"] = json!("alice_user");
    ctx.send(old_profane.clone()).await;

    let (before_created, before_edited): (
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT created_at, edited_at FROM messages WHERE chat_id = $1 AND message_id = 10",
    )
    .bind(CHAT)
    .fetch_one(ctx.pool())
    .await
    .unwrap();

    // Start Alice's challenge after the old profane message.
    ctx.send(message(CHAT, 11, ALICE, "/nomat")).await;
    assert!(ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
    let started_before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT started_at FROM nofuck_challenges WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(CHAT)
    .bind(ALICE)
    .fetch_one(ctx.pool())
    .await
    .unwrap();

    // Configure positive and negative emoji triggers.
    ctx.mock
        .set_response("getChatMember", member(ALICE, "administrator"));
    ctx.send(message(CHAT, 12, ALICE, "/rating_commands emoji + add 👍"))
        .await;
    ctx.mock
        .set_response("getChatMember", member(ALICE, "administrator"));
    ctx.send(message(CHAT, 13, ALICE, "/rating_commands emoji - add 👎"))
        .await;

    // 1. Reply "+" on Alice's old profane post + redelivery of same update.
    ctx.mock.take_requests();
    let mut plus_reply = message(CHAT, 14, BOB, "+");
    plus_reply["from"]["username"] = json!("bob_voter");
    ctx.send(reply(plus_reply.clone(), old_profane.clone()))
        .await;
    let notice = only_request(&ctx.mock, "sendMessage");
    let notice_text = notice.fields["text"].as_str().unwrap();
    assert!(!notice_text.contains("@alice_user") && !notice_text.contains("@bob_voter"));
    assert!(!notice_text.contains("нарушил"));
    assert!(notice.fields.get("reply_parameters").is_none());

    // Redelivery of the exact same reply vote must not change reputation again.
    ctx.mock.take_requests();
    ctx.send(reply(plus_reply, old_profane.clone())).await;
    let balance_after_reply: i64 =
        sqlx::query_scalar("SELECT balance FROM rep_balances WHERE chat_id = $1 AND user_id = $2")
            .bind(CHAT)
            .bind(ALICE)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(balance_after_reply, 1);

    // 2. Reaction rejection while Bob is on cooldown on another post must NOT reply to Alice's post!
    let mut old_profane_2 = message(CHAT, 15, ALICE, "еще одно старое сообщение");
    old_profane_2["date"] = json!(now - 200);
    old_profane_2["from"]["username"] = json!("alice_user");
    ctx.send(old_profane_2.clone()).await;
    let make_reaction = |emoji: &str| {
        let payload = json!({
            "chat": old_profane_2["chat"],
            "message_id": 15,
            "user": {"id": BOB, "is_bot": false, "first_name": "Bob", "username": "bob_voter"},
            "date": now,
            "old_reaction": [],
            "new_reaction": [{"type": "emoji", "emoji": emoji}],
        });
        let update: Update = serde_json::from_str(&format!(
            r#"{{"update_id":99,"message_reaction":{payload}}}"#
        ))
        .unwrap();
        let teloxide::types::UpdateKind::MessageReaction(reaction) = update.kind else {
            panic!("expected reaction");
        };
        reaction
    };

    ctx.mock.take_requests();
    handle_message_reaction(ctx.bot.clone(), make_reaction("👍"), ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    let cooldown_notice = only_request(&ctx.mock, "sendMessage");
    assert!(cooldown_notice.fields.get("reply_parameters").is_none());
    assert!(
        cooldown_notice.fields["text"]
            .as_str()
            .unwrap()
            .contains("секунд")
    );

    // Clear cooldown, test negative reaction on old profane post + redelivery.
    sqlx::query("DELETE FROM rep_cooldowns WHERE chat_id = $1")
        .bind(CHAT)
        .execute(ctx.pool())
        .await
        .unwrap();
    ctx.state.aggregated_slots.clear();
    ctx.mock.take_requests();
    handle_message_reaction(ctx.bot.clone(), make_reaction("👎"), ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    let neg_notice = only_request(&ctx.mock, "sendMessage");
    assert!(neg_notice.fields.get("reply_parameters").is_none());
    let neg_text = neg_notice.fields["text"].as_str().unwrap();
    assert!(!neg_text.contains("@alice_user") && !neg_text.contains("@bob_voter"));

    // Redelivery of the exact same negative reaction must be deduplicated without changing balance.
    sqlx::query("DELETE FROM rep_cooldowns WHERE chat_id = $1")
        .bind(CHAT)
        .execute(ctx.pool())
        .await
        .unwrap();
    ctx.state.aggregated_slots.clear();
    ctx.mock.take_requests();
    handle_message_reaction(ctx.bot.clone(), make_reaction("👎"), ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    assert!(ctx.mock.requests("sendMessage").is_empty());
    let balance_after_dup_reaction: i64 =
        sqlx::query_scalar("SELECT balance FROM rep_balances WHERE chat_id = $1 AND user_id = $2")
            .bind(CHAT)
            .bind(ALICE)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(balance_after_dup_reaction, 0);

    // Verify Alice's streak, started_at, and archive timestamps are completely untouched.
    assert!(ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
    let (active_after, started_after): (bool, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "SELECT active, started_at FROM nofuck_challenges WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(CHAT)
    .bind(ALICE)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert!(active_after);
    assert_eq!(started_after, started_before);

    let (after_created, after_edited): (
        chrono::DateTime<chrono::Utc>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as(
        "SELECT created_at, edited_at FROM messages WHERE chat_id = $1 AND message_id = 10",
    )
    .bind(CHAT)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(after_created, before_created);
    assert_eq!(after_edited, before_edited);

    // Control check: a genuinely new profane message by Alice DOES break her streak.
    ctx.mock.take_requests();
    let mut new_profane = message(CHAT, 20, ALICE, "блять");
    new_profane["date"] = json!(now + 10);
    ctx.send(new_profane).await;
    assert!(!ctx.state.active_nofuck.contains(&(CHAT, ALICE)));
}

#[tokio::test]
async fn otlp_exports_correlated_spans_without_private_fields() {
    use slovobot_pro::observability::otel::{OtelConfig, OtelLayer};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::prelude::*;

    const GROUP: i64 = -1008880171;
    const USER: i64 = 880071;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (finished, mut finish) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut spans = Vec::new();
        loop {
            let (mut socket, _) = tokio::select! {
                _ = &mut finish => break,
                connection = listener.accept() => connection.unwrap(),
            };
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            let (header_end, length) = loop {
                let count = socket.read(&mut chunk).await.unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                    assert!(headers.starts_with("POST /v1/traces "));
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    break (end + 4, length);
                }
            };
            while bytes.len() < header_end + length {
                let count = socket.read(&mut chunk).await.unwrap();
                assert_ne!(count, 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let body: serde_json::Value =
                serde_json::from_slice(&bytes[header_end..header_end + length]).unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                .await
                .unwrap();
            let batch = body["resourceSpans"][0]["scopeSpans"][0]["spans"]
                .as_array()
                .unwrap();
            assert_eq!(
                body["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
                "test"
            );
            spans.extend(batch.iter().cloned());
        }
        spans
    });
    let config = OtelConfig::new(format!("http://{address}"), "test".into(), None);
    let (layer, handle) = OtelLayer::new(config, Arc::clone(&ctx.state.metrics)).unwrap();
    // Keep callsite interest scoped while other tests use the same commands without tracing.
    let _untraced = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let subscriber = tracing_subscriber::registry().with(layer);
    async {
        let source = message(GROUP, 17, USER, "private text");
        ctx.send(source.clone()).await;
        ctx.send(reply(message(GROUP, 18, USER, "/q"), source))
            .await;
        ctx.drain().await;
    }
    .with_subscriber(subscriber)
    .await;
    sent_quote_sticker(&ctx.mock, GROUP);
    handle.shutdown(Duration::from_secs(2)).await;
    finished.send(()).unwrap();
    let spans = tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();
    let command = spans
        .iter()
        .find(|s| s["name"] == "tg.command")
        .unwrap_or_else(|| panic!("missing tg.command in {spans:?}"));
    let quote = spans
        .iter()
        .find(|s| s["name"] == "quote.render")
        .unwrap_or_else(|| panic!("missing quote.render in {spans:?}"));
    assert!(
        command["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|attr| {
                attr["key"] == "slovobot.offloaded" && attr["value"]["boolValue"] == true
            })
    );
    assert!(
        spans.iter().any(|span| {
            span["name"] == "tg.update" && span["spanId"] == command["parentSpanId"]
        }),
        "missing update parent in {spans:?}"
    );
    assert!(spans.iter().any(|span| span["name"] == "db.ingest"));
    assert_eq!(command["traceId"], quote["traceId"]);
    assert_eq!(command["spanId"], quote["parentSpanId"]);
    assert_eq!(command["traceId"].as_str().unwrap().len(), 32);
    assert_eq!(quote["spanId"].as_str().unwrap().len(), 16);
    let serialized = Value::Array(spans).to_string();
    assert!(!serialized.contains("private text"));
    assert!(!serialized.contains("chat_id"));
    assert!(!serialized.contains("user_id"));
}

#[tokio::test]
async fn word_stats_exclude_forwards_and_dms_track_edits_and_cap_top_at_20() {
    const GROUP_X: i64 = -1008880231;
    const GROUP_Y: i64 = -1008880232;
    const ALICE: i64 = 880231;
    const BOB: i64 = 880232;
    let Some(ctx) = TestContext::new(&[GROUP_X, GROUP_Y, ALICE], &[ALICE, BOB]).await else {
        return;
    };

    // Group X: Alice regular message + duplicate redelivery + Bob regular message.
    let alice_msg = message(GROUP_X, 1, ALICE, "компилятор компилятор");
    ctx.send(alice_msg.clone()).await;
    ctx.send(alice_msg.clone()).await; // redelivery must not double-count
    ctx.send(message(GROUP_X, 2, BOB, "паяльник паяльник паяльник"))
        .await;

    // Group X: forwarded message by Alice MUST NOT count toward /me or group /top.
    let mut fwd = message(GROUP_X, 3, ALICE, "пересылка пересылка пересылка");
    fwd["forward_origin"] =
        json!({"type": "hidden_user", "date": 1_767_100_000, "sender_user_name": "Someone"});
    ctx.send(fwd).await;

    // Group Y: Alice regular message.
    ctx.send(message(
        GROUP_Y,
        1,
        ALICE,
        "телеметрия телеметрия телеметрия телеметрия",
    ))
    .await;

    // DM messages & DM forwards by Alice MUST NOT count toward global /me or DM /top.
    ctx.send(message(
        ALICE,
        1,
        ALICE,
        "личное личное личное личное личное",
    ))
    .await;

    // Check Group X /me for Alice.
    ctx.mock.take_requests();
    ctx.send(message(GROUP_X, 4, ALICE, "/me")).await;
    let group_me = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(group_me.contains("Компилятор (2)"));
    assert!(!group_me.contains("<blockquote"));
    assert!(!group_me.contains("Паяльник"));
    assert!(!group_me.contains("Телеметрия"));
    assert!(!group_me.contains("Пересылка"));
    assert!(!group_me.contains("Личное"));

    // Check DM /me and /start me for Alice.
    ctx.mock.take_requests();
    ctx.send(message(ALICE, 2, ALICE, "/me")).await;
    let dm_me = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(dm_me.contains("Телеметрия (4)"));
    assert!(dm_me.contains("Компилятор (2)"));
    assert!(dm_me.contains("Топ-20 ваших частых слов: /top"));
    assert!(!dm_me.contains("<blockquote"));
    assert!(!dm_me.contains("Пересылка"));
    assert!(!dm_me.contains("Личное"));

    ctx.mock.take_requests();
    ctx.send(message(ALICE, 3, ALICE, "/start me")).await;
    let start_me = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(start_me.contains("Телеметрия (4)"));
    assert!(start_me.contains("Компилятор (2)"));

    // Edit Alice's message in Group X: old count replaced by new text; redelivery idempotent.
    let mut edited = alice_msg.clone();
    edited["text"] = json!("компилятор интерпретатор");
    edited["edit_date"] = json!(1_767_100_100);
    ctx.edit(edited.clone()).await;
    ctx.edit(edited).await;

    ctx.mock.take_requests();
    ctx.send(message(GROUP_X, 5, ALICE, "/me")).await;
    let group_me_edited = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(group_me_edited.contains("Компилятор (1)"));
    assert!(group_me_edited.contains("Интерпретатор (1)"));

    // Add 25 distinct words in Group X and confirm /top caps at 20.
    let letters: Vec<char> = "абвгдежзийклмнопрстуфхцчш".chars().collect();
    let many_words: String = letters
        .iter()
        .map(|ch| format!("словотест{ch}"))
        .collect::<Vec<_>>()
        .join(" ");
    ctx.send(message(GROUP_X, 6, BOB, &many_words)).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP_X, 7, BOB, "/top")).await;
    let top_text = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(top_text.contains("Топ-20 слов чата"));
    assert!(!top_text.contains("<blockquote expandable>"));
    let word_lines = top_text
        .lines()
        .filter(|line| line.ends_with(')'))
        .filter(|line| {
            line.chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit() || matches!(c, '🥇' | '🥈' | '🥉'))
        })
        .count();
    assert_eq!(
        word_lines, 20,
        "expected exactly 20 lines in /top: {top_text}"
    );

    // Edit Alice's message again so both previous words drop to 0 and confirm rows are deleted.
    let mut edited2 = alice_msg;
    edited2["text"] = json!("ассемблер");
    edited2["edit_date"] = json!(1_767_100_200);
    ctx.edit(edited2).await;

    let leftover_ws: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM word_stats WHERE chat_id = $1 AND user_id = $2 AND word IN ('компилятор', 'интерпретатор')",
    )
    .bind(GROUP_X)
    .bind(ALICE)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    let leftover_cws: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM chat_word_stats WHERE chat_id = $1 AND word IN ('компилятор', 'интерпретатор')",
    )
    .bind(GROUP_X)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(leftover_ws, 0);
    assert_eq!(leftover_cws, 0);
    let user_top = slovobot_pro::db::stats::get_user_top_words(ctx.pool(), ALICE, 20)
        .await
        .unwrap();
    assert!(user_top.iter().any(|w| w.word == "ассемблер" && w.cnt == 1));
    assert!(
        user_top
            .iter()
            .any(|w| w.word == "телеметрия" && w.cnt == 4)
    );
}

#[tokio::test]
async fn command_cooldowns_are_admin_only_post_validation_and_chat_scoped() {
    const GROUP: i64 = -1008880251;
    const OTHER_GROUP: i64 = -1008880252;
    const ADMIN: i64 = 880250;
    const USER_A: i64 = 880251;
    const USER_B: i64 = 880252;
    const OUTSIDER: i64 = 880253;
    let Some(mut ctx) =
        TestContext::new(&[GROUP, OTHER_GROUP], &[ADMIN, USER_A, USER_B, OUTSIDER]).await
    else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, OTHER_GROUP]).await;
    let mut cfg = (*ctx.state.cfg).clone();
    cfg.cooldowns.notice_delete_secs = 1;
    ctx.state.command_cooldowns =
        slovobot_pro::bot::cooldowns::CommandCooldowns::new(&cfg.cooldowns);
    ctx.state.cfg = Arc::new(cfg);

    // Seed USER_A in GROUP and OUTSIDER only in OTHER_GROUP.
    let mut msg_a = message(GROUP, 1, USER_A, "привет");
    msg_a["from"]["username"] = json!("user_a_in_chat");
    ctx.send(msg_a).await;
    let mut msg_out = message(OTHER_GROUP, 1, OUTSIDER, "чужой чат");
    msg_out["from"]["username"] = json!("outsider_nick");
    ctx.send(msg_out).await;

    // 1. Off by default: repeated /help works without blocking.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 2, USER_A, "/help")).await;
    ctx.send(message(GROUP, 3, USER_A, "/help")).await;
    assert_eq!(ctx.mock.requests("sendMessage").len(), 2);

    // 2. Non-admin cannot change cooldowns AND `/cooldown self` is removed (returns usage).
    ctx.mock
        .set_response("getChatMember", member(USER_A, "member"));
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 4, USER_A, "/cooldown user 60"))
        .await;
    let denied = only_request(&ctx.mock, "sendMessage");
    assert!(
        denied.fields["text"]
            .as_str()
            .unwrap()
            .contains("только администраторы")
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 5, USER_A, "/cooldown self 60"))
        .await;
    let self_usage = only_request(&ctx.mock, "sendMessage");
    assert!(
        self_usage.fields["text"]
            .as_str()
            .unwrap()
            .contains("Использование:")
    );

    // 3. Admin configures user=60s, global=30s; cannot target @outsider_nick from OTHER_GROUP.
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 6, ADMIN, "/cooldown user 60"))
        .await;
    ctx.send(message(GROUP, 7, ADMIN, "/cooldown global 30"))
        .await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 8, ADMIN, "/cooldown @outsider_nick 120"))
        .await;
    let not_found = only_request(&ctx.mock, "sendMessage");
    assert!(
        not_found.fields["text"]
            .as_str()
            .unwrap()
            .contains("в текущем чате")
    );

    // 4. Admin targets @user_a_in_chat -> succeeds and displays plain name without @ ping or em-dash.
    let mut msg_a_refresh = message(GROUP, 24, USER_A, "я тут");
    msg_a_refresh["from"]["username"] = json!("user_a_in_chat");
    ctx.send(msg_a_refresh).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 9, ADMIN, "/cooldown @user_a_in_chat 75"))
        .await;
    let targeted = only_request(&ctx.mock, "sendMessage");
    let targeted_text = targeted.fields["text"].as_str().unwrap();
    assert!(
        targeted_text.contains("1 минута 15 секунд"),
        "unexpected targeted_text: {targeted_text}"
    );
    assert!(!targeted_text.contains("@user_a_in_chat"));
    assert!(!targeted_text.contains('—'));

    // 5. Replying to a bot message with `/cooldown reset` MUST refuse and NOT wipe chat cooldowns!
    let mut bot_msg = message(GROUP, 10, BOT_ID, "сообщение бота");
    bot_msg["from"]["is_bot"] = json!(true);
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 11, ADMIN, "/cooldown reset"), bot_msg))
        .await;
    let bot_refused = only_request(&ctx.mock, "sendMessage");
    assert!(
        bot_refused.fields["text"]
            .as_str()
            .unwrap()
            .contains("бота или канала")
    );
    let stored = slovobot_pro::db::cooldowns::get_chat_cooldowns(ctx.pool(), GROUP)
        .await
        .unwrap();
    assert_eq!(stored.user_secs, Some(60));
    assert_eq!(stored.global_secs, Some(30));

    // 6. Post-validation charging: `/q` WITHOUT reply must NOT consume cooldown; valid `/q` works right after.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 12, USER_B, "/q")).await;
    ctx.drain().await;
    let hint = only_request(&ctx.mock, "sendMessage");
    assert!(hint.fields["text"].as_str().unwrap().contains("/q"));
    let source = message(GROUP, 13, USER_B, "цитата после ошибки");
    ctx.send(source.clone()).await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 14, USER_B, "/q"), source))
        .await;
    ctx.drain().await;
    assert!(
        !ctx.mock.requests("sendSticker").is_empty(),
        "valid /q must succeed after invalid /q without reply"
    );

    // 7. Post-validation charging: disabled `/gif` must NOT charge cooldown!
    ctx.send(message(GROUP, 15, ADMIN, "/gif_off")).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 16, USER_B, "/gif")).await;
    let disabled_msg = only_request(&ctx.mock, "sendMessage");
    assert!(
        disabled_msg.fields["text"]
            .as_str()
            .unwrap()
            .contains("отключены")
    );
    ctx.send(message(GROUP, 17, ADMIN, "/gif_off")).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 18, USER_B, "/gif")).await;
    ctx.drain().await;
    let gif_reply = only_request(&ctx.mock, "sendMessage");
    assert!(
        gif_reply.fields["text"]
            .as_str()
            .unwrap()
            .contains("Одобренных гифок пока нет"),
        "expected empty pool notice, not cooldown: {}",
        gif_reply.fields["text"]
    );

    // 8. Unconfigured `/ia` must NOT charge global cooldown.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 19, USER_B, "/ia")).await;
    let no_llm = only_request(&ctx.mock, "sendMessage");
    assert!(no_llm.fields["text"].as_str().unwrap().contains("/anek"));
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 20, USER_A, "/ia")).await;
    let no_llm_2 = only_request(&ctx.mock, "sendMessage");
    assert!(no_llm_2.fields["text"].as_str().unwrap().contains("/anek"));

    // 9. Normal cooldown enforcement: standalone mention-free auto-deleted notice, silent repeat.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 21, USER_B, "/help")).await;
    let help_msg = only_request(&ctx.mock, "sendMessage");
    assert!(
        help_msg.fields["text"].as_str().unwrap().contains("/stat"),
        "group /help must show the command list"
    );
    assert!(
        !help_msg.fields["text"]
            .as_str()
            .unwrap()
            .contains("<blockquote"),
        "group /help must not collapse into a blockquote"
    );
    ctx.mock.take_requests();
    ctx.state
        .chat_settings()
        .set_auto_cleanup_secs(GROUP, Some(10))
        .await
        .unwrap();
    let mut spam = message(GROUP, 22, USER_B, "/help");
    spam["from"]["username"] = json!("user_b_nick");
    ctx.send(spam).await;
    ctx.drain().await;
    let reqs = ctx.mock.take_requests();
    let notice = reqs
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("sendMessage"))
        .expect("cooldown notice");
    assert!(notice.fields.get("reply_parameters").is_none());
    let notice_text = notice.fields["text"].as_str().unwrap();
    assert!(!notice_text.contains("@user_b_nick"));
    assert!(
        reqs.iter()
            .any(|r| r.method.eq_ignore_ascii_case("deleteMessage"))
    );
    ctx.send(message(GROUP, 23, USER_B, "/help")).await;
    ctx.drain().await;
    assert!(ctx.mock.take_requests().is_empty());

    ctx.state
        .chat_settings()
        .set_auto_cleanup_secs(GROUP, None)
        .await
        .unwrap();

    // 10. `/cooldown reset` must immediately clear active timers so re-enabling does not block.
    ctx.send(message(GROUP, 24, ADMIN, "/cooldown reset")).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 25, ADMIN, "/cooldown help 60"))
        .await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 26, USER_B, "/help")).await;
    ctx.drain().await;
    let post_reset_help = only_request(&ctx.mock, "sendMessage");
    assert!(
        post_reset_help.fields["text"]
            .as_str()
            .unwrap()
            .contains("Возможности чата"),
        "expected fresh /help after reset+re-enable, got: {}",
        post_reset_help.fields["text"]
    );
}

#[tokio::test]
async fn v1_3_0_pardon_privacy_pii_and_forum_cooldown_e2e() {
    const GROUP: i64 = -100_880_901;
    const ADMIN: i64 = 880_901;
    const ALICE: i64 = 880_902;
    const BOB: i64 = 880_903;
    let Some(ctx) = TestContext::new(&[GROUP], &[ADMIN, ALICE, BOB]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));

    // 1. NoFuck violation + admin /nofuck_pardon reply restores streak & re-activates cache.
    ctx.send(message(GROUP, 1, ALICE, "/nomat")).await;
    assert!(ctx.state.active_nofuck.contains(&(GROUP, ALICE)));
    ctx.mock.take_requests();
    let mut bad_payload = message(GROUP, 2, ALICE, "блять сломалось");
    bad_payload["date"] = json!(chrono::Utc::now().timestamp() + 1);
    let bad_msg = ctx.send(bad_payload).await;
    assert!(!ctx.state.active_nofuck.contains(&(GROUP, ALICE)));
    ctx.mock.take_requests();

    let mut pardon_req = message(GROUP, 3, ADMIN, "/pardon");
    pardon_req["reply_to_message"] = serde_json::to_value(&bad_msg).unwrap();
    ctx.send(pardon_req).await;
    let pardon_reply = only_request(&ctx.mock, "sendMessage");
    assert!(
        pardon_reply.fields["text"]
            .as_str()
            .unwrap()
            .contains("отменен"),
        "expected pardon confirmation, got: {}",
        pardon_reply.fields["text"]
    );
    assert!(ctx.state.active_nofuck.contains(&(GROUP, ALICE)));

    // 2. PII stripping: Contact and Location messages never persist phone/GPS in special_payload,
    //    while live `/q` reply on the Contact/Location message still renders its rich card.
    let mut contact_msg = message(GROUP, 4, ALICE, "");
    contact_msg.as_object_mut().unwrap().remove("text");
    contact_msg["contact"] = json!({"phone_number": "+79990001122", "first_name": "Secret"});
    let sent_contact = ctx.send(contact_msg).await;

    let mut loc_msg = message(GROUP, 5, ALICE, "");
    loc_msg.as_object_mut().unwrap().remove("text");
    loc_msg["location"] = json!({"latitude": 55.7558, "longitude": 37.6173});
    let sent_loc = ctx.send(loc_msg).await;

    let pii_rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE chat_id = $1 AND message_id IN (4, 5) AND special_payload IS NOT NULL",
    )
    .bind(GROUP)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(pii_rows, 0, "Contact/Location PII must not persist in DB");

    // Live `/q` replying to Contact and Location must still render WebP stickers cleanly.
    for (q_mid, replied) in [(104, &sent_contact), (105, &sent_loc)] {
        ctx.mock.take_requests();
        let mut q_req = message(GROUP, q_mid, ALICE, "/q");
        q_req["reply_to_message"] = serde_json::to_value(replied).unwrap();
        ctx.send(q_req).await;
        ctx.drain().await;
        let stickers = ctx.mock.requests("sendSticker");
        assert_eq!(
            stickers.len(),
            1,
            "live /q on Contact/Location must render a sticker even when DB strips PII"
        );
    }

    // 3. /privacy archive off -> stats still count, text is NULL in DB.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 6, ADMIN, "/privacy archive off"))
        .await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("только статистики")
    );
    ctx.send(message(GROUP, 7, BOB, "секретное приватное сообщение"))
        .await;
    let archived_text: Option<String> =
        sqlx::query_scalar("SELECT text FROM messages WHERE chat_id = $1 AND message_id = 7")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert!(
        archived_text.is_none(),
        "archive off must not store message text"
    );
    let bob_words = slovobot_pro::db::stats::get_user_chat_stats(ctx.pool(), GROUP, BOB)
        .await
        .unwrap()
        .expect("bob stats recorded in stats-only mode");
    assert_eq!(bob_words.user_messages, 1);
    assert!(bob_words.top_words.iter().any(|w| w.word == "секретное"));

    // 4. Re-enable archive, test /forget_me redacts only caller's texts.
    ctx.send(message(GROUP, 8, ADMIN, "/privacy archive on"))
        .await;
    ctx.send(message(GROUP, 9, ALICE, "текст алисы")).await;
    ctx.send(message(GROUP, 10, BOB, "текст боба")).await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 11, ALICE, "/forget_me")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("удалены")
    );
    let alice_remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE chat_id = $1 AND user_id = $2 AND text IS NOT NULL",
    )
    .bind(GROUP)
    .bind(ALICE)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(alice_remaining, 0);
    let bob_remaining: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM messages WHERE chat_id = $1 AND user_id = $2 AND text IS NOT NULL",
    )
    .bind(GROUP)
    .bind(BOB)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert!(bob_remaining >= 1);

    // 5. Forum topic /cooldown with implicit topic-root reply must show settings, not fail.
    ctx.mock.take_requests();
    let mut forum_cd = message(GROUP, 12, ADMIN, "/cooldown");
    forum_cd["chat"]["is_forum"] = json!(true);
    forum_cd["is_topic_message"] = json!(true);
    forum_cd["message_thread_id"] = json!(4349);
    forum_cd["reply_to_message"] = json!({
        "message_id": 4349,
        "date": 1_767_225_600,
        "chat": {"id": GROUP, "type": "supergroup", "title": "Forum", "is_forum": true},
        "from": {"id": ADMIN, "is_bot": false, "first_name": "Admin"},
        "forum_topic_created": {"name": "Bot testing", "icon_color": 7322096}
    });
    ctx.send(forum_cd).await;
    let cd_reply = only_request(&ctx.mock, "sendMessage");
    assert!(
        cd_reply.fields["text"]
            .as_str()
            .unwrap()
            .contains("Кулдауны команд"),
        "forum topic root reply must not break /cooldown: {}",
        cd_reply.fields["text"]
    );

    // 6. delete_on_leave on -> bot kicked/left redacts all chat texts automatically.
    ctx.send(message(GROUP, 13, ADMIN, "/privacy delete_on_leave on"))
        .await;
    let leave_upd: teloxide::types::ChatMemberUpdated = serde_json::from_value(json!({
        "chat": {"id": GROUP, "type": "supergroup", "title": "Group"},
        "from": user(ADMIN),
        "date": 1_767_225_700,
        "old_chat_member": {"status": "member", "user": {"id": BOT_ID, "is_bot": true, "first_name": "Bot"}},
        "new_chat_member": {"status": "left", "user": {"id": BOT_ID, "is_bot": true, "first_name": "Bot"}}
    }))
    .unwrap();
    slovobot_pro::bot::handlers::handle_my_chat_member(
        ctx.bot.clone(),
        leave_upd,
        ctx.state.clone(),
    )
    .await
    .unwrap();
    let texts_after_leave: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE chat_id = $1 AND text IS NOT NULL")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(
        texts_after_leave, 0,
        "delete_on_leave must redact all texts"
    );
}

#[tokio::test]
async fn outbound_sender_isolates_sibling_chats_and_enforces_ia_daily_budget() {
    const HOT: i64 = -100_880_910;
    const SIBLING: i64 = -100_880_911;
    const USER: i64 = 880_910;
    let Some(mut ctx) = TestContext::new(&[HOT, SIBLING], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[HOT, SIBLING]).await;

    // Spawn a tiny mock OpenAI-compatible HTTP server: 1st request returns 500 (proving upstream
    // errors refund the daily quota), requests 2 & 3 return 200 OK jokes, so request 4 hits limit.
    let llm_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let llm_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let llm_hits_bg = Arc::clone(&llm_hits);
    let llm_task = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut sock, _)) = llm_listener.accept().await {
            let hit = llm_hits_bg.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let resp = if hit == 0 {
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno"
                    .to_owned()
            } else {
                let body = r#"{"choices":[{"message":{"content":"Шутка про тест","reasoning_content":"Рассуждения"},"finish_reason":"stop"}]}"#;
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            };
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });

    // Configure mock LLM with daily_chat_limit = 2 and zero cooldown for fast budget verification.
    let mut cfg = (*ctx.state.cfg).clone();
    cfg.llm.base_url = format!("http://{llm_addr}/v1");
    cfg.llm.api_key = "test-llm-key".to_owned();
    cfg.llm.user_cooldown_secs = 0;
    cfg.llm.daily_chat_limit = 2;
    cfg.cooldowns.user_secs = 0;
    cfg.cooldowns.global_secs = 0;
    ctx.state.cfg = Arc::new(cfg);

    // 1. Burst hot chat via send_nowait while sending /help in sibling chat.
    ctx.mock.take_requests();
    for i in 1..=10 {
        ctx.send_nowait(message(HOT, i, USER, "/help")).await;
    }
    ctx.send(message(SIBLING, 1, USER, "/help")).await;
    ctx.drain().await;

    let reqs = ctx.mock.take_requests();
    let sibling_replies = reqs
        .iter()
        .filter(|r| {
            r.method.eq_ignore_ascii_case("sendMessage")
                && r.fields["chat_id"].as_i64() == Some(SIBLING)
        })
        .count();
    assert_eq!(sibling_replies, 1, "sibling chat must receive its reply");
    assert_eq!(
        ctx.state.outbound.queue_depth(),
        0,
        "outbound queue must drain cleanly to 0"
    );

    // 2. /ia daily per-chat budget:
    //    - call #1 fails upstream (500) -> refunds quota
    //    - calls #2 and #3 succeed -> consume budget (2/2)
    //    - call #4 hits daily limit notice without calling upstream
    ctx.mock.take_requests();
    ctx.send(message(SIBLING, 2, USER, "/ia тест0")).await;
    ctx.drain().await;
    ctx.send(message(SIBLING, 3, USER, "/ia тест1")).await;
    ctx.drain().await;
    ctx.send(message(SIBLING, 4, USER, "/ia тест2")).await;
    ctx.drain().await;
    let replies = ctx.mock.take_requests();
    assert_eq!(
        replies
            .iter()
            .filter(|r| {
                r.method.eq_ignore_ascii_case("sendMessage")
                    && r.fields["chat_id"].as_i64() == Some(SIBLING)
                    && r.fields["text"].as_str() == Some("Шутка про тест")
            })
            .count(),
        2,
        "both successful calls must send only the joke to Telegram"
    );
    ctx.send(message(SIBLING, 5, USER, "/ia тест3")).await;
    ctx.drain().await;
    let limited = only_request(&ctx.mock, "sendMessage");
    assert!(
        limited.fields["text"]
            .as_str()
            .unwrap()
            .contains("Дневной лимит"),
        "expected daily /ia budget message, got: {}",
        limited.fields["text"]
    );
    assert_eq!(
        llm_hits.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "1 failed + 2 succeeded upstream calls; 4th must be blocked locally"
    );
    llm_task.abort();
}

#[tokio::test]
async fn daily_games_full_lifecycle_e2e() {
    const GROUP: i64 = -100_880_920;
    const OTHER_GROUP: i64 = -100_880_921;
    const ADMIN: i64 = 880_920;
    const USER_B: i64 = 880_921;
    const USER_C: i64 = 880_922;
    const USER_D: i64 = 880_923;
    let Some(mut ctx) =
        TestContext::new(&[GROUP, OTHER_GROUP], &[ADMIN, USER_B, USER_C, USER_D]).await
    else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, OTHER_GROUP]).await;
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "member"));

    // 1. DM rejects group-only daily game commands.
    ctx.mock.take_requests();
    ctx.send(message(ADMIN, 1, ADMIN, "/pidor")).await;
    let dm_reply = only_request(&ctx.mock, "sendMessage");
    assert!(
        dm_reply.fields["text"]
            .as_str()
            .unwrap()
            .contains("только в групповых")
    );

    // 2. Empty chat, Reg mode: ADMIN calls /pidor -> caller is NOT auto-registered,
    //    bot answers "сейчас в пуле: <b>0</b>" with dg:reg button.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 10, ADMIN, "/pidor")).await;
    ctx.drain().await;
    let first_reply = only_request(&ctx.mock, "sendMessage");
    let first_text = first_reply.fields["text"].as_str().unwrap();
    assert!(
        first_text.contains("сейчас в пуле: <b>0</b>")
            && !first_text.contains("автоматически добавлены"),
        "{first_text}"
    );
    let first_markup = first_reply.fields["reply_markup"].to_string();
    assert!(first_markup.contains("dg:reg"), "{first_markup}");

    // ADMIN and USER_B join explicitly via the dg:reg button.
    ctx.mock.take_requests();
    ctx.callback(
        "join_admin",
        ADMIN,
        "dg:reg",
        message(GROUP, 100, BOT_ID, "Pool"),
    )
    .await;
    ctx.drain().await;
    let admin_toast = only_request(&ctx.mock, "answerCallbackQuery").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(admin_toast.contains("всего: 1"), "{admin_toast}");

    ctx.mock.take_requests();
    ctx.callback(
        "join_user_b",
        USER_B,
        "dg:reg",
        message(GROUP, 100, BOT_ID, "Pool"),
    )
    .await;
    ctx.drain().await;
    let user_b_toast = only_request(&ctx.mock, "answerCallbackQuery").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(user_b_toast.contains("всего: 2"), "{user_b_toast}");

    // USER_B calls /pidor -> suspense edits + final reveal WITH stable
    // tg://user?id= ping + 1 WebP badge sticker; reveal markup carries a
    // single "Участвовать · 2" dg:reg button (no dg:unreg).
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 11, USER_B, "/pidor")).await;
    ctx.drain().await;
    let roll_reqs = ctx.mock.take_requests();
    let sent_msgs: Vec<_> = roll_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("sendMessage"))
        .collect();
    let sent_stickers: Vec<_> = roll_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("sendSticker"))
        .collect();
    let edited_msgs: Vec<_> = roll_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("editMessageText"))
        .collect();
    assert_eq!(
        sent_msgs.len(),
        1,
        "expected only the initial suspense message"
    );
    assert_eq!(
        edited_msgs.len(),
        3,
        "expected 2 suspense edits and 1 reveal edit"
    );
    let reveal = edited_msgs.last().unwrap();
    let reveal_text = reveal.fields["text"].as_str().unwrap();
    assert!(
        reveal_text.contains("tg://user?id=") && !reveal_text.contains('@'),
        "reveal message must ping via stable tg://user?id= without raw @username: {reveal_text}"
    );
    let reveal_markup = reveal.fields["reply_markup"].to_string();
    assert!(
        reveal_markup.contains("Участвовать · 2")
            && reveal_markup.contains("dg:reg")
            && !reveal_markup.contains("dg:unreg"),
        "reveal markup must carry the dg:reg join button and no dg:unreg button: {reveal_markup}"
    );
    assert_eq!(
        sent_stickers.len(),
        1,
        "daily badge WebP sticker must be sent when sticker_enabled=true"
    );

    // 3. Repeat /pidor on the same day -> 1 reminder message, NO ping, NO sticker.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 12, ADMIN, "/pidor")).await;
    ctx.drain().await;
    let repeat_reqs = ctx.mock.take_requests();
    let repeat_msgs: Vec<_> = repeat_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("sendMessage"))
        .collect();
    assert_eq!(repeat_msgs.len(), 1);
    let repeat_text = repeat_msgs[0].fields["text"].as_str().unwrap();
    assert!(repeat_text.contains("уже разыгран"));
    assert!(
        !repeat_text.contains('@') && !repeat_text.contains("tg://user?id="),
        "repeat reminder must never ping: {repeat_text}"
    );
    assert!(
        !repeat_reqs
            .iter()
            .any(|r| r.method.eq_ignore_ascii_case("sendSticker"))
    );

    // Step 3b: unregistered USER_C calls /pidor on an already-rolled game:
    // 1) ephemeral personal invite (dg:eph_reg + dg:eph_hide),
    // 2) public AlreadyRolled with the "Участвовать · 2" dg:reg button
    //    and WITHOUT the italic "Вы сами пока не в игре" hint.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 20, USER_C, "/pidor")).await;
    ctx.drain().await;
    let userc_reqs = ctx.mock.take_requests();
    let userc_sent: Vec<_> = userc_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("sendMessage"))
        .collect();
    assert_eq!(
        userc_sent.len(),
        2,
        "expected ephemeral invite + AlreadyRolled, got {}",
        userc_sent.len()
    );
    let eph_invite = userc_sent[0];
    assert!(
        eph_invite
            .fields
            .get("ephemeral_message_parameters")
            .is_some(),
        "first sendMessage must be the ephemeral invite"
    );
    let eph_markup = eph_invite.fields["reply_markup"].to_string();
    assert!(
        eph_markup.contains(&format!("dg:eph_reg:{USER_C}"))
            && eph_markup.contains(&format!("dg:eph_hide:{USER_C}")),
        "{eph_markup}"
    );
    let rolled_reply = userc_sent[1];
    let rolled_text = rolled_reply.fields["text"].as_str().unwrap();
    assert!(
        !rolled_text.contains("Еще не в игре?"),
        "no public hint when the ephemeral invite succeeded: {rolled_text}"
    );
    let rolled_markup = rolled_reply.fields["reply_markup"].to_string();
    assert!(
        rolled_markup.contains("Участвовать · 2")
            && rolled_markup.contains("dg:reg")
            && !rolled_markup.contains("dg:unreg"),
        "{rolled_markup}"
    );

    // Step 3b+: cross-user spoofing - USER_D clicks dg:eph_hide:{USER_C} on the invite:
    // an alert about another participant, zero deletions.
    ctx.mock.take_requests();
    ctx.callback(
        "eph_hide_spoof_user_d",
        USER_D,
        &format!("dg:eph_hide:{USER_C}"),
        message(GROUP, 25, BOT_ID, "Invite"),
    )
    .await;
    ctx.drain().await;
    let spoof_reqs = ctx.mock.take_requests();
    let spoof_answer = spoof_reqs
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("answercallbackquery"))
        .expect("spoofed click must answer the callback query");
    assert!(
        spoof_answer.fields["text"]
            .as_str()
            .unwrap_or_default()
            .contains("другому участнику"),
        "{spoof_answer:?}"
    );
    assert!(
        !spoof_reqs.iter().any(|r| {
            let m = r.method.to_ascii_lowercase();
            m == "deletemessage" || m == "deleteephemeralmessage"
        }),
        "spoofed click must not delete anything"
    );

    // Step 3b++: forged delete protection - a regular bot message WITHOUT dg:eph_* markup
    // must never be deleted even when deleteEphemeralMessage returns 400.
    ctx.mock.enqueue_error(
        "deleteEphemeralMessage",
        400,
        "Bad Request: ephemeral messages are not supported",
    );
    ctx.mock.take_requests();
    ctx.callback(
        "eph_hide_forged",
        USER_C,
        &format!("dg:eph_hide:{USER_C}"),
        message(GROUP, 26, BOT_ID, "Regular message"),
    )
    .await;
    ctx.drain().await;
    let forged_reqs = ctx.mock.take_requests();
    assert!(
        !forged_reqs
            .iter()
            .any(|r| r.method.eq_ignore_ascii_case("deletemessage")),
        "forged dg:eph_hide on a regular message must not delete it"
    );

    // Step 3c: USER_C taps dg:eph_reg:{USER_C} on the invite -> register + ephemeral removed.
    ctx.mock.take_requests();
    ctx.callback(
        "eph_reg_user_c",
        USER_C,
        &format!("dg:eph_reg:{USER_C}"),
        message_with_markup(
            GROUP,
            21,
            BOT_ID,
            "Join",
            json!({
                "inline_keyboard": [[{
                    "text": "🙋 Участвовать",
                    "callback_data": format!("dg:eph_reg:{USER_C}")
                }]]
            }),
        ),
    )
    .await;
    ctx.drain().await;
    let eph_reg_reqs = ctx.mock.take_requests();
    let toast_req = eph_reg_reqs
        .iter()
        .find(|r| r.method.eq_ignore_ascii_case("answerCallbackQuery"))
        .expect("answerCallbackQuery toast expected");
    let eph_toast = toast_req.fields["text"].as_str().unwrap().to_owned();
    assert!(eph_toast.contains("всего: 3"), "{eph_toast}");
    assert!(
        eph_reg_reqs.iter().any(|r| {
            let m = r.method.to_ascii_lowercase();
            m == "deletemessage" || m == "deleteephemeralmessage"
        }),
        "expected deleteMessage or deleteEphemeralMessage after dg:eph_reg"
    );

    // Step 3d: USER_C opts out via /unreg, then /pidor again:
    // opted-out caller gets NO ephemeral invite (single sendMessage only).
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 22, USER_C, "/unreg")).await;
    ctx.drain().await;
    ctx.state.command_cooldowns =
        slovobot_pro::bot::cooldowns::CommandCooldowns::new(&ctx.state.cfg.cooldowns);
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 23, USER_C, "/pidor")).await;
    ctx.drain().await;
    let opted_out_reqs = ctx.mock.take_requests();
    let opted_out_sent: Vec<_> = opted_out_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("sendMessage"))
        .collect();
    assert_eq!(
        opted_out_sent.len(),
        1,
        "opted-out caller must not receive the ephemeral invite, got {}",
        opted_out_sent.len()
    );
    assert!(
        opted_out_sent[0]
            .fields
            .get("ephemeral_message_parameters")
            .is_none(),
        "opted-out public message must not be ephemeral"
    );
    assert!(
        opted_out_sent[0].fields["text"]
            .as_str()
            .unwrap()
            .contains("уже разыгран"),
        "opted-out public message must say the roll already happened: {:?}",
        opted_out_sent[0].fields["text"]
    );

    // Step 3e: BOT_NOT_ADMIN fallback for a fresh unregistered USER_D:
    // the ephemeral sendMessage fails, the public AlreadyRolled message gets
    // the neutral "Еще не в игре?" hint appended.
    ctx.mock
        .enqueue_error("sendMessage", 400, "Bad Request: BOT_NOT_ADMIN");
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 24, USER_D, "/pidor")).await;
    ctx.drain().await;
    let userd_reqs = ctx.mock.take_requests();
    let userd_sent: Vec<_> = userd_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("sendMessage"))
        .collect();
    assert_eq!(
        userd_sent.len(),
        2,
        "expected failed ephemeral attempt + public AlreadyRolled, got {}",
        userd_sent.len()
    );
    let hinted = userd_sent
        .iter()
        .find(|r| {
            r.fields["text"]
                .as_str()
                .map(|t| t.contains("Еще не в игре?"))
                .unwrap_or(false)
        })
        .expect("public message must carry the fallback hint");
    assert!(
        hinted.fields["text"]
            .as_str()
            .unwrap()
            .contains("<i>Еще не в игре? Присоединиться можно кнопкой ниже.</i>"),
        "{hinted:?}"
    );

    // Step 3f: "ephemeral messages are not supported" produces the same fallback hint,
    // and a valid dg:eph_hide:{USER_C} dismissal deletes exactly one invite message.
    ctx.state.command_cooldowns =
        slovobot_pro::bot::cooldowns::CommandCooldowns::new(&ctx.state.cfg.cooldowns);
    ctx.mock.enqueue_error(
        "sendMessage",
        400,
        "Bad Request: ephemeral messages are not supported",
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 27, USER_D, "/pidor")).await;
    ctx.drain().await;
    let unsupported_reqs = ctx.mock.take_requests();
    assert!(
        unsupported_reqs.iter().any(|r| {
            r.method.eq_ignore_ascii_case("sendMessage")
                && r.fields["text"]
                    .as_str()
                    .map(|t| t.contains("<i>Еще не в игре? Присоединиться можно кнопкой ниже.</i>"))
                    .unwrap_or(false)
        }),
        "step 3f: unsupported-ephemeral chat must fall back to the same neutral hint"
    );

    // Valid dismissal: USER_C hides their own invite carrying the dg:eph_hide:{USER_C} markup.
    ctx.mock.enqueue_ok("deleteEphemeralMessage", json!(true));
    ctx.mock.take_requests();
    ctx.callback(
        "eph_hide_user_c",
        USER_C,
        &format!("dg:eph_hide:{USER_C}"),
        message_with_markup(
            GROUP,
            28,
            BOT_ID,
            "Invite",
            json!({
                "inline_keyboard": [[{
                    "text": "Скрыть",
                    "callback_data": format!("dg:eph_hide:{USER_C}")
                }]]
            }),
        ),
    )
    .await;
    ctx.drain().await;
    let hide_reqs = ctx.mock.take_requests();
    let eph_deleted = hide_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("deleteephemeralmessage"))
        .count();
    let regular_deleted = hide_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("deletemessage"))
        .count();
    assert_eq!(
        (eph_deleted, regular_deleted),
        (1, 0),
        "valid dg:eph_hide must delete exactly one ephemeral invite message without regular fallback"
    );

    // 4. /human works independently on the exact same day.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 13, ADMIN, "/human")).await;
    ctx.drain().await;
    let human_reqs = ctx.mock.take_requests();
    assert_eq!(
        human_reqs
            .iter()
            .filter(|r| r.method.eq_ignore_ascii_case("sendMessage"))
            .count(),
        1
    );
    let edited_msgs: Vec<_> = human_reqs
        .iter()
        .filter(|r| r.method.eq_ignore_ascii_case("editMessageText"))
        .collect();
    assert_eq!(
        edited_msgs.len(),
        3,
        "expected 2 suspense edits and 1 reveal edit"
    );
    let reveal = edited_msgs.last().unwrap();
    assert_eq!(reveal.fields["parse_mode"].as_str(), Some("HTML"));
    assert_eq!(
        human_reqs
            .iter()
            .filter(|r| r.method.eq_ignore_ascii_case("sendSticker"))
            .count(),
        1
    );

    // 5. /pidor_stats + inline callback switching + panel/cross-chat fail-closed checks.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 14, USER_B, "/day_stats pidor"))
        .await;
    let stats_msg = only_request(&ctx.mock, "sendMessage");
    assert!(
        stats_msg.fields["text"]
            .as_str()
            .unwrap()
            .contains("Пидор дня")
    );
    let panel = json!({
        "message_id": 100,
        "date": 1_765_600_000,
        "chat": {"id": GROUP, "type": "supergroup", "title": "Daily Test"},
        "from": user(BOT_ID),
        "text": "stats",
        "reply_markup": {
            "inline_keyboard": [[
                {"text": "Рекорды", "callback_data": format!("daystats:{GROUP}:pidor:records")}
            ]]
        }
    });
    ctx.mock.take_requests();
    ctx.callback(
        "cb_records",
        USER_B,
        &format!("daystats:{GROUP}:pidor:records"),
        panel.clone(),
    )
    .await;
    let edited = only_request(&ctx.mock, "editMessageText");
    assert!(
        edited.fields["text"]
            .as_str()
            .unwrap()
            .contains("рекорды чата")
    );

    // Cross-chat forged callback and non-daystats panel callback must both be rejected with alert.
    ctx.mock.take_requests();
    ctx.callback(
        "cb_forged",
        USER_B,
        &format!("daystats:{OTHER_GROUP}:pidor:all"),
        panel,
    )
    .await;
    let cb_reqs = ctx.mock.take_requests();
    assert!(
        !cb_reqs
            .iter()
            .any(|r| r.method.eq_ignore_ascii_case("editMessageText"))
    );
    assert!(cb_reqs.iter().any(|r| {
        r.method.eq_ignore_ascii_case("answerCallbackQuery")
            && r.fields["show_alert"].as_bool() == Some(true)
    }));

    let foreign_panel = json!({
        "message_id": 101,
        "date": 1_765_600_000,
        "chat": {"id": GROUP, "type": "supergroup", "title": "Daily Test"},
        "from": user(BOT_ID),
        "text": "other panel",
        "reply_markup": {
            "inline_keyboard": [[
                {"text": "Other", "callback_data": format!("qtop:{GROUP}:all")}
            ]]
        }
    });
    ctx.mock.take_requests();
    ctx.callback(
        "cb_wrong_panel",
        USER_B,
        &format!("daystats:{GROUP}:pidor:all"),
        foreign_panel,
    )
    .await;
    let wrong_panel_reqs = ctx.mock.take_requests();
    assert!(
        !wrong_panel_reqs
            .iter()
            .any(|r| r.method.eq_ignore_ascii_case("editMessageText"))
    );
    assert!(wrong_panel_reqs.iter().any(|r| {
        r.method.eq_ignore_ascii_case("answerCallbackQuery")
            && r.fields["show_alert"].as_bool() == Some(true)
    }));

    // 6. /day_settings: non-admin denied, admin toggles sticker/mode/tz/pidor off.
    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(USER_B, "member"));
    ctx.send(message(GROUP, 15, USER_B, "/day_settings sticker off"))
        .await;
    let denied = only_request(&ctx.mock, "sendMessage");
    assert!(
        denied.fields["text"]
            .as_str()
            .unwrap()
            .contains("только администраторы")
    );

    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.send(message(GROUP, 16, ADMIN, "/day_settings sticker off"))
        .await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("отключен")
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 17, ADMIN, "/day_settings tz msk"))
        .await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("Europe/Moscow")
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 18, ADMIN, "/day_settings pidor off"))
        .await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 19, USER_B, "/pidor")).await;
    ctx.drain().await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("отключена")
    );

    // 7. /unreg removes user cleanly and /reg restores them.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 20, USER_B, "/unreg")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("больше не участвует")
    );
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 21, USER_B, "/reg")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("снова в игре")
    );
}

#[tokio::test]
async fn outbound_auto_delete_uses_its_own_ttl_when_chat_cleanup_is_off() {
    const GROUP: i64 = -100_880_947;
    const USER: i64 = 880_947;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.send(message(GROUP, 1, USER, "Setup")).await;
    for (id, chat_ttl, expected) in [(901, 0, 60), (902, 10, 10)] {
        ctx.state.auto_cleanup_secs.insert(GROUP, chat_ttl);
        ctx.mock
            .set_response("sendMessage", message(GROUP, id, BOT_ID, "Cooldown"));
        assert!(ctx.state.outbound.enqueue_auto_delete_html(
            &ctx.bot,
            &ctx.state,
            ChatId(GROUP),
            None,
            "Cooldown",
            Duration::from_secs(60),
        ));
        ctx.state.outbound.drain().await;
        assert_eq!(cleanup_ttl(ctx.pool(), GROUP, id).await, Some(expected));
    }
    ctx.state.shutdown.cancel();
}

#[tokio::test]
async fn outbound_ephemeral_html_keeps_expandable_formatting() {
    const GROUP: i64 = -100_880_948;
    const USER: i64 = 880_948;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.send(message(GROUP, 1, USER, "Setup")).await;
    ctx.state.auto_cleanup_secs.insert(GROUP, 45);
    ctx.mock
        .set_response("sendMessage", message(GROUP, 901, BOT_ID, "Reply"));
    assert!(ctx.state.outbound.enqueue(
        ctx.bot.clone(),
        ctx.state.clone(),
        OutboundPriority::Interactive,
        Duration::from_secs(30),
        OutboundJob::Html {
            chat_id: ChatId(GROUP),
            thread_id: None,
            reply_to: Some(MessageId(1)),
            html: "а".repeat(801),
            collapse: Some((Some("Анекдот".to_owned()), CollapseThresholds::default())),
            ephemeral: true,
        },
    ));
    ctx.state.outbound.drain().await;
    let reply = only_request(&ctx.mock, "sendMessage");
    assert!(
        reply.fields["text"]
            .as_str()
            .unwrap()
            .starts_with("<b>Анекдот:</b>\n<blockquote expandable>")
    );
    assert_eq!(cleanup_ttl(ctx.pool(), GROUP, 901).await, Some(45));
    ctx.state.shutdown.cancel();
}

async fn cleanup_ttl(pool: &PgPool, chat_id: i64, message_id: i32) -> Option<i64> {
    sqlx::query_scalar(
        "SELECT EXTRACT(epoch FROM next_attempt_at - expires_at + INTERVAL '48 hours')::BIGINT
         FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2",
    )
    .bind(chat_id)
    .bind(message_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn ephemeral_messages_are_persisted_for_cleanup_but_about_and_stat_are_not() {
    const GROUP: i64 = -100_880_940;
    const USER: i64 = 880_940;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    let mut cfg = (*ctx.state.cfg).clone();
    cfg.telegram.auto_cleanup_secs = 45;
    ctx.state.cfg = Arc::new(cfg);
    ctx.send(message(GROUP, 1, USER, "Сообщение для статистики"))
        .await;
    ctx.mock
        .set_response("sendMessage", message(GROUP, 901, BOT_ID, "Notice"));
    ctx.send(message(GROUP, 2, USER, "/reg")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("теперь в списке")
    );
    for (id, kind, expected) in [
        (904, EventNotice::Reputation, Some(45)),
        (906, EventNotice::GifVote, Some(45)),
        (907, EventNotice::StickerVote, Some(45)),
        (908, EventNotice::ToxicRejected, Some(20)),
        (909, EventNotice::Toxic, Some(120)),
        (910, EventNotice::NoFuck, Some(120)),
    ] {
        ctx.mock
            .set_response("sendMessage", message(GROUP, id, BOT_ID, "Notice"));
        send_event_notice(
            &ctx.bot,
            &ctx.state,
            ChatId(GROUP),
            None,
            None,
            kind,
            "Notice",
        )
        .await
        .unwrap();
        assert_eq!(
            cleanup_ttl(ctx.pool(), GROUP, id).await,
            expected,
            "{kind:?}"
        );
    }
    let scheduled: Vec<i32> = sqlx::query_scalar(
        "SELECT message_id FROM bot_event_notice_deletions WHERE chat_id = $1 ORDER BY message_id",
    )
    .bind(GROUP)
    .fetch_all(ctx.pool())
    .await
    .unwrap();
    // All group bot messages (plus fast 5s cleanup of /reg trigger command 2) are persisted for auto-cleanup.
    assert_eq!(scheduled, vec![2, 901, 904, 906, 907, 908, 909, 910]);
    for (id, command) in [(902, "/stat"), (903, "/start")] {
        ctx.mock
            .set_response("sendMessage", message(GROUP, id, BOT_ID, "Reply"));
        ctx.mock.take_requests();
        ctx.send(message(GROUP, id + 100, USER, command)).await;
        ctx.state.command_tasks.close();
        ctx.state.command_tasks.wait().await;
        ctx.state.command_tasks.reopen();
        ctx.state.outbound.drain().await;
        assert!(!ctx.mock.requests("sendMessage").is_empty(), "{command}");
    }
    ctx.mock
        .set_response("sendSticker", message(GROUP, 905, BOT_ID, ""));
    ctx.mock
        .set_response("sendMessage", message(GROUP, 915, BOT_ID, "Controls"));
    ctx.mock.take_requests();
    ctx.send(reply(
        message(GROUP, 1005, USER, "/q"),
        message(GROUP, 1, USER, "Сообщение для статистики"),
    ))
    .await;
    ctx.state.command_tasks.close();
    ctx.state.command_tasks.wait().await;
    ctx.state.command_tasks.reopen();
    ctx.state.outbound.drain().await;
    assert!(!ctx.mock.requests("sendSticker").is_empty());
    let scheduled: Vec<i32> = sqlx::query_scalar(
        "SELECT message_id FROM bot_event_notice_deletions WHERE chat_id = $1 ORDER BY message_id",
    )
    .bind(GROUP)
    .fetch_all(ctx.pool())
    .await
    .unwrap();
    // /stat (902), /start (903), /q sticker (905), and /q controls (915) are also scheduled for auto-cleanup (plus /reg trigger 2).
    assert_eq!(
        scheduled,
        vec![2, 901, 902, 903, 904, 905, 906, 907, 908, 909, 910, 915]
    );
    ctx.state.shutdown.cancel();
}

#[tokio::test]
async fn cleanup_settings_are_admin_only_and_persisted() {
    const GROUP: i64 = -100_880_941;
    const ADMIN: i64 = 880_941;
    const USER: i64 = 880_942;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[ADMIN, USER]).await else {
        return;
    };
    let mut cfg = (*ctx.state.cfg).clone();
    cfg.telegram.auto_cleanup_secs = 45;
    ctx.state.cfg = Arc::new(cfg);
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    for (id, command, expected, stored) in [
        (
            1,
            "/cleanup",
            "Автоочистка служебных сообщений: 45 сек",
            None,
        ),
        (
            2,
            "/cleanup 120",
            "Автоочистка служебных сообщений: 120 сек",
            Some(120_i32),
        ),
        (
            3,
            "/cleanup",
            "Автоочистка служебных сообщений: 120 сек",
            Some(120),
        ),
        (
            4,
            "/cleanup off",
            "Автоочистка служебных сообщений: выключена",
            Some(0),
        ),
        (
            5,
            "/cleanup reset",
            "Автоочистка служебных сообщений: 45 сек",
            None,
        ),
    ] {
        ctx.mock.take_requests();
        ctx.send(message(GROUP, id, ADMIN, command)).await;
        let response = only_request(&ctx.mock, "sendMessage");
        assert!(
            response.fields["text"]
                .as_str()
                .unwrap()
                .starts_with(expected),
            "{command}: {}",
            response.fields["text"]
        );
        let actual: Option<i32> =
            sqlx::query_scalar("SELECT auto_cleanup_secs FROM chats WHERE chat_id = $1")
                .bind(GROUP)
                .fetch_one(ctx.pool())
                .await
                .unwrap();
        assert_eq!(actual, stored, "{command}");
    }
    ctx.mock
        .set_response("getChatMember", member(USER, "member"));
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 6, USER, "/cleanup 120")).await;
    assert!(
        only_request(&ctx.mock, "sendMessage").fields["text"]
            .as_str()
            .unwrap()
            .contains("Настраивать автоочистку могут только администраторы чата.")
    );
    let actual: Option<i32> =
        sqlx::query_scalar("SELECT auto_cleanup_secs FROM chats WHERE chat_id = $1")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(actual, None);
    ctx.state.shutdown.cancel();
}

#[tokio::test]
async fn help_hub_navigation_and_callback_boundaries() {
    const GROUP: i64 = -100_880_943;
    const OTHER_GROUP: i64 = -100_880_944;
    const OWNER: i64 = 880_943;
    const OTHER: i64 = 880_944;
    let Some(mut ctx) = TestContext::new(&[GROUP, OTHER_GROUP], &[OWNER, OTHER]).await else {
        return;
    };
    Arc::make_mut(&mut ctx.state.cfg).telegram.auto_cleanup_secs = 45;
    ctx.send(message(GROUP, 1, OWNER, "/help")).await;
    assert_eq!(cleanup_ttl(ctx.pool(), GROUP, 1).await, Some(120));
    let initial = only_request(&ctx.mock, "sendMessage");
    let mut panel = message(GROUP, 1, BOT_ID, "Hub");
    panel["reply_markup"] = initial.fields["reply_markup"].clone();
    let data = |panel: &Value, view: &str| -> String {
        panel["reply_markup"]["inline_keyboard"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|row| row.as_array().unwrap())
            .filter_map(|button| button["callback_data"].as_str())
            .find(|value| value.split(':').nth(2) == Some(view))
            .unwrap()
            .to_owned()
    };
    ctx.mock
        .set_response("getChatMember", member(OTHER, "member"));
    ctx.mock.take_requests();
    ctx.callback("other", OTHER, &data(&panel, "quotes"), panel.clone())
        .await;
    // Read-only `/help` browsing is unlocked for all group members in v1.5.0.
    let _ = only_request(&ctx.mock, "answerCallbackQuery");
    let edited = only_request(&ctx.mock, "editMessageText");
    assert!(
        edited.fields["text"]
            .as_str()
            .unwrap()
            .contains("Цитаты и стикеры")
    );
    ctx.state.help_debounce.invalidate_all();

    ctx.mock.take_requests();
    let mut admin_panel = panel.clone();
    admin_panel["reply_markup"] = json!({
        "inline_keyboard": [[{"text": "Admin", "callback_data": format!("h1:{GROUP}:adm:{OWNER}")}]]
    });
    ctx.callback(
        "admin-denied",
        OWNER,
        &format!("h1:{GROUP}:adm:{OWNER}"),
        admin_panel,
    )
    .await;
    let answer = only_request(&ctx.mock, "answerCallbackQuery");
    assert_eq!(answer.fields["text"], "Только для администраторов чата");
    assert_eq!(answer.fields["show_alert"], true);
    assert!(ctx.mock.requests("editMessageText").is_empty());

    let valid = data(&panel, "quotes");
    for (id, mut foreign) in [
        ("cross-chat", panel.clone()),
        ("cross-panel", panel.clone()),
    ] {
        if id == "cross-chat" {
            foreign["chat"] = chat(OTHER_GROUP);
        } else {
            foreign["reply_markup"] =
                json!({"inline_keyboard": [[{"text":"Other", "callback_data":"qtop:other"}]]});
        }
        ctx.mock.take_requests();
        ctx.callback(id, OWNER, &valid, foreign).await;
        assert_eq!(
            only_request(&ctx.mock, "answerCallbackQuery").fields["show_alert"],
            true
        );
        assert!(ctx.mock.requests("editMessageText").is_empty());
    }
    ctx.mock
        .set_response("getChatMember", member(OWNER, "administrator"));
    sqlx::query(
        "UPDATE bot_event_notice_deletions SET next_attempt_at = NOW() WHERE chat_id = $1 AND message_id = 1",
    )
    .bind(GROUP)
    .execute(ctx.pool())
    .await
    .unwrap();
    for view in ["quotes", "hub", "stats"] {
        ctx.mock.take_requests();
        ctx.callback(view, OWNER, &data(&panel, view), panel.clone())
            .await;
        assert_eq!(cleanup_ttl(ctx.pool(), GROUP, 1).await, Some(120));
        let edited = only_request(&ctx.mock, "editMessageText");
        panel["reply_markup"] = edited.fields["reply_markup"].clone();
        if view == "quotes" {
            assert!(edited.fields["text"].as_str().unwrap().contains("/q"));
        }
        tokio::time::sleep(Duration::from_millis(650)).await;
    }
    let extended: bool = sqlx::query_scalar(
        "SELECT next_attempt_at > NOW() + INTERVAL '30 seconds'
         FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = 1",
    )
    .bind(GROUP)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert!(extended);
    let claimed_deadline: chrono::DateTime<Utc> = sqlx::query_scalar(
        "UPDATE bot_event_notice_deletions SET next_attempt_at = NOW() + INTERVAL '5 minutes',
         deleting = TRUE WHERE chat_id = $1 AND message_id = 1 RETURNING next_attempt_at",
    )
    .bind(GROUP)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    ctx.mock.take_requests();
    ctx.callback("deleting", OWNER, &data(&panel, "hub"), panel)
        .await;
    assert!(ctx.mock.requests("editMessageText").is_empty());
    let deadline: chrono::DateTime<Utc> = sqlx::query_scalar(
        "SELECT next_attempt_at FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = 1",
    )
    .bind(GROUP)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(deadline, claimed_deadline);
    ctx.state.shutdown.cancel();
}

#[tokio::test]
async fn admin_welcome_replays_with_about_and_opens_hub() {
    const GROUP: i64 = -100_880_945;
    const USER: i64 = 880_945;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    let update = serde_json::from_value(json!({
        "chat": chat(GROUP), "from": user(USER), "date": 1_767_225_600,
        "old_chat_member": member(BOT_ID, "left"),
        "new_chat_member": member(BOT_ID, "administrator")
    }))
    .unwrap();
    handle_my_chat_member(ctx.bot.clone(), update, ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    let welcome = only_request(&ctx.mock, "sendMessage");
    assert!(
        !welcome.fields["text"]
            .as_str()
            .unwrap()
            .contains("Дайте права администратора")
    );
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 2, BOT_ID, "Replay"));
    ctx.send(message(GROUP, 4, USER, "/start")).await;
    let replay = only_request(&ctx.mock, "sendMessage");
    assert_eq!(replay.fields["text"], welcome.fields["text"]);
    let mut panel = message(GROUP, 2, BOT_ID, "Welcome");
    panel["reply_markup"] = replay.fields["reply_markup"].clone();
    let open = format!("h1:{GROUP}:open:0");
    ctx.mock
        .set_response("sendMessage", message(GROUP, 3, BOT_ID, "First hub"));
    ctx.send(message(GROUP, 5, USER, "/help")).await;
    ctx.state.active_help_hubs.clear();
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 4, BOT_ID, "Opened hub"));
    ctx.mock.set_response("deleteMessage", json!(true));
    ctx.callback("open", USER, &open, panel).await;
    let hub = only_request(&ctx.mock, "sendMessage");
    assert!(
        hub.fields["text"]
            .as_str()
            .unwrap()
            .contains("Возможности чата")
    );
    ctx.drain().await;
    assert_eq!(
        ctx.state.active_help_hubs.get(&(GROUP, 1)).map(|id| *id),
        Some(4)
    );
    assert_eq!(
        only_request(&ctx.mock, "deleteMessage").fields["message_id"],
        3
    );
    assert!(ctx.mock.requests("editMessageText").is_empty());
}

#[tokio::test]
async fn configured_message_overrides_are_used() {
    const GROUP: i64 = -100_880_946;
    const USER: i64 = 880_946;
    let Some(mut ctx) = TestContext::new(&[GROUP, USER], &[USER]).await else {
        return;
    };
    let mut cfg = (*ctx.state.cfg).clone();
    cfg.messages.group_welcome = "Custom welcome".to_owned();
    cfg.messages.group_help = "Custom group help".to_owned();
    cfg.messages.group_service = "Custom service".to_owned();
    cfg.messages.private_help = "Custom private help".to_owned();
    ctx.state.cfg = Arc::new(cfg);
    let update = serde_json::from_value(json!({
        "chat": chat(GROUP), "from": user(USER), "date": 1_767_225_600,
        "old_chat_member": member(BOT_ID, "left"), "new_chat_member": member(BOT_ID, "member")
    }))
    .unwrap();
    handle_my_chat_member(ctx.bot.clone(), update, ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    assert_eq!(
        only_request(&ctx.mock, "sendMessage").fields["text"],
        "Custom welcome"
    );
    ctx.mock
        .set_response("getChatMember", member(USER, "administrator"));
    for (chat_id, id, command, expected) in [
        (GROUP, 1, "/help", "Custom group help"),
        (GROUP, 2, "/settings", "Custom service"),
        (USER, 3, "/help", "Custom private help"),
    ] {
        ctx.mock.take_requests();
        ctx.send(message(chat_id, id, USER, command)).await;
        assert_eq!(
            only_request(&ctx.mock, "sendMessage").fields["text"],
            expected
        );
    }
}

#[tokio::test]
async fn gif_pool_is_global_while_sticker_pool_stays_per_chat() {
    let default_cfg = AppConfig::default();
    assert!(default_cfg.storage.is_global_gif_pool());
    assert!(!default_cfg.storage.is_global_sticker_pool());

    const CHAT_A: i64 = -1008880291;
    const CHAT_B: i64 = -1008880292;
    const USER: i64 = 880291;
    let Some(mut ctx) = TestContext::new(&[CHAT_A, CHAT_B], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[CHAT_A, CHAT_B]).await;
    Arc::make_mut(&mut ctx.state.cfg).storage.gif_pool_scope = "global".to_owned();

    // Seed one unique GIF and one unique sticker strictly in CHAT_A.
    let gif_uid = "global_gif_uid_880291";
    let gif_fid = "global_gif_fid_880291";
    let stk_uid = "local_stk_uid_880291";
    let stk_fid = "local_stk_fid_880291";
    slovobot_pro::db::media_pool::index_media(
        ctx.pool(),
        "gif",
        gif_uid,
        gif_fid,
        CHAT_A,
        Some(USER),
    )
    .await
    .unwrap();
    slovobot_pro::db::media_pool::index_media(
        ctx.pool(),
        "sticker",
        stk_uid,
        stk_fid,
        CHAT_A,
        Some(USER),
    )
    .await
    .unwrap();

    // CHAT_B sees CHAT_A's GIF via /gfi (global GIF pool).
    ctx.mock.take_requests();
    ctx.mock
        .enqueue_ok("sendAnimation", bot_animation(CHAT_B, 701));
    ctx.send(message(CHAT_B, 1, USER, "/gif new")).await;
    ctx.drain().await;
    assert_eq!(ctx.mock.requests("sendAnimation").len(), 1);

    // CHAT_B does NOT see CHAT_A's sticker via /sticker (chat-scoped sticker pool).
    ctx.mock.take_requests();
    ctx.send(message(CHAT_B, 2, USER, "/sticker")).await;
    ctx.drain().await;
    assert!(ctx.mock.requests("sendSticker").is_empty());
    let notice = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(notice.contains("Стикеров в пуле этого чата пока нет"));
}

#[tokio::test]
async fn new_chat_defaults_to_core_three_modules_and_toggles_cleanly() {
    const GROUP: i64 = -1008880299;
    const USER: i64 = 880299;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };

    // First message creates the chat row with new-chat defaults:
    // Stats + Quotes + Reputation ON; Daily + Challenges + Fun OFF.
    ctx.send(message(GROUP, 1, USER, "Привет, новый чат!"))
        .await;
    let modules = ctx.state.chat_settings().chat_modules(GROUP).await.unwrap();
    assert!(modules.stats);
    assert!(modules.reputation);
    assert!(modules.quotes);
    assert!(!modules.daily);
    assert!(!modules.challenges);
    assert!(!modules.fun);

    // Disabled modules return a clean ephemeral notice and do not execute.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 2, USER, "/pidor")).await;
    ctx.drain().await;
    let reply = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(reply.contains("отключен в этом чате"), "{reply}");

    // Enabling the Daily module persists to DB and unlocks /reg immediately.
    let updated = ctx
        .state
        .chat_settings()
        .set_chat_module(
            GROUP,
            slovobot_pro::bot::modules::FeatureModule::Daily,
            true,
        )
        .await
        .unwrap();
    assert!(updated.daily);
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 3, USER, "/reg")).await;
    ctx.drain().await;
    let reg_reply = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!reg_reply.contains("отключен в этом чате"), "{reg_reply}");
}

#[tokio::test]
async fn dm_settings_panel_auth_toggle_and_audit_notice() {
    const GROUP: i64 = -1008880301;
    const ADMIN: i64 = 880301;
    const MEMBER: i64 = 880302;
    let Some(ctx) = TestContext::new(&[GROUP, ADMIN, MEMBER], &[ADMIN, MEMBER]).await else {
        return;
    };

    // Seed group row + user_chat_counters via a normal message.
    ctx.send(message(GROUP, 1, ADMIN, "Привет группе")).await;
    ctx.mock.take_requests();

    // Non-admin opening deep link in DM is rejected fail-closed.
    ctx.mock
        .set_response("getChatMember", member(MEMBER, "member"));
    ctx.send(message(MEMBER, 10, MEMBER, &format!("/start cfg_{GROUP}")))
        .await;
    let denied = only_request(&ctx.mock, "sendMessage");
    let denied_text = denied.fields["text"].as_str().unwrap();
    assert!(
        denied_text.contains("только его администраторы"),
        "{denied_text}"
    );
    assert!(
        !denied_text.contains("Test Group"),
        "must not leak private group title to non-admin: {denied_text}"
    );

    // Admin opens DM settings panel via deep link.
    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.mock
        .set_response("sendMessage", message(ADMIN, 20, BOT_ID, "Panel"));
    ctx.send(message(ADMIN, 11, ADMIN, &format!("/start cfg_{GROUP}")))
        .await;
    let home = only_request(&ctx.mock, "sendMessage");
    assert!(
        home.fields["text"]
            .as_str()
            .unwrap()
            .contains("Настройки чата")
    );

    // Toggle Daily module ON via callback -> updates DB, syncs chat commands, queues major audit.
    let mut panel_msg = message(ADMIN, 20, BOT_ID, "Panel");
    panel_msg["reply_markup"] = home.fields["reply_markup"].clone();
    ctx.mock.take_requests();
    ctx.mock.set_response("editMessageText", panel_msg.clone());
    ctx.mock.set_response("setMyCommands", json!(true));
    ctx.callback(
        "dm_toggle_daily",
        ADMIN,
        &format!("cfg:{GROUP}:mods:daily"),
        panel_msg.clone(),
    )
    .await;
    let modules = ctx.state.chat_settings().chat_modules(GROUP).await.unwrap();
    assert!(modules.daily);
    assert!(!ctx.mock.requests("setMyCommands").is_empty());

    // Pressing "Готово" immediately flushes the permanent audit notice into the group.
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 25, BOT_ID, "Audit"));
    ctx.callback("dm_done", ADMIN, &format!("cfg:{GROUP}:done:0"), panel_msg)
        .await;
    let audit = only_request(&ctx.mock, "sendMessage");
    assert_eq!(audit.fields["chat_id"].as_i64(), Some(GROUP));
    assert!(
        audit.fields["text"]
            .as_str()
            .unwrap()
            .contains("Модуль «Игры дня»: вкл")
    );
}

#[tokio::test]
async fn welcome_promotion_edit_dm_forget_me_and_non_silent_dm_commands() {
    const GROUP: i64 = -1008880302;
    const USER: i64 = 880303;
    let Some(ctx) = TestContext::new(&[GROUP, USER], &[USER]).await else {
        return;
    };

    // Bot joins as regular member -> welcome card warns about admin permission and stores msg_id.
    ctx.mock
        .set_response("sendMessage", message(GROUP, 50, BOT_ID, "Welcome"));
    let join_update = serde_json::from_value(json!({
        "chat": chat(GROUP), "from": user(USER), "date": 1_767_225_600,
        "old_chat_member": member(BOT_ID, "left"), "new_chat_member": member(BOT_ID, "member")
    }))
    .unwrap();
    handle_my_chat_member(ctx.bot.clone(), join_update, ctx.state.clone())
        .await
        .unwrap();
    ctx.state.outbound.drain().await;
    let welcome = only_request(&ctx.mock, "sendMessage");
    assert!(
        welcome.fields["text"]
            .as_str()
            .unwrap()
            .contains("Удалять сообщения")
    );
    assert_eq!(
        ctx.state
            .chat_settings()
            .welcome_message_id(GROUP)
            .await
            .unwrap(),
        Some(50)
    );

    // Promoting bot to admin edits welcome message #50 in place to remove the admin warning.
    ctx.mock.take_requests();
    ctx.mock
        .set_response("editMessageText", message(GROUP, 50, BOT_ID, "Edited"));
    let promo_update = serde_json::from_value(json!({
        "chat": chat(GROUP), "from": user(USER), "date": 1_767_225_605,
        "old_chat_member": member(BOT_ID, "member"), "new_chat_member": member(BOT_ID, "administrator")
    }))
    .unwrap();
    handle_my_chat_member(ctx.bot.clone(), promo_update, ctx.state.clone())
        .await
        .unwrap();
    let edited = only_request(&ctx.mock, "editMessageText");
    assert_eq!(edited.fields["message_id"].as_i64(), Some(50));
    assert!(
        !edited.fields["text"]
            .as_str()
            .unwrap()
            .contains("Удалять сообщения")
    );

    // User sends a message in GROUP, then opens /forget_me in DM and redacts GROUP texts.
    ctx.send(message(GROUP, 51, USER, "Секретное сообщение в группе"))
        .await;
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(USER, 60, BOT_ID, "Picker"));
    ctx.send(message(USER, 59, USER, "/forget_me")).await;
    let picker = only_request(&ctx.mock, "sendMessage");
    assert!(
        picker.fields["reply_markup"]
            .to_string()
            .contains(&format!("fm:{GROUP}"))
    );
    ctx.mock.take_requests();
    ctx.mock
        .set_response("editMessageText", message(USER, 60, BOT_ID, "Done"));
    ctx.callback(
        "fm_pick",
        USER,
        &format!("fm:{GROUP}"),
        message(USER, 60, BOT_ID, "Picker"),
    )
    .await;
    let remaining: Option<String> =
        sqlx::query_scalar("SELECT text FROM messages WHERE chat_id = $1 AND message_id = 51")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(remaining, None);

    // The all-groups action also invalidates the saved summary of each affected group.
    use slovobot_pro::features::ai_summary::{load_latest_daily_summary, save_daily_summary};
    ctx.send(message(GROUP, 52, USER, "Еще одно сообщение в группе"))
        .await;
    save_daily_summary(ctx.pool(), GROUP, Utc::now().date_naive(), "Сводка группы")
        .await
        .unwrap();
    ctx.callback(
        "fm_all",
        USER,
        "fm:all",
        message(USER, 60, BOT_ID, "Picker"),
    )
    .await;
    assert!(
        load_latest_daily_summary(ctx.pool(), GROUP)
            .await
            .unwrap()
            .is_none()
    );

    save_daily_summary(ctx.pool(), GROUP, Utc::now().date_naive(), "Новый выпуск")
        .await
        .unwrap();
    ctx.callback(
        "fm_repeat",
        USER,
        "fm:all",
        message(USER, 60, BOT_ID, "Picker"),
    )
    .await;
    assert_eq!(
        load_latest_daily_summary(ctx.pool(), GROUP)
            .await
            .unwrap()
            .unwrap()
            .html,
        "Новый выпуск"
    );

    // Previously silent group-only commands now reply clearly in DM.
    for (id, cmd) in [
        (70, "/gif"),
        (71, "/rating_switch"),
        (72, "/nofuck_hardcore"),
        (73, "/sticker"),
    ] {
        ctx.mock.take_requests();
        ctx.send(message(USER, id, USER, cmd)).await;
        let reply = only_request(&ctx.mock, "sendMessage");
        assert!(
            reply.fields["text"]
                .as_str()
                .unwrap()
                .contains("только в группах"),
            "{cmd}: {:?}",
            reply.fields["text"]
        );
    }
}

#[tokio::test]
async fn forum_help_hubs_are_isolated_per_thread_and_close_button_deletes() {
    const GROUP: i64 = -1008880303;
    const USER: i64 = 880304;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.send(message(GROUP, 1, USER, "Старт форума")).await;
    ctx.mock.take_requests();

    // Open /help in thread 10 and thread 20 — neither should delete the other.
    let mut m10 = message(GROUP, 10, USER, "/help");
    m10["message_thread_id"] = json!(10);
    let mut resp10 = message(GROUP, 100, BOT_ID, "Hub 10");
    resp10["message_thread_id"] = json!(10);
    ctx.mock.set_response("sendMessage", resp10);
    ctx.send(m10).await;
    ctx.drain().await;

    let mut m20 = message(GROUP, 20, USER, "/help");
    m20["message_thread_id"] = json!(20);
    let mut resp20 = message(GROUP, 200, BOT_ID, "Hub 20");
    resp20["message_thread_id"] = json!(20);
    ctx.mock.take_requests();
    ctx.mock.set_response("sendMessage", resp20.clone());
    ctx.send(m20).await;
    ctx.drain().await;

    assert!(ctx.mock.requests("deleteMessage").is_empty());
    assert_eq!(
        ctx.state.active_help_hubs.get(&(GROUP, 10)).map(|v| *v),
        Some(100)
    );
    assert_eq!(
        ctx.state.active_help_hubs.get(&(GROUP, 20)).map(|v| *v),
        Some(200)
    );

    // Clicking "❌ Закрыть" on hub 200 deletes the hub panel and the /help
    // trigger command (20), and clears only (GROUP, 20).
    let sent20 = only_request(&ctx.mock, "sendMessage");
    resp20["reply_markup"] = sent20.fields["reply_markup"].clone();
    ctx.mock.take_requests();
    ctx.mock.set_response("deleteMessage", json!(true));
    ctx.callback("close_hub", USER, &format!("h1:{GROUP}:close:0"), resp20)
        .await;
    let deleted: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    assert!(
        deleted.contains(&200),
        "hub 200 must be deleted, got {deleted:?}"
    );
    assert!(
        deleted.contains(&20),
        "/help trigger (20) must be deleted, got {deleted:?}"
    );
    assert_eq!(
        ctx.state.active_help_hubs.get(&(GROUP, 10)).map(|v| *v),
        Some(100)
    );
    assert!(ctx.state.active_help_hubs.get(&(GROUP, 20)).is_none());
}

#[tokio::test]
async fn manual_delete_and_close_buttons_remove_trigger_commands_e2e() {
    fn find_button_data(
        markup: &serde_json::Value,
        text: Option<&str>,
        data_prefix: Option<&str>,
    ) -> Option<String> {
        let parsed = match markup.as_str() {
            Some(s) => serde_json::from_str(s).expect("reply_markup must be valid JSON"),
            None => markup.clone(),
        };
        let rows = parsed
            .get("inline_keyboard")
            .and_then(|v| v.as_array())
            .expect("panel reply_markup must contain inline_keyboard");
        rows.iter()
            .flat_map(|row| row.as_array().into_iter().flatten())
            .find(|btn| {
                text.is_some_and(|t| btn.get("text").and_then(|v| v.as_str()) == Some(t))
                    || data_prefix.is_some_and(|p| {
                        btn.get("callback_data")
                            .and_then(|v| v.as_str())
                            .is_some_and(|d| d.starts_with(p))
                    })
            })
            .and_then(|btn| btn.get("callback_data").and_then(|v| v.as_str()))
            .map(str::to_owned)
    }

    const GROUP: i64 = -1008880906;
    const ALICE: i64 = 880906;
    const BOB: i64 = 880907;
    const ADMIN: i64 = 880908;
    let Some(ctx) = TestContext::new(&[GROUP], &[ALICE, BOB, ADMIN]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    ctx.state.delete_trigger_commands.insert(GROUP, false);

    // a) /q with auto_cleanup_secs = 180: the vote (1/5) cancels the scheduled
    // cleanup, then the manual del: button removes panel, sticker and /q.
    ctx.state.auto_cleanup_secs.insert(GROUP, 180);
    let src_a = message(GROUP, 10, ALICE, "Фраза для цитаты под ручное удаление");
    ctx.send(src_a.clone()).await;
    ctx.send(message(GROUP, 11, BOB, "Поддерживаю фразу")).await;

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendSticker", message(GROUP, 500, BOT_ID, ""));
    ctx.mock
        .set_response("sendMessage", message(GROUP, 501, BOT_ID, "Controls"));
    ctx.send(reply(message(GROUP, 12, BOB, "/q"), src_a.clone()))
        .await;
    ctx.drain_commands().await;

    let sticker_a = only_request(&ctx.mock, "sendSticker");
    assert_eq!(sticker_a.fields["reply_parameters"]["message_id"], 10);
    let controls_kb = only_request(&ctx.mock, "sendMessage").fields["reply_markup"].clone();
    assert!(
        controls_kb.to_string().contains("qt:500:v"),
        "{controls_kb}"
    );
    assert!(ctx.mock.requests("deleteMessage").is_empty());

    let _pack = slovobot_pro::db::quotes::create_pack_record(
        ctx.pool(),
        GROUP,
        1,
        ADMIN,
        "pack_manual_del_by_testbot",
        "Цитаты ручного удаления",
        1,
    )
    .await
    .unwrap();

    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(BOB, "member"));
    ctx.mock
        .set_response("editMessageReplyMarkup", message(GROUP, 501, BOT_ID, ""));
    ctx.callback(
        "vote_before_manual_del",
        BOB,
        "qt:500:v",
        message(GROUP, 501, BOT_ID, ""),
    )
    .await;
    let edit_kb =
        only_request(&ctx.mock, "editMessageReplyMarkup").fields["reply_markup"].to_string();
    assert!(edit_kb.contains("(1/5)"), "{edit_kb}");

    let del_data = find_button_data(&controls_kb, None, Some("del:"))
        .expect("controls panel must have a del: button");
    ctx.mock.take_requests();
    ctx.mock.set_response("deleteMessage", json!(true));
    ctx.mock
        .set_response("getChatMember", member(BOB, "member"));
    ctx.callback(
        "manual_del_q",
        BOB,
        &del_data,
        message(GROUP, 501, BOT_ID, "Controls"),
    )
    .await;
    let deleted_a: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    for id in [12, 500, 501] {
        assert!(
            deleted_a.contains(&id),
            "del: must remove {id} (panel, sticker and /q), got {deleted_a:?}"
        );
    }

    // b) /q, /stat and /qtop with auto_cleanup_secs = 0: the manual del:
    // button removes the bot responses and the trigger commands.
    ctx.state.auto_cleanup_secs.insert(GROUP, 0);
    ctx.state.delete_trigger_commands.insert(GROUP, false);

    let src_b = message(GROUP, 20, ALICE, "Еще одна фраза для цитаты");
    ctx.send(src_b.clone()).await;

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendSticker", message(GROUP, 510, BOT_ID, ""));
    ctx.mock
        .set_response("sendMessage", message(GROUP, 511, BOT_ID, "Controls"));
    ctx.send(reply(message(GROUP, 21, BOB, "/q"), src_b.clone()))
        .await;
    ctx.drain().await;
    let panel_q_kb = only_request(&ctx.mock, "sendMessage").fields["reply_markup"].clone();

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 512, BOT_ID, "Stats"));
    ctx.send(message(GROUP, 22, ALICE, "/stat")).await;
    ctx.drain().await;
    let panel_stat_kb = only_request(&ctx.mock, "sendMessage").fields["reply_markup"].clone();

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 513, BOT_ID, "Top"));
    ctx.send(message(GROUP, 23, BOB, "/qtop")).await;
    ctx.drain().await;
    let panel_qtop_kb = only_request(&ctx.mock, "sendMessage").fields["reply_markup"].clone();

    ctx.mock.set_response("deleteMessage", json!(true));

    let del_q = find_button_data(&panel_q_kb, None, Some("del:"))
        .expect("/q panel must have a del: button");
    ctx.mock.take_requests();
    ctx.callback(
        "del_q_panel_b",
        BOB,
        &del_q,
        message(GROUP, 511, BOT_ID, "Controls"),
    )
    .await;
    let deleted_b_q: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    for id in [21, 510, 511] {
        assert!(
            deleted_b_q.contains(&id),
            "del: on /q panel must remove {id} (sticker, panel, /q), got {deleted_b_q:?}"
        );
    }

    let del_stat = find_button_data(&panel_stat_kb, None, Some("del:"))
        .expect("/stat panel must have a del: button");
    ctx.mock.take_requests();
    ctx.callback(
        "del_stat_panel_b",
        ALICE,
        &del_stat,
        message(GROUP, 512, BOT_ID, "Stats"),
    )
    .await;
    let deleted_b_stat: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    for id in [22, 512] {
        assert!(
            deleted_b_stat.contains(&id),
            "del: on /stat panel must remove {id} (response and /stat), got {deleted_b_stat:?}"
        );
    }

    let del_qtop = find_button_data(&panel_qtop_kb, None, Some("del:"))
        .expect("/qtop panel must have a del: button");
    ctx.mock.take_requests();
    ctx.callback(
        "del_qtop_panel_b",
        BOB,
        &del_qtop,
        message(GROUP, 513, BOT_ID, "Top"),
    )
    .await;
    let deleted_b_qtop: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    for id in [23, 513] {
        assert!(
            deleted_b_qtop.contains(&id),
            "del: on /qtop panel must remove {id} (response and /qtop), got {deleted_b_qtop:?}"
        );
    }

    // c) /help: a stranger (non-admin) gets a show_alert toast; the owner
    // deletes both the panel and the /help trigger command.
    ctx.state.auto_cleanup_secs.insert(GROUP, 180);
    ctx.state.delete_trigger_commands.insert(GROUP, false);

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 600, BOT_ID, "Help hub"));
    ctx.send(message(GROUP, 30, ALICE, "/help")).await;
    ctx.drain_commands().await;
    let help_panel_kb = only_request(&ctx.mock, "sendMessage").fields["reply_markup"].clone();
    let close_data = find_button_data(&help_panel_kb, Some("❌ Закрыть"), None)
        .expect("/help panel must have a close button");
    let mut help_panel_msg = message(GROUP, 600, BOT_ID, "Help hub");
    help_panel_msg["reply_markup"] = help_panel_kb;

    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(BOB, "member"));
    ctx.callback(
        "close_by_stranger",
        BOB,
        &close_data,
        help_panel_msg.clone(),
    )
    .await;
    let alert = only_request(&ctx.mock, "answerCallbackQuery");
    assert_eq!(alert.fields["show_alert"].as_bool(), Some(true));

    ctx.mock.take_requests();
    ctx.mock.set_response("deleteMessage", json!(true));
    ctx.mock
        .set_response("getChatMember", member(ALICE, "member"));
    ctx.callback("close_by_owner", ALICE, &close_data, help_panel_msg)
        .await;
    let deleted_c: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    for id in [30, 600] {
        assert!(
            deleted_c.contains(&id),
            "close by owner must remove {id} (panel and /help), got {deleted_c:?}"
        );
    }

    // d) /del as a reply to the bot response: removes the bot response, the
    // original command and the /del message itself.
    ctx.state.auto_cleanup_secs.insert(GROUP, 180);
    ctx.state.delete_trigger_commands.insert(GROUP, false);

    let src_d = message(GROUP, 40, ALICE, "Фраза для /del");
    ctx.send(src_d.clone()).await;

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendSticker", message(GROUP, 520, BOT_ID, ""));
    ctx.mock
        .set_response("sendMessage", message(GROUP, 521, BOT_ID, "Controls"));
    ctx.send(reply(message(GROUP, 41, BOB, "/q"), src_d.clone()))
        .await;
    ctx.drain_commands().await;

    ctx.mock.take_requests();
    ctx.mock.set_response("deleteMessage", json!(true));
    ctx.mock
        .set_response("getChatMember", member(ALICE, "administrator"));
    ctx.send(reply(
        message(GROUP, 42, ALICE, "/del"),
        message(GROUP, 521, BOT_ID, "Controls"),
    ))
    .await;
    ctx.drain_commands().await;
    let deleted_d: Vec<i64> = ctx
        .mock
        .requests("deleteMessage")
        .iter()
        .filter_map(|r| r.fields["message_id"].as_i64())
        .collect();
    for id in [41, 42, 520, 521] {
        assert!(
            deleted_d.contains(&id),
            "/del must remove {id} (command, /del itself, sticker and panel), got {deleted_d:?}"
        );
    }
}

#[tokio::test]
async fn wave3_reputation_below_zero_alias_deprecation_media_and_challenges() {
    const GROUP: i64 = -1008880310;
    const ALICE: i64 = 880310;
    const BOB: i64 = 880311;
    let Some(ctx) = TestContext::new(&[GROUP], &[ALICE, BOB]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;

    // 1. Retired aliases return soft-deprecation redirect hints.
    for (id, old_cmd, expected_new) in [
        (1, "/commands", "/help"),
        (2, "/service", "/settings"),
        (3, "/gfi", "/gif new"),
        (4, "/nofuck_challenge", "/nomat"),
    ] {
        ctx.mock.take_requests();
        ctx.send(message(GROUP, id, ALICE, old_cmd)).await;
        let reply = only_request(&ctx.mock, "sendMessage");
        let text = reply.fields["text"].as_str().unwrap();
        assert!(text.contains("переехала на"), "{old_cmd}: {text}");
        assert!(text.contains(expected_new), "{old_cmd}: {text}");
    }

    // 2. Downvoting a user at 0 reputation sends an explicit ephemeral notice (not silence).
    let alice_msg = message(GROUP, 10, ALICE, "Привет");
    ctx.send(alice_msg.clone()).await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 11, BOB, "-"), alice_msg.clone()))
        .await;
    let zero_notice = only_request(&ctx.mock, "sendMessage");
    assert!(
        zero_notice.fields["text"]
            .as_str()
            .unwrap()
            .contains("уже 0 репутации, ниже некуда"),
        "{:?}",
        zero_notice.fields["text"]
    );

    // 3. +3 shorthand works and shows remaining balance.
    sqlx::query(
        "INSERT INTO rep_balances (chat_id, user_id, balance) VALUES ($1, $2, 10)
         ON CONFLICT (chat_id, user_id) DO UPDATE SET balance = 10",
    )
    .bind(GROUP)
    .bind(BOB)
    .execute(ctx.pool())
    .await
    .unwrap();
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 12, BOB, "+3"), alice_msg))
        .await;
    let plus3 = only_request(&ctx.mock, "sendMessage");
    let plus3_text = plus3.fields["text"].as_str().unwrap();
    assert!(
        plus3_text.contains("Списано 3 очка, осталось 7"),
        "{plus3_text}"
    );

    // 4. Empty /gif new explains why and offers a fallback button.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 20, ALICE, "/gif new")).await;
    ctx.drain().await;
    let empty_gif = only_request(&ctx.mock, "sendMessage");
    assert!(
        empty_gif.fields["text"]
            .as_str()
            .unwrap()
            .contains("Новых гифок на оценку пока нет")
    );
    assert!(
        empty_gif.fields["reply_markup"]
            .to_string()
            .contains("md:g:a")
    );

    // 5. /privacy explicitly discloses GIF pool scope.
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 21, ALICE, "/privacy")).await;
    let priv_msg = only_request(&ctx.mock, "sendMessage");
    assert!(
        priv_msg.fields["text"]
            .as_str()
            .unwrap()
            .contains("GIF-пул")
    );

    // 6. /nomat splits active vs records and supports 1-tap exit via nm:stop.
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 30, BOT_ID, "Nomat"));
    ctx.send(message(GROUP, 22, ALICE, "/nomat")).await;
    let nomat_msg = only_request(&ctx.mock, "sendMessage");
    assert!(
        nomat_msg.fields["text"]
            .as_str()
            .unwrap()
            .contains("Сейчас держатся")
    );
    assert!(
        nomat_msg.fields["text"]
            .as_str()
            .unwrap()
            .contains("Рекорды чата")
    );
    assert!(
        nomat_msg.fields["reply_markup"]
            .to_string()
            .contains("nm:stop")
    );

    ctx.mock.take_requests();
    ctx.mock
        .set_response("editMessageText", message(GROUP, 30, BOT_ID, "Updated"));
    ctx.callback(
        "stop_nomat",
        ALICE,
        "nm:stop",
        message(GROUP, 30, BOT_ID, "Nomat"),
    )
    .await;
    assert!(!ctx.state.active_nofuck.contains(&(GROUP, ALICE)));

    // 7. /toxic displays current holder duration and Hall of Fame.
    let bob_msg = message(GROUP, 40, BOB, "Тест токсика");
    ctx.send(bob_msg.clone()).await;
    ctx.send(reply(message(GROUP, 41, ALICE, "Токсик"), bob_msg))
        .await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 42, ALICE, "/toxic")).await;
    let toxic_msg = only_request(&ctx.mock, "sendMessage");
    let toxic_text = toxic_msg.fields["text"].as_str().unwrap();
    assert!(toxic_text.contains("держит уже"), "{toxic_text}");
    assert!(toxic_text.contains("Зал славы токсиков"), "{toxic_text}");
}

#[tokio::test]
async fn v1_5_wave4_quote_actions_voting_and_stats_tabs() {
    const GROUP: i64 = -1008880904;
    const EMPTY_GROUP: i64 = -1008880905;
    const ALICE: i64 = 880904;
    const BOB: i64 = 880905;
    const ADMIN: i64 = 880906;
    let Some(ctx) = TestContext::new(&[GROUP, EMPTY_GROUP], &[ALICE, BOB, ADMIN]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, EMPTY_GROUP]).await;

    // Seed messages in GROUP
    let source = message(GROUP, 10, ALICE, "Отличная фраза для стикерпака чата");
    ctx.send(source.clone()).await;
    ctx.send(message(GROUP, 11, BOB, "Поддерживаю фразу")).await;

    // 1. /q replies to source message (10), sends separate macOS-compatible controls panel (501),
    // and links trigger (12) to the 7m auto-cleanup group.
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendSticker", message(GROUP, 500, BOT_ID, ""));
    ctx.mock
        .set_response("sendMessage", message(GROUP, 501, BOT_ID, "Controls"));
    ctx.send(reply(message(GROUP, 12, BOB, "/q"), source.clone()))
        .await;
    ctx.drain().await;

    let sticker_req = only_request(&ctx.mock, "sendSticker");
    assert_eq!(sticker_req.fields["reply_parameters"]["message_id"], 10);
    let controls_req = only_request(&ctx.mock, "sendMessage");
    assert_eq!(controls_req.fields["reply_parameters"]["message_id"], 500);
    let controls_kb = controls_req.fields["reply_markup"].to_string();
    assert!(!controls_kb.contains("qt:500:s"), "{controls_kb}");
    assert!(!controls_kb.contains("qt:500:p"), "{controls_kb}");
    assert!(controls_kb.contains("qt:500:v"), "{controls_kb}");
    assert!(
        ctx.mock
            .requests("deleteMessage")
            .iter()
            .any(|r| r.fields["message_id"] == 12),
        "trigger /q message must be deleted immediately when auto_cleanup_secs is 0 and delete_trigger_commands is enabled"
    );

    // 2. Non-admin vote updates counter 1/5, duplicate vote stays 1/5, admin saves immediately
    let _pack = slovobot_pro::db::quotes::create_pack_record(
        ctx.pool(),
        GROUP,
        1,
        ADMIN,
        "pack_wave4_by_testbot",
        "Цитаты волны 4",
        1,
    )
    .await
    .unwrap();

    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(BOB, "member"));
    ctx.mock
        .set_response("editMessageReplyMarkup", message(GROUP, 501, BOT_ID, ""));
    ctx.callback(
        "vote_bob_1",
        BOB,
        "qt:500:v",
        message(GROUP, 501, BOT_ID, ""),
    )
    .await;
    let edit_kb =
        only_request(&ctx.mock, "editMessageReplyMarkup").fields["reply_markup"].to_string();
    assert!(edit_kb.contains("(1/5)"), "{edit_kb}");

    // Duplicate vote from Bob keeps 1/5
    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(BOB, "member"));
    ctx.callback(
        "vote_bob_2",
        BOB,
        "qt:500:v",
        message(GROUP, 501, BOT_ID, ""),
    )
    .await;
    let dup_toast = only_request(&ctx.mock, "answerCallbackQuery").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(dup_toast.contains("уже голосовали (1/5)"), "{dup_toast}");

    // Admin 1-tap saves immediately into active pack.
    // Even with auto_cleanup_secs > 0 and delete_trigger_commands = true, the confirmation
    // reply (502) gets auto-cleaned, while the quote sticker (500) was preserved by interaction.
    ctx.state.auto_cleanup_secs.insert(GROUP, 1);
    ctx.mock.take_requests();
    ctx.mock
        .set_response("getChatMember", member(ADMIN, "administrator"));
    ctx.mock.set_response("addStickerToSet", json!(true));
    ctx.mock
        .set_response("sendMessage", message(GROUP, 502, BOT_ID, "Added"));
    ctx.mock.set_response(
        "getStickerSet",
        json!({
            "name": "pack_wave4_by_testbot",
            "title": "Цитаты волны 4",
            "sticker_type": "regular",
            "stickers": [sticker("st_new", Some("pack_wave4_by_testbot"))]
        }),
    );
    ctx.callback(
        "vote_admin",
        ADMIN,
        "qt:500:v",
        message(GROUP, 501, BOT_ID, ""),
    )
    .await;
    assert_eq!(ctx.mock.requests("addStickerToSet").len(), 1);
    let saved_kb =
        only_request(&ctx.mock, "editMessageReplyMarkup").fields["reply_markup"].to_string();
    assert!(saved_kb.contains("qt:500:done"), "{saved_kb}");
    assert_eq!(
        cleanup_ttl(ctx.pool(), GROUP, 502).await,
        Some(1),
        "confirmation notice should still be auto-cleaned"
    );
    assert_eq!(
        cleanup_ttl(ctx.pool(), GROUP, 500).await,
        None,
        "quote sticker must NEVER be scheduled for trigger deletion"
    );
    ctx.state.auto_cleanup_secs.insert(GROUP, 0);

    // 3. /stat shows period tabs & switches to Top Members via st:7d:mb; empty chat shows honest empty state
    ctx.mock.take_requests();
    ctx.callback(
        "empty_stat_launch",
        ALICE,
        "hrun:stat",
        message(EMPTY_GROUP, 1, BOT_ID, "Help"),
    )
    .await;
    ctx.drain().await;
    let empty_stat = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        empty_stat.contains("Статистика пока пуста (считаю с"),
        "{empty_stat}"
    );

    ctx.mock.take_requests();
    ctx.send(message(GROUP, 20, ALICE, "/stat")).await;
    ctx.drain().await;
    let stat_req = only_request(&ctx.mock, "sendMessage");
    assert!(
        stat_req.fields["reply_markup"]
            .to_string()
            .contains("st:all:mb")
    );
    ctx.mock.take_requests();
    ctx.mock
        .set_response("editMessageText", message(GROUP, 600, BOT_ID, "Members"));
    ctx.callback(
        "stat_members",
        ALICE,
        "st:7d:mb",
        message(GROUP, 600, BOT_ID, "Stat"),
    )
    .await;
    let members_edit = only_request(&ctx.mock, "editMessageText").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(members_edit.contains("Топ участников"), "{members_edit}");

    // 4. /top has period tabs and handles tp:today
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 21, ALICE, "/top")).await;
    let top_req = only_request(&ctx.mock, "sendMessage");
    assert!(
        top_req.fields["reply_markup"]
            .to_string()
            .contains("tp:today")
    );
    ctx.mock.take_requests();
    ctx.mock
        .set_response("editMessageText", message(GROUP, 601, BOT_ID, "Top"));
    ctx.callback(
        "top_today",
        ALICE,
        "tp:today",
        message(GROUP, 601, BOT_ID, "Top"),
    )
    .await;
    assert_eq!(ctx.mock.requests("editMessageText").len(), 1);

    // 5. /me includes [🖼 Карточка] and me_card renders & sends PNG photo
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 22, ALICE, "/me")).await;
    let me_req = only_request(&ctx.mock, "sendMessage");
    let me_kb = me_req.fields["reply_markup"].to_string();
    assert!(
        me_kb.contains(&format!("me_card:{GROUP}:{ALICE}")),
        "{me_kb}"
    );
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendPhoto", message(GROUP, 602, BOT_ID, ""));
    ctx.callback(
        "me_card_btn",
        ALICE,
        &format!("me_card:{GROUP}:{ALICE}"),
        message(GROUP, 602, BOT_ID, "Me"),
    )
    .await;
    assert_eq!(ctx.mock.requests("sendPhoto").len(), 1);
}

#[tokio::test]
async fn v1_5_wave5_daily_buttons_schedulers_and_metrics() {
    use chrono::TimeZone;

    const ACTIVE_CHAT: i64 = -1008880950;
    const QUIET_CHAT: i64 = -1008880951;
    const ALICE: i64 = 880950;
    const BOB: i64 = 880951;
    let Some(ctx) = TestContext::new(&[ACTIVE_CHAT, QUIET_CHAT], &[ALICE, BOB]).await else {
        return;
    };
    ctx.enable_all_modules(&[ACTIVE_CHAT, QUIET_CHAT]).await;
    ctx.mock
        .set_response("getChatMember", member(ALICE, "member"));

    // 1. NotEnoughPlayers includes 1-tap [🙋 Участвовать] (dg:reg) button; clicking registers ALICE then BOB.
    ctx.mock.take_requests();
    ctx.send(message(ACTIVE_CHAT, 1, ALICE, "/human")).await;
    ctx.drain().await;
    let need_players = only_request(&ctx.mock, "sendMessage");
    assert!(
        need_players.fields["reply_markup"]
            .to_string()
            .contains("dg:reg")
    );
    ctx.mock.take_requests();
    ctx.callback(
        "join_alice",
        ALICE,
        "dg:reg",
        message(ACTIVE_CHAT, 100, BOT_ID, "Need players"),
    )
    .await;
    ctx.drain().await;
    let alice_toast = only_request(&ctx.mock, "answerCallbackQuery").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(alice_toast.contains("всего: 1"), "{alice_toast}");

    ctx.mock.take_requests();
    ctx.callback(
        "join_bob",
        BOB,
        "dg:reg",
        message(ACTIVE_CHAT, 100, BOT_ID, "Need players"),
    )
    .await;
    ctx.drain().await;
    let join_toast = only_request(&ctx.mock, "answerCallbackQuery").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(join_toast.contains("всего: 2"), "{join_toast}");

    // 2. Unified /day_stats includes game switcher + period tabs + dg:reg/dg:unreg
    ctx.mock.take_requests();
    ctx.send(message(ACTIVE_CHAT, 2, ALICE, "/day_stats")).await;
    let day_stats_kb = only_request(&ctx.mock, "sendMessage").fields["reply_markup"].to_string();
    assert!(
        day_stats_kb.contains(&format!("daystats:{ACTIVE_CHAT}:human:year")),
        "{day_stats_kb}"
    );
    assert!(
        day_stats_kb.contains(&format!("daystats:{ACTIVE_CHAT}:pidor:year")),
        "{day_stats_kb}"
    );
    assert!(day_stats_kb.contains("dg:reg"), "{day_stats_kb}");

    // 3. Daily Auto-Draw scheduler runs at chat local hour 12:00, respects home_thread_id, and is idempotent!
    sqlx::query(
        "UPDATE chats
         SET home_thread_id = 77, daily_autodraw_enabled = TRUE, daily_autodraw_hour = 12
         WHERE chat_id = $1",
    )
    .bind(ACTIVE_CHAT)
    .execute(ctx.pool())
    .await
    .unwrap();
    // 2026-12-13 (Sunday) 09:05 UTC == 12:05 Europe/Moscow
    let noon_msk = chrono::Utc.with_ymd_and_hms(2026, 12, 13, 9, 5, 0).unwrap();
    ctx.mock.take_requests();
    let drawn =
        slovobot_pro::bot::schedulers::run_daily_autodraw_tick(&ctx.bot, &ctx.state, noon_msk)
            .await
            .unwrap();
    assert!(
        drawn >= 2,
        "both Human and Pidor should auto-draw at 12:05 MSK"
    );
    assert!(
        ctx.mock
            .requests("sendMessage")
            .iter()
            .any(|r| r.fields["chat_id"] == ACTIVE_CHAT && r.fields["message_thread_id"] == 77),
        "auto-draw must target home_thread_id"
    );
    assert!(
        ctx.state
            .metrics
            .bot_autodraw_sent_total
            .load(Ordering::Relaxed)
            >= 2
    );

    // Second tick on the same day is strictly idempotent (0 new draws for ACTIVE_CHAT).
    ctx.mock.take_requests();
    let _ = slovobot_pro::bot::schedulers::run_daily_autodraw_tick(&ctx.bot, &ctx.state, noon_msk)
        .await
        .unwrap();
    assert!(
        !ctx.mock
            .requests("sendMessage")
            .iter()
            .any(|r| r.fields["chat_id"] == ACTIVE_CHAT),
        "second autodraw tick must not re-draw ACTIVE_CHAT"
    );

    // Recover the recorded winner after a failed announcement, without touching an active lease.
    let local_date = noon_msk.date_naive();
    let winner: i64 = sqlx::query_scalar(
        "UPDATE daily_game_rolls SET revealed = FALSE, reveal_lease_token = gen_random_uuid(),
         reveal_lease_until = NOW() + INTERVAL '1 hour'
         WHERE chat_id = $1 AND roll_date = $2 AND game_kind = 'human' RETURNING winner_user_id",
    )
    .bind(ACTIVE_CHAT)
    .bind(local_date)
    .fetch_one(ctx.pool())
    .await
    .unwrap();

    // 1) Активный lease: фоновый тик не должен трогать чат.
    slovobot_pro::bot::schedulers::run_daily_autodraw_tick(&ctx.bot, &ctx.state, noon_msk)
        .await
        .unwrap();
    assert!(
        !ctx.mock
            .requests("sendMessage")
            .iter()
            .any(|r| r.fields["chat_id"] == ACTIVE_CHAT)
    );

    // 2) Lease явно освобожден после ошибки: cooldown в 10 минут удерживает повтор.
    sqlx::query(
        "UPDATE daily_game_rolls SET reveal_lease_token = NULL, reveal_lease_until = NOW() - INTERVAL '1 second'
         WHERE chat_id = $1 AND roll_date = $2 AND game_kind = 'human'",
    )
    .bind(ACTIVE_CHAT)
    .bind(local_date)
    .execute(ctx.pool())
    .await
    .unwrap();
    let sends_before_cooldown = ctx.mock.requests("sendMessage").len();
    slovobot_pro::bot::schedulers::run_daily_autodraw_tick(&ctx.bot, &ctx.state, noon_msk)
        .await
        .unwrap();
    assert_eq!(
        ctx.mock.requests("sendMessage").len(),
        sends_before_cooldown
    );

    // 3) Cooldown истек: тот же победитель объявляется.
    sqlx::query(
        "UPDATE daily_game_rolls SET reveal_lease_until = NOW() - INTERVAL '11 minutes'
         WHERE chat_id = $1 AND roll_date = $2 AND game_kind = 'human'",
    )
    .bind(ACTIVE_CHAT)
    .bind(local_date)
    .execute(ctx.pool())
    .await
    .unwrap();
    slovobot_pro::bot::schedulers::run_daily_autodraw_tick(&ctx.bot, &ctx.state, noon_msk)
        .await
        .unwrap();
    let recovered: (i64, bool) = sqlx::query_as(
        "SELECT winner_user_id, revealed FROM daily_game_rolls
         WHERE chat_id = $1 AND roll_date = $2 AND game_kind = 'human'",
    )
    .bind(ACTIVE_CHAT)
    .bind(local_date)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(recovered, (winner, true));
    assert!(
        ctx.mock
            .requests("sendMessage")
            .iter()
            .any(|r| r.fields["chat_id"] == ACTIVE_CHAT)
    );

    // 4. Weekly Digest scheduler runs on Sunday 20:00 MSK, skips QUIET_CHAT, delivers to ACTIVE_CHAT once!
    // 2026-12-13 (Sunday) 17:05 UTC == 20:05 Europe/Moscow
    let sunday_evening = chrono::Utc
        .with_ymd_and_hms(2026, 12, 13, 17, 5, 0)
        .unwrap();
    // Turn Stats off before ingest: both reports should still include the games.
    sqlx::query(
        "UPDATE chats SET module_stats = FALSE, daily_summary_enabled = TRUE WHERE chat_id = $1",
    )
    .bind(ACTIVE_CHAT)
    .execute(ctx.pool())
    .await
    .unwrap();
    ctx.state.chat_modules.invalidate(&ACTIVE_CHAT);
    let msg_ts = sunday_evening.timestamp() - 3600;
    for i in 10..22 {
        let mut m = message(ACTIVE_CHAT, i, ALICE, "активное сообщение недели");
        m["date"] = json!(msg_ts);
        ctx.send(m).await;
    }
    let mut quiet_msg = message(QUIET_CHAT, 10, BOB, "тихое сообщение");
    quiet_msg["date"] = json!(msg_ts);
    ctx.send(quiet_msg).await;
    ctx.mock.take_requests();
    let digests =
        slovobot_pro::bot::schedulers::run_weekly_digest_tick(&ctx.bot, &ctx.state, sunday_evening)
            .await
            .unwrap();
    assert!(digests >= 1, "ACTIVE_CHAT (>= 10 msgs) should get digest");
    let digest_msgs = ctx.mock.requests("sendMessage");
    assert_eq!(
        digest_msgs
            .iter()
            .filter(|r| r.fields["chat_id"] == ACTIVE_CHAT
                && r.fields["message_thread_id"] == 77
                && r.fields["text"]
                    .as_str()
                    .is_some_and(|t| t.contains("Итоги недели")))
            .count(),
        1,
        "weekly digest must be delivered once to home_thread_id"
    );
    assert!(
        !digest_msgs
            .iter()
            .any(|r| r.fields["chat_id"] == QUIET_CHAT),
        "quiet chat must not receive weekly digest"
    );

    // Second tick in the same ISO week is strictly idempotent for ACTIVE_CHAT.
    ctx.mock.take_requests();
    let _ =
        slovobot_pro::bot::schedulers::run_weekly_digest_tick(&ctx.bot, &ctx.state, sunday_evening)
            .await
            .unwrap();
    assert!(
        !ctx.mock
            .requests("sendMessage")
            .iter()
            .any(|r| r.fields["chat_id"] == ACTIVE_CHAT),
        "second digest tick in same ISO week must not resend to ACTIVE_CHAT"
    );

    ctx.mock.take_requests();
    let daily_evening = sunday_evening + chrono::Duration::hours(2);
    slovobot_pro::bot::schedulers::run_daily_summary_tick(&ctx.bot, &ctx.state, daily_evening)
        .await
        .unwrap();
    assert!(ctx.mock.requests("sendMessage").iter().any(|r| {
        r.fields["chat_id"] == ACTIVE_CHAT
            && r.fields["text"].as_str().is_some_and(|text| {
                text.contains("Итоги игр дня") && !text.contains("Активность за день")
            })
    }));

    // Re-enabling Stats must not retroactively count those twelve messages.
    sqlx::query(
        "UPDATE chats SET module_stats = TRUE, weekly_digest_last_sent_week = NULL WHERE chat_id = $1",
    )
    .bind(ACTIVE_CHAT)
    .execute(ctx.pool())
    .await
    .unwrap();
    ctx.state.chat_modules.invalidate(&ACTIVE_CHAT);
    ctx.mock.take_requests();
    slovobot_pro::bot::schedulers::run_weekly_digest_tick(&ctx.bot, &ctx.state, sunday_evening)
        .await
        .unwrap();
    assert!(
        !ctx.mock
            .requests("sendMessage")
            .iter()
            .any(|r| r.fields["chat_id"] == ACTIVE_CHAT)
    );

    // 5. Prometheus metrics export all 5 aggregate funnel counters without PII/chat_id labels.
    let prom = ctx.state.metrics.render_prometheus(ctx.pool());
    for metric in [
        "bot_group_joins_total",
        "bot_dm_settings_opens_total",
        "bot_digest_sent_total",
        "bot_autodraw_sent_total",
        "bot_quote_pack_votes_total",
    ] {
        assert!(prom.contains(metric), "missing metric {metric}");
    }
    assert!(
        !prom.contains("chat_id="),
        "no chat_id labels allowed in metrics"
    );
}

#[cfg(feature = "miniapp")]
#[tokio::test]
async fn v1_6_miniapp_quiz_stats_auth_and_summary() {
    use slovobot_pro::webapp::auth::{LaunchTab, encode_startapp_token, hmac_sha256};
    use slovobot_pro::webapp::build_router;
    use slovobot_pro::webapp::middleware::WebAppRuntime;

    const GROUP: i64 = -1008880960;
    const GOLD_ONLY_GROUP: i64 = -1008880961;
    const U1: i64 = 880961;
    const U2: i64 = 880962;
    const U3: i64 = 880963;
    const U4: i64 = 880964;
    const OUTSIDER: i64 = 880969;

    let Some(mut ctx) =
        TestContext::new(&[GROUP, GOLD_ONLY_GROUP], &[U1, U2, U3, U4, OUTSIDER]).await
    else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, GOLD_ONLY_GROUP]).await;
    Arc::make_mut(&mut ctx.state.cfg).telegram.token = "123456:E2E_TEST_TOKEN".to_owned();
    Arc::make_mut(&mut ctx.state.cfg).webapp.enabled = true;
    Arc::make_mut(&mut ctx.state.cfg).webapp.short_name = "app".to_owned();
    Arc::make_mut(&mut ctx.state.cfg).webapp.secret = Some("e2e-miniapp-secret".to_owned());

    // Seed 4 active users and 8 quality messages in GROUP
    let sample_msgs = [
        (
            101,
            U1,
            "Я вообще зашел на пять минут посмотреть, а остался до ночи",
        ),
        (
            102,
            U2,
            "Деплой в пятницу вечером это отдельная форма экстремального спорта",
        ),
        (
            103,
            U3,
            "Если тест упал один раз, просто запусти его еще раз и не смотри",
        ),
        (
            104,
            U4,
            "Настоящий архитектор всегда рисует сначала квадратики, потом стрелочки",
        ),
        (
            105,
            U1,
            "База данных никогда не врет, врут только наши кэши в памяти",
        ),
        (
            106,
            U2,
            "Кофе закончился ровно в момент когда продакшн начал греться",
        ),
        (
            107,
            U3,
            "Оптимизация без профилирования это просто гадание на кофейной гуще",
        ),
        (
            108,
            U4,
            "Лучший багфикс это тот, который удаляет триста строк старого кода",
        ),
    ];
    for (mid, uid, text) in sample_msgs {
        ctx.send(message(GROUP, mid, uid, text)).await;
    }

    // 1. Test /app command emits Direct Link with signed startapp token, and /quiz_off toggles opt-out
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 120, U1, "/app")).await;
    let app_msg = only_request(&ctx.mock, "sendMessage");
    let btn_url = app_msg.fields["reply_markup"]["inline_keyboard"][0][0]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        btn_url.contains("t.me/e2etestbot/app?startapp=h_m1008880960_"),
        "{btn_url}"
    );

    ctx.mock.take_requests();
    ctx.send(message(GROUP, 121, OUTSIDER, "/quiz_off")).await;
    let opt_text = only_request(&ctx.mock, "sendMessage").fields["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(opt_text.contains("исключены"), "{opt_text}");

    // Isolate the global joke buffer from concurrently running Telegram command tests.
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("CREATE TEMP TABLE anek_cache (LIKE anek_cache INCLUDING ALL)")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_with(ctx.pool().connect_options().as_ref().clone())
        .await
        .unwrap();
    ctx.state.db = Database::from_pool(pool);
    let cooldowns = &mut Arc::make_mut(&mut ctx.state.cfg).cooldowns;
    cooldowns.user_secs = 0;
    cooldowns.global_secs = 0;

    // 2. Start real Axum Mini App router on ephemeral local port
    let bot_token = ctx.state.cfg.telegram.token.clone();
    let secret = ctx.state.cfg.webapp.effective_secret(&bot_token);
    let rt = Arc::new(WebAppRuntime::new(
        ctx.bot.clone(),
        ctx.state.clone(),
        bot_token.clone(),
        secret.clone(),
    ));
    let app = build_router(rt);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    let sign_init_data = |uid: i64, name: &str| -> String {
        let now = chrono::Utc::now().timestamp().to_string();
        let user_json = format!(r#"{{"id":{uid},"first_name":"{name}"}}"#);
        let pairs = [("auth_date", now.as_str()), ("user", user_json.as_str())];
        let dcs = format!("auth_date={}\nuser={}", now, user_json);
        let sk = hmac_sha256(b"WebAppData", bot_token.as_bytes());
        let hash = hex::encode(hmac_sha256(&sk, dcs.as_bytes()));
        let mut ser = url::form_urlencoded::Serializer::new(String::new());
        for (k, v) in pairs {
            ser.append_pair(k, v);
        }
        ser.append_pair("hash", &hash);
        ser.finish()
    };

    let startapp = encode_startapp_token(&secret, GROUP, LaunchTab::Hub);

    // 2a. Missing auth -> 401
    let r401 = client
        .get(format!("{base}/api/v1/bootstrap?startapp={startapp}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r401.status(), 401);
    assert!(r401.headers().contains_key("content-security-policy"));

    // 2b. Valid initData for outsider (left chat) -> 403 fail-closed
    ctx.mock
        .set_response("getChatMember", member(OUTSIDER, "left"));
    let r403 = client
        .get(format!("{base}/api/v1/bootstrap?startapp={startapp}"))
        .header(
            "Authorization",
            format!("tma {}", sign_init_data(OUTSIDER, "Out")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r403.status(), 403);

    // 2c. Valid initData for U1 (member) -> 200 bootstrap
    ctx.mock.set_response("getChatMember", member(U1, "member"));
    let auth_u1 = format!("tma {}", sign_init_data(U1, "Alice"));
    let boot: Value = client
        .get(format!("{base}/api/v1/bootstrap?startapp={startapp}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(boot["chat_id"], GROUP);
    assert_eq!(boot["tab"], "hub");

    // Mini App REST: daily games state and reg toggle.
    let games_path = format!("/api/v1/chats/{GROUP}/games");
    let reg_path = format!("/api/v1/chats/{GROUP}/games/reg");

    let daily0: Value = client
        .get(format!("{base}{games_path}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(daily0["daily_enabled"], true);
    assert_eq!(daily0["daily_pool_mode"], "reg");
    assert_eq!(daily0["daily_registered"], false);
    assert_eq!(daily0["daily_opted_out"], false);
    assert_eq!(daily0["daily_participants_count"], 0);

    let reg1: Value = client
        .post(format!("{base}{reg_path}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reg1["daily_registered"], true);
    assert_eq!(reg1["daily_opted_out"], false);
    assert_eq!(reg1["daily_participants_count"], 1);

    let reg2: Value = client
        .post(format!("{base}{reg_path}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reg2["daily_registered"], false);
    assert_eq!(reg2["daily_opted_out"], true);
    assert_eq!(reg2["daily_participants_count"], 0);

    let daily2: Value = client
        .get(format!("{base}{games_path}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(daily2["daily_registered"], false);
    assert_eq!(daily2["daily_opted_out"], true);
    assert_eq!(daily2["daily_participants_count"], 0);

    let reg3: Value = client
        .post(format!("{base}{reg_path}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reg3["daily_registered"], true);
    assert_eq!(reg3["daily_opted_out"], false);
    assert_eq!(reg3["daily_participants_count"], 1);

    // Duplicate POST with an explicit registered: true must stay idempotent.
    let reg4: Value = client
        .post(format!("{base}{reg_path}"))
        .header("Authorization", &auth_u1)
        .json(&json!({ "registered": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reg4["daily_registered"], true);
    assert_eq!(reg4["daily_opted_out"], false);
    assert_eq!(reg4["daily_participants_count"], 1);

    let publish = || {
        client
            .post(format!("{base}/api/v1/chats/{GROUP}/publish"))
            .header("Authorization", &auth_u1)
            .json(&json!({ "action": "anek" }))
            .send()
    };
    use slovobot_pro::db::anek::store_jokes;
    store_jokes(ctx.pool(), "old", &[("Архив".to_owned(), None)])
        .await
        .unwrap();
    ctx.mock.take_requests();
    assert_eq!(publish().await.unwrap().status(), 404);
    assert!(ctx.mock.requests("sendMessage").is_empty());

    store_jokes(ctx.pool(), "random", &[("Раз < два".to_owned(), None)])
        .await
        .unwrap();
    assert_eq!(publish().await.unwrap().status(), 200);
    let joke_msg = only_request(&ctx.mock, "sendMessage");
    assert_eq!(joke_msg.fields["chat_id"], GROUP);
    assert_eq!(
        joke_msg.fields["text"],
        "😂 Раз &lt; два\n\n<i>По запросу Alice</i>"
    );
    let served: i32 =
        sqlx::query_scalar("SELECT serve_count FROM anek_cache WHERE category = 'random'")
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    assert_eq!(served, 1);

    // A broken cache isn't an empty cache. Change only the connection-local table.
    sqlx::query("ALTER TABLE pg_temp.anek_cache RENAME COLUMN body TO unavailable")
        .execute(ctx.pool())
        .await
        .unwrap();
    ctx.mock.take_requests();
    assert_eq!(publish().await.unwrap().status(), 500);
    assert!(ctx.mock.requests("sendMessage").is_empty());

    // 3. Full 5-question Daily Quiz lifecycle + PNG card + 50/50 hint + leaderboard
    let mut sess: Value = client
        .post(format!("{base}/api/v1/quiz/start"))
        .header("Authorization", &auth_u1)
        .json(&json!({ "chat_id": GROUP, "mode": "daily" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess["finished"], false);
    assert_eq!(sess["total_questions"], 5);
    let sid = sess["session_id"].as_i64().unwrap();
    let card_url = sess["card_url"].as_str().unwrap().to_owned();

    // Render masked QuotLy PNG card
    let card_bytes = client
        .get(format!("{base}{card_url}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(
        card_bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "card must be valid PNG"
    );

    // 50/50 hint eliminates exactly 2 wrong options (idempotent with question_index)
    let hint: Value = client
        .post(format!("{base}/api/v1/quiz/hint"))
        .header("Authorization", &auth_u1)
        .json(&json!({ "session_id": sid, "question_index": 0 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hint["eliminated_option_ids"].as_array().unwrap().len(), 2);

    // Stale question_index on answer is rejected with 409 Conflict
    let r409 = client
        .post(format!("{base}/api/v1/quiz/answer"))
        .header("Authorization", &auth_u1)
        .json(&json!({ "session_id": sid, "question_index": 2, "option_id": "opt_0" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r409.status(), 409);

    // Answer all 5 questions
    for step in 0..5 {
        let ans: Value = client
            .post(format!("{base}/api/v1/quiz/answer"))
            .header("Authorization", &auth_u1)
            .json(&json!({ "session_id": sid, "question_index": step, "option_id": "opt_0" }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(ans["author_name"].as_str().is_some());
        if step < 4 {
            assert_eq!(ans["finished"], false);
            sess = ans["next_question"].clone();
            assert!(sess["card_url"].as_str().is_some());
        } else {
            assert_eq!(ans["finished"], true);
            assert_eq!(ans["result_grid"].as_str().unwrap().chars().count(), 5);
        }
    }

    // Leaderboard includes U1 with streak >= 1
    let lb: Value = client
        .get(format!(
            "{base}/api/v1/quiz/leaderboard?chat_id={GROUP}&period=day"
        ))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(lb["my_streak"], 1);
    assert_eq!(lb["rows"].as_array().unwrap().len(), 1);

    // 4. Stats / Wrapped + Heatmap + Personal PNG card
    let ov: Value = client
        .get(format!(
            "{base}/api/v1/stats/overview?chat_id={GROUP}&period=all"
        ))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ov["summary"]["total_messages"].as_i64().unwrap() >= 8);

    let hm: Value = client
        .get(format!("{base}/api/v1/stats/heatmap?chat_id={GROUP}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hm["grid"].as_array().unwrap().len(), 7);

    let me_card = client
        .get(format!("{base}/api/v1/stats/me/card?chat_id={GROUP}"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert!(
        me_card.starts_with(b"\x89PNG\r\n\x1a\n"),
        "personal stat card must be valid PNG"
    );

    // 5. Gold Pool works even when archive_texts = FALSE
    for (mid, uid, text) in &sample_msgs[..5] {
        ctx.send(message(GOLD_ONLY_GROUP, *mid, *uid, text)).await;
    }
    let pack = slovobot_pro::db::quotes::create_pack_record(
        ctx.pool(),
        GOLD_ONLY_GROUP,
        1,
        U1,
        "gold_only_pack_by_e2etestbot",
        "Золотой фонд",
        5,
    )
    .await
    .unwrap();
    for (i, (mid, _, _)) in sample_msgs[..5].iter().enumerate() {
        sqlx::query(
            "INSERT INTO sticker_pack_items (pack_id, sticker_file_id, sticker_file_unique_id, source_chat_id, source_message_id, added_by_user_id) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(pack.id)
        .bind(format!("gold_fid_{i}"))
        .bind(format!("gold_uid_{i}"))
        .bind(GOLD_ONLY_GROUP)
        .bind(*mid)
        .bind(U1)
        .execute(ctx.pool())
        .await
        .unwrap();
    }
    sqlx::query("UPDATE chats SET archive_texts = FALSE WHERE chat_id = $1")
        .bind(GOLD_ONLY_GROUP)
        .execute(ctx.pool())
        .await
        .unwrap();

    let gold_resp = client
        .post(format!("{base}/api/v1/quiz/start"))
        .header("Authorization", &auth_u1)
        .json(&json!({ "chat_id": GOLD_ONLY_GROUP, "mode": "daily" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        gold_resp.status(),
        200,
        "Gold Pool stickerpack quotes must work even when archive_texts = FALSE"
    );

    // 6. Quiet evening summary tick fires at 21:00 only when >= 3 players finished today
    let today: chrono::NaiveDate =
        sqlx::query_scalar("SELECT (NOW() AT TIME ZONE 'Europe/Moscow')::DATE")
            .fetch_one(ctx.pool())
            .await
            .unwrap();
    for (uid, sc) in [(U2, 420), (U3, 350)] {
        sqlx::query(
            "INSERT INTO quote_game_daily_scores (chat_id, user_id, round_date, score, correct_count, total_count, result_grid, duration_ms)
             VALUES ($1, $2, $3, $4, 4, 5, '🟩🟩🟩🟩🟥', 12000) ON CONFLICT DO NOTHING",
        )
        .bind(GROUP)
        .bind(uid)
        .bind(today)
        .bind(sc)
        .execute(ctx.pool())
        .await
        .unwrap();
    }
    ctx.mock.take_requests();
    let evening_utc = today.and_hms_opt(18, 5, 0).unwrap().and_utc(); // 21:05 Europe/Moscow
    let score_cnt: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM quote_game_daily_scores WHERE chat_id = $1 AND round_date = $2",
    )
    .bind(GROUP)
    .bind(today)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    let tick_sent = slovobot_pro::bot::schedulers::run_daily_quiz_summary_tick(
        &ctx.bot,
        &ctx.state,
        evening_utc,
    )
    .await
    .unwrap();
    assert_eq!(score_cnt, 3, "expected 3 daily scores for {today}");
    assert_eq!(tick_sent, 1, "expected summary tick to send 1 message");
    let sent_summaries: Vec<_> = ctx
        .mock
        .requests("sendMessage")
        .into_iter()
        .filter(|r| r.fields["chat_id"] == GROUP)
        .collect();
    assert_eq!(sent_summaries.len(), 1);
    assert!(
        sent_summaries[0].fields["text"]
            .as_str()
            .unwrap()
            .contains("Итоги «Цитаты дня»")
    );

    use slovobot_pro::features::ai_summary::{load_latest_daily_summary, save_daily_summary};
    for chat_id in [GROUP, GOLD_ONLY_GROUP] {
        save_daily_summary(ctx.pool(), chat_id, today, "Сводка группы")
            .await
            .unwrap();
    }
    let saved = load_latest_daily_summary(ctx.pool(), GROUP)
        .await
        .unwrap()
        .unwrap();
    let share_id = slovobot_pro::bot::telegram::create_shareable_snapshot(
        &ctx.state,
        ChatId(GROUP),
        U2 as u64,
        "Bob",
        "Выпуск",
        Some(&saved),
    );
    let erased = client
        .post(format!("{base}/api/v1/chats/{GROUP}/privacy/forget-me"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(erased["redacted"].as_u64().unwrap() > 0);
    assert!(
        load_latest_daily_summary(ctx.pool(), GROUP)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        load_latest_daily_summary(ctx.pool(), GOLD_ONLY_GROUP)
            .await
            .unwrap()
            .is_some()
    );
    save_daily_summary(ctx.pool(), GROUP, today, "Новый выпуск")
        .await
        .unwrap();
    ctx.mock.take_requests();
    ctx.callback(
        "share_erased",
        U2,
        &format!("sh:{share_id}"),
        message(GROUP, 250, BOT_ID, "Выпуск"),
    )
    .await;
    assert!(ctx.mock.requests("sendMessage").is_empty());
    assert_eq!(
        only_request(&ctx.mock, "answerCallbackQuery").fields["show_alert"],
        true
    );

    let repeated: Value = client
        .post(format!("{base}/api/v1/chats/{GROUP}/privacy/forget-me"))
        .header("Authorization", &auth_u1)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(repeated["redacted"], 0);
    assert_eq!(
        load_latest_daily_summary(ctx.pool(), GROUP)
            .await
            .unwrap()
            .unwrap()
            .html,
        "Новый выпуск"
    );
    let resumed: Value = client
        .post(format!("{base}/api/v1/quiz/start"))
        .header("Authorization", &auth_u1)
        .json(&json!({ "chat_id": GROUP, "mode": "daily" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed["finished"], true);
    assert_eq!(resumed["session_id"], sid);

    server_handle.abort();
}

#[tokio::test]
#[cfg(all(
    feature = "miniapp",
    feature = "reputation",
    feature = "challenges",
    feature = "fun"
))]
async fn v1_7_tag_votes_taboo_inline_and_webhook() {
    use slovobot_pro::bot::inline::handle_inline_query;
    use slovobot_pro::bot::taboo::run_taboo_rounds_expiry_tick;
    use slovobot_pro::bot::tag_votes::run_tag_votes_expiry_tick;
    use slovobot_pro::webapp::auth::hmac_sha256;
    use slovobot_pro::webapp::build_router_with_webhook;
    use slovobot_pro::webapp::middleware::WebAppRuntime;

    const GROUP: i64 = -100_971_700_001;
    const ADMIN: i64 = 71_701;
    const BOB: i64 = 71_702;
    const CHARLIE: i64 = 71_703;
    const DAVE: i64 = 71_704;

    let Some(mut ctx) = TestContext::new(&[GROUP], &[ADMIN, BOB, CHARLIE, DAVE]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    Arc::make_mut(&mut ctx.state.cfg).telegram.token = "123456:E2E_V17_TOKEN".to_owned();
    Arc::make_mut(&mut ctx.state.cfg).webapp.enabled = true;
    Arc::make_mut(&mut ctx.state.cfg).webapp.public_url =
        Some("https://slovobot.example.test".to_owned());

    // Seed group chat & users.
    ctx.send(message(GROUP, 1, ADMIN, "привет чат")).await;
    ctx.send(message(GROUP, 2, BOB, "кринж и дебил")).await;
    ctx.send(message(GROUP, 3, CHARLIE, "имба")).await;
    ctx.send(message(GROUP, 4, DAVE, "база")).await;

    // 1. #40 Tag vote lifecycle: /tag -> ballots -> expiry -> setChatMemberTag.
    ctx.mock.set_response(
        "getChatMember",
        json!({
            "status": "administrator",
            "user": user(BOT_ID),
            "can_manage_tags": true
        }),
    );
    ctx.mock.set_response("setChatMemberTag", json!(true));
    // Note: telegram_mock returns the same getChatMember stub unless overridden per user,
    // so verify validate_tag_text + DB vote lifecycle + expiry tick with a regular member response.
    ctx.mock.set_response(
        "getChatMember",
        json!({
            "status": "member",
            "user": user(BOB),
            "can_manage_tags": true
        }),
    );
    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 50, BOT_ID, "poll"));
    ctx.send(reply(
        message(GROUP, 10, ADMIN, "/tag Хранитель мемов"),
        message(GROUP, 2, BOB, "кринж и дебил"),
    ))
    .await;
    let poll_req = only_request(&ctx.mock, "sendMessage");
    assert!(
        poll_req.fields["text"]
            .as_str()
            .unwrap()
            .contains("Хранитель мемов")
    );

    let vote_id: i64 =
        sqlx::query_scalar("SELECT id FROM tag_votes WHERE chat_id = $1 AND status = 'open'")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();

    // 3 Yes votes (meeting default quorum = 3).
    for (idx, uid) in [ADMIN, CHARLIE, DAVE].into_iter().enumerate() {
        ctx.callback(
            &format!("tag_yes_{idx}"),
            uid,
            &format!("tagv:{vote_id}:yes"),
            message(GROUP, 50, BOT_ID, "poll"),
        )
        .await;
    }

    // Expire vote and run tick -> must call setChatMemberTag once and mark 'applied'.
    ctx.mock.take_requests();
    let future = chrono::Utc::now() + chrono::Duration::minutes(30);
    let resolved = run_tag_votes_expiry_tick(&ctx.bot, &ctx.state, future)
        .await
        .unwrap();
    assert_eq!(resolved, 1);
    let set_reqs = ctx.mock.requests("setChatMemberTag");
    assert_eq!(set_reqs.len(), 1);
    assert_eq!(set_reqs[0].fields["tag"], "Хранитель мемов");

    // Re-running tick is idempotent (0 calls).
    ctx.mock.take_requests();
    let resolved_again = run_tag_votes_expiry_tick(&ctx.bot, &ctx.state, future)
        .await
        .unwrap();
    assert_eq!(resolved_again, 0);
    assert!(ctx.mock.requests("setChatMemberTag").is_empty());

    // 2. #14 /words_top + /taboo custom words (including Russian stopwords!).
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 20, ADMIN, "/words_top slang 7d"))
        .await;
    let wt_req = only_request(&ctx.mock, "sendMessage");
    assert!(wt_req.fields["text"].as_str().unwrap().contains("Сленг"));

    ctx.mock.take_requests();
    ctx.mock
        .set_response("sendMessage", message(GROUP, 60, BOT_ID, "taboo"));
    ctx.send(message(
        GROUP,
        21,
        ADMIN,
        "/taboo 1h спасибо, ладно, короче",
    ))
    .await;
    let round_id: i64 =
        sqlx::query_scalar("SELECT id FROM taboo_rounds WHERE chat_id = $1 AND status = 'active'")
            .bind(GROUP)
            .fetch_one(ctx.pool())
            .await
            .unwrap();

    // BOB joins; ADMIN says «короче» -> breaks ADMIN's streak, BOB stays clean.
    ctx.callback(
        "taboo_join",
        BOB,
        &format!("taboo:{round_id}:join"),
        message(GROUP, 60, BOT_ID, "taboo"),
    )
    .await;
    ctx.mock.take_requests();
    ctx.send(message(GROUP, 22, ADMIN, "короче, всем пока"))
        .await;
    let break_msgs = ctx.mock.requests("sendMessage");
    assert!(break_msgs.iter().any(|r| {
        r.fields["text"]
            .as_str()
            .unwrap_or("")
            .contains("Табу нарушено")
    }));

    // Expire round -> BOB wins, ADMIN is in fallen list.
    ctx.mock.take_requests();
    let done = run_taboo_rounds_expiry_tick(
        &ctx.bot,
        &ctx.state,
        chrono::Utc::now() + chrono::Duration::hours(2),
    )
    .await
    .unwrap();
    assert_eq!(done, 1);

    // 3. Inline query handler (`q <text>`).
    ctx.mock.take_requests();
    ctx.mock.set_response("answerInlineQuery", json!(true));
    let iq: teloxide::types::InlineQuery = serde_json::from_value(json!({
        "id": "iq_1",
        "from": user(ADMIN),
        "query": "q Привет из инлайна",
        "offset": ""
    }))
    .unwrap();
    handle_inline_query(ctx.bot.clone(), iq, ctx.state.clone())
        .await
        .unwrap();
    let iq_reqs = ctx.mock.requests("answerInlineQuery");
    assert_eq!(iq_reqs.len(), 1);

    // 4. Webhook secret validation (403 on wrong secret, 200 on valid secret) + Mini App categories API.
    let (wh_tx, mut wh_rx) = tokio::sync::mpsc::channel(8);
    ctx.state.metrics.set_ready(true);
    let rt = Arc::new(WebAppRuntime::new(
        ctx.bot.clone(),
        ctx.state.clone(),
        ctx.state.cfg.telegram.token.clone(),
        ctx.state
            .cfg
            .webapp
            .effective_secret(&ctx.state.cfg.telegram.token),
    ));
    let app = build_router_with_webhook(rt, Some(("super_secret_v17".to_owned(), wh_tx)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = reqwest::Client::new();
    let sample_update = json!({
        "update_id": 999_001,
        "message": message(GROUP, 77, ADMIN, "webhook ping")
    });
    let r_bad = client
        .post(format!("http://{addr}/telegram/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", "wrong_token")
        .json(&sample_update)
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad.status(), 403);

    let r_ok = client
        .post(format!("http://{addr}/telegram/webhook"))
        .header("X-Telegram-Bot-Api-Secret-Token", "super_secret_v17")
        .json(&sample_update)
        .send()
        .await
        .unwrap();
    assert_eq!(r_ok.status(), 200);
    assert!(wh_rx.try_recv().is_ok());

    // The dispatcher may still be busy with an earlier update, with the channel open.
    ctx.state.metrics.mark_shutting_down();
    let mut next = sample_update.clone();
    next["update_id"] = json!(999_002);
    for (update, expected) in [(&sample_update, 200), (&next, 503)] {
        let response = client
            .post(format!("http://{addr}/telegram/webhook"))
            .header("X-Telegram-Bot-Api-Secret-Token", "super_secret_v17")
            .json(update)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert!(wh_rx.is_empty());

    let bot_token = ctx.state.cfg.telegram.token.clone();
    let now_s = chrono::Utc::now().timestamp().to_string();
    let user_json = format!(r#"{{"id":{ADMIN},"first_name":"Admin"}}"#);
    let dcs = format!("auth_date={now_s}\nuser={user_json}");
    let sk = hmac_sha256(b"WebAppData", bot_token.as_bytes());
    let hash = hex::encode(hmac_sha256(&sk, dcs.as_bytes()));
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("auth_date", &now_s);
    ser.append_pair("user", &user_json);
    ser.append_pair("hash", &hash);
    let init_data = ser.finish();
    let r_cat = client
        .get(format!(
            "http://{addr}/api/v1/stats/categories?chat_id={GROUP}&category=slang&period=7d"
        ))
        .header("Authorization", format!("tma {init_data}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r_cat.status(), 200);
    let cat_json: Value = r_cat.json().await.unwrap();
    assert_eq!(cat_json["category"], "slang");

    srv.abort();
}

#[tokio::test]
async fn summary_ephemeral_fallback_and_silent_regeneration_e2e() {
    use chrono::{NaiveDate, TimeZone};
    use slovobot_pro::bot::schedulers::regenerate_daily_summaries_silent;
    use slovobot_pro::features::ai_summary::{load_latest_daily_summary, save_daily_summary};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const GROUP: i64 = -1_009_932_001;
    const USER: i64 = 993_2001;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;
    sqlx::query(
        "UPDATE chats SET daily_summary_enabled = TRUE, archive_texts = TRUE WHERE chat_id = $1",
    )
    .bind(GROUP)
    .execute(ctx.state.db.pool())
    .await
    .unwrap();
    slovobot_pro::db::archive::upsert_user(
        ctx.state.db.pool(),
        USER,
        Some("tester"),
        "Тестер",
        None,
        false,
    )
    .await
    .unwrap();

    let target_date = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
    save_daily_summary(
        ctx.state.db.pool(),
        GROUP,
        target_date,
        "🌙 <b>Итоги дня</b>\n\nСтарый снимок",
    )
    .await
    .unwrap();

    // 1. `/summary` when Telegram returns `BOT_NOT_ADMIN` on ephemeral send -> must fall back to public sendMessage (no share button).
    ctx.mock.take_requests();
    ctx.mock
        .enqueue_error("sendMessage", 400, "Bad Request: BOT_NOT_ADMIN");
    ctx.send(message(GROUP, 10, USER, "/summary")).await;
    let msgs = ctx.mock.requests("sendMessage");
    assert_eq!(
        msgs.len(),
        2,
        "BOT_NOT_ADMIN on ephemeral must trigger public fallback"
    );
    assert!(
        msgs[0].fields.get("ephemeral_message_parameters").is_some(),
        "first attempt must be ephemeral"
    );
    assert!(
        msgs[1].fields.get("ephemeral_message_parameters").is_none(),
        "fallback must be public sendMessage"
    );
    assert!(
        msgs[1].fields["text"]
            .as_str()
            .unwrap_or("")
            .contains("Старый снимок")
    );
    let fallback_markup = msgs[1]
        .fields
        .get("reply_markup")
        .map(Value::to_string)
        .unwrap_or_default();
    assert!(
        !fallback_markup.contains("Показать в чат") && !fallback_markup.contains("sh:"),
        "public fallback must not attach share button, got: {fallback_markup}"
    );

    // 2. `/summary` when Telegram returns transient 500 -> must NOT fall back publicly.
    ctx.mock.take_requests();
    ctx.mock
        .enqueue_error("sendMessage", 500, "Internal Server Error");
    ctx.send(message(GROUP, 11, USER, "/summary")).await;
    let err_msgs = ctx.mock.requests("sendMessage");
    assert_eq!(
        err_msgs.len(),
        1,
        "transient 500 must not leak a duplicate public message"
    );

    // 3. Silent historical regeneration for 2026-12-19: must strictly include only 2026-12-19 MSK
    // messages and exclude 2026-12-20 MSK messages, without touching Telegram API.
    let msk_day_msg = Utc.with_ymd_and_hms(2026, 12, 19, 12, 0, 0).unwrap();
    let msk_next_day_msg = Utc.with_ymd_and_hms(2026, 12, 19, 22, 0, 0).unwrap(); // 2026-12-20 01:00 MSK
    for i in 1..=16i32 {
        let text = if i == 1 {
            "Релиз пойдет ровно после всех тестов".to_owned()
        } else {
            format!("Сообщение номер {i} про обсуждение архитектуры и миграций")
        };
        sqlx::query(
            "INSERT INTO messages (chat_id, message_id, user_id, text, media_type, analytics_counted, created_at)
             VALUES ($1, $2, $3, $4, 'text', TRUE, $5)",
        )
        .bind(GROUP)
        .bind(100 + i)
        .bind(USER)
        .bind(text)
        .bind(msk_day_msg + chrono::Duration::minutes(i64::from(i)))
        .execute(ctx.state.db.pool())
        .await
        .unwrap();
    }
    for i in 1..=4i32 {
        sqlx::query(
            "INSERT INTO messages (chat_id, message_id, user_id, text, media_type, analytics_counted, created_at)
             VALUES ($1, $2, $3, $4, 'text', TRUE, $5)",
        )
        .bind(GROUP)
        .bind(200 + i)
        .bind(USER)
        .bind(format!("NEXT_DAY_SHOULD_NOT_APPEAR_{i}"))
        .bind(msk_next_day_msg + chrono::Duration::minutes(i64::from(i)))
        .execute(ctx.state.db.pool())
        .await
        .unwrap();
    }

    // Start local mock OpenAI-compatible server capturing the exact request body.
    let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_port = llm_listener.local_addr().unwrap().port();
    let captured_body = Arc::new(std::sync::Mutex::new(String::new()));
    let captured_body_c = Arc::clone(&captured_body);
    let llm_srv = tokio::spawn(async move {
        if let Ok((mut stream, _)) = llm_listener.accept().await {
            let mut buf = vec![0u8; 65_536];
            let mut full = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
            let mut content_len: Option<usize> = None;
            let mut header_end: Option<usize> = None;
            while tokio::time::Instant::now() < deadline {
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await
                else {
                    break;
                };
                if n == 0 {
                    break;
                }
                full.extend_from_slice(&buf[..n]);
                if header_end.is_none()
                    && let Some(pos) = full.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let hdr = String::from_utf8_lossy(&full[..pos]);
                    for line in hdr.lines() {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = v.trim().parse::<usize>().ok();
                        }
                    }
                }
                if let (Some(he), Some(cl)) = (header_end, content_len)
                    && full.len() >= he + cl
                {
                    break;
                }
            }
            if let Some(he) = header_end {
                *captured_body_c.lock().unwrap() =
                    String::from_utf8_lossy(&full[he..]).into_owned();
            }
            let summary_json = json!({
                "day_type": "normal",
                "topics": [{
                    "title": "Подготовка релиза",
                    "text": "В чате разобрали архитектуру и договорились проверить все тесты до выкладки.",
                    "anchor_id": 1,
                    "evidence_ids": [1, 2]
                }],
                "quote": {
                    "message_id": 1,
                    "text": "Релиз пойдет ровно после всех тестов"
                }
            })
            .to_string();
            let resp_body = json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": { "role": "assistant", "content": summary_json }
                }],
                "usage": { "prompt_tokens": 320, "completion_tokens": 90 }
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let mut regen_cfg = (*ctx.state.cfg).clone();
    regen_cfg.summary.enabled = true;
    regen_cfg.summary.base_url = Some(format!("http://127.0.0.1:{llm_port}/v1"));
    regen_cfg.summary.api_key = "local-test-key".to_owned();
    regen_cfg.summary.model = "gemini-4-helium".to_owned();
    regen_cfg.summary.min_messages = 15;

    ctx.mock.take_requests();
    let reports = regenerate_daily_summaries_silent(
        ctx.state.db.pool(),
        &ctx.state.llm_http,
        None,
        &ctx.state.ai_cost,
        &regen_cfg,
        target_date,
        Some(GROUP),
    )
    .await
    .unwrap();
    llm_srv.abort();

    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].provider, "gemini");
    assert_eq!(reports[0].status, "ok");
    assert!(reports[0].saved);
    assert!(
        ctx.mock.take_requests().is_empty(),
        "silent regeneration must never call Telegram API"
    );

    let sent_prompt = captured_body.lock().unwrap().clone();
    assert!(sent_prompt.contains("Релиз пойдет ровно после всех тестов"));
    assert!(
        !sent_prompt.contains("NEXT_DAY_SHOULD_NOT_APPEAR"),
        "day_end_utc must exclude next-day messages"
    );

    let saved = load_latest_daily_summary(ctx.state.db.pool(), GROUP)
        .await
        .unwrap()
        .expect("regenerated summary must exist in DB");
    assert_eq!(saved.summary_date, target_date);
    assert!(saved.html.contains("Подготовка релиза"));
    assert!(saved.html.contains("/summary"));

    // Verify `chats.daily_summary_last_sent_date` was NOT touched by silent regeneration.
    let last_sent: Option<NaiveDate> =
        sqlx::query_scalar("SELECT daily_summary_last_sent_date FROM chats WHERE chat_id = $1")
            .bind(GROUP)
            .fetch_one(ctx.state.db.pool())
            .await
            .unwrap();
    assert!(
        last_sent.is_none(),
        "silent regeneration must not alter chats.daily_summary_last_sent_date"
    );

    // 4. Safety guard: when AI fails on a subsequent silent regen, the existing AI summary
    // must NOT be overwritten with a degraded stats-only fallback.
    let mut failing_cfg = regen_cfg.clone();
    failing_cfg.summary.base_url = Some("http://127.0.0.1:1/v1".to_owned());
    let fail_reports = regenerate_daily_summaries_silent(
        ctx.state.db.pool(),
        &ctx.state.llm_http,
        None,
        &ctx.state.ai_cost,
        &failing_cfg,
        target_date,
        Some(GROUP),
    )
    .await
    .unwrap();
    assert_eq!(fail_reports.len(), 1);
    assert!(
        !fail_reports[0].saved,
        "failed AI regen must not clobber existing saved summary"
    );
    let preserved = load_latest_daily_summary(ctx.state.db.pool(), GROUP)
        .await
        .unwrap()
        .expect("previous AI summary must remain intact");
    assert!(preserved.html.contains("Подготовка релиза"));

    sqlx::query("DELETE FROM analytics.ai_summary_runs WHERE chat_id = $1")
        .bind(GROUP)
        .execute(ctx.state.db.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM analytics.llm_usage_chat_monthly WHERE chat_id = $1")
        .bind(GROUP)
        .execute(ctx.state.db.pool())
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM analytics.llm_usage_daily WHERE day = $1 AND provider = 'gemini' AND model = 'gemini-4-helium' AND feature = 'summary'",
    )
    .bind(Utc::now().date_naive())
    .execute(ctx.state.db.pool())
    .await
    .unwrap();
    sqlx::query("DELETE FROM public.chat_daily_summaries WHERE chat_id = $1")
        .bind(GROUP)
        .execute(ctx.state.db.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM messages WHERE chat_id = $1")
        .bind(GROUP)
        .execute(ctx.state.db.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn mat_send_rich_message_fallback_and_guest_query_e2e() {
    use slovobot_pro::bot::inline::handle_guest_or_unknown_update;

    const GROUP: i64 = -1_009_933_001;
    const USER: i64 = 993_3001;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;

    // Enable opt-in Bot API 10.x sendRichMessage on state.cfg.
    let mut cfg = (*ctx.state.cfg).clone();
    cfg.telegram.rich_messages = true;
    ctx.state.cfg = Arc::new(cfg);

    // Seed group messages with profanity so `/mat` renders a table.
    ctx.send(message(
        GROUP,
        1,
        USER,
        "ну блядь пиздец какая длинная проверка для рейтинга мата в чате",
    ))
    .await;

    // 1a. `sendRichMessage` succeeds -> Telegram receives `sendRichMessage` directly.
    ctx.mock.take_requests();
    ctx.mock.enqueue_ok(
        "sendRichMessage",
        json!({
            "message_id": 9001,
            "date": 1_700_000_000,
            "chat": chat(GROUP),
            "text": "rich"
        }),
    );
    ctx.send(message(GROUP, 2, USER, "/mat")).await;
    assert_eq!(ctx.mock.requests("sendRichMessage").len(), 1);
    assert_eq!(ctx.mock.requests("sendMessage").len(), 0);

    // 1b. `sendRichMessage` returns API 400 -> automatic fallback to HTML `sendMessage`.
    ctx.mock.take_requests();
    ctx.mock
        .enqueue_error("sendRichMessage", 400, "Bad Request: method not found");
    ctx.send(message(GROUP, 3, USER, "/mat")).await;
    assert_eq!(ctx.mock.requests("sendRichMessage").len(), 1);
    let fallback_msgs = ctx.mock.requests("sendMessage");
    assert_eq!(fallback_msgs.len(), 1);
    assert!(
        fallback_msgs[0].fields["text"]
            .as_str()
            .unwrap_or("")
            .contains("Рейтинг матершинников")
    );

    // 2. Bot API 10.5 `guest_message` -> `answerGuestQuery` (quote mode + private GIF isolation).
    // Note: in polling mode `teloxide` populates `UpdateKind::Error(raw)` with the full update JSON;
    // in webhook mode `telegram_webhook_handler` preserves raw JSON the same way.
    ctx.mock.take_requests();
    ctx.mock.set_response(
        "answerGuestQuery",
        json!({ "inline_message_id": "guest_inline_1" }),
    );
    let guest_update = teloxide::types::Update {
        id: teloxide::types::UpdateId(993_301),
        kind: teloxide::types::UpdateKind::Error(json!({
            "update_id": 993_301,
            "guest_message": {
                "guest_query_id": "gq_test_1",
                "from": user(USER),
                "text": "@e2etestbot q Привет гостю из теста"
            }
        })),
    };
    handle_guest_or_unknown_update(ctx.bot.clone(), guest_update, ctx.state.clone())
        .await
        .unwrap();
    let gq_reqs = ctx.mock.requests("answerGuestQuery");
    assert_eq!(gq_reqs.len(), 1);
    assert_eq!(gq_reqs[0].fields["guest_query_id"], "gq_test_1");

    // Seed an approved group-scoped GIF in `media_pool`, then verify:
    // (a) with `gif_pool_scope = "chat"`, guest `gif` query returns safe empty article (no cross-chat leak);
    // (b) with `gif_pool_scope = "global"`, guest `gif` query returns the approved cached GIF.
    sqlx::query(
        "INSERT INTO media_pool (pool_kind, file_unique_id, file_id, source_chat_id, status)
         VALUES ('gif', 'guest_priv_gif_uid', 'guest_priv_gif_fid', $1, 'approved')",
    )
    .bind(GROUP)
    .execute(ctx.state.db.pool())
    .await
    .unwrap();

    ctx.mock.take_requests();
    let gif_guest_update = teloxide::types::Update {
        id: teloxide::types::UpdateId(993_302),
        kind: teloxide::types::UpdateKind::Error(json!({
            "update_id": 993_302,
            "guest_message": {
                "guest_query_id": "gq_test_gif_chat",
                "from": user(USER),
                "text": "@e2etestbot gif"
            }
        })),
    };
    handle_guest_or_unknown_update(ctx.bot.clone(), gif_guest_update, ctx.state.clone())
        .await
        .unwrap();
    let gif_gq_reqs = ctx.mock.requests("answerGuestQuery");
    assert_eq!(gif_gq_reqs.len(), 1);
    assert_eq!(gif_gq_reqs[0].fields["guest_query_id"], "gq_test_gif_chat");
    assert_eq!(gif_gq_reqs[0].fields["result"]["type"], "article");

    let mut global_cfg = (*ctx.state.cfg).clone();
    global_cfg.storage.gif_pool_scope = "global".to_owned();
    ctx.state.cfg = Arc::new(global_cfg);
    ctx.mock.take_requests();
    let gif_guest_global = teloxide::types::Update {
        id: teloxide::types::UpdateId(993_303),
        kind: teloxide::types::UpdateKind::Error(json!({
            "update_id": 993_303,
            "guest_message": {
                "guest_query_id": "gq_test_gif_global",
                "from": user(USER),
                "text": "@e2etestbot gif"
            }
        })),
    };
    handle_guest_or_unknown_update(ctx.bot.clone(), gif_guest_global, ctx.state.clone())
        .await
        .unwrap();
    let gif_global_reqs = ctx.mock.requests("answerGuestQuery");
    assert_eq!(gif_global_reqs.len(), 1);
    assert_eq!(gif_global_reqs[0].fields["result"]["type"], "gif");
}

#[tokio::test]
async fn public_avatar_fallback_and_quote_emoji_status_e2e() {
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    const GROUP: i64 = -100_880_991;
    const USER: i64 = 880_991;
    const GROUP2: i64 = -100_880_992;
    const USER_B: i64 = 880_992;
    const USER_C: i64 = 880_993;

    fn png(color: [u8; 4]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(32, 32, Rgba(color)))
            .write_to(&mut buf, ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    fn count_px(img: &RgbaImage, f: impl Fn([u8; 4]) -> bool) -> usize {
        img.pixels().filter(|p| f(p.0)).count()
    }
    let green =
        |img: &RgbaImage| count_px(img, |[r, g, b, a]| g > 160 && r < 140 && b < 160 && a > 200);
    let yellow =
        |img: &RgbaImage| count_px(img, |[r, g, b, a]| r > 210 && g > 160 && b < 110 && a > 200);

    let Some(ctx) = TestContext::new(&[GROUP, GROUP2], &[USER, USER_B, USER_C]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP, GROUP2]).await;

    ctx.mock.set_file("pub_big.png", png([40, 220, 80, 255]));
    ctx.mock.set_file("status_ce.png", png([255, 210, 40, 255]));
    ctx.mock.set_response(
        "getchat",
        json!({
            "id": USER,
            "type": "private",
            "photo": {"small_file_id": "pub_small", "big_file_id": "pub_big"},
            "emoji_status_custom_emoji_id": "5368324170671202286",
            "accepted_gift_types": {
                "unlimited_gifts": false,
                "limited_gifts": false,
                "unique_gifts": false,
                "premium_subscription": false
            },
            "max_reaction_count": 1,
        }),
    );
    ctx.mock.set_response(
        "getcustomemojistickers",
        json!([{
            "custom_emoji_id": "5368324170671202286",
            "type": "custom_emoji",
            "width": 100,
            "height": 100,
            "is_animated": false,
            "is_video": false,
            "needs_repainting": false,
            "file_id": "status_ce",
            "file_unique_id": "u_status_ce",
        }]),
    );
    ctx.mock
        .set_response("getchatmember", member(USER_B, "member"));

    // 1) GROUP: /q в ответ на сообщение USER - fallback на публичное фото
    //    плюс premium emoji-статус рядом с ником.
    let quoted = message(GROUP, 1, USER, "Проверка публичной аватарки");
    ctx.send(quoted.clone()).await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 2, USER, "/q"), quoted)).await;
    ctx.drain().await;

    assert!(
        !ctx.mock.requests("getUserProfilePhotos").is_empty(),
        "getUserProfilePhotos must be called"
    );
    assert!(
        !ctx.mock.requests("getChat").is_empty(),
        "getChat fallback must be called"
    );
    assert!(
        !ctx.mock.requests("getCustomEmojiStickers").is_empty(),
        "getCustomEmojiStickers must be called"
    );
    let file_ids: Vec<String> = ctx
        .mock
        .requests("getFile")
        .iter()
        .map(|r| r.fields["file_id"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        file_ids.iter().any(|f| f == "pub_big"),
        "getFile for pub_big: {file_ids:?}"
    );
    assert!(
        file_ids.iter().any(|f| f == "status_ce"),
        "getFile for status_ce: {file_ids:?}"
    );
    let downloaded: Vec<String> = ctx
        .mock
        .requests("GET_FILE")
        .iter()
        .map(|r| {
            r.fields["file_path"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert!(downloaded.iter().any(|p| p == "pub_big.png"));
    assert!(downloaded.iter().any(|p| p == "status_ce.png"));

    let quote_img = image::load_from_memory(&sent_quote_sticker(&ctx.mock, GROUP))
        .unwrap()
        .to_rgba8();
    assert!(
        green(&quote_img) > 100,
        "quote sticker must contain green avatar pixels"
    );
    assert!(
        yellow(&quote_img) > 100,
        "quote sticker must contain yellow status pixels"
    );

    // 2) GROUP2: регистрация USER_B и USER_C до /pidor (в Reg-режиме нет автозаписи).
    ctx.send(message(GROUP2, 1, USER_B, "/reg")).await;
    ctx.drain().await;
    ctx.send(message(GROUP2, 2, USER_C, "/reg")).await;
    ctx.drain().await;
    ctx.mock.take_requests();

    // 2) GROUP2: /pidor от USER_B - публичное фото в стикере дня.
    ctx.send(message(GROUP2, 3, USER_B, "/pidor")).await;
    ctx.drain().await;

    assert!(
        !ctx.mock.requests("getChat").is_empty(),
        "getChat must be called for daily sticker"
    );
    let file_ids2: Vec<String> = ctx
        .mock
        .requests("getFile")
        .iter()
        .map(|r| r.fields["file_id"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(
        file_ids2.iter().any(|f| f == "pub_big"),
        "getFile for pub_big in daily flow: {file_ids2:?}"
    );

    let daily_req = only_request(&ctx.mock, "sendSticker");
    let daily_bytes = daily_req
        .files
        .first()
        .map(|f| f.bytes.clone())
        .unwrap_or_default();
    let daily_img = image::load_from_memory(&daily_bytes).unwrap().to_rgba8();
    assert!(
        green(&daily_img) > 100,
        "daily sticker must contain green public photo pixels"
    );
}

#[tokio::test]
async fn quote_renders_sticker_and_gif_previews_e2e() {
    use image::{ImageFormat, Rgba, RgbaImage};
    use std::io::Cursor;

    const GROUP: i64 = -100_881_001;
    const USER: i64 = 881_001;

    fn png(color: [u8; 4]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(RgbaImage::from_pixel(32, 32, Rgba(color)))
            .write_to(&mut buf, ImageFormat::Png)
            .unwrap();
        buf.into_inner()
    }

    fn count_px(img: &RgbaImage, f: impl Fn([u8; 4]) -> bool) -> usize {
        img.pixels().filter(|p| f(p.0)).count()
    }

    let cyan =
        |img: &RgbaImage| count_px(img, |[r, g, b, a]| r < 140 && g > 160 && b > 160 && a > 200);
    let magenta =
        |img: &RgbaImage| count_px(img, |[r, g, b, a]| r > 160 && g < 140 && b > 160 && a > 200);
    let green =
        |img: &RgbaImage| count_px(img, |[r, g, b, a]| r < 140 && g > 160 && b < 160 && a > 200);
    let orange = |img: &RgbaImage| {
        count_px(img, |[r, g, b, a]| {
            r > 210 && g > 80 && g < 180 && b < 120 && a > 200
        })
    };
    let dark_top_left = |img: &RgbaImage| {
        let (w, h) = img.dimensions();
        img.enumerate_pixels()
            .filter(|(x, y, p)| {
                let [r, g, b, a] = p.0;
                *x < w / 2 && *y < h / 2 && a > 200 && r < 90 && g < 90 && b < 90
            })
            .count()
    };
    let file_ids = |mock: &MockTelegram| -> Vec<String> {
        mock.requests("getFile")
            .iter()
            .map(|r| r.fields["file_id"].as_str().unwrap_or_default().to_owned())
            .collect()
    };

    fn media_message(chat_id: i64, id: i32, from: i64, field: &str, content: Value) -> Value {
        let mut msg = message(chat_id, id, from, "");
        msg.as_object_mut().unwrap().remove("text");
        msg[field] = content;
        msg
    }

    let Some(ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };
    ctx.enable_all_modules(&[GROUP]).await;

    // Пре-сид Twemoji для 🔥 (U+1F525), чтобы тест проходил под TWEMOJI_OFFLINE=1.
    let twemoji_dir = ctx.state.cfg.storage.cache_dir.join("twemoji");
    std::fs::create_dir_all(&twemoji_dir).unwrap();
    std::fs::write(twemoji_dir.join("1f525.png"), png([255, 110, 48, 255])).unwrap();

    ctx.mock.set_file("st_static.png", png([40, 220, 220, 255]));
    ctx.mock.set_file("tgs_thumb.png", png([230, 50, 230, 255]));
    ctx.mock.set_file("anim_thumb.png", png([40, 220, 80, 255]));

    // Кейс A: статичный .webp стикер берется из самого файла.
    let st_static = media_message(
        GROUP,
        10,
        USER,
        "sticker",
        json!({
            "file_id": "st_static",
            "file_unique_id": "u_st_static",
            "type": "regular",
            "width": 512,
            "height": 512,
            "is_animated": false,
            "is_video": false,
            "emoji": "😎",
        }),
    );
    ctx.send(st_static.clone()).await;
    ctx.drain().await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 11, USER, "/q"), st_static))
        .await;
    ctx.drain().await;

    let ids = file_ids(&ctx.mock);
    assert!(
        ids.iter().any(|f| f == "st_static"),
        "getFile st_static must be called: {ids:?}"
    );
    let img = image::load_from_memory(&sent_quote_sticker(&ctx.mock, GROUP))
        .unwrap()
        .to_rgba8();
    assert!(cyan(&img) > 100, "quote must contain cyan sticker pixels");
    ctx.mock.take_requests();

    // Кейс B: анимированный .tgs с thumbnail берет thumbnail, а не сам tgs-файл.
    let tgs_with_thumb = media_message(
        GROUP,
        20,
        USER,
        "sticker",
        json!({
            "file_id": "tgs_raw",
            "file_unique_id": "u_tgs_raw",
            "type": "regular",
            "width": 320,
            "height": 320,
            "is_animated": true,
            "is_video": false,
            "emoji": "🎩",
            "thumbnail": {
                "file_id": "tgs_thumb",
                "file_unique_id": "u_tgs_thumb",
                "width": 512,
                "height": 512,
            },
        }),
    );
    ctx.send(tgs_with_thumb.clone()).await;
    ctx.drain().await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 21, USER, "/q"), tgs_with_thumb))
        .await;
    ctx.drain().await;

    let ids = file_ids(&ctx.mock);
    assert!(
        ids.iter().any(|f| f == "tgs_thumb"),
        "getFile tgs_thumb must be called: {ids:?}"
    );
    assert!(
        !ids.iter().any(|f| f == "tgs_raw"),
        "tgs_raw must not be downloaded: {ids:?}"
    );
    let img = image::load_from_memory(&sent_quote_sticker(&ctx.mock, GROUP))
        .unwrap()
        .to_rgba8();
    assert!(
        magenta(&img) > 100,
        "quote must contain magenta thumbnail pixels"
    );
    ctx.mock.take_requests();

    // Кейс C: анимированный .tgs без thumbnail дает фолбэк Twemoji 🔥.
    let tgs_bare = media_message(
        GROUP,
        30,
        USER,
        "sticker",
        json!({
            "file_id": "tgs_nothumb",
            "file_unique_id": "u_tgs_nothumb",
            "type": "regular",
            "width": 320,
            "height": 320,
            "is_animated": true,
            "is_video": false,
            "emoji": "🔥",
        }),
    );
    ctx.send(tgs_bare.clone()).await;
    ctx.drain().await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 31, USER, "/q"), tgs_bare))
        .await;
    ctx.drain().await;

    let ids = file_ids(&ctx.mock);
    assert!(
        !ids.iter().any(|f| f == "tgs_nothumb"),
        "tgs_nothumb must not be downloaded: {ids:?}"
    );
    let img = image::load_from_memory(&sent_quote_sticker(&ctx.mock, GROUP))
        .unwrap()
        .to_rgba8();
    assert!(
        orange(&img) > 100,
        "quote must contain orange twemoji fallback pixels"
    );
    ctx.mock.take_requests();

    // Кейс D: MP4-анимация с thumbnail использует thumbnail и бейдж «GIF»,
    // при этом anim_mp4 остается проиндексированным в media_pool для /gif.
    let anim = media_message(
        GROUP,
        40,
        USER,
        "animation",
        json!({
            "file_id": "anim_mp4",
            "file_unique_id": "u_anim_mp4",
            "width": 480,
            "height": 270,
            "duration": 2,
            "mime_type": "video/mp4",
            "thumbnail": {
                "file_id": "anim_thumb",
                "file_unique_id": "u_anim_thumb",
                "width": 160,
                "height": 90,
            },
        }),
    );
    ctx.send(anim.clone()).await;
    ctx.drain().await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 41, USER, "/q"), anim)).await;
    ctx.drain().await;

    let ids = file_ids(&ctx.mock);
    assert!(
        ids.iter().any(|f| f == "anim_thumb"),
        "getFile anim_thumb must be called: {ids:?}"
    );
    assert!(
        !ids.iter().any(|f| f == "anim_mp4"),
        "anim_mp4 must not be downloaded for the quote: {ids:?}"
    );
    let img = image::load_from_memory(&sent_quote_sticker(&ctx.mock, GROUP))
        .unwrap()
        .to_rgba8();
    assert!(
        green(&img) > 100,
        "quote must contain green thumbnail pixels"
    );
    assert!(
        dark_top_left(&img) > 10,
        "GIF badge capsule must sit in the top-left corner"
    );

    let indexed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_pool WHERE file_id = $1 AND source_chat_id = $2",
    )
    .bind("anim_mp4")
    .bind(GROUP)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert!(
        indexed > 0,
        "anim_mp4 must stay indexed in media_pool for /gif"
    );
}

#[tokio::test]
async fn admin_status_cache_caches_ok_skips_errors_and_invalidates() {
    const GROUP: i64 = -1008880991;
    const USER: i64 = 880991;
    let Some(mut ctx) = TestContext::new(&[GROUP], &[USER]).await else {
        return;
    };

    let mut cfg = (*ctx.state.cfg).clone();
    cfg.telegram.admin_cache_ttl_secs = 180;
    ctx.state.cfg = Arc::new(cfg);
    ctx.state.admin_status_cache = Cache::builder()
        .max_capacity(100)
        .time_to_live(Duration::from_secs(180))
        .support_invalidation_closures()
        .build();

    let is_admin = || async {
        slovobot_pro::bot::telegram::is_chat_admin_cached(
            &ctx.bot,
            &ctx.state,
            teloxide::types::ChatId(GROUP),
            teloxide::types::UserId(USER as u64),
        )
        .await
    };

    ctx.mock
        .enqueue_error("getChatMember", 500, "Internal Server Error");
    assert!(!is_admin().await);
    assert_eq!(ctx.mock.requests("getChatMember").len(), 1);

    ctx.mock
        .enqueue_ok("getChatMember", member(USER, "administrator"));
    assert!(is_admin().await);
    assert_eq!(ctx.mock.requests("getChatMember").len(), 2);

    assert!(is_admin().await);
    assert_eq!(ctx.mock.requests("getChatMember").len(), 2);

    ctx.state.chat_settings().invalidate_chat(GROUP);
    ctx.mock.enqueue_ok("getChatMember", member(USER, "member"));
    assert!(!is_admin().await);
    assert_eq!(ctx.mock.requests("getChatMember").len(), 3);
}
