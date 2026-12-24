use crate::bot::avatar::{fetch_user_active_emoji_status_id, fetch_user_avatar};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use futures_util::stream::{self, StreamExt};
use image::RgbaImage;
use teloxide::prelude::*;
use teloxide::types::{CustomEmojiId, ThreadId};
use tracing::{debug, warn};
use unicode_segmentation::UnicodeSegmentation;

use crate::bot::commands::{QuoteFlagOutput, parse_quote_flags};
use crate::bot::telegram::{
    convert_message_entities, delete_button_markup, download_file_bytes,
    download_file_bytes_limited, extract_forward_json, extract_media_info, extract_quote_entities,
    extract_special_card, extract_sticker_meta_json, is_forum_chat, is_group_chat,
    lookup_command_owner, record_bot_message_owner, record_bot_message_trigger, resolve_role_badge,
    send_ephemeral_html, send_png_photo_with_markup, send_webp_sticker,
};
use crate::bot::{AppBot, AppState};
use crate::db::archive::{self, ArchivedMessage, UserRow};
use crate::db::quotes;
use crate::error::AppResult;
use crate::features::stats::effective_reply_parent;
use crate::observability::Metrics;
use crate::render::assets::{
    AssetCache, CEMOJI_CACHE_MAX_EDGE, CachedImageLookup, decode_and_cap_rgba_with_metrics,
    decode_quote_attachment_with_metrics,
};
use crate::render::{
    PartialQuoteMode, QuoteBubbleInput, QuoteBubbleStyle, QuoteEntity, QuoteEntityKind,
    QuoteMediaKind, QuoteOutputFormat, QuoteRenderJob, QuoteReplyPreview, QuoteSpecialCard,
    QuoteStatusEmoji, QuotedFragment,
};

pub(super) const QUOTE_BUSY: &str = "Бот уже готовит цитаты. Попробуйте через несколько секунд.";
const MAX_QUOTE_PREVIEWS: usize = 20;
const MAX_QUOTE_PREVIEW_EDGE: u32 = 768;
const MAX_DOCUMENT_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ATTACHMENT_THUMBNAIL_BYTES: usize = 1024 * 1024;

fn image_document_hint(name: &str, mime: Option<&str>) -> bool {
    match mime {
        Some("image/jpeg" | "image/png" | "image/webp" | "image/gif") => true,
        None | Some("application/octet-stream") => Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "jpg" | "jpeg" | "png" | "webp" | "gif"
                )
            }),
        _ => false,
    }
}

/// Any picture sent as a file, decodable or not. Its Telegram thumbnail and its own
/// content both show the same image, so a rendered preview already represents it.
fn is_image_file(name: &str, mime: Option<&str>) -> bool {
    match mime {
        Some(mime) if mime.starts_with("image/") => true,
        None | Some("application/octet-stream") => Path::new(name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "jpg"
                        | "jpeg"
                        | "png"
                        | "webp"
                        | "gif"
                        | "bmp"
                        | "heic"
                        | "heif"
                        | "avif"
                        | "tif"
                        | "tiff"
                )
            }),
        _ => false,
    }
}

type PreviewFile = (String, Option<usize>);

fn preview_file(
    message: &ArchivedMessage,
    special: Option<&QuoteSpecialCard>,
) -> Option<PreviewFile> {
    match special {
        Some(QuoteSpecialCard::Document {
            thumbnail_file_id,
            file_name,
            mime,
            size_bytes,
        }) => thumbnail_file_id
            .clone()
            .map(|id| (id, Some(MAX_ATTACHMENT_THUMBNAIL_BYTES)))
            .or_else(|| {
                if !image_document_hint(file_name, mime.as_deref())
                    || (*size_bytes as usize) > MAX_DOCUMENT_IMAGE_BYTES
                {
                    return None;
                }
                Some((message.file_id.clone()?, Some(MAX_DOCUMENT_IMAGE_BYTES)))
            }),
        Some(QuoteSpecialCard::Audio {
            thumbnail_file_id, ..
        }) => thumbnail_file_id
            .clone()
            .map(|id| (id, Some(MAX_ATTACHMENT_THUMBNAIL_BYTES))),
        _ if has_quote_preview(&message.media_type) => Some((message.file_id.clone()?, None)),
        _ => None,
    }
}

fn parse_special_card(message: &ArchivedMessage) -> Option<QuoteSpecialCard> {
    message
        .special_payload
        .as_ref()
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .or_else(|| {
            (message.media_type == "document").then(|| QuoteSpecialCard::Document {
                file_name: "Файл".to_owned(),
                size_bytes: 0,
                mime: None,
                thumbnail_file_id: None,
            })
        })
}

fn has_quote_preview(media_type: &str) -> bool {
    matches!(
        media_type,
        "photo" | "sticker" | "video" | "video_note" | "animation"
    )
}

/// Handle `/q` command in group or DM.
pub async fn handle_quote_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    let Some(replied) = msg
        .reply_to_message()
        .filter(|r| !(msg.is_topic_message && Some(r.id.0) == msg.thread_id.map(|t| t.0.0)))
    else {
        let messages = &state.cfg.messages;
        let intro = if msg.chat.is_private() {
            &messages.quote_private_intro
        } else {
            &messages.quote_group_intro
        };
        let hint = format!("{intro}\n{}", messages.quote_examples);
        send_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), &hint).await?;
        return Ok(());
    };

    let Ok(_permit) = state.renderer.try_admit() else {
        return send_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), QUOTE_BUSY).await;
    };

    let settings =
        quotes::get_or_default_settings(state.db.pool(), chat_id.0, state.cfg.quotes.default_scale)
            .await?;
    let flags = parse_quote_flags(args, &settings, state.cfg.quotes.max_messages);
    let filter_by_thread = is_forum_chat(&msg.chat);

    let count = flags.count.unsigned_abs() as usize;
    let mut archived_list = if count == 1 {
        archive::get_message(state.db.pool(), chat_id.0, replied.id.0)
            .await?
            .into_iter()
            .collect()
    } else {
        let pool = state.db.pool();
        let thread_id = replied.thread_id.map(|t| t.0.0);
        let limit = count as i64;
        if flags.count > 0 {
            archive::get_messages_forward(
                pool,
                chat_id.0,
                replied.id.0,
                filter_by_thread,
                thread_id,
                limit,
            )
            .await?
        } else {
            archive::get_messages_backward(
                pool,
                chat_id.0,
                replied.id.0,
                filter_by_thread,
                thread_id,
                limit,
            )
            .await?
        }
    };
    if !archived_list
        .iter()
        .any(|row| row.message_id == replied.id.0)
    {
        let target = message_to_archived(replied);
        if flags.count > 0 {
            archived_list.insert(0, target);
        } else {
            archived_list.push(target);
            archived_list.reverse();
        }

        let mut keys = HashSet::new();
        archived_list.retain(|row| {
            let key = row.bubble_key().map(str::to_owned);
            if keys.len() < count {
                keys.insert(key);
                true
            } else {
                keys.contains(&key)
            }
        });
        if flags.count < 0 {
            archived_list.reverse();
        }
    }

    let refresh_special = replied.document().is_some()
        || replied.audio().is_some()
        || replied.contact().is_some()
        || replied.location().is_some()
        || replied.venue().is_some();
    let refresh_media = replied.animation().is_some() || replied.sticker().is_some();
    if (refresh_special || refresh_media)
        && let Some(row) = archived_list
            .iter_mut()
            .find(|row| row.message_id == replied.id.0)
    {
        let fresh = message_to_archived(replied);
        if refresh_special {
            row.special_payload = fresh.special_payload;
        } else if refresh_media {
            // file_id обновляем всегда: если у свежего сообщения нет миниатюры,
            // он должен стать None и стереть устаревший сырой MP4 или .tgs.
            row.file_id = fresh.file_id;
            if row.special_payload.is_none() {
                row.special_payload = fresh.special_payload;
            }
        }
    }

    let partial_mode = PartialQuoteMode::from_db(&settings.partial_quote_mode);
    let first_quote_override = if flags.count.abs() == 1 && partial_mode != PartialQuoteMode::Off {
        msg.quote().filter(|q| !q.text.trim().is_empty()).map(|q| {
            (
                partial_mode,
                QuotedFragment {
                    text: q.text.clone(),
                    entities: convert_message_entities(&q.entities),
                },
            )
        })
    } else {
        None
    };

    let single_album_auto = flags.count.abs() == 1
        && !flags.text_only
        && archived_list
            .first()
            .and_then(|m| m.media_group_id.as_deref())
            .is_some();

    let (bubbles, avatar_user_ids) = hydrate_bubbles_with_avatars(
        bot,
        state,
        &archived_list,
        HydrateOptions {
            include_reply: flags.include_reply,
            include_media: flags.include_media,
            text_only: flags.text_only,
            allow_album_collage: !flags.text_only && (flags.include_media || single_album_auto),
            fetch_albums_from_db: true,
            show_role_badge: settings.show_role_badge,
            show_topic_badge: settings.show_topic_badge,
            first_quote_override,
        },
    )
    .await;

    let output_format = match flags.output_mode {
        QuoteFlagOutput::Sticker => QuoteOutputFormat::WebpSticker {
            exact_512_edge: false,
        },
        QuoteFlagOutput::BackdropPhoto => QuoteOutputFormat::BackdropPhoto {
            backdrop: flags.backdrop,
        },
    };

    let is_group = is_group_chat(&msg.chat);
    let reply_target = if is_group { replied.id } else { msg.id };
    let keep_fallback_text = !is_group
        || state
            .chat_settings()
            .archive_texts_enabled(chat_id.0)
            .await
            .unwrap_or(true);
    let stored_ctx = super::actions::StoredQuoteContext {
        message_ids: archived_list.iter().map(|m| m.message_id).collect(),
        fallback_bubbles: if keep_fallback_text {
            avatar_user_ids
                .iter()
                .zip(&bubbles)
                .map(|(uid, b)| super::actions::StoredFallbackBubble {
                    sender_id: b.sender_id,
                    sender_name: b.sender_name.clone(),
                    text: b.text.clone(),
                    avatar_user_id: *uid,
                })
                .collect()
        } else {
            Vec::new()
        },
        include_reply: flags.include_reply,
        include_media: flags.include_media,
        text_only: flags.text_only,
        smart_crop: flags.smart_crop,
        show_role_badge: settings.show_role_badge,
        show_topic_badge: settings.show_topic_badge,
        style: flags.style.as_db().to_owned(),
        backdrop: flags.backdrop.as_db().to_owned(),
        sticker_emoji: settings.sticker_emoji.clone(),
        is_group,
        command_message_id: is_group.then_some(msg.id.0),
    };

    let linked_cleanup_scheduled = is_group
        && state
            .chat_settings()
            .auto_cleanup_secs(chat_id.0)
            .await
            .unwrap_or(0)
            > 0;
    let sent_ok = render_and_send_quote(
        bot,
        state,
        chat_id,
        thread_id,
        Some(reply_target),
        bubbles,
        flags.style,
        output_format,
        settings.show_role_badge,
        settings.show_topic_badge,
        flags.smart_crop,
        Some((&stored_ctx, Some(replied.id.0))),
        if is_group { Some(msg.id) } else { None },
    )
    .await?;

    if sent_ok
        && !linked_cleanup_scheduled
        && is_group
        && state
            .chat_settings()
            .delete_trigger_commands(chat_id.0)
            .await
            .unwrap_or(false)
    {
        let _ = bot.delete_message(chat_id, msg.id).await;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn render_and_send_quote(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    bubbles: Vec<QuoteBubbleInput>,
    style: QuoteBubbleStyle,
    output_format: QuoteOutputFormat,
    show_role_badge: bool,
    show_topic_badge: bool,
    smart_crop: bool,
    quote_ctx: Option<(&super::actions::StoredQuoteContext, Option<i32>)>,
    command_msg_id: Option<teloxide::types::MessageId>,
) -> AppResult<bool> {
    let twemoji_texts = collect_twemoji_texts(&bubbles);
    let twemoji_map = state
        .assets
        .prefetch_twemojis_for_texts(twemoji_texts)
        .await;

    let started = Instant::now();
    let job = QuoteRenderJob {
        messages: bubbles,
        scale: state.cfg.quotes.default_scale.clamp(1.0, 4.0),
        style,
        output_format,
        show_role_badge,
        show_topic_badge,
        smart_crop,
        twemoji_map,
    };

    let rendered = match state.renderer.render(job).await {
        Ok(r) => {
            state
                .metrics
                .record_quote_render_ms(started.elapsed().as_millis() as u64);
            r
        }
        Err(err) => {
            state.metrics.record_quote_render_failure();
            warn!(target: super::LOG_TARGET, error = %err, "quote render failed");
            let _ = send_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                reply_to,
                "Не удалось сделать цитату. Попробуйте еще раз.",
            )
            .await
            .inspect_err(|err| state.metrics.record_app_error(err));
            return Ok(false);
        }
    };

    match rendered.format {
        QuoteOutputFormat::BackdropPhoto { .. } => {
            let group_with_trigger = chat_id.0 < 0 && command_msg_id.is_some();
            let owner_uid = if group_with_trigger {
                lookup_command_owner(state, chat_id, command_msg_id)
            } else {
                None
            };
            let markup = if group_with_trigger {
                Some(delete_button_markup(owner_uid.unwrap_or(0), None))
            } else {
                None
            };
            let sent = send_png_photo_with_markup(
                bot,
                &state.metrics,
                chat_id,
                thread_id,
                reply_to,
                rendered.bytes,
                markup,
            )
            .await?;
            if group_with_trigger {
                record_bot_message_owner(state, chat_id, sent.id, owner_uid);
                record_bot_message_trigger(state, chat_id, sent.id, command_msg_id);
            }
            let _ = crate::bot::telegram::schedule_content_message_cleanup(
                bot,
                state,
                chat_id,
                sent.id,
                command_msg_id,
                command_msg_id.or(Some(sent.id)),
            )
            .await;
        }
        QuoteOutputFormat::WebpSticker { .. } => {
            if let Some((ctx, source_msg_id)) = quote_ctx {
                // Стикер и панель кнопок отправляются отдельными сообщениями:
                // на нативном macOS Telegram кнопки под самим стикером сразу не видны.
                super::actions::send_quote_sticker_with_controls(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    reply_to,
                    rendered.bytes,
                    ctx,
                    source_msg_id,
                    command_msg_id,
                )
                .await?;
            } else {
                let sent = send_webp_sticker(
                    bot,
                    &state.metrics,
                    chat_id,
                    thread_id,
                    reply_to,
                    rendered.bytes,
                )
                .await?;
                let _ = crate::bot::telegram::schedule_content_message_cleanup(
                    bot,
                    state,
                    chat_id,
                    sent.id,
                    command_msg_id,
                    command_msg_id.or(Some(sent.id)),
                )
                .await;
            }
        }
    }
    Ok(true)
}

pub(super) fn collect_twemoji_texts(bubbles: &[QuoteBubbleInput]) -> Vec<&str> {
    let mut texts: Vec<&str> = Vec::new();
    for b in bubbles {
        texts.push(b.sender_name.as_str());
        texts.push(b.text.as_str());
        if let Some(ref topic) = b.topic_name {
            texts.push(topic.as_str());
        }
        if let Some(ref rep) = b.reply {
            texts.push(rep.snippet.as_str());
        }
        if let Some(ref frag) = b.quoted_fragment {
            texts.push(frag.text.as_str());
        }
        if let Some(ref spec) = b.special {
            match spec {
                QuoteSpecialCard::Poll {
                    question, options, ..
                } => {
                    texts.push(question.as_str());
                    for opt in options {
                        texts.push(opt.text.as_str());
                    }
                }
                QuoteSpecialCard::Service { text } => texts.push(text.as_str()),
                QuoteSpecialCard::Audio {
                    title, performer, ..
                } => {
                    texts.push(title.as_str());
                    if let Some(p) = performer {
                        texts.push(p.as_str());
                    }
                }
                QuoteSpecialCard::Giveaway { title, subtitle } => {
                    texts.push(title.as_str());
                    texts.push(subtitle.as_str());
                }
                QuoteSpecialCard::Location { title, address, .. } => {
                    if let Some(t) = title {
                        texts.push(t.as_str());
                    }
                    if let Some(a) = address {
                        texts.push(a.as_str());
                    }
                }
                QuoteSpecialCard::Story { chat_title } => texts.push(chat_title.as_str()),
                QuoteSpecialCard::Contact { name, .. } => texts.push(name.as_str()),
                QuoteSpecialCard::Document { file_name, .. } => texts.push(file_name.as_str()),
                QuoteSpecialCard::Voice { .. } | QuoteSpecialCard::VideoNote { .. } => {}
            }
        }
    }
    texts
}

pub(super) struct HydrateOptions {
    pub(super) include_reply: bool,
    pub(super) include_media: bool,
    pub(super) text_only: bool,
    pub(super) allow_album_collage: bool,
    pub(super) fetch_albums_from_db: bool,
    pub(super) show_role_badge: bool,
    pub(super) show_topic_badge: bool,
    pub(super) first_quote_override: Option<(PartialQuoteMode, QuotedFragment)>,
}

struct BubbleSource {
    primary: ArchivedMessage,
    album_file_ids: Vec<PreviewFile>,
    quoted_override: Option<(PartialQuoteMode, QuotedFragment)>,
}

async fn collapse_album_sources(
    pool: &sqlx::PgPool,
    items: &[ArchivedMessage],
    opts: &HydrateOptions,
) -> Vec<BubbleSource> {
    let mut out = Vec::with_capacity(items.len());
    let mut seen_groups: HashSet<String> = HashSet::new();

    for msg in items {
        if let Ok(mgid) = msg.bubble_key() {
            if !seen_groups.insert(mgid.to_owned()) {
                continue;
            }
            let mut album_rows: Vec<ArchivedMessage> = if opts.fetch_albums_from_db {
                archive::get_album_messages(pool, msg.chat_id, mgid, 10)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            // Merge in-memory items from the same media_group_id (covers DM forwards and unarchived items)
            for cand in items {
                if cand.media_group_id.as_deref() == Some(mgid)
                    && !album_rows.iter().any(|r| r.message_id == cand.message_id)
                {
                    album_rows.push(cand.clone());
                }
            }
            album_rows.sort_by_key(|r| r.message_id);

            let mut primary = album_rows.first().cloned().unwrap_or_else(|| msg.clone());

            // Caption in Telegram albums can live on any item (usually the first)
            if primary.text.as_deref().is_none_or(|t| t.trim().is_empty())
                && let Some(with_text) = album_rows
                    .iter()
                    .find(|r| r.text.as_deref().is_some_and(|t| !t.trim().is_empty()))
            {
                primary.text = with_text.text.clone();
                primary.entities = with_text.entities.clone();
            }

            let mut album_file_ids = Vec::new();
            if opts.allow_album_collage {
                for r in &album_rows {
                    let special = parse_special_card(r);
                    if let Some(file) = preview_file(r, special.as_ref())
                        && !album_file_ids.contains(&file)
                    {
                        album_file_ids.push(file);
                    }
                }
            }
            // Only treat as a collage when 2+ media items exist
            if album_file_ids.len() < 2 {
                album_file_ids.clear();
            }

            out.push(BubbleSource {
                primary,
                album_file_ids,
                quoted_override: None,
            });
        } else {
            out.push(BubbleSource {
                primary: msg.clone(),
                album_file_ids: Vec::new(),
                quoted_override: None,
            });
        }
    }

    if let Some(first) = out.first_mut() {
        first.quoted_override = opts.first_quote_override.clone();
    }

    out
}

/// Batch DB queries and concurrently hydrate avatars, Premium emoji statuses,
/// custom emojis, role badges, Forum topics, special cards, and media/albums
/// across all bubbles. Returns the bubbles plus the per-bubble avatar owner id
/// (used by `StoredFallbackBubble` to restore avatars on the fallback path).
pub(super) async fn hydrate_bubbles_with_avatars(
    bot: &AppBot,
    state: &AppState,
    items: &[ArchivedMessage],
    opts: HydrateOptions,
) -> (Vec<QuoteBubbleInput>, Vec<Option<i64>>) {
    if items.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let pool = state.db.pool();
    let sources = collapse_album_sources(pool, items, &opts).await;
    if sources.is_empty() {
        return (Vec::new(), Vec::new());
    }

    // 1. Parse entities & special cards once per bubble source
    let parsed_entities: Vec<Vec<QuoteEntity>> = sources
        .iter()
        .map(|src| {
            src.primary
                .entities
                .as_ref()
                .and_then(|v| serde_json::from_value::<Vec<QuoteEntity>>(v.clone()).ok())
                .unwrap_or_default()
        })
        .collect();

    let parsed_specials: Vec<_> = sources
        .iter()
        .map(|src| parse_special_card(&src.primary))
        .collect();

    // 2. Batch-fetch reply parent messages (1 DB round-trip per chat)
    let mut reply_parents: HashMap<(i64, i32), ArchivedMessage> = HashMap::new();
    if opts.include_reply {
        let mut by_chat: HashMap<i64, Vec<i32>> = HashMap::new();
        for src in &sources {
            if let Some(pid) = effective_reply_parent(&src.primary) {
                by_chat.entry(src.primary.chat_id).or_default().push(pid);
            }
        }
        for (cid, mut pids) in by_chat {
            pids.sort_unstable();
            pids.dedup();
            if let Ok(rows) = archive::get_messages_by_ids(pool, cid, &pids).await {
                for r in rows {
                    reply_parents.insert((r.chat_id, r.message_id), r);
                }
            }
        }
    }

    // 2b. Batch-fetch Forum topic titles (1 DB round-trip per chat)
    let mut topic_names: HashMap<(i64, i32), String> = HashMap::new();
    if opts.show_topic_badge {
        let mut by_chat: HashMap<i64, Vec<i32>> = HashMap::new();
        for src in &sources {
            if src.primary.chat_id < 0
                && src.primary.is_topic_message
                && let Some(tid) = src.primary.message_thread_id
            {
                by_chat.entry(src.primary.chat_id).or_default().push(tid);
            }
        }
        for (cid, mut tids) in by_chat {
            tids.sort_unstable();
            tids.dedup();
            if let Ok(map) = archive::get_forum_topics_map(pool, cid, &tids).await {
                for (tid, name) in map {
                    topic_names.insert((cid, tid), name);
                }
            }
        }
    }

    // 3. Batch-fetch all referenced users (items + reply parents) in 1 DB query
    let mut user_ids: Vec<i64> = Vec::new();
    for src in &sources {
        if src.primary.forward_origin.is_none()
            && let Some(uid) = src.primary.user_id
        {
            user_ids.push(uid);
        }
    }
    for parent in reply_parents.values() {
        if parent.forward_origin.is_none()
            && let Some(uid) = parent.user_id
        {
            user_ids.push(uid);
        }
    }
    user_ids.sort_unstable();
    user_ids.dedup();
    let users_map = archive::get_users_map(pool, &user_ids)
        .await
        .unwrap_or_default();

    let identities: Vec<(i64, String, Option<i64>)> = sources
        .iter()
        .map(|src| resolve_sender_identity_cached(&users_map, &src.primary))
        .collect();

    let avatar_uids: Vec<i64> = identities
        .iter()
        .filter_map(|(_, _, uid)| *uid)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();

    let role_targets: Vec<(i64, i64)> = if opts.show_role_badge {
        sources
            .iter()
            .filter(|src| src.primary.chat_id < 0 && src.primary.forward_origin.is_none())
            .filter_map(|src| src.primary.user_id.map(|uid| (src.primary.chat_id, uid)))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect()
    } else {
        Vec::new()
    };

    let mut all_cemoji_ids: HashSet<String> = parsed_entities
        .iter()
        .flat_map(|list| list.iter())
        .filter_map(|ent| match &ent.kind {
            QuoteEntityKind::CustomEmoji(id) => Some(id.clone()),
            _ => None,
        })
        .collect();
    for src in &sources {
        if let Some((_, ref frag)) = src.quoted_override {
            for ent in &frag.entities {
                if let QuoteEntityKind::CustomEmoji(id) = &ent.kind {
                    all_cemoji_ids.insert(id.clone());
                }
            }
        }
    }

    // Collect single media, album items, and VideoNote circular thumbnails (unless /q t text-only)
    let primary_previews: Vec<Option<PreviewFile>> = sources
        .iter()
        .zip(&parsed_specials)
        .map(|(src, special)| {
            let video_note = src.primary.media_type == "video_note";
            (!opts.text_only && (opts.include_media || (src.primary.chat_id < 0 && video_note)))
                .then(|| preview_file(&src.primary, special.as_ref()))
                .flatten()
        })
        .collect();
    let mut seen_media = HashSet::new();
    let mut media_file_ids = Vec::new();
    if !opts.text_only {
        'previews: for index in 0..MAX_QUOTE_PREVIEWS {
            for (src, primary_preview) in sources.iter().zip(&primary_previews) {
                let file = if src.album_file_ids.is_empty() && index == 0 {
                    primary_preview.clone()
                } else {
                    src.album_file_ids.get(index).cloned()
                };
                if let Some(file) = file
                    && seen_media.insert(file.clone())
                {
                    media_file_ids.push(file);
                    if media_file_ids.len() == MAX_QUOTE_PREVIEWS {
                        break 'previews;
                    }
                }
            }
        }
    }

    // 4. Run avatar+status, role and media waves concurrently; the cemoji
    // batch starts only after status ids are known (getChat коалесцируется,
    // так что это ровно один getCustomEmojiStickers-батч).
    let avatars_fut = async {
        let fetched: Vec<(i64, Option<Arc<RgbaImage>>, Option<String>)> = stream::iter(avatar_uids)
            .map(|uid| async move {
                let (avatar, status_id) = tokio::join!(
                    fetch_user_avatar(bot, state, uid),
                    fetch_user_active_emoji_status_id(bot, state, uid),
                );
                (uid, avatar, status_id)
            })
            .buffer_unordered(2)
            .collect()
            .await;
        let mut avatars = HashMap::with_capacity(fetched.len());
        let mut status_ids = HashMap::with_capacity(fetched.len());
        for (uid, avatar, status_id) in fetched {
            if let Some(img) = avatar {
                avatars.insert(uid, img);
            }
            if let Some(status_id) = status_id {
                status_ids.insert(uid, status_id);
            }
        }
        (avatars, status_ids)
    };

    let roles_fut = async {
        let fetched: Vec<((i64, i64), Option<String>)> = stream::iter(role_targets)
            .map(|(cid, uid)| async move {
                (
                    (cid, uid),
                    resolve_role_badge(bot, pool, &state.metrics, cid, uid).await,
                )
            })
            .buffer_unordered(8)
            .collect()
            .await;
        let mut map = HashMap::with_capacity(fetched.len());
        for (k, badge) in fetched {
            if let Some(badge) = badge {
                map.insert(k, badge);
            }
        }
        map
    };

    let media_fut = async {
        let fetched: Vec<(PreviewFile, Option<Arc<RgbaImage>>)> = stream::iter(media_file_ids)
            .map(|file| async move {
                let (fid, limit) = &file;
                let image = if let Some(limit) = limit {
                    match download_file_bytes_limited(bot, &state.metrics, fid, *limit).await {
                        Some(bytes) => {
                            decode_quote_attachment_with_metrics(
                                bytes,
                                MAX_QUOTE_PREVIEW_EDGE,
                                Some(&state.metrics),
                            )
                            .await
                        }
                        None => None,
                    }
                } else {
                    match download_file_bytes(bot, &state.metrics, fid).await {
                        Some(bytes) => {
                            decode_and_cap_rgba_with_metrics(
                                bytes,
                                Some(MAX_QUOTE_PREVIEW_EDGE),
                                Some(&state.metrics),
                            )
                            .await
                        }
                        None => None,
                    }
                };
                (file, image.map(Arc::new))
            })
            .buffer_unordered(1)
            .collect()
            .await;
        let mut map = HashMap::with_capacity(fetched.len());
        for (fid, img) in fetched {
            if let Some(img) = img {
                map.insert(fid, img);
            }
        }
        map
    };

    let avatars_and_cemojis_fut = async {
        let (avatars, status_ids) = avatars_fut.await;
        for status_id in status_ids.values() {
            all_cemoji_ids.insert(status_id.clone());
        }
        let cemojis = fetch_custom_emojis_batch(bot, state, all_cemoji_ids).await;
        (avatars, status_ids, cemojis)
    };

    let ((avatars_map, status_ids_map, cemojis_map), roles_map, media_map) =
        tokio::join!(avatars_and_cemojis_fut, roles_fut, media_fut);

    // 5. Assemble bubbles in original message order
    let avatar_user_ids: Vec<Option<i64>> = identities.iter().map(|(_, _, uid)| *uid).collect();
    let mut bubbles = Vec::with_capacity(sources.len());
    for (
        (((src, mut entities), mut special), (sender_id, sender_name, avatar_uid)),
        primary_preview,
    ) in sources
        .into_iter()
        .zip(parsed_entities)
        .zip(parsed_specials)
        .zip(identities)
        .zip(primary_previews)
    {
        let msg = &src.primary;
        let role_badge = if opts.show_role_badge && msg.chat_id < 0 && msg.forward_origin.is_none()
        {
            msg.user_id
                .and_then(|uid| roles_map.get(&(msg.chat_id, uid)).cloned())
        } else {
            None
        };

        let topic_name = if opts.show_topic_badge && msg.chat_id < 0 && msg.is_topic_message {
            msg.message_thread_id
                .and_then(|tid| topic_names.get(&(msg.chat_id, tid)).cloned())
        } else {
            None
        };

        let avatar_rgba = avatar_uid.and_then(|uid| avatars_map.get(&uid).cloned());

        let emoji_status = avatar_uid
            .and_then(|uid| status_ids_map.get(&uid))
            .and_then(|cid| cemojis_map.get(cid))
            .map(|ce| QuoteStatusEmoji {
                image: Arc::clone(&ce.image),
                needs_repainting: ce.needs_repainting,
            });

        let reply = if opts.include_reply {
            effective_reply_parent(msg)
                .and_then(|pid| reply_parents.get(&(msg.chat_id, pid)))
                .map(|parent| {
                    let (pid, pname, _) = resolve_sender_identity_cached(&users_map, parent);
                    let snippet = parent
                        .text
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| media_placeholder_label(&parent.media_type).to_owned());
                    QuoteReplyPreview {
                        author_id: pid,
                        author_name: pname,
                        snippet,
                    }
                })
        } else {
            None
        };

        let album_media: Vec<Arc<RgbaImage>> = if !opts.text_only && !src.album_file_ids.is_empty()
        {
            src.album_file_ids
                .iter()
                .filter_map(|file| media_map.get(file).cloned())
                .collect()
        } else {
            Vec::new()
        };

        let mut media_rgba = if album_media.len() < 2 {
            primary_preview
                .as_ref()
                .and_then(|file| media_map.get(file).cloned())
        } else {
            None
        };

        // Sticker without a decodable preview: try the archived sticker emoji as
        // a Twemoji fallback; otherwise the text placeholder below stays.
        if !opts.text_only
            && opts.include_media
            && msg.media_type == "sticker"
            && media_rgba.is_none()
        {
            let sticker_emoji = msg.special_payload.as_ref().and_then(|sp| {
                if sp.get("kind").and_then(|v| v.as_str()) != Some("sticker_meta") {
                    return None;
                }
                sp.get("emoji").and_then(|v| v.as_str())
            });
            let first_grapheme = sticker_emoji.and_then(|e| e.trim().graphemes(true).next());
            if let Some(g) = first_grapheme
                && let Some(img) = state.assets.get_twemoji(g).await
            {
                debug!(grapheme = %g, "quote sticker preview fell back to Twemoji");
                media_rgba = Some(img);
            } else {
                debug!(
                    chat_id = msg.chat_id,
                    message_id = msg.message_id,
                    "quote sticker preview unavailable; keeping text placeholder"
                );
            }
        }

        // Resolve the media kind BEFORE the document card may be cleared below.
        let media_kind = if msg.media_type == "sticker" {
            QuoteMediaKind::Sticker
        } else if msg.media_type == "animation"
            || (msg.media_type == "document"
                && matches!(
                    special.as_ref(),
                    Some(QuoteSpecialCard::Document {
                        file_name,
                        mime,
                        ..
                    }) if mime.as_deref().is_some_and(|m| m.eq_ignore_ascii_case("image/gif"))
                        || file_name.to_ascii_lowercase().ends_with(".gif")
                ))
        {
            QuoteMediaKind::Gif
        } else {
            QuoteMediaKind::Photo
        };

        // A picture sent as a file is already rendered as embedded media (from its
        // Telegram thumbnail or its own content); the document card below it would
        // only repeat the picture. Other files keep their card next to a thumbnail.
        if document_card_duplicates_media(media_rgba.is_some(), special.as_ref()) {
            special = None;
        }

        // For `/q t` (text-only), suppress special card when plain text exists
        if opts.text_only && msg.text.as_deref().is_some_and(|t| !t.trim().is_empty()) {
            special = None;
        }

        let mut quoted_fragment = None;
        let mut text = match msg.text.as_deref() {
            Some(t) if !t.trim().is_empty() => t.to_owned(),
            _ if !album_media.is_empty() || media_rgba.is_some() || special.is_some() => {
                String::new()
            }
            _ => media_placeholder_label(&msg.media_type).to_owned(),
        };

        // Apply Telegram highlighted partial quote (`Message.quote()`)
        if let Some((mode, frag)) = src.quoted_override {
            match mode {
                PartialQuoteMode::Framed => {
                    quoted_fragment = Some(frag);
                    text.clear();
                    entities.clear();
                }
                PartialQuoteMode::Plain => {
                    text = frag.text;
                    entities = frag.entities;
                }
                PartialQuoteMode::Off => {}
            }
        }

        // Адаптивные черные кастом-эмодзи тонируем под темный бабл, чтобы
        // они оставались читаемыми в тексте и в цитатах.
        let mut custom_emojis = HashMap::new();
        for ent in &entities {
            if let QuoteEntityKind::CustomEmoji(id) = &ent.kind
                && let Some(ce) = cemojis_map.get(id)
            {
                custom_emojis.insert(id.clone(), tint_custom_emoji_if_needed(ce, (244, 244, 250)));
            }
        }
        if let Some(ref frag) = quoted_fragment {
            for ent in &frag.entities {
                if let QuoteEntityKind::CustomEmoji(id) = &ent.kind
                    && let Some(ce) = cemojis_map.get(id)
                {
                    custom_emojis
                        .insert(id.clone(), tint_custom_emoji_if_needed(ce, (244, 244, 250)));
                }
            }
        }

        bubbles.push(QuoteBubbleInput {
            sender_id,
            sender_name,
            role_badge,
            topic_name,
            avatar_rgba,
            emoji_status,
            text,
            entities,
            quoted_fragment,
            reply,
            media_rgba,
            media_kind,
            album_media,
            special,
            custom_emojis,
        });
    }

    (bubbles, avatar_user_ids)
}

pub(super) async fn hydrate_bubbles(
    bot: &AppBot,
    state: &AppState,
    items: &[ArchivedMessage],
    opts: HydrateOptions,
) -> Vec<QuoteBubbleInput> {
    hydrate_bubbles_with_avatars(bot, state, items, opts)
        .await
        .0
}

/// The painter draws a rendered preview as a large media block above the special
/// card, and the document card never draws a thumbnail itself. For a picture sent
/// as a file that preview already is the picture (its Telegram thumbnail or the
/// decoded file), so the card below would duplicate it. Returns true when the card
/// should be dropped. Non-image files (PDF, video, archives) keep the card next to
/// their thumbnail because it names the file and its type, and every card stays when
/// no media was rendered, since it is then the file's only representation.
pub(super) fn document_card_duplicates_media(
    media_rendered: bool,
    special: Option<&QuoteSpecialCard>,
) -> bool {
    media_rendered
        && matches!(
            special,
            Some(QuoteSpecialCard::Document { file_name, mime, .. })
                if is_image_file(file_name, mime.as_deref())
        )
}

fn resolve_sender_identity_cached(
    users_map: &HashMap<i64, UserRow>,
    msg: &ArchivedMessage,
) -> (i64, String, Option<i64>) {
    if let Some(fwd) = msg.forward_origin.as_ref()
        && let Some(name) = fwd.get("sender_name").and_then(|v| v.as_str())
    {
        let fid = fwd
            .get("sender_id")
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| {
                name.bytes().fold(17i64, |acc, b| {
                    acc.wrapping_mul(31).wrapping_add(i64::from(b))
                })
            });
        let avatar_uid = fwd.get("avatar_user_id").and_then(|v| v.as_i64());
        return (fid, name.to_owned(), avatar_uid);
    }

    if let Some(uid) = msg.user_id {
        if let Some(u) = users_map.get(&uid) {
            return (uid, u.display_name(), Some(uid));
        }
        let fallback = msg
            .sender_name_cache
            .clone()
            .unwrap_or_else(|| format!("User {uid}"));
        return (uid, fallback, Some(uid));
    }

    let cid = msg.sender_chat_id.unwrap_or(msg.chat_id);
    let name = msg
        .sender_name_cache
        .clone()
        .unwrap_or_else(|| "Канал".to_owned());
    (cid, name, None)
}

#[derive(Clone)]
pub(super) struct CachedCustomEmoji {
    pub image: Arc<RgbaImage>,
    pub needs_repainting: bool,
}

/// Тонирует кастом-эмодзи под темный бабл, только если она помечена
/// needs_repainting и реально имеет альфа-маску (адаптивная иконка).
fn tint_custom_emoji_if_needed(emoji: &CachedCustomEmoji, rgb: (u8, u8, u8)) -> Arc<RgbaImage> {
    if emoji.needs_repainting && emoji.image.pixels().any(|p| p.0[3] < 250) {
        let mut img = emoji.image.as_ref().clone();
        for px in img.pixels_mut() {
            if px.0[3] > 0 {
                px.0[0] = rgb.0;
                px.0[1] = rgb.1;
                px.0[2] = rgb.2;
            }
        }
        Arc::new(img)
    } else {
        Arc::clone(&emoji.image)
    }
}

pub(super) async fn fetch_custom_emojis_batch(
    bot: &AppBot,
    state: &AppState,
    ids: HashSet<String>,
) -> HashMap<String, CachedCustomEmoji> {
    fetch_custom_emojis_batch_with(bot, &state.assets, &state.metrics, ids).await
}

pub(super) async fn fetch_custom_emojis_batch_with(
    bot: &AppBot,
    assets: &AssetCache,
    metrics: &Metrics,
    ids: HashSet<String>,
) -> HashMap<String, CachedCustomEmoji> {
    if ids.is_empty() {
        return HashMap::new();
    }

    let mut out = HashMap::with_capacity(ids.len());
    let mut missing = Vec::new();
    for id in ids {
        match assets
            .lookup_cached_image("cemoji", &id, Some(CEMOJI_CACHE_MAX_EDGE))
            .await
        {
            CachedImageLookup::Hit(img) => {
                // F1: старый кэш без маркера `.repaint` перезапрашивает метаданные.
                match assets.lookup_cemoji_needs_repainting(&id).await {
                    Some(needs_repainting) => {
                        out.insert(
                            id,
                            CachedCustomEmoji {
                                image: img,
                                needs_repainting,
                            },
                        );
                    }
                    None => missing.push(CustomEmojiId(id)),
                }
            }
            CachedImageLookup::NegativeHit => {}
            CachedImageLookup::Miss => {
                // F6: до похода в Telegram смотрим кэш fallback-решений.
                match assets.lookup_cemoji_fallback(&id).await {
                    Some(Some(img)) => {
                        out.insert(
                            id,
                            CachedCustomEmoji {
                                image: img,
                                needs_repainting: false,
                            },
                        );
                    }
                    Some(None) => {}
                    None => missing.push(CustomEmojiId(id)),
                }
            }
        }
    }

    if !missing.is_empty() {
        // Telegram limits getCustomEmojiStickers to 200 IDs per call
        for chunk in missing.chunks(200) {
            match bot.get_custom_emoji_stickers(chunk.to_vec()).await {
                Ok(stickers) => {
                    // F6: ID, которых API не вернул, считаются постоянно
                    // недоступными и кэшируются как negative fallback.
                    let returned_cids: HashSet<String> = stickers
                        .iter()
                        .filter_map(|st| st.custom_emoji_id())
                        .map(|cid| cid.0.clone())
                        .collect();
                    for req_id in chunk {
                        if !returned_cids.contains(&req_id.0) {
                            assets.put_cemoji_fallback(&req_id.0, None).await;
                        }
                    }

                    let targets: Vec<(String, bool, Option<String>, Option<String>)> = stickers
                        .into_iter()
                        .filter_map(|st| {
                            let cid = st.custom_emoji_id()?.0.clone();
                            let needs_repainting = st.needs_repainting;
                            let fallback_emoji = st.emoji.clone();
                            let fid = if st.is_animated() || st.is_video() {
                                st.thumbnail.as_ref().map(|t| t.file.id.0.clone())
                            } else {
                                Some(st.file.id.0.clone())
                            };
                            Some((cid, needs_repainting, fallback_emoji, fid))
                        })
                        .collect();

                    let downloaded: Vec<(String, bool, Option<Arc<RgbaImage>>)> =
                        stream::iter(targets)
                            .map(|(cid, needs_repainting, fallback_emoji, fid)| async move {
                                let mut needs_repainting = needs_repainting;
                                let (mut img, permanent_no_raster) = match fid.as_deref() {
                                    Some(fid) => {
                                        match download_file_bytes(bot, metrics, fid).await {
                                            Some(bytes) => {
                                                let decoded = assets
                                                    .put_cached_cemoji_image(
                                                        &cid,
                                                        bytes,
                                                        Some(CEMOJI_CACHE_MAX_EDGE),
                                                        needs_repainting,
                                                    )
                                                    .await;
                                                let permanent_no_raster = decoded.is_none();
                                                (decoded, permanent_no_raster)
                                            }
                                            None => (None, false), // временный сбой сети/getFile
                                        }
                                    }
                                    None => (None, true), // animated/video без thumbnail
                                };
                                if img.is_none() {
                                    if let Some(g) = fallback_emoji
                                        .as_deref()
                                        .and_then(|e| e.graphemes(true).next())
                                    {
                                        if let Some(tw) = assets.get_twemoji(g).await {
                                            if permanent_no_raster {
                                                assets
                                                    .put_cemoji_fallback(
                                                        &cid,
                                                        Some(Arc::clone(&tw)),
                                                    )
                                                    .await;
                                            }
                                            img = Some(tw);
                                            needs_repainting = false;
                                        } else if permanent_no_raster
                                            && assets.is_twemoji_permanently_unavailable(g).await
                                        {
                                            assets.put_cemoji_fallback(&cid, None).await;
                                        }
                                    } else if permanent_no_raster {
                                        assets.put_cemoji_fallback(&cid, None).await;
                                    }
                                }
                                (cid, needs_repainting, img)
                            })
                            .buffer_unordered(2)
                            .collect()
                            .await;

                    for (cid, needs_repainting, img) in downloaded {
                        if let Some(img) = img {
                            out.insert(
                                cid,
                                CachedCustomEmoji {
                                    image: img,
                                    needs_repainting,
                                },
                            );
                        }
                    }
                }
                Err(err) => {
                    // F6: ошибку Telegram не кэшируем в cemoji_fallbacks.
                    metrics.record_telegram_error(&err);
                    debug!(
                        target: super::LOG_TARGET,
                        error = %err,
                        "failed to fetch custom emoji stickers"
                    );
                }
            }
        }
    }

    out
}

pub fn message_to_archived(msg: &Message) -> ArchivedMessage {
    let (media_type, file_id, file_unique_id) = extract_media_info(msg);
    let text = msg.text().or_else(|| msg.caption()).map(str::to_owned);
    let entities = extract_quote_entities(msg);
    let entities_json = if entities.is_empty() {
        None
    } else {
        serde_json::to_value(&entities).ok()
    };
    let forward_origin = extract_forward_json(msg);
    let sender_name = msg
        .from
        .as_ref()
        .map(|u| match &u.last_name {
            Some(l) if !l.trim().is_empty() => format!("{} {}", u.first_name, l),
            _ => u.first_name.clone(),
        })
        .or_else(|| {
            msg.sender_chat
                .as_ref()
                .and_then(|c| c.title().map(str::to_owned))
        });

    let media_group_id = msg.media_group_id().map(|g| g.0.clone());
    let special_payload = extract_special_card(msg)
        .and_then(|c| serde_json::to_value(c).ok())
        .or_else(|| extract_sticker_meta_json(msg));

    ArchivedMessage {
        id: 0,
        chat_id: msg.chat.id.0,
        message_id: msg.id.0,
        message_thread_id: msg.thread_id.map(|t| t.0.0),
        user_id: msg.from.as_ref().map(|u| u.id.0 as i64),
        sender_chat_id: msg.sender_chat.as_ref().map(|c| c.id.0),
        sender_name_cache: sender_name,
        reply_to_message_id: msg.reply_to_message().map(|r| r.id.0),
        forward_origin,
        text,
        entities: entities_json,
        media_type: media_type.to_owned(),
        file_id,
        file_unique_id,
        media_group_id,
        special_payload,
        is_topic_message: msg.is_topic_message,
        created_at: msg.date,
    }
}

fn media_placeholder_label(media_type: &str) -> &'static str {
    match media_type {
        "photo" => "[Фото]",
        "video" => "[Видео]",
        "animation" => "[GIF]",
        "sticker" => "[Стикер]",
        "voice" => "[Голосовое сообщение]",
        "video_note" => "[Кружочек]",
        "audio" => "[Аудио]",
        "document" => "[Файл]",
        "poll" => "[Опрос]",
        "contact" => "[Контакт]",
        "location" => "[Геолокация]",
        "venue" => "[Место]",
        "giveaway" => "[Розыгрыш]",
        "story" => "[История]",
        "service" => "[Событие]",
        _ => "[Сообщение]",
    }
}

#[cfg(test)]
mod preview_tests {
    use super::*;

    #[tokio::test]
    async fn document_previews_only_decode_supported_raster_formats() {
        let raster = image::DynamicImage::new_rgba8(2, 2);
        let mut bytes = std::io::Cursor::new(Vec::new());
        raster
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        assert!(
            decode_quote_attachment_with_metrics(bytes.into_inner(), 768, None)
                .await
                .is_some()
        );

        let mut bytes = std::io::Cursor::new(Vec::new());
        raster
            .write_to(&mut bytes, image::ImageFormat::Gif)
            .unwrap();
        assert!(
            decode_quote_attachment_with_metrics(bytes.into_inner(), 768, None)
                .await
                .is_some(),
            "однокадровый GIF должен декодироваться как растровое превью"
        );

        let not_raster = b"%PDF-1.7\n".to_vec();
        assert!(
            decode_quote_attachment_with_metrics(not_raster, 768, None)
                .await
                .is_none()
        );

        assert!(image_document_hint("loop.GIF", Some("image/gif")));
        assert!(image_document_hint(
            "loop.gif",
            Some("application/octet-stream")
        ));
        assert!(!image_document_hint("book.pdf", Some("application/pdf")));
        assert!(!image_document_hint("book.png", Some("application/pdf")));
        assert!(image_document_hint(
            "photo.PNG",
            Some("application/octet-stream")
        ));
    }
}
