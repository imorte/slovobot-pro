#[allow(unused_imports)]
use crate::*;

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
