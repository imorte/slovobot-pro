use std::collections::HashSet;
use std::time::Instant;

use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, ThreadId};
use unicode_segmentation::UnicodeSegmentation;

use crate::bot::telegram::download_file_bytes;
use crate::bot::{AppBot, AppState};
use crate::db::archive;
use crate::db::quotes::{QuoteSettings, StickerPackRow};
use crate::error::AppResult;
use crate::features::text::escape_html;
use crate::render::assets::decode_rgba_bounded_async;
use crate::render::{QuoteBubbleStyle, QuoteOutputFormat, QuoteRenderJob};

use super::packs::MAX_REGULAR_STICKERS_PER_PACK;
use super::render::{HydrateOptions, collect_twemoji_texts, hydrate_bubbles, message_to_archived};

const MAX_STICKER_EMOJIS: usize = 20;
pub(super) const MAX_PACK_TITLE_CHARS: usize = 64;

pub(super) async fn prepare_sticker_source(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    replied: &Message,
    settings: &QuoteSettings,
) -> Result<(Vec<u8>, Option<String>), String> {
    let _permit = state
        .renderer
        .try_admit()
        .map_err(|_| super::render::QUOTE_BUSY.to_owned())?;
    if let Some(sticker) = replied.sticker() {
        if sticker.is_animated() || sticker.is_video() {
            return Err(
                "В стикерпак цитат можно добавлять только статические стикеры, фото или текстовые цитаты."
                    .to_owned(),
            );
        }
        let raw = download_file_bytes(bot, &state.metrics, &sticker.file.id.0)
            .await
            .ok_or_else(|| "Не удалось скачать стикер.".to_owned())?;
        let img = decode_rgba_bounded_async(raw)
            .await
            .ok_or_else(|| "Стикер слишком большой или в неподдерживаемом формате.".to_owned())?;
        let bytes = tokio::task::spawn_blocking(move || {
            crate::render::encode::encode_webp_sticker(&img, true, false)
        })
        .await
        .map_err(|_| "Не удалось обработать стикер.".to_owned())?
        .map_err(|_| "Не удалось обработать стикер.".to_owned())?
        .0;
        return Ok((bytes, sticker.emoji.clone()));
    }

    // Direct photo or JPEG/PNG image document without text caption -> save raw 512px sticker (1:1 with @QuotLyBot)
    if is_caption_empty_or_emoji_only(replied.caption()) {
        if let Some(photos) = replied.photo()
            && let Some(best) = photos.iter().max_by_key(|p| p.width)
        {
            let raw = download_file_bytes(bot, &state.metrics, &best.file.id.0)
                .await
                .ok_or_else(|| "Не удалось скачать изображение.".to_owned())?;
            let img = decode_rgba_bounded_async(raw).await.ok_or_else(|| {
                "Изображение слишком большое или имеет неподдерживаемый формат.".to_owned()
            })?;
            let bytes = tokio::task::spawn_blocking(move || {
                crate::render::encode::encode_webp_sticker(&img, true, true)
            })
            .await
            .map_err(|_| "Не удалось подготовить фото для стикерпака.".to_owned())?
            .map_err(|_| "Не удалось подготовить фото для стикерпака.".to_owned())?
            .0;
            return Ok((bytes, replied.caption().map(str::to_owned)));
        }

        if let Some(doc) = replied.document()
            && let Some(mime) = doc.mime_type.as_ref()
            && matches!(mime.as_ref(), "image/jpeg" | "image/png")
        {
            let raw = download_file_bytes(bot, &state.metrics, &doc.file.id.0)
                .await
                .ok_or_else(|| "Не удалось скачать файл изображения.".to_owned())?;
            let img = decode_rgba_bounded_async(raw).await.ok_or_else(|| {
                "Изображение слишком большое или имеет неподдерживаемый формат.".to_owned()
            })?;
            let bytes = tokio::task::spawn_blocking(move || {
                crate::render::encode::encode_webp_sticker(&img, true, true)
            })
            .await
            .map_err(|_| "Не удалось подготовить файл для стикерпака.".to_owned())?
            .map_err(|_| "Не удалось подготовить файл для стикерпака.".to_owned())?
            .0;
            return Ok((bytes, replied.caption().map(str::to_owned)));
        }
    }

    // Fallback superset: render the replied message directly as a quote sticker at strict 512px max edge
    let mut archived = match archive::get_message(state.db.pool(), chat_id.0, replied.id.0).await {
        Ok(Some(row)) => row,
        _ => message_to_archived(replied),
    };
    if replied.animation().is_some() || replied.sticker().is_some() {
        let fresh = message_to_archived(replied);
        // file_id присваиваем всегда: если у свежего сообщения нет миниатюры,
        // устаревший file_id обнулится и не останется сырым MP4 или .tgs.
        archived.file_id = fresh.file_id;
        if archived.special_payload.is_none() {
            archived.special_payload = fresh.special_payload;
        }
    }
    let include_media = settings.include_media
        || replied.photo().is_some()
        || replied.document().is_some()
        || replied.animation().is_some()
        || replied.sticker().is_some();
    let bubbles = hydrate_bubbles(
        bot,
        state,
        &[archived],
        HydrateOptions {
            include_reply: settings.include_reply,
            include_media,
            text_only: false,
            allow_album_collage: include_media,
            fetch_albums_from_db: true,
            show_role_badge: settings.show_role_badge,
            show_topic_badge: settings.show_topic_badge,
            first_quote_override: None,
        },
    )
    .await;
    let twemoji_texts = collect_twemoji_texts(&bubbles);
    let twemoji_map = state
        .assets
        .prefetch_twemojis_for_texts(twemoji_texts)
        .await;
    let render_started = Instant::now();
    let rendered = match state
        .renderer
        .render(QuoteRenderJob {
            messages: bubbles,
            scale: state.cfg.quotes.default_scale.clamp(1.0, 4.0),
            style: QuoteBubbleStyle::from_db(&settings.bubble_style),
            output_format: QuoteOutputFormat::WebpSticker {
                exact_512_edge: true,
            },
            show_role_badge: settings.show_role_badge,
            show_topic_badge: settings.show_topic_badge,
            smart_crop: settings.smart_crop,
            twemoji_map,
        })
        .await
    {
        Ok(rendered) => {
            state
                .metrics
                .record_quote_render_ms(render_started.elapsed().as_millis() as u64);
            rendered
        }
        Err(_) => {
            state.metrics.record_quote_render_failure();
            return Err("Не удалось сделать цитату для стикерпака.".to_owned());
        }
    };
    Ok((rendered.bytes, None))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_pack_full_prompt(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    pack: &StickerPackRow,
    next_idx: i32,
    token: &str,
) -> AppResult<()> {
    let html = format!(
        "📦 <b>Стикерпак чата заполнен ({}/{MAX_REGULAR_STICKERS_PER_PACK})</b>\n\
         Текущий пак #{}: <a href=\"https://t.me/addstickers/{}\">{}</a>\n\n\
         Telegram ограничивает стикерпак {MAX_REGULAR_STICKERS_PER_PACK} стикерами. Выберите действие:\n\
         • удалите лишние стикеры командой <code>/qd</code> (в ответ на стикер из пака);\n\
         • переключитесь на другой пак командой <code>/qpack</code>;\n\
         • или создайте стикерпак #{next_idx} кнопкой ниже (или ответом <code>/qpack new [название]</code>).",
        pack.sticker_count,
        pack.pack_index,
        escape_html(&pack.pack_name),
        escape_html(&pack.pack_title),
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        format!("➕ Создать стикерпак #{next_idx}"),
        format!("qpack:new:{token}"),
    )]]);
    state
        .outbound
        .enqueue_ephemeral_markup_html(bot, state, chat_id, thread_id, reply_to, html, kb);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_deleted_pack_prompt(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    pack: &StickerPackRow,
    next_idx: i32,
    token: &str,
) -> AppResult<()> {
    let html = format!(
        "⚠️ Активный стикерпак #{} («{}») был удален в Telegram.\n\
         Нажмите кнопку ниже, чтобы создать стикерпак #{next_idx} с этим стикером, или переключитесь на другой пак через <code>/qpack</code>.",
        pack.pack_index,
        escape_html(&pack.pack_title),
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        format!("➕ Создать стикерпак #{next_idx}"),
        format!("qpack:new:{token}"),
    )]]);
    state
        .outbound
        .enqueue_ephemeral_markup_html(bot, state, chat_id, thread_id, reply_to, html, kb);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn send_owner_unreachable_prompt(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    pack: &StickerPackRow,
    next_idx: i32,
    token: &str,
) -> AppResult<()> {
    let html = format!(
        "⚠️ Telegram не разрешает добавлять новые стикеры в пак #{} (<a href=\"https://t.me/addstickers/{}\">{}</a>): аккаунт его владельца удален или заблокировал бота.\n\
         Удаление (<code>/qd</code>), переименование (<code>/qpack rename</code>) и сортировка (<code>/qpos</code>) для него по-прежнему работают, а для новых стикеров можно создать стикерпак #{next_idx} кнопкой ниже.",
        pack.pack_index,
        escape_html(&pack.pack_name),
        escape_html(&pack.pack_title),
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        format!("➕ Создать стикерпак #{next_idx}"),
        format!("qpack:new:{token}"),
    )]]);
    state
        .outbound
        .enqueue_ephemeral_markup_html(bot, state, chat_id, thread_id, reply_to, html, kb);
    Ok(())
}

pub(super) fn is_stickerset_full(err_text: &str) -> bool {
    let u = err_text.to_uppercase();
    u.contains("STICKERS_TOO_MUCH")
        || u.contains("TOO_MUCH")
        || u.contains("TOO MANY")
        || u.contains("STICKER SET FULL")
}

pub(super) fn is_stickerset_invalid(err_text: &str) -> bool {
    err_text.to_uppercase().contains("STICKERSET_INVALID")
}

pub(super) fn is_sticker_not_found(err_text: &str) -> bool {
    let u = err_text.to_uppercase();
    u.contains("STICKER_INVALID") || u.contains("STICKERSET_INVALID") || u.contains("NOT FOUND")
}

pub(super) fn is_owner_unavailable(err_text: &str) -> bool {
    let u = err_text.to_uppercase();
    u.contains("PEER_ID_INVALID")
        || u.contains("USER_ID_INVALID")
        || u.contains("USER_IS_DEACTIVATED")
        || u.contains("BOT WAS BLOCKED")
        || u.contains("HAVE NO ACCESS TO THE USER")
        || u.contains("USER NOT FOUND")
}

pub(super) fn is_title_invalid(err_text: &str) -> bool {
    let u = err_text.to_uppercase();
    u.contains("STICKERSET_TITLE_INVALID") || u.contains("TITLE_INVALID")
}

pub(super) fn parse_pack_name_arg(raw: &str) -> Option<String> {
    let token = raw
        .split_whitespace()
        .next()?
        .trim_matches(|c| matches!(c, '<' | '>' | '"' | '\'' | '(' | ')'));
    if token.is_empty() {
        return None;
    }

    let lower = token.to_ascii_lowercase();
    let stripped = if let Some(pos) = lower.find("addstickers/") {
        &token[pos + "addstickers/".len()..]
    } else if lower.contains("://") || lower.starts_with("t.me/") || lower.starts_with("telegram.")
    {
        return None;
    } else {
        token
    };

    let clean = stripped.split(['?', '#', '/']).next().unwrap_or("").trim();

    if clean.is_empty() || clean.len() > 64 {
        return None;
    }
    let mut chars = clean.chars();
    let first = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    if !clean.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    Some(clean.to_owned())
}

pub(super) fn make_pack_name(chat_id: i64, index: i64, bot_username: &str) -> String {
    let prefix = if chat_id < 0 {
        format!("g{}", chat_id.unsigned_abs())
    } else {
        format!("u{chat_id}")
    };
    let clean_bot: String = bot_username
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    let candidate = format!("{prefix}_p{index}_by_{clean_bot}");
    // Telegram pack name max length is 64 chars
    if candidate.len() <= 64 {
        candidate
    } else {
        let suffix = format!("_p{index}_by_{clean_bot}");
        let keep = 64usize.saturating_sub(suffix.len()).max(2);
        format!("{}{}", &prefix[..keep.min(prefix.len())], suffix)
    }
}

pub(super) fn build_default_pack_title(
    chat_title: &str,
    pack_index: i32,
    bot_username: &str,
) -> String {
    let clean_chat: String = chat_title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned();
    let base_chat = if clean_chat.is_empty() {
        "Цитаты чата"
    } else {
        clean_chat.as_str()
    };

    let long_suffix = format!(" · цитаты #{pack_index} (@{bot_username})");
    let suffix = if long_suffix.chars().count() <= MAX_PACK_TITLE_CHARS - 8 {
        long_suffix
    } else {
        format!(" #{pack_index} (@{bot_username})")
    };

    let suffix_len = suffix.chars().count();
    if suffix_len >= MAX_PACK_TITLE_CHARS {
        return suffix.chars().take(MAX_PACK_TITLE_CHARS).collect();
    }
    let max_prefix = MAX_PACK_TITLE_CHARS - suffix_len;
    let prefix: String = base_chat.chars().take(max_prefix).collect();
    let prefix = prefix.trim_end();
    if prefix.is_empty() {
        format!("Чат{suffix}")
            .chars()
            .take(MAX_PACK_TITLE_CHARS)
            .collect()
    } else {
        format!("{prefix}{suffix}")
    }
}

pub(super) fn sanitize_custom_pack_title(raw: &str) -> Result<String, String> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let len = cleaned.chars().count();
    if len == 0 {
        return Err("Укажите новое название стикерпака (от 1 до 64 символов).".to_owned());
    }
    if len > MAX_PACK_TITLE_CHARS {
        return Err(format!(
            "Название слишком длинное ({len}/{MAX_PACK_TITLE_CHARS} символов). Сократите его до {MAX_PACK_TITLE_CHARS} символов."
        ));
    }
    Ok(cleaned)
}

pub(super) fn parse_rename_args(rest: &str) -> (Option<i32>, &str) {
    let trimmed = rest.trim();
    if let Some(after_hash) = trimmed.strip_prefix('#')
        && let Some((num_part, title_part)) = after_hash.split_once(char::is_whitespace)
        && let Ok(idx) = num_part.parse::<i32>()
        && idx > 0
    {
        return (Some(idx), title_part.trim());
    }
    (None, trimmed)
}

fn is_emoji_grapheme(g: &str) -> bool {
    if g.is_ascii() {
        return false;
    }
    g.chars().any(|c| {
        let cp = c as u32;
        matches!(
            cp,
            0x203C
                | 0x2049
                | 0x20E3
                | 0x2122
                | 0x2139
                | 0x2194..=0x21AA
                | 0x2300..=0x23FF
                | 0x24C2
                | 0x25AA..=0x25AB
                | 0x25B6
                | 0x25C0
                | 0x25FB..=0x25FE
                | 0x2600..=0x27BF
                | 0x2934..=0x2935
                | 0x2B05..=0x2B07
                | 0x2B1B..=0x2B1C
                | 0x2B50
                | 0x2B55
                | 0x3030
                | 0x303D
                | 0x3297
                | 0x3299
                | 0x1F000..=0x1FAFF
        )
    })
}

pub(super) fn is_caption_empty_or_emoji_only(caption: Option<&str>) -> bool {
    let Some(text) = caption else {
        return true;
    };
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    trimmed
        .graphemes(true)
        .filter(|g| !g.chars().all(char::is_whitespace))
        .all(is_emoji_grapheme)
}

pub(super) fn extract_emoji_list(
    args: &str,
    source_emoji: Option<&str>,
    fallback: &str,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for input in [Some(args), source_emoji].into_iter().flatten() {
        for g in input.graphemes(true) {
            if is_emoji_grapheme(g) && seen.insert(g.to_owned()) {
                out.push(g.to_owned());
                if out.len() >= MAX_STICKER_EMOJIS {
                    return out;
                }
            }
        }
    }

    if out.is_empty() {
        for g in fallback.graphemes(true) {
            if is_emoji_grapheme(g) && seen.insert(g.to_owned()) {
                out.push(g.to_owned());
                if out.len() >= MAX_STICKER_EMOJIS {
                    break;
                }
            }
        }
    }

    if out.is_empty() {
        out.push("💜".to_owned());
    }
    out
}
