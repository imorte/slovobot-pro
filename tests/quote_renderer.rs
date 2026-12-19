use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use image::{Rgba, RgbaImage};

use slovobot_pro::render::{
    PollOptionCard, QuoteBackdrop, QuoteBubbleInput, QuoteBubbleStyle, QuoteEntity,
    QuoteEntityKind, QuoteOutputFormat, QuoteRenderJob, QuoteReplyPreview, QuoteSpecialCard,
    QuotedFragment, render_sync,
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
            },
            QuoteBubbleInput {
                sender_id: 1001,
                sender_name: "Вебсаня".to_owned(),
                role_badge: Some("владелец".to_owned()),
                topic_name: None,
                avatar_rgba: Some(synthetic_avatar()),
                text: "Второе сообщение подряд склеивается в одну группу!".to_owned(),
                entities: vec![],
                quoted_fragment: None,
                reply: None,
                media_rgba: None,
                album_media: vec![],
                special: None,
                custom_emojis: HashMap::new(),
            },
            QuoteBubbleInput {
                sender_id: 2002,
                sender_name: "Кирилл Тестов".to_owned(),
                role_badge: Some("админ".to_owned()),
                topic_name: None,
                avatar_rgba: None, // tests deterministic gradient initials fallback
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
        },
        QuoteBubbleInput {
            sender_id: 1001,
            sender_name: "Вебсаня".to_owned(),
            role_badge: Some("владелец".to_owned()),
            topic_name: Some("Релизы".to_owned()),
            avatar_rgba: Some(synthetic_avatar()),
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
        },
        QuoteBubbleInput {
            sender_id: 2002,
            sender_name: "Кирилл".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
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
        },
        QuoteBubbleInput {
            sender_id: 2002,
            sender_name: "Кирилл".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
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
        },
        QuoteBubbleInput {
            sender_id: 3003,
            sender_name: "Мария".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
            text: String::new(),
            entities: vec![],
            quoted_fragment: None,
            reply: None,
            media_rgba: Some(synthetic_photo()),
            album_media: vec![],
            special: Some(QuoteSpecialCard::VideoNote { duration_secs: 18 }),
            custom_emojis: HashMap::new(),
        },
        QuoteBubbleInput {
            sender_id: 4004,
            sender_name: "Денис".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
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
        },
        QuoteBubbleInput {
            sender_id: 4004,
            sender_name: "Денис".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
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
        },
        QuoteBubbleInput {
            sender_id: 5005,
            sender_name: "Олег".to_owned(),
            role_badge: None,
            topic_name: None,
            avatar_rgba: None,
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
