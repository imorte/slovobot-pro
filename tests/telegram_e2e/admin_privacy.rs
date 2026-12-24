#[allow(unused_imports)]
use crate::*;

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

pub(crate) fn is_webp(bytes: &[u8]) -> bool {
    bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP")
}

pub(crate) fn sent_quote_sticker(mock: &MockTelegram, chat_id: i64) -> Vec<u8> {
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

pub(crate) fn album_photo(chat_id: i64, id: i32, from: i64, album: &str) -> Value {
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

pub(crate) async fn cleanup_ttl(pool: &PgPool, chat_id: i64, message_id: i32) -> Option<i64> {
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
