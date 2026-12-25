#[allow(unused_imports)]
use crate::*;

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
    let public_versions: Vec<&str> = include_str!("../../CHANGELOG.md")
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
async fn quote_shows_member_tag_of_regular_user() {
    const GROUP: i64 = -1008880197;
    const USER: i64 = 880197;
    const ADMIN: i64 = 880198;
    let Some(ctx) = TestContext::new(&[GROUP], &[USER, ADMIN]).await else {
        return;
    };
    let original = message(GROUP, 1, USER, "Original message");
    ctx.send(original.clone()).await;

    ctx.mock
        .set_response("getChatMember", member(USER, "member"));
    ctx.send(reply(message(GROUP, 2, USER, "/q"), original.clone()))
        .await;
    ctx.drain().await;
    let without_tag = sent_quote_sticker(&ctx.mock, GROUP);
    ctx.mock.take_requests();

    // The empty badge is cached now; a tag set by the bot must still reach the next quote.
    ctx.mock.set_response("setChatMemberTag", json!(true));
    let tag = "Хранитель мемов";
    slovobot_pro::bot::tag_votes::set_chat_member_tag(
        &ctx.bot,
        &ctx.state,
        GROUP,
        USER as u64,
        tag,
    )
    .await
    .unwrap();
    let mut tagged = member(USER, "member");
    tagged["tag"] = json!(tag);
    ctx.mock.set_response("getChatMember", tagged.clone());
    ctx.send(reply(message(GROUP, 3, USER, "/q"), original.clone()))
        .await;
    ctx.drain().await;
    let with_tag = sent_quote_sticker(&ctx.mock, GROUP);
    assert_ne!(with_tag, without_tag, "member tag must be drawn");
    let cached: (bool, Option<String>) = sqlx::query_as(
        "SELECT is_tg_admin, tg_admin_title FROM chat_members WHERE chat_id = $1 AND user_id = $2",
    )
    .bind(GROUP)
    .bind(USER)
    .fetch_one(ctx.pool())
    .await
    .unwrap();
    assert_eq!(cached, (false, Some(tag.to_owned())));
    ctx.mock.take_requests();

    ctx.send(reply(message(GROUP, 4, USER, "/q"), original.clone()))
        .await;
    ctx.drain().await;
    assert!(ctx.mock.requests("getChatMember").is_empty());
    assert_eq!(
        sent_quote_sticker(&ctx.mock, GROUP),
        with_tag,
        "cached tag must render the same quote"
    );
    ctx.mock.take_requests();

    // `/untag` checks the bot, the target, and then the calling admin twice.
    let manager = |id: i64| {
        let mut raw = member(id, "administrator");
        raw["can_manage_tags"] = json!(true);
        raw
    };
    for response in [manager(BOT_ID), tagged, manager(ADMIN), manager(ADMIN)] {
        ctx.mock.enqueue_ok("getChatMember", response);
    }
    ctx.mock
        .set_response("getChatMember", member(USER, "member"));
    ctx.send(reply(message(GROUP, 5, ADMIN, "/untag"), original.clone()))
        .await;
    assert_eq!(
        only_request(&ctx.mock, "setChatMemberTag").fields["tag"],
        ""
    );
    ctx.drain().await;
    ctx.mock.take_requests();
    ctx.send(reply(message(GROUP, 6, USER, "/q"), original))
        .await;
    ctx.drain().await;
    assert_eq!(
        sent_quote_sticker(&ctx.mock, GROUP),
        without_tag,
        "removed tag must disappear from the next quote"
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

pub(crate) fn sticker(file_id: &str, set_name: Option<&str>) -> Value {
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
