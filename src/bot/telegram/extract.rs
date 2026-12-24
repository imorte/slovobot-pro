#[allow(unused_imports)]
use super::*;

/// Convert a slice of Telegram `MessageEntity` items into serializable `QuoteEntity` items.
pub fn convert_message_entities(list: &[MessageEntity]) -> Vec<QuoteEntity> {
    let mut out = Vec::with_capacity(list.len());
    for ent in list {
        let kind = match &ent.kind {
            MessageEntityKind::Bold => QuoteEntityKind::Bold,
            MessageEntityKind::Italic => QuoteEntityKind::Italic,
            MessageEntityKind::Underline => QuoteEntityKind::Underline,
            MessageEntityKind::Strikethrough => QuoteEntityKind::Strikethrough,
            MessageEntityKind::Code => QuoteEntityKind::Code,
            MessageEntityKind::Pre { .. } => QuoteEntityKind::Pre,
            MessageEntityKind::Spoiler => QuoteEntityKind::Spoiler,
            MessageEntityKind::Blockquote | MessageEntityKind::ExpandableBlockquote => {
                QuoteEntityKind::Blockquote
            }
            MessageEntityKind::Mention
            | MessageEntityKind::Hashtag
            | MessageEntityKind::Cashtag
            | MessageEntityKind::BotCommand
            | MessageEntityKind::Url
            | MessageEntityKind::Email
            | MessageEntityKind::PhoneNumber
            | MessageEntityKind::TextLink { .. }
            | MessageEntityKind::TextMention { .. } => QuoteEntityKind::Link,
            MessageEntityKind::CustomEmoji { custom_emoji_id } => {
                QuoteEntityKind::CustomEmoji(custom_emoji_id.0.clone())
            }
        };
        out.push(QuoteEntity {
            offset_utf16: ent.offset,
            length_utf16: ent.length,
            kind,
        });
    }
    out
}

/// Convert Telegram `MessageEntity` list from a `Message` into serializable `QuoteEntity` items.
pub fn extract_quote_entities(msg: &Message) -> Vec<QuoteEntity> {
    let raw = msg.entities().or_else(|| msg.caption_entities());
    match raw {
        Some(list) => convert_message_entities(list),
        None => Vec::new(),
    }
}

/// Extract structured rich-card metadata for special message types (polls, voice, audio,
/// video notes, contacts, locations, venues, documents, giveaways, stories, and service events).
pub fn extract_special_card(msg: &Message) -> Option<QuoteSpecialCard> {
    if let Some(poll) = msg.poll() {
        return Some(QuoteSpecialCard::Poll {
            question: poll.question.clone(),
            is_quiz: matches!(poll.poll_type, PollType::Quiz),
            is_closed: poll.is_closed,
            total_voters: poll.total_voter_count,
            options: poll
                .options
                .iter()
                .map(|o| PollOptionCard {
                    text: o.text.clone(),
                    voter_count: o.voter_count,
                })
                .collect(),
        });
    }
    if let Some(voice) = msg.voice() {
        let seed = voice.file.unique_id.0.bytes().fold(
            u64::from(voice.duration.seconds()).wrapping_add(17),
            |acc, b| acc.wrapping_mul(31).wrapping_add(u64::from(b)),
        );
        return Some(QuoteSpecialCard::Voice {
            duration_secs: voice.duration.seconds(),
            seed,
        });
    }
    if let Some(audio) = msg.audio() {
        let title = audio
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| audio.file_name.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| "Аудиозапись".to_owned());
        return Some(QuoteSpecialCard::Audio {
            title,
            performer: audio.performer.clone(),
            duration_secs: audio.duration.seconds(),
            thumbnail_file_id: audio.thumbnail.as_ref().map(|t| t.file.id.0.clone()),
        });
    }
    if let Some(vn) = msg.video_note() {
        return Some(QuoteSpecialCard::VideoNote {
            duration_secs: vn.duration.seconds(),
        });
    }
    if let Some(contact) = msg.contact() {
        let name = match contact.last_name.as_deref() {
            Some(last) if !last.trim().is_empty() => format!("{} {last}", contact.first_name),
            _ => contact.first_name.clone(),
        };
        return Some(QuoteSpecialCard::Contact {
            name,
            phone: contact.phone_number.clone(),
        });
    }
    if let Some(venue) = msg.venue() {
        return Some(QuoteSpecialCard::Location {
            latitude: venue.location.latitude,
            longitude: venue.location.longitude,
            title: Some(venue.title.clone()),
            address: Some(venue.address.clone()),
        });
    }
    if let Some(loc) = msg.location() {
        return Some(QuoteSpecialCard::Location {
            latitude: loc.latitude,
            longitude: loc.longitude,
            title: None,
            address: None,
        });
    }
    if let Some(doc) = msg.document() {
        return Some(QuoteSpecialCard::Document {
            file_name: doc
                .file_name
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Файл".to_owned()),
            size_bytes: doc.file.size,
            mime: doc.mime_type.as_ref().map(|m| m.to_string()),
            thumbnail_file_id: doc.thumbnail.as_ref().map(|t| t.file.id.0.clone()),
        });
    }
    if let Some(gw) = msg.giveaway() {
        return Some(QuoteSpecialCard::Giveaway {
            title: format!("Розыгрыш · {} поб.", gw.winner_count),
            subtitle: format!("Итоги {}", gw.winners_selection_date.format("%d.%m.%Y")),
        });
    }
    if let Some(gww) = msg.giveaway_winners() {
        return Some(QuoteSpecialCard::Giveaway {
            title: "Победители розыгрыша".to_owned(),
            subtitle: format!("Победителей: {}", gww.winner_count),
        });
    }
    if let Some(gwc) = msg.giveaway_completed() {
        return Some(QuoteSpecialCard::Giveaway {
            title: "Розыгрыш завершен".to_owned(),
            subtitle: format!("Победителей: {}", gwc.winner_count),
        });
    }
    if let Some(story) = msg.story() {
        let chat_title = story
            .chat
            .title()
            .or_else(|| story.chat.first_name())
            .unwrap_or("Telegram")
            .to_owned();
        return Some(QuoteSpecialCard::Story { chat_title });
    }

    // Service messages (rendered as centered glass pills)
    if let Some(pinned) = msg.pinned_message() {
        let snippet = pinned
            .regular_message()
            .and_then(|m| m.text().or_else(|| m.caption()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let short: String = s.chars().take(40).collect();
                if s.chars().count() > 40 {
                    format!("Закреплено: «{short}…»")
                } else {
                    format!("Закреплено: «{short}»")
                }
            })
            .unwrap_or_else(|| "Закреплено сообщение".to_owned());
        return Some(QuoteSpecialCard::Service { text: snippet });
    }
    if let Some(title) = msg.new_chat_title() {
        return Some(QuoteSpecialCard::Service {
            text: format!("Название группы изменено на «{title}»"),
        });
    }
    if msg.new_chat_photo().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Фото группы обновлено".to_owned(),
        });
    }
    if msg.is_delete_chat_photo() {
        return Some(QuoteSpecialCard::Service {
            text: "Фото группы удалено".to_owned(),
        });
    }
    if let Some(members) = msg.new_chat_members() {
        let names: Vec<String> = members
            .iter()
            .take(4)
            .map(|u| u.first_name.clone())
            .collect();
        let text = if names.is_empty() {
            "Новые участники в группе".to_owned()
        } else {
            format!("В группе: {}", names.join(", "))
        };
        return Some(QuoteSpecialCard::Service { text });
    }
    if let Some(left) = msg.left_chat_member() {
        return Some(QuoteSpecialCard::Service {
            text: format!("{} покидает группу", left.first_name),
        });
    }
    if let Some(ftc) = msg.forum_topic_created() {
        return Some(QuoteSpecialCard::Service {
            text: format!("Создана тема «{}»", ftc.name),
        });
    }
    if let Some(fte) = msg.forum_topic_edited() {
        let text = match fte.name.as_deref() {
            Some(n) if !n.trim().is_empty() => format!("Тема переименована в «{n}»"),
            _ => "Значок темы изменен".to_owned(),
        };
        return Some(QuoteSpecialCard::Service { text });
    }
    if msg.forum_topic_closed().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема закрыта".to_owned(),
        });
    }
    if msg.forum_topic_reopened().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема снова открыта".to_owned(),
        });
    }
    if msg.general_forum_topic_hidden().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема «General» скрыта".to_owned(),
        });
    }
    if msg.general_forum_topic_unhidden().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Тема «General» снова показана".to_owned(),
        });
    }
    if let Some(boost) = msg.boost_added() {
        return Some(QuoteSpecialCard::Service {
            text: format!("Группа получила буст (+{})", boost.boost_count),
        });
    }
    if msg.video_chat_started().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Видеочат начат".to_owned(),
        });
    }
    if msg.video_chat_ended().is_some() {
        return Some(QuoteSpecialCard::Service {
            text: "Видеочат завершен".to_owned(),
        });
    }
    if let Some(vcs) = msg.video_chat_scheduled() {
        return Some(QuoteSpecialCard::Service {
            text: format!(
                "Видеочат запланирован на {}",
                vcs.start_date.format("%d.%m %H:%M UTC")
            ),
        });
    }

    None
}

fn build_utf16_offset_map(text: &str) -> Vec<usize> {
    let mut map = Vec::with_capacity(text.len() + 1);
    for (byte_idx, ch) in text.char_indices() {
        for _ in 0..ch.len_utf16() {
            map.push(byte_idx);
        }
    }
    map.push(text.len());
    map
}

/// Extract UTF-8 byte ranges for code/pre/url entities so profanity detection skips code blocks and URLs.
pub fn extract_profanity_skip_ranges(text: &str, entities: &[QuoteEntity]) -> Vec<(usize, usize)> {
    let map = build_utf16_offset_map(text);
    let max_u16 = map.len().saturating_sub(1);
    let mut ranges = Vec::new();
    for ent in entities {
        if matches!(
            ent.kind,
            QuoteEntityKind::Code | QuoteEntityKind::Pre | QuoteEntityKind::Link
        ) {
            let s = map[ent.offset_utf16.min(max_u16)];
            let e = map[ent
                .offset_utf16
                .saturating_add(ent.length_utf16)
                .min(max_u16)];
            if s < e {
                ranges.push((s, e));
            }
        }
    }
    ranges
}

/// Extract normalized media type + (file_id, file_unique_id) for archival & media pool indexing.
pub fn extract_media_info(msg: &Message) -> (&'static str, Option<String>, Option<String>) {
    if let Some(photos) = msg.photo() {
        if let Some(best) = photos.last() {
            return (
                "photo",
                Some(best.file.id.0.clone()),
                Some(best.file.unique_id.0.clone()),
            );
        }
        return ("photo", None, None);
    }
    if let Some(anim) = msg.animation() {
        // Quotes show only a GIF thumbnail (or a real image/gif animation);
        // never download an undecodable MP4 payload for a quote preview.
        let quote_fid = anim
            .thumbnail
            .as_ref()
            .map(|t| t.file.id.0.clone())
            .or_else(|| {
                let mime = anim.mime_type.as_ref().map(|m| m.as_ref());
                // Расширение .gif доверяем только если MIME не задан или равен
                // application/octet-stream (как в image_document_hint): video/mp4
                // с именем fake.gif считается видео, и file_id не отдается.
                let gif_by_name = mime
                    .is_none_or(|m| m.eq_ignore_ascii_case("application/octet-stream"))
                    && anim
                        .file_name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().ends_with(".gif"));
                let is_gif =
                    mime.is_some_and(|m| m.eq_ignore_ascii_case("image/gif")) || gif_by_name;
                is_gif.then(|| anim.file.id.0.clone())
            });
        return ("animation", quote_fid, Some(anim.file.unique_id.0.clone()));
    }
    if let Some(sticker) = msg.sticker() {
        // Animated/video stickers have no decodable body: quotes use only
        // the thumbnail, never the .tgs/.webm file id.
        let fid = if sticker.is_animated() || sticker.is_video() {
            sticker.thumbnail.as_ref().map(|t| t.file.id.0.clone())
        } else {
            Some(sticker.file.id.0.clone())
        };
        return ("sticker", fid, Some(sticker.file.unique_id.0.clone()));
    }
    if let Some(video) = msg.video() {
        let fid = video
            .thumbnail
            .as_ref()
            .map(|t| t.file.id.0.clone())
            .unwrap_or_else(|| video.file.id.0.clone());
        return ("video", Some(fid), Some(video.file.unique_id.0.clone()));
    }
    if let Some(vn) = msg.video_note() {
        let fid = vn
            .thumbnail
            .as_ref()
            .map(|t| t.file.id.0.clone())
            .unwrap_or_else(|| vn.file.id.0.clone());
        return ("video_note", Some(fid), Some(vn.file.unique_id.0.clone()));
    }
    if let Some(voice) = msg.voice() {
        return (
            "voice",
            Some(voice.file.id.0.clone()),
            Some(voice.file.unique_id.0.clone()),
        );
    }
    if let Some(audio) = msg.audio() {
        return (
            "audio",
            Some(audio.file.id.0.clone()),
            Some(audio.file.unique_id.0.clone()),
        );
    }
    if let Some(doc) = msg.document() {
        return (
            "document",
            Some(doc.file.id.0.clone()),
            Some(doc.file.unique_id.0.clone()),
        );
    }
    if msg.poll().is_some() {
        return ("poll", None, None);
    }
    if msg.contact().is_some() {
        return ("contact", None, None);
    }
    if msg.venue().is_some() || msg.location().is_some() {
        return ("location", None, None);
    }
    if msg.story().is_some() {
        return ("story", None, None);
    }
    if msg.giveaway().is_some()
        || msg.giveaway_winners().is_some()
        || msg.giveaway_completed().is_some()
    {
        return ("giveaway", None, None);
    }
    ("text", None, None)
}

/// Sticker emoji metadata for quote rebuilds: .tgs/.webm stickers have no
/// decodable preview, so the archived emoji drives the Twemoji fallback.
pub fn extract_sticker_meta_json(msg: &Message) -> Option<serde_json::Value> {
    let emoji = msg.sticker()?.emoji.as_deref()?.trim();
    if emoji.is_empty() {
        return None;
    }
    Some(serde_json::json!({
        "kind": "sticker_meta",
        "emoji": emoji,
    }))
}

pub fn extract_forward_json(msg: &Message) -> Option<serde_json::Value> {
    let origin = msg.forward_origin()?;
    let val = match origin {
        teloxide::types::MessageOrigin::User { sender_user, .. } => {
            let name = match &sender_user.last_name {
                Some(l) if !l.trim().is_empty() => format!("{} {}", sender_user.first_name, l),
                _ => sender_user.first_name.clone(),
            };
            serde_json::json!({
                "kind": "user",
                "sender_id": sender_user.id.0 as i64,
                "avatar_user_id": sender_user.id.0 as i64,
                "sender_name": name,
            })
        }
        teloxide::types::MessageOrigin::HiddenUser {
            sender_user_name, ..
        } => {
            serde_json::json!({
                "kind": "hidden_user",
                "sender_name": sender_user_name,
            })
        }
        teloxide::types::MessageOrigin::Chat {
            sender_chat,
            author_signature,
            ..
        } => {
            let name = author_signature
                .clone()
                .or_else(|| sender_chat.title().map(str::to_owned))
                .unwrap_or_else(|| "Чат".to_owned());
            serde_json::json!({
                "kind": "chat",
                "sender_id": sender_chat.id.0,
                "sender_name": name,
            })
        }
        teloxide::types::MessageOrigin::Channel {
            chat,
            author_signature,
            ..
        } => {
            let name = chat
                .title()
                .map(str::to_owned)
                .or_else(|| author_signature.clone())
                .unwrap_or_else(|| "Канал".to_owned());
            serde_json::json!({
                "kind": "channel",
                "sender_id": chat.id.0,
                "sender_name": name,
            })
        }
    };
    Some(val)
}
