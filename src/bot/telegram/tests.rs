use super::*;

#[test]
fn rating_context_links_only_to_addressable_messages() {
    let public: Chat = serde_json::from_value(serde_json::json!({
        "id": -1001234567183_i64, "type": "supergroup", "username": "sample_chat"
    }))
    .unwrap();
    let mut notice = "Оценка".to_owned();
    append_rating_context(&mut notice, &public, MessageId(37), Some("  \n"));
    assert_eq!(
        notice,
        "Оценка\n<a href=\"https://t.me/sample_chat/37\">к сообщению</a>"
    );

    let group: Chat = serde_json::from_value(serde_json::json!({
        "id": -123456, "type": "group", "title": "Группа"
    }))
    .unwrap();
    for (chat, id) in [(&group, 37), (&public, 0)] {
        let mut notice = "Оценка".to_owned();
        append_rating_context(&mut notice, chat, MessageId(id), None);
        assert_eq!(notice, "Оценка");
    }

    let mut notice = "Оценка".to_owned();
    append_rating_context(
        &mut notice,
        &public,
        MessageId(37),
        Some(" Пост для @name "),
    );
    assert_eq!(
        notice,
        "Оценка\n<blockquote>Пост для ＠name</blockquote>\n<a href=\"https://t.me/sample_chat/37\">к сообщению</a>"
    );
}

#[test]
fn long_rating_context_is_cut_without_splitting_emoji_or_entities() {
    let chat: Chat = serde_json::from_value(serde_json::json!({
        "id": -123456, "type": "group", "title": "Группа"
    }))
    .unwrap();
    let mut notice = "Оценка".to_owned();
    let text = "👩‍💻&".repeat(800);
    append_rating_context(&mut notice, &chat, MessageId(37), Some(&text));
    let excerpt = notice
        .strip_prefix("Оценка\n<blockquote>")
        .unwrap()
        .strip_suffix("…</blockquote>")
        .unwrap();
    assert_eq!(excerpt, "👩‍💻&amp;".repeat(100));

    let mut notice = "Оценка".to_owned();
    append_rating_context(
        &mut notice,
        &chat,
        MessageId(37),
        Some("1\n2\r\n3\n4\n5\n6"),
    );
    assert_eq!(notice, "Оценка\n<blockquote>1\n2\r\n3\n4…</blockquote>");

    let mut notice = "Оценка".to_owned();
    append_rating_context(&mut notice, &chat, MessageId(37), Some("1\n2\n3\n4"));
    assert_eq!(notice, "Оценка\n<blockquote>1\n2\n3\n4</blockquote>");
}

#[test]
fn splits_long_html_on_line_boundaries_within_utf16_limit() {
    let mut big = String::from("<b>Топ-100</b>\n\n");
    for i in 1..=100 {
        big.push_str(&format!("{i}. Программирование 🚀 ({})\n", 1000 - i));
    }
    let chunks = split_telegram_html(&big, 500);
    assert!(chunks.len() > 2);
    for c in &chunks {
        assert!(
            c.encode_utf16().count() <= 500,
            "chunk exceeded UTF-16 limit"
        );
    }
    assert_eq!(chunks.join("\n"), big);
}

#[test]
fn keeps_short_messages_unwrapped_and_counts_visible_html_only() {
    let short_toxic = "Токсик чата: Иван 🙊";
    assert_eq!(
        format_telegram_html_chunks(short_toxic, MAX_TELEGRAM_HTML_UTF16),
        vec![short_toxic]
    );

    let at_limit_lines = ["строка"; DEFAULT_EXPANDABLE_HTML_MAX_LINES].join("\n");
    assert_eq!(
        format_telegram_html_chunks(&at_limit_lines, MAX_TELEGRAM_HTML_UTF16),
        vec![at_limit_lines]
    );

    let exact_limit_with_tags = format!(
        "<b>{}</b> <a href=\"https://www.anekdot.ru/id/123456/\">.</a>",
        "&lt;".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS - 2)
    );
    let chunks = format_telegram_html_chunks(&exact_limit_with_tags, MAX_TELEGRAM_HTML_UTF16);
    assert_eq!(chunks, vec![exact_limit_with_tags]);
}

#[test]
fn collapses_long_plain_messages_like_jokes_by_chars_or_lines() {
    let long_joke = format!(
        "{} <a href=\"https://www.anekdot.ru/id/42/\">.</a>",
        "а".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 1)
    );
    let chunks = format_telegram_html_chunks(&long_joke, MAX_TELEGRAM_HTML_UTF16);
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].starts_with("<blockquote expandable>"));
    assert!(chunks[0].ends_with("<a href=\"https://www.anekdot.ru/id/42/\">.</a></blockquote>"));

    let over_limit_lines = ["Привет"; DEFAULT_EXPANDABLE_HTML_MAX_LINES + 1].join("\n");
    let chunks = format_telegram_html_chunks(&over_limit_lines, MAX_TELEGRAM_HTML_UTF16);
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        chunks[0],
        format!("<blockquote expandable>{over_limit_lines}</blockquote>")
    );

    // Zero thresholds disable collapsing cleanly.
    let disabled = format_telegram_html_chunks_with_thresholds(
        &long_joke,
        Some("Анекдот"),
        MAX_TELEGRAM_HTML_UTF16,
        CollapseThresholds {
            max_chars: 0,
            max_lines: 0,
        },
    );
    assert_eq!(disabled, vec![long_joke]);
}

#[test]
fn keeps_leading_bold_header_outside_expandable_blockquote() {
    let mut rating = String::from("<b>Рейтинг чата</b>\n\n");
    for i in 1..=10 {
        rating.push_str(&format!("{i}. Участник {i}: {}\n", 100 - i));
    }
    let chunks = format_telegram_html_chunks_with_thresholds(
        &rating,
        None,
        MAX_TELEGRAM_HTML_UTF16,
        CollapseThresholds {
            max_chars: 100,
            max_lines: 6,
        },
    );
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].starts_with("<b>Рейтинг чата</b>\n<blockquote expandable>1. Участник 1"));
    assert!(chunks[0].ends_with("10. Участник 10: 90</blockquote>"));
}

#[test]
fn interactive_panel_cleanup_respects_off_and_floors_enabled_ttls() {
    for (configured, expected) in [(0, 0), (10, 120), (45, 120), (300, 300)] {
        assert_eq!(
            interactive_panel_cleanup_ttl(configured),
            std::time::Duration::from_secs(expected),
        );
    }
}

#[test]
fn never_double_wraps_existing_blockquote_or_pre() {
    let existing = format!(
        "<blockquote expandable>{}</blockquote>",
        "а".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 50)
    );
    assert_eq!(
        format_telegram_html_chunks(&existing, MAX_TELEGRAM_HTML_UTF16),
        vec![existing]
    );

    let pre = format!("<pre>{}</pre>", "x\n".repeat(20));
    assert_eq!(
        format_telegram_html_chunks(&pre, MAX_TELEGRAM_HTML_UTF16),
        vec![pre]
    );
}

#[test]
fn multi_chunk_collapsible_messages_keep_balanced_tags_within_utf16_limit() {
    let mut big_top = String::from("<b>Топ-20 слов чата</b>\n\n");
    for i in 1..=100 {
        big_top.push_str(&format!("{i}. Программирование 🚀 ({})\n", 1000 - i));
    }
    let chunks = format_telegram_html_chunks(&big_top, 500);
    assert!(chunks.len() > 2);
    assert!(chunks[0].starts_with("<b>Топ-20 слов чата</b>\n<blockquote expandable>"));
    for (idx, chunk) in chunks.iter().enumerate() {
        assert!(
            chunk.encode_utf16().count() <= 500,
            "chunk {idx} exceeded UTF-16 limit"
        );
        assert_eq!(chunk.matches("<blockquote expandable>").count(), 1);
        assert_eq!(chunk.matches("</blockquote>").count(), 1);
        assert!(chunk.ends_with("</blockquote>"));
    }
}

#[test]
fn adds_collapse_title_only_when_collapsed_and_escapes_html() {
    let short_joke = "Короткий анекдот.";
    assert_eq!(
        format_telegram_html_chunks_with_title(
            short_joke,
            Some("Анекдот:"),
            MAX_TELEGRAM_HTML_UTF16
        ),
        vec![short_joke]
    );

    let long_joke = "а".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 10);
    let chunks = format_telegram_html_chunks_with_title(
        &long_joke,
        Some("Анекдот <1>"),
        MAX_TELEGRAM_HTML_UTF16,
    );
    assert_eq!(
        chunks,
        vec![format!(
            "<b>Анекдот &lt;1&gt;:</b>\n<blockquote expandable>{long_joke}</blockquote>"
        )]
    );

    let with_own_header = format!(
        "<b>Свой заголовок</b>\n\n{}",
        "б".repeat(DEFAULT_EXPANDABLE_HTML_MAX_CHARS + 20)
    );
    let chunks = format_telegram_html_chunks_with_title(
        &with_own_header,
        Some("Fallback"),
        MAX_TELEGRAM_HTML_UTF16,
    );
    assert!(chunks[0].starts_with("<b>Свой заголовок</b>\n<blockquote expandable>"));
}

#[test]
fn delete_callback_parsing_and_button_appending_work() {
    assert_eq!(parse_delete_callback("del:42"), Some((42, None)));
    assert_eq!(parse_delete_callback("del:0"), Some((0, None)));
    assert_eq!(parse_delete_callback("del:42:999"), Some((42, Some(999))));
    assert_eq!(parse_delete_callback("del:-1"), None);
    assert_eq!(parse_delete_callback("del:42:0"), None);
    assert_eq!(parse_delete_callback("del:42:1:2"), None);
    assert_eq!(parse_delete_callback("other:42"), None);

    let cb = delete_callback_data(i64::MAX, Some(i32::MAX));
    assert!(
        cb.len() <= 64,
        "callback_data must fit Telegram 64-byte cap"
    );

    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback("OK", "st:1")]]);
    let with_del = append_delete_button(kb, 777, None);
    assert_eq!(with_del.inline_keyboard.len(), 2);
    let deduped = append_delete_button(with_del.clone(), 777, None);
    assert_eq!(deduped.inline_keyboard.len(), 2);

    let qset_kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "Style",
        "qset:1:style",
    )]]);
    let untouched = append_delete_button(qset_kb, 777, None);
    assert_eq!(untouched.inline_keyboard.len(), 1);
}

#[test]
fn style_slovobot_keyboard_assigns_expected_button_styles() {
    let kb = InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback("За", "tagv:5:yes"),
            InlineKeyboardButton::callback("Против", "tagv:5:no"),
            InlineKeyboardButton::callback("Отказаться", "tagv:5:veto"),
            InlineKeyboardButton::callback("Отменить", "tagv:5:cancel"),
        ],
        vec![
            InlineKeyboardButton::callback("Показать", "sh:deadbeef"),
            InlineKeyboardButton::callback("Удалить", "del:123"),
        ],
    ]);
    let styled = style_slovobot_keyboard(&kb);
    let rows = styled["inline_keyboard"].as_array().unwrap();
    assert_eq!(rows[0][0]["style"].as_str(), Some("success"));
    assert_eq!(rows[0][1]["style"].as_str(), Some("danger"));
    assert!(rows[0][2].get("style").is_none());
    assert_eq!(rows[0][3]["style"].as_str(), Some("danger"));
    assert_eq!(rows[1][0]["style"].as_str(), Some("primary"));
    assert_eq!(rows[1][1]["style"].as_str(), Some("danger"));
}

#[test]
fn extract_media_info_handles_stickers_and_animations() {
    fn message_with(content_key: &str, content: serde_json::Value) -> teloxide::types::Message {
        let mut base = serde_json::json!({
            "message_id": 101,
            "date": 1_767_225_600,
            "chat": {"id": -1001234567890i64, "type": "supergroup", "title": "Медиа-тест"},
        });
        base[content_key] = content;
        serde_json::from_value(base).unwrap()
    }

    fn assert_sticker_meta(msg: &teloxide::types::Message, emoji: &str) {
        let parsed = extract_sticker_meta_json(msg).expect("sticker meta json");
        assert_eq!(parsed["kind"], serde_json::json!("sticker_meta"));
        assert_eq!(parsed["emoji"], serde_json::json!(emoji));
    }

    let msg = message_with(
        "animation",
        serde_json::json!({
            "file_id": "anim_raw",
            "file_unique_id": "u_anim",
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
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "animation");
    assert_eq!(file_id.as_deref(), Some("anim_thumb"));
    assert_eq!(unique_id.as_deref(), Some("u_anim"));

    let msg = message_with(
        "animation",
        serde_json::json!({
            "file_id": "anim_raw2",
            "file_unique_id": "u_anim2",
            "width": 480,
            "height": 270,
            "duration": 1,
            "mime_type": "video/mp4",
        }),
    );
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "animation");
    assert!(file_id.is_none());
    assert_eq!(unique_id.as_deref(), Some("u_anim2"));

    let msg = message_with(
        "animation",
        serde_json::json!({
            "file_id": "gif_anim",
            "file_unique_id": "u_gif",
            "width": 320,
            "height": 320,
            "duration": 2,
            "mime_type": "image/gif",
        }),
    );
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "animation");
    assert_eq!(file_id.as_deref(), Some("gif_anim"));
    assert_eq!(unique_id.as_deref(), Some("u_gif"));

    // video/mp4 с именем fake.gif без миниатюры: превью не скачиваем.
    let msg = message_with(
        "animation",
        serde_json::json!({
            "file_id": "fake_gif",
            "file_unique_id": "u_fake_gif",
            "mime_type": "video/mp4",
            "file_name": "fake.gif",
            "width": 480,
            "height": 270,
            "duration": 2,
        }),
    );
    let (kind, file_id, _unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "animation");
    assert!(
        file_id.is_none(),
        "video/mp4 с именем fake.gif без миниатюры должен давать file_id None"
    );

    // octet-stream с именем loop.gif: расширению .gif доверяем.
    let msg = message_with(
        "animation",
        serde_json::json!({
            "file_id": "oct_gif",
            "file_unique_id": "u_oct_gif",
            "mime_type": "application/octet-stream",
            "file_name": "loop.gif",
            "width": 320,
            "height": 240,
            "duration": 1,
        }),
    );
    let (kind, file_id, _unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "animation");
    assert_eq!(
        file_id.as_deref(),
        Some("oct_gif"),
        "application/octet-stream с именем loop.gif должен доверять расширению .gif"
    );

    let msg = message_with(
        "sticker",
        serde_json::json!({
            "file_id": "st_static",
            "file_unique_id": "u_static",
            "type": "regular",
            "width": 512,
            "height": 512,
            "is_animated": false,
            "is_video": false,
            "emoji": "😎",
        }),
    );
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "sticker");
    assert_eq!(file_id.as_deref(), Some("st_static"));
    assert_eq!(unique_id.as_deref(), Some("u_static"));
    assert_sticker_meta(&msg, "😎");

    let msg = message_with(
        "sticker",
        serde_json::json!({
            "file_id": "tgs_raw",
            "file_unique_id": "u_tgs",
            "type": "regular",
            "width": 320,
            "height": 320,
            "is_animated": true,
            "is_video": false,
            "thumbnail": {
                "file_id": "tgs_thumb",
                "file_unique_id": "u_tgs_thumb",
                "width": 512,
                "height": 512,
            },
        }),
    );
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "sticker");
    assert_eq!(file_id.as_deref(), Some("tgs_thumb"));
    assert_eq!(unique_id.as_deref(), Some("u_tgs"));

    let msg = message_with(
        "sticker",
        serde_json::json!({
            "file_id": "tgs_raw2",
            "file_unique_id": "u_tgs2",
            "type": "regular",
            "width": 320,
            "height": 320,
            "is_animated": true,
            "is_video": false,
            "emoji": "🔥",
        }),
    );
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "sticker");
    assert!(file_id.is_none());
    assert_eq!(unique_id.as_deref(), Some("u_tgs2"));
    assert_sticker_meta(&msg, "🔥");

    let msg = message_with(
        "sticker",
        serde_json::json!({
            "file_id": "webm_st",
            "file_unique_id": "u_webm",
            "type": "regular",
            "width": 256,
            "height": 256,
            "is_animated": false,
            "is_video": true,
        }),
    );
    let (kind, file_id, unique_id) = extract_media_info(&msg);
    assert_eq!(kind, "sticker");
    assert!(file_id.is_none());
    assert_eq!(unique_id.as_deref(), Some("u_webm"));
    assert!(extract_sticker_meta_json(&msg).is_none());
}

#[test]
fn role_badge_uses_admin_title_or_member_tag() {
    let badge = |status: &str, extra: serde_json::Value| {
        let mut raw = serde_json::json!({
            "status": status,
            "user": {"id": 1, "is_bot": false, "first_name": "Tester"},
            "is_anonymous": false, "can_be_edited": false, "can_manage_chat": true,
            "can_change_info": true, "can_delete_messages": true, "can_manage_video_chats": false,
            "can_invite_users": true, "can_restrict_members": true, "can_promote_members": false,
        });
        raw.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        role_badge(&serde_json::from_value(raw).unwrap())
    };
    let title = serde_json::json!({"custom_title": "главный"});
    let none = serde_json::json!({});

    assert_eq!(badge("creator", title.clone()).as_deref(), Some("главный"));
    assert_eq!(badge("creator", none.clone()).as_deref(), Some("владелец"));
    assert_eq!(badge("administrator", title).as_deref(), Some("главный"));
    assert_eq!(
        badge("administrator", none.clone()).as_deref(),
        Some("админ")
    );
    assert_eq!(
        badge("member", serde_json::json!({"tag": "Хранитель мемов"})).as_deref(),
        Some("Хранитель мемов")
    );
    assert_eq!(badge("member", none), None);
}
