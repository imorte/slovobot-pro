#[allow(unused_imports)]
use crate::*;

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
