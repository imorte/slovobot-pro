use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use image::{Rgba, RgbaImage};

use slovobot_pro::render::painter::author_color_rgb;
use slovobot_pro::render::{
    PollOptionCard, QuoteBackdrop, QuoteBubbleInput, QuoteBubbleStyle, QuoteEntity,
    QuoteEntityKind, QuoteMediaKind, QuoteOutputFormat, QuoteRenderJob, QuoteReplyPreview,
    QuoteSpecialCard, QuoteStatusEmoji, QuotedFragment, render_sync,
};

fn synthetic_avatar() -> Arc<RgbaImage> {
    let mut img = RgbaImage::new(128, 128);
    for y in 0..128 {
        for x in 0..128 {
            let r = (40 + (x * 180 / 128)) as u8;
            let g = (90 + (y * 120 / 128)) as u8;
            let b = 210u8;
            img.put_pixel(x, y, Rgba([r, g, b, 255]));
        }
    }
    Arc::new(img)
}

fn synthetic_photo() -> Arc<RgbaImage> {
    let mut img = RgbaImage::from_pixel(400, 600, Rgba([28, 34, 52, 255]));
    // High-contrast focal banner in the middle-upper band
    for y in 180..320 {
        for x in 40..360 {
            let stripe = if ((x / 12) + (y / 12)) % 2 == 0 {
                Rgba([245, 168, 72, 255])
            } else {
                Rgba([54, 140, 224, 255])
            };
            img.put_pixel(x, y, stripe);
        }
    }
    Arc::new(img)
}

fn synthetic_emoji_rgba(color: [u8; 4]) -> Arc<RgbaImage> {
    let mut img = RgbaImage::new(72, 72);
    let cx = 36.0f32;
    let cy = 36.0f32;
    for y in 0..72 {
        for x in 0..72 {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            if dx * dx + dy * dy <= 30.0 * 30.0 {
                img.put_pixel(x, y, Rgba(color));
            } else {
                img.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
        }
    }
    Arc::new(img)
}

#[test]
fn renders_rich_multi_message_quote_png_and_webp() {
    let mut twemoji = HashMap::new();
    twemoji.insert("😊".to_owned(), synthetic_emoji_rgba([255, 208, 64, 255]));
    twemoji.insert("🔥".to_owned(), synthetic_emoji_rgba([255, 110, 48, 255]));

    let mut custom_emojis = HashMap::new();
    custom_emojis.insert(
        "5368324170671202286".to_owned(),
        synthetic_emoji_rgba([160, 120, 255, 255]),
    );

    // "Проверка цитаты: жирный, курсив, код и 😊🔥"
    let text1 = "Проверка цитаты: жирный, курсив, код и 😊🔥";
    let bold_off = "Проверка цитаты: ".encode_utf16().count();
    let bold_len = "жирный".encode_utf16().count();
    let italic_off = "Проверка цитаты: жирный, ".encode_utf16().count();
    let italic_len = "курсив".encode_utf16().count();
    let code_off = "Проверка цитаты: жирный, курсив, ".encode_utf16().count();
    let code_len = "код".encode_utf16().count();

    let job = QuoteRenderJob {
        messages: vec![
            QuoteBubbleInput {
                sender_id: 1001,
                sender_name: "Вебсаня".to_owned(),
                role_badge: Some("владелец".to_owned()),
                topic_name: Some("Разработка".to_owned()),
                avatar_rgba: Some(synthetic_avatar()),
                emoji_status: None,
                text: text1.to_owned(),
                entities: vec![
                    QuoteEntity {
                        offset_utf16: bold_off,
                        length_utf16: bold_len,
                        kind: QuoteEntityKind::Bold,
                    },
                    QuoteEntity {
                        offset_utf16: italic_off,
                        length_utf16: italic_len,
                        kind: QuoteEntityKind::Italic,
                    },
                    QuoteEntity {
                        offset_utf16: code_off,
                        length_utf16: code_len,
                        kind: QuoteEntityKind::Code,
                    },
                ],
                quoted_fragment: None,
                reply: None,
                media_rgba: None,
                album_media: vec![],
                special: None,
                custom_emojis: custom_emojis.clone(),
                media_kind: QuoteMediaKind::Photo,
            },
            QuoteBubbleInput {
                sender_id: 1001,
                sender_name: "Вебсаня".to_owned(),
                role_badge: Some("владелец".to_owned()),
                topic_name: None,
                avatar_rgba: Some(synthetic_avatar()),
                emoji_status: None,
                text: "Второе сообщение подряд склеивается в одну группу!".to_owned(),
                entities: vec![],
                quoted_fragment: None,
                reply: None,
                media_rgba: None,
                album_media: vec![],
                special: None,
                custom_emojis: HashMap::new(),
                media_kind: QuoteMediaKind::Photo,
            },
            QuoteBubbleInput {
                sender_id: 2002,
                sender_name: "Кирилл Тестов".to_owned(),
                role_badge: Some("админ".to_owned()),
                topic_name: None,
                avatar_rgba: None, // tests deterministic gradient initials fallback
                emoji_status: None,
                text: "А это ответ с медиа и умной обрезкой 🔥".to_owned(),
                entities: vec![],
                quoted_fragment: None,
                reply: Some(QuoteReplyPreview {
                    author_id: 1001,
                    author_name: "Вебсаня".to_owned(),
                    snippet: "Проверка цитаты: жирный, курсив, код и 😊🔥".to_owned(),
                }),
                media_rgba: Some(synthetic_photo()),
                album_media: vec![],
                special: None,
                custom_emojis: HashMap::new(),
                media_kind: QuoteMediaKind::Photo,
            },
        ],
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::BackdropPhoto {
            backdrop: QuoteBackdrop::Aurora,
        },
        show_role_badge: true,
        show_topic_badge: true,
        smart_crop: true,
        twemoji_map: twemoji.clone(),
    };

    let png = render_sync(&job).expect("PNG quote render succeeds");
    assert!(png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(png.width >= 300 && png.height >= 200);

    // Verify rendered pixels aren't blank
    let decoded = image::load_from_memory(&png.bytes).unwrap().to_rgba8();
    let opaque_pixels = decoded.pixels().filter(|p| p.0[3] > 200).count();
    assert!(
        opaque_pixels > 10_000,
        "expected rich non-empty bubble render"
    );

    // Optionally persist visual proof PNG when QUOTE_SAMPLE_DIR is passed
    if let Ok(dir) = std::env::var("QUOTE_SAMPLE_DIR") {
        let out_dir = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&out_dir);
        let _ = std::fs::write(out_dir.join("sample_multi_quote.png"), &png.bytes);
    }

    // Now test strict 512px WebP stickerpack output
    let webp_job = QuoteRenderJob {
        output_format: QuoteOutputFormat::WebpSticker {
            exact_512_edge: true,
        },
        ..job
    };
    let webp = render_sync(&webp_job).expect("WebP sticker render succeeds");
    assert!(webp.bytes.starts_with(b"RIFF"));
    assert_eq!(webp.width.max(webp.height), 512);
    assert!(webp.bytes.len() <= 512 * 1024);

    if let Ok(dir) = std::env::var("QUOTE_SAMPLE_DIR") {
        let out_dir = PathBuf::from(dir);
        let _ = std::fs::write(out_dir.join("sample_multi_quote.webp"), &webp.bytes);
    }
}

fn synthetic_tile(r: u8, g: u8, b: u8) -> Arc<RgbaImage> {
    let mut img = RgbaImage::new(320, 240);
    for y in 0..240 {
        for x in 0..320 {
            let dr = ((x * 55) / 320) as u8;
            let dg = ((y * 55) / 240) as u8;
            img.put_pixel(
                x,
                y,
                Rgba([r.saturating_add(dr), g.saturating_add(dg), b, 255]),
            );
        }
    }
    Arc::new(img)
}

#[test]
fn renders_glass_partial_quote_backdrops_and_9x16_story() {
    let mut twemoji = HashMap::new();
    twemoji.insert("🔥".to_owned(), synthetic_emoji_rgba([255, 110, 48, 255]));

    let frag_text = "Главное правило продакшна: никогда не верь кешу без проверки 🔥";
    let bold_len = "Главное правило продакшна:".encode_utf16().count();

    let base_bubble = QuoteBubbleInput {
        sender_id: 3003,
        sender_name: "Александр".to_owned(),
        role_badge: Some("архитектор".to_owned()),
        topic_name: Some("Инциденты".to_owned()),
        avatar_rgba: Some(synthetic_avatar()),
        emoji_status: None,
        text: String::new(),
        entities: vec![],
        quoted_fragment: Some(QuotedFragment {
            text: frag_text.to_owned(),
            entities: vec![QuoteEntity {
                offset_utf16: 0,
                length_utf16: bold_len,
                kind: QuoteEntityKind::Bold,
            }],
        }),
        reply: None,
        media_rgba: None,
        album_media: vec![],
        special: None,
        custom_emojis: HashMap::new(),
        media_kind: QuoteMediaKind::Photo,
    };

    // 1. Glass bubble on Aurora backdrop photo (/q i)
    let aurora_job = QuoteRenderJob {
        messages: vec![base_bubble.clone()],
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::BackdropPhoto {
            backdrop: QuoteBackdrop::Aurora,
        },
        show_role_badge: true,
        show_topic_badge: true,
        smart_crop: false,
        twemoji_map: twemoji.clone(),
    };
    let aurora_png = render_sync(&aurora_job).expect("aurora backdrop photo renders");
    assert!(aurora_png.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(aurora_png.width >= 350 && aurora_png.height >= 200);

    // 2. Classic bubble on Mesh & Doodle backdrops
    for (name, backdrop) in [
        ("mesh", QuoteBackdrop::Mesh),
        ("doodle", QuoteBackdrop::Doodle),
    ] {
        let j = QuoteRenderJob {
            style: QuoteBubbleStyle::Classic,
            output_format: QuoteOutputFormat::BackdropPhoto { backdrop },
            ..aurora_job.clone()
        };
        let out = render_sync(&j).expect("backdrop renders");
        assert!(out.bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "{name} PNG");
    }

    if let Ok(dir) = std::env::var("QUOTE_SAMPLE_DIR") {
        let out_dir = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&out_dir);
        let _ = std::fs::write(
            out_dir.join("sample_glass_partial_aurora.png"),
            &aurora_png.bytes,
        );
    }
}

#[test]
fn renders_all_special_cards_service_pill_and_album_collage() {
    let mut twemoji = HashMap::new();
    twemoji.insert("📌".to_owned(), synthetic_emoji_rgba([240, 88, 96, 255]));
    twemoji.insert("🎉".to_owned(), synthetic_emoji_rgba([255, 200, 72, 255]));

    let bubbles = vec![
        QuoteBubbleInput {
            sender_id: 0,
            sender_name: String::new(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: Some(QuoteSpecialCard::Service {
                text: "📌 Вебсаня закрепил сообщение".to_owned(),
            }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 1001,
            sender_name: "Вебсаня".to_owned(),
            role_badge: Some("владелец".to_owned()),
            topic_name: Some("Релизы".to_owned()),
            avatar_rgba: Some(synthetic_avatar()),
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: Some(QuoteSpecialCard::Poll {
                question: "Какой стиль цитат оставляем по умолчанию?".to_owned(),
                is_quiz: false,
                is_closed: false,
                total_voters: 42,
                options: vec![
                    PollOptionCard {
                        text: "Glass с градиентом".to_owned(),
                        voter_count: 34,
                    },
                    PollOptionCard {
                        text: "Classic".to_owned(),
                        voter_count: 8,
                    },
                ],
            }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 2002,
            sender_name: "Кирилл".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: Some(QuoteSpecialCard::Voice {
                duration_secs: 47,
                seed: 987_654_321,
            }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 2002,
            sender_name: "Кирилл".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: Some(QuoteSpecialCard::Audio {
                title: "Midnight Rust".to_owned(),
                performer: Some("Compiler FM".to_owned()),
                duration_secs: 214,
                thumbnail_file_id: None,
            }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 3003,
            sender_name: "Мария".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: Some(synthetic_photo()),
            album_media: vec![],
            special: Some(QuoteSpecialCard::VideoNote { duration_secs: 18 }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 4004,
            sender_name: "Денис".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: Some(QuoteSpecialCard::Location {
                latitude: 55.7558,
                longitude: 37.6173,
                title: Some("Красная площадь".to_owned()),
                address: Some("Москва, Россия".to_owned()),
            }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 4004,
            sender_name: "Денис".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: Some(QuoteSpecialCard::Document {
                file_name: "architecture-v2.pdf".to_owned(),
                size_bytes: 2_450_000,
                mime: Some("application/pdf".to_owned()),
                thumbnail_file_id: None,
            }),
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
        QuoteBubbleInput {
            sender_id: 5005,
            sender_name: "Олег".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            emoji_status: None,
            text: "Фотографии с митапа (альбом из 5 фото)".to_owned(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![
                synthetic_tile(180, 65, 85),
                synthetic_tile(55, 130, 195),
                synthetic_tile(60, 165, 115),
                synthetic_tile(185, 135, 55),
                synthetic_tile(135, 80, 195),
            ],
            special: None,
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        },
    ];

    let job = QuoteRenderJob {
        messages: bubbles,
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::BackdropPhoto {
            backdrop: QuoteBackdrop::Mesh,
        },
        show_role_badge: true,
        show_topic_badge: true,
        smart_crop: false,
        twemoji_map: twemoji,
    };

    let out = render_sync(&job).expect("rich special cards + album collage renders");
    assert!(out.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert!(out.width >= 400 && out.height >= 1200);

    if let Ok(dir) = std::env::var("QUOTE_SAMPLE_DIR") {
        let out_dir = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&out_dir);
        let _ = std::fs::write(out_dir.join("sample_special_cards_album.png"), &out.bytes);
    }
}

#[test]
fn golden_snapshot_determinism_and_unicode_math_symbols() {
    use sha2::{Digest, Sha256};

    let job = QuoteRenderJob {
        messages: vec![QuoteBubbleInput {
            sender_id: 7777,
            sender_name: "Математик ∑".to_owned(),
            role_badge: Some("профессор".to_owned()),
            topic_name: Some("Формулы".to_owned()),
            avatar_rgba: Some(synthetic_avatar()),
            emoji_status: None,
            text: "Инвариант: ∀x ∈ ℝ, x² ≥ 0 ⇒ ∑ᵢ aᵢ ≈ ∞ ✓ ★".to_owned(),
            entities: vec![],
            quoted_fragment: Some(QuotedFragment {
                text: "∀x ∈ ℝ: x² ≥ 0".to_owned(),
                entities: vec![],
            }),
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: None,
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        }],
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::WebpSticker {
            exact_512_edge: false,
        },
        show_role_badge: true,
        show_topic_badge: true,
        smart_crop: false,
        twemoji_map: HashMap::new(),
    };

    let run1 = render_sync(&job).expect("first deterministic render succeeds");
    let run2 = render_sync(&job).expect("second deterministic render succeeds");
    assert_eq!(run1.width, run2.width);
    assert_eq!(run1.height, run2.height);
    assert_eq!(
        Sha256::digest(&run1.bytes).as_slice(),
        Sha256::digest(&run2.bytes).as_slice(),
        "quote renderer must be byte-deterministic for identical inputs"
    );

    let decoded = image::load_from_memory(&run1.bytes).unwrap().to_rgba8();
    let opaque_ratio = decoded.pixels().filter(|p| p.0[3] > 200).count() as f64
        / (run1.width * run1.height) as f64;
    assert!(
        (0.20..=0.95).contains(&opaque_ratio),
        "unexpected opaque ratio {opaque_ratio:.3} for Glass bubble snapshot"
    );
}

#[test]
fn renders_daily_game_badge_stickers_deterministically() {
    use sha2::{Digest, Sha256};
    use slovobot_pro::features::daily_games::DailyGameKind;
    use slovobot_pro::render::{DailyBadgeInput, render_daily_badge_sync};

    let pidor_input = DailyBadgeInput {
        game_kind: DailyGameKind::Pidor,
        winner_user_id: 1001,
        winner_name: "Вебсаня".to_owned(),
        avatar_rgba: Some(synthetic_avatar()),
        date_label: "14.12.2026".to_owned(),
        total_wins: 7,
        streak_len: 2,
        is_combo: false,
        twemoji_map: HashMap::new(),
    };
    let webp1 = render_daily_badge_sync(&pidor_input).expect("pidor badge renders");
    let webp2 = render_daily_badge_sync(&pidor_input).expect("pidor badge repeats cleanly");
    assert_eq!(&webp1[0..4], b"RIFF");
    assert_eq!(&webp1[8..12], b"WEBP");
    assert!(webp1.len() <= 510 * 1024);
    assert_eq!(
        Sha256::digest(&webp1).as_slice(),
        Sha256::digest(&webp2).as_slice(),
        "daily badge render must be byte-deterministic"
    );
    let pidor_img = image::load_from_memory(&webp1).unwrap().to_rgba8();
    assert_eq!(pidor_img.dimensions(), (512, 512));
    assert_eq!(
        pidor_img.get_pixel(0, 0).0[3],
        0,
        "die-cut sticker must have transparent corners"
    );

    let human_input = DailyBadgeInput {
        game_kind: DailyGameKind::Human,
        winner_user_id: 2002,
        winner_name: "Очень Длинное Имя Участника Чата Для Проверки Обрезки".to_owned(),
        avatar_rgba: None,
        date_label: "14.12.2026".to_owned(),
        total_wins: 1,
        streak_len: 1,
        is_combo: false,
        twemoji_map: HashMap::new(),
    };
    let human_webp = render_daily_badge_sync(&human_input).expect("human badge renders");
    assert_eq!(&human_webp[0..4], b"RIFF");
    assert_eq!(&human_webp[8..12], b"WEBP");
    let human_img = image::load_from_memory(&human_webp).unwrap().to_rgba8();
    assert_eq!(human_img.dimensions(), (512, 512));
    assert_eq!(human_img.get_pixel(0, 0).0[3], 0);

    let combo_input = DailyBadgeInput {
        game_kind: DailyGameKind::Pidor,
        winner_user_id: 3003,
        winner_name: "Александр".to_owned(),
        avatar_rgba: Some(synthetic_avatar()),
        date_label: "14.12.2026".to_owned(),
        total_wins: 12,
        streak_len: 3,
        is_combo: true,
        twemoji_map: HashMap::new(),
    };
    let combo_webp = render_daily_badge_sync(&combo_input).expect("combo badge renders");
    assert_eq!(&combo_webp[0..4], b"RIFF");
    assert_eq!(&combo_webp[8..12], b"WEBP");
    let combo_img = image::load_from_memory(&combo_webp).unwrap().to_rgba8();
    assert_eq!(combo_img.dimensions(), (512, 512));
    assert_eq!(combo_img.get_pixel(0, 0).0[3], 0);
}

#[test]
fn renders_personal_stat_card_png_deterministically() {
    use sha2::{Digest, Sha256};
    use slovobot_pro::render::{StatCardInput, render_stat_card_sync};

    let input = StatCardInput {
        user_id: 1001,
        display_name: "Вебсаня".to_owned(),
        subtitle: "Закрытый чат разработчиков".to_owned(),
        avatar_rgba: Some(synthetic_avatar()),
        metric_1_label: "Сообщений в чате".to_owned(),
        metric_1_value: "1 234 (28%)".to_owned(),
        metric_2_label: "Словарный запас".to_owned(),
        metric_2_value: "842 слова".to_owned(),
        metric_3_label: "Любимый формат".to_owned(),
        metric_3_value: "Стикеры".to_owned(),
        metric_4_label: "Главное слово".to_owned(),
        metric_4_value: "Релиз (56)".to_owned(),
        top_words: vec![
            "Релиз".to_owned(),
            "Бот".to_owned(),
            "Стикер".to_owned(),
            "Тест".to_owned(),
        ],
    };
    let png1 = render_stat_card_sync(&input).expect("stat card renders");
    let png2 = render_stat_card_sync(&input).expect("stat card repeats");
    assert!(png1.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(Sha256::digest(&png1), Sha256::digest(&png2));
    let decoded = image::load_from_memory(&png1).unwrap().to_rgba8();
    assert_eq!(decoded.dimensions(), (900, 520));
}

fn yellow_count(img: &RgbaImage) -> usize {
    img.pixels()
        .filter(|p| {
            let [r, g, b, a] = p.0;
            r > 220 && g > 180 && b < 100 && a > 200
        })
        .count()
}

fn author_accent_count(img: &RgbaImage, accent: (u8, u8, u8)) -> usize {
    let (ar, ag, ab) = accent;
    img.pixels()
        .filter(|p| {
            let [r, g, b, a] = p.0;
            a > 200
                && i16::from(r).abs_diff(i16::from(ar))
                    + i16::from(g).abs_diff(i16::from(ag))
                    + i16::from(b).abs_diff(i16::from(ab))
                    <= 45
        })
        .count()
}

fn short_quote_job(emoji_status: Option<QuoteStatusEmoji>) -> QuoteRenderJob {
    QuoteRenderJob {
        messages: vec![QuoteBubbleInput {
            sender_id: 1001,
            sender_name: "Я".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: Some(synthetic_avatar()),
            emoji_status,
            text: "Ок".to_owned(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: None,
            album_media: vec![],
            special: None,
            custom_emojis: HashMap::new(),
            media_kind: QuoteMediaKind::Photo,
        }],
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::WebpSticker {
            exact_512_edge: false,
        },
        show_role_badge: true,
        show_topic_badge: true,
        smart_crop: false,
        twemoji_map: HashMap::new(),
    }
}

#[test]
fn renders_sticker_transparency_without_crop_and_gif_badge_overlay() {
    fn stripe_height(img: &RgbaImage) -> u32 {
        let mut min_y = u32::MAX;
        let mut max_y = 0u32;
        for (_x, y, px) in img.enumerate_pixels() {
            let [r, g, b, a] = px.0;
            if a > 200 && r > 220 && (60..150).contains(&g) && b < 110 {
                if y < min_y {
                    min_y = y;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
        if min_y == u32::MAX {
            0
        } else {
            max_y - min_y + 1
        }
    }

    let bubble = |media: Arc<RgbaImage>, kind: QuoteMediaKind| QuoteBubbleInput {
        sender_id: 4004,
        sender_name: "Стикер".to_owned(),
        role_badge: None,
        topic_name: None,
        avatar_rgba: Some(synthetic_avatar()),
        emoji_status: None,
        text: String::new(),
        entities: vec![],
        quoted_fragment: None,
        reply: None,
        media_rgba: Some(media),
        album_media: vec![],
        special: None,
        custom_emojis: HashMap::new(),
        media_kind: kind,
    };

    let job_for = |media: Arc<RgbaImage>, kind: QuoteMediaKind| QuoteRenderJob {
        messages: vec![bubble(media, kind)],
        scale: 2.0,
        style: QuoteBubbleStyle::Glass,
        output_format: QuoteOutputFormat::BackdropPhoto {
            backdrop: QuoteBackdrop::Aurora,
        },
        show_role_badge: true,
        show_topic_badge: true,
        smart_crop: true,
        twemoji_map: HashMap::new(),
    };

    let mut tall = RgbaImage::new(200, 400);
    for y in 0..400u32 {
        for x in 0..200u32 {
            let px = if (150..250).contains(&y) && (60..140).contains(&x) {
                Rgba([255, 90, 40, 255])
            } else {
                Rgba([0, 0, 0, 0])
            };
            tall.put_pixel(x, y, px);
        }
    }
    let tall = Arc::new(tall);

    let sticker_out =
        render_sync(&job_for(tall.clone(), QuoteMediaKind::Sticker)).expect("tall sticker renders");
    let photo_out = render_sync(&job_for(tall, QuoteMediaKind::Photo)).expect("tall photo renders");
    let sticker_img = image::load_from_memory(&sticker_out.bytes)
        .unwrap()
        .to_rgba8();
    let sticker_h = stripe_height(&sticker_img);
    assert!(sticker_h > 0, "полоса должна остаться в стикер-рендере");
    assert!(
        sticker_out.height > photo_out.height,
        "высокий стикер должен давать более высокий рендер, чем умно обрезанное фото: {} против {}",
        sticker_out.height,
        photo_out.height
    );

    let circle = synthetic_emoji_rgba([255, 110, 48, 255]);
    let circle_out =
        render_sync(&job_for(circle, QuoteMediaKind::Sticker)).expect("circle sticker renders");
    let circle_img = image::load_from_memory(&circle_out.bytes)
        .unwrap()
        .to_rgba8();
    let orange = circle_img
        .pixels()
        .filter(|p| {
            let [r, g, b, a] = p.0;
            a > 200 && r > 220 && (60..170).contains(&g) && b < 120
        })
        .count();
    let circle_area = (std::f32::consts::PI * 30.0f32 * 30.0) as usize;
    assert!(
        orange > circle_area * 2,
        "круглый стикер должен апскейлиться: {orange} оранжевых пикселей против площади круга {circle_area}"
    );

    // Ярко-циановый квадрат 300x300 (между 256 и 384 при scale 2.0):
    // размер медиа одинаков для Sticker и Photo, а скругление есть только у фото,
    // поэтому у стикера строго больше циановых пикселей по углам.
    let cyan = Arc::new(RgbaImage::from_pixel(300, 300, Rgba([40, 220, 220, 255])));
    let mut job_sticker_sq = job_for(cyan.clone(), QuoteMediaKind::Sticker);
    job_sticker_sq.smart_crop = false;
    let mut job_photo_sq = job_for(cyan, QuoteMediaKind::Photo);
    job_photo_sq.smart_crop = false;
    let cyan_sticker_out = render_sync(&job_sticker_sq).expect("cyan sticker renders");
    let cyan_photo_out = render_sync(&job_photo_sq).expect("cyan photo renders");
    let cyan_sticker_img = image::load_from_memory(&cyan_sticker_out.bytes)
        .unwrap()
        .to_rgba8();
    let cyan_photo_img = image::load_from_memory(&cyan_photo_out.bytes)
        .unwrap()
        .to_rgba8();
    assert_eq!(cyan_sticker_img.dimensions(), cyan_photo_img.dimensions());

    let bright_cyan = |img: &RgbaImage| {
        img.pixels()
            .filter(|p| {
                let [r, g, b, a] = p.0;
                a > 200 && (20..90).contains(&r) && g > 180 && b > 180
            })
            .count()
    };
    let sticker_cyan = bright_cyan(&cyan_sticker_img);
    let photo_cyan = bright_cyan(&cyan_photo_img);
    assert!(
        sticker_cyan > photo_cyan,
        "стикер не должен обрезаться скруглением: {sticker_cyan} циановых пикселей против {photo_cyan} у фото"
    );

    // Крошечный GIF 24x16: бейдж «GIF» не влезает, рендер обязан совпадать
    // с рендером фото пиксель в пиксель.
    let tiny = || Arc::new(RgbaImage::from_pixel(24, 16, Rgba([220, 230, 255, 255])));
    let tiny_gif_out =
        render_sync(&job_for(tiny(), QuoteMediaKind::Gif)).expect("tiny gif renders");
    let tiny_photo_out =
        render_sync(&job_for(tiny(), QuoteMediaKind::Photo)).expect("tiny photo renders");
    let tiny_gif_img = image::load_from_memory(&tiny_gif_out.bytes)
        .unwrap()
        .to_rgba8();
    let tiny_photo_img = image::load_from_memory(&tiny_photo_out.bytes)
        .unwrap()
        .to_rgba8();
    assert_eq!(
        tiny_gif_img.dimensions(),
        tiny_photo_img.dimensions(),
        "крошечный GIF и фото должны давать одинаковый размер холста"
    );
    let mut tiny_diffs = 0usize;
    for (x, y, pa) in tiny_gif_img.enumerate_pixels() {
        if pa.0 != tiny_photo_img.get_pixel(x, y).0 {
            tiny_diffs += 1;
        }
    }
    assert_eq!(
        tiny_diffs, 0,
        "крошечный GIF 24x16 не должен рисовать бейдж: расхождений с фото {tiny_diffs} px"
    );

    let solid = || Arc::new(RgbaImage::from_pixel(240, 180, Rgba([220, 230, 255, 255])));
    let photo_solid =
        render_sync(&job_for(solid(), QuoteMediaKind::Photo)).expect("solid photo renders");
    let gif_solid = render_sync(&job_for(solid(), QuoteMediaKind::Gif)).expect("solid gif renders");
    let photo_img = image::load_from_memory(&photo_solid.bytes)
        .unwrap()
        .to_rgba8();
    let gif_img = image::load_from_memory(&gif_solid.bytes)
        .unwrap()
        .to_rgba8();
    assert_eq!(photo_img.dimensions(), gif_img.dimensions());

    let (w, h) = photo_img.dimensions();
    let mut diffs = 0usize;
    let mut dark = 0usize;
    let mut white = 0usize;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for (x, y, pa) in photo_img.enumerate_pixels() {
        let pb = gif_img.get_pixel(x, y);
        if pa.0 != pb.0 {
            diffs += 1;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            assert!(
                x > w / 4 && x < (w * 2) / 3 && y > h / 4 && y < (h * 2) / 3,
                "изменения бейджа «GIF» вне левого верхнего угла медиа: пиксель ({x}, {y}) при {w}x{h}"
            );
            let [r, g, b, a] = pb.0;
            if a > 200 && r < 90 && g < 90 && b < 90 {
                dark += 1;
            }
            if a > 200 && r > 230 && g > 230 && b > 230 {
                white += 1;
            }
        }
    }
    assert!(
        diffs > 100,
        "бейдж «GIF» должен рисовать пиксели: {diffs} px"
    );
    assert!(
        max_x - min_x <= 130 && max_y - min_y <= 50,
        "бейдж «GIF» должен быть компактной капсулой: {}x{}",
        max_x - min_x + 1,
        max_y - min_y + 1
    );
    assert!(dark > 0, "у бейджа «GIF» должна быть темная капсула");
    assert!(white > 0, "у бейджа «GIF» должны быть белые глифы");
}

#[test]
fn renders_premium_emoji_status_next_to_author_name() {
    let plain = render_sync(&short_quote_job(None)).expect("plain quote renders");
    let with_status = render_sync(&short_quote_job(Some(QuoteStatusEmoji {
        image: synthetic_emoji_rgba([255, 220, 40, 255]),
        needs_repainting: false,
    })))
    .expect("quote with emoji status renders");

    let plain_img = image::load_from_memory(&plain.bytes).unwrap().to_rgba8();
    let status_img = image::load_from_memory(&with_status.bytes)
        .unwrap()
        .to_rgba8();

    let width_grew = with_status.width > plain.width;
    let yellow_grew = yellow_count(&status_img) as i64 - yellow_count(&plain_img) as i64 >= 200;
    assert!(
        width_grew || yellow_grew,
        "emoji status must widen the bubble or add yellow pixels (width {width_grew})"
    );

    // Длинный ник + бейдж роли + статус: валидный WebP без паники.
    let mut long_job = short_quote_job(Some(QuoteStatusEmoji {
        image: synthetic_emoji_rgba([255, 220, 40, 255]),
        needs_repainting: false,
    }));
    long_job.messages[0].sender_name = "Очень Длинный Никнейм Участника Чата".to_owned();
    long_job.messages[0].role_badge = Some("владелец".to_owned());
    let mut long_plain_job = short_quote_job(None);
    long_plain_job.messages[0].sender_name = "Очень Длинный Никнейм Участника Чата".to_owned();
    long_plain_job.messages[0].role_badge = Some("владелец".to_owned());
    let long_plain = render_sync(&long_plain_job).expect("long nickname without status renders");
    let long_plain_img = image::load_from_memory(&long_plain.bytes)
        .unwrap()
        .to_rgba8();

    let long = render_sync(&long_job).expect("long nickname with status renders");
    assert_eq!(&long.bytes[0..4], b"RIFF");
    assert_eq!(&long.bytes[8..12], b"WEBP");
    let long_img = image::load_from_memory(&long.bytes).unwrap().to_rgba8();
    let long_yellow_delta = yellow_count(&long_img) as i64 - yellow_count(&long_plain_img) as i64;
    assert!(
        long_yellow_delta >= 80,
        "long nickname with role badge must keep visible status emoji pixels (delta {long_yellow_delta}, plain {}, with {})",
        yellow_count(&long_plain_img),
        yellow_count(&long_img)
    );
}

#[test]
fn repaints_adaptive_emoji_status_to_author_accent_color() {
    let accent = author_color_rgb(1001);

    let plain = render_sync(&short_quote_job(None)).expect("plain quote renders");
    let plain_img = image::load_from_memory(&plain.bytes).unwrap().to_rgba8();
    let base_accent = author_accent_count(&plain_img, accent);

    // Черная альфа-маска с needs_repainting: красим в цвет автора.
    let mut mask = RgbaImage::new(72, 72);
    for y in 0..72u32 {
        for x in 0..72u32 {
            let dx = x as f32 - 36.0;
            let dy = y as f32 - 36.0;
            mask.put_pixel(
                x,
                y,
                if dx * dx + dy * dy <= 30.0 * 30.0 {
                    Rgba([0, 0, 0, 255])
                } else {
                    Rgba([0, 0, 0, 0])
                },
            );
        }
    }
    let repainted = render_sync(&short_quote_job(Some(QuoteStatusEmoji {
        image: Arc::new(mask),
        needs_repainting: true,
    })))
    .expect("repainted status renders");
    let repainted_img = image::load_from_memory(&repainted.bytes)
        .unwrap()
        .to_rgba8();
    let accent_count = author_accent_count(&repainted_img, accent);
    assert!(
        accent_count as i64 - base_accent as i64 >= 200,
        "repainted mask must add author-accent pixels (base {base_accent}, got {accent_count})"
    );

    // Полностью непрозрачный квадрат (защита от JPEG-превью): перекрас не включается.
    let opaque = render_sync(&short_quote_job(Some(QuoteStatusEmoji {
        image: Arc::new(RgbaImage::from_pixel(72, 72, Rgba([20, 180, 90, 255]))),
        needs_repainting: true,
    })))
    .expect("opaque status renders");
    let opaque_img = image::load_from_memory(&opaque.bytes).unwrap().to_rgba8();
    let opaque_accent = author_accent_count(&opaque_img, accent);
    assert!(
        opaque_accent as i64 <= base_accent as i64 + 10,
        "opaque square must not trigger repaint (base {base_accent}, got {opaque_accent})"
    );
}
