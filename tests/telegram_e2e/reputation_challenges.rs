#[allow(unused_imports)]
use crate::*;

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

pub(crate) fn bot_animation(group: i64, id: i32) -> Value {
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
