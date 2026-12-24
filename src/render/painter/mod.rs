mod chrome;
mod daily_badge;
mod special_cards;
mod stat_card;
mod text;

pub use daily_badge::paint_daily_badge;
pub use stat_card::paint_stat_card;
pub use text::build_utf16_offset_map;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use cosmic_text::{
    Attrs, Buffer, Color as CtColor, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap,
};
use fast_image_resize::{FilterType as FirFilterType, ResizeAlg};
use image::RgbaImage;
use tiny_skia::{FillRule, Mask, Paint, Pixmap, PixmapPaint, Stroke, Transform};
use unicode_segmentation::UnicodeSegmentation;

use crate::error::{AppError, AppResult};
use crate::render::cards::{compose_album_collage, paint_backdrop, rounded_rect_path};
use crate::render::encode::{pixmap_to_straight_rgba, resize_rgba, straight_rgba_to_pixmap};
use crate::render::smart_crop::focal_crop_rect;
use crate::render::{
    QuoteBubbleInput, QuoteBubbleStyle, QuoteMediaKind, QuoteOutputFormat, QuoteRenderJob,
    QuoteSpecialCard,
};

use self::chrome::{draw_avatar, draw_bubble_chrome, fill_clipped_accent_bar};
use self::special_cards::{PreparedSpecial, draw_special_card, prepare_special_card};
use self::text::{
    STYLE_BOLD, attrs_from_style, build_plain_emoji_spans, build_rich_spans, draw_text_buffer,
    measure_buffer_width, truncate_single_line,
};

type Rgb = (u8, u8, u8);

const AUTHOR_PALETTE: [Rgb; 7] = [
    (255, 122, 122), // coral
    (255, 169, 92),  // amber
    (184, 148, 255), // lavender
    (92, 225, 150),  // mint
    (92, 200, 255),  // sky
    (255, 122, 198), // pink
    (255, 213, 92),  // gold
];

pub fn author_color_rgb(sender_id: i64) -> (u8, u8, u8) {
    let mixed = (sender_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56;
    let idx = (mixed as usize) % AUTHOR_PALETTE.len();
    AUTHOR_PALETTE[idx]
}

/// Перекрашивает адаптивную (альфа-масочную) кастом-эмодзи в плоский RGB-тон.
/// Для полностью непрозрачных изображений (JPEG-превью) возвращает `None`:
/// их перекраска уничтожила бы картинку, вызывающий оставляет оригинал.
fn repaint_if_alpha_mask(img: &RgbaImage, rgb: Rgb) -> Option<RgbaImage> {
    if !img.pixels().any(|p| p.0[3] < 250) {
        return None;
    }
    let mut out = img.clone();
    for px in out.pixels_mut() {
        if px.0[3] > 0 {
            px.0[0] = rgb.0;
            px.0[1] = rgb.1;
            px.0[2] = rgb.2;
        }
    }
    Some(out)
}

struct RenderWorker {
    font_system: FontSystem,
    swash_cache: SwashCache,
    renders: u32,
}

static CURATED_FONT_BYTES: OnceLock<Option<Vec<Vec<u8>>>> = OnceLock::new();
static WORKER_POOL: OnceLock<Mutex<Vec<RenderWorker>>> = OnceLock::new();

fn create_font_system() -> FontSystem {
    let curated = CURATED_FONT_BYTES.get_or_init(|| {
        let dir = std::env::var_os("FONT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/share/fonts/slovobot"));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return None;
        };
        let mut blobs = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"))
                && let Ok(bytes) = std::fs::read(&path)
            {
                blobs.push(bytes);
            }
        }
        if blobs.is_empty() { None } else { Some(blobs) }
    });

    if let Some(blobs) = curated {
        let mut db = cosmic_text::fontdb::Database::new();
        for blob in blobs {
            db.load_font_data(blob.clone());
        }
        db.set_sans_serif_family("Noto Sans");
        db.set_monospace_family("DejaVu Sans Mono");
        FontSystem::new_with_locale_and_db("ru-RU".to_owned(), db)
    } else {
        FontSystem::new()
    }
}

struct WorkerLease(Option<RenderWorker>);

impl WorkerLease {
    fn acquire() -> Self {
        let pool = WORKER_POOL.get_or_init(|| Mutex::new(Vec::new()));
        let existing = pool.lock().unwrap_or_else(|p| p.into_inner()).pop();
        let mut worker = existing.unwrap_or_else(|| RenderWorker {
            font_system: create_font_system(),
            swash_cache: SwashCache::new(),
            renders: 0,
        });
        worker.renders = worker.renders.saturating_add(1);
        if worker.renders > 500 {
            worker.swash_cache = SwashCache::new();
            worker.renders = 1;
        }
        Self(Some(worker))
    }

    fn parts_mut(&mut self) -> (&mut FontSystem, &mut SwashCache) {
        let w = self.0.as_mut().expect("worker present while leased");
        (&mut w.font_system, &mut w.swash_cache)
    }
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        if let Some(worker) = self.0.take() {
            let pool = WORKER_POOL.get_or_init(|| Mutex::new(Vec::new()));
            let mut guard = pool.lock().unwrap_or_else(|p| p.into_inner());
            if guard.len() < 8 {
                guard.push(worker);
            }
        }
    }
}

struct PreparedBubble<'a> {
    input: &'a QuoteBubbleInput,
    is_service: bool,
    is_first_in_group: bool,
    is_last_in_group: bool,
    topic_buf: Option<Buffer>,
    topic_w: f32,
    header_buf: Option<Buffer>,
    badge_buf: Option<Buffer>,
    badge_w: f32,
    header_name_w: f32,
    status_sz: f32,
    status_gap: f32,
    reply_author_buf: Option<Buffer>,
    reply_text_buf: Option<Buffer>,
    reply_h: f32,
    album_pixmap: Option<Pixmap>,
    album_overflow_buf: Option<Buffer>,
    album_h: f32,
    media_img: Option<RgbaImage>,
    media_h: f32,
    special: Option<PreparedSpecial>,
    special_h: f32,
    partial_quote_buf: Option<Buffer>,
    partial_quote_h: f32,
    body_buf: Option<Buffer>,
    body_h: f32,
    inline_assets: Vec<Arc<RgbaImage>>,
    bubble_w: f32,
    bubble_h: f32,
    y_offset: f32,
}

pub fn paint_quote(job: &QuoteRenderJob) -> AppResult<RgbaImage> {
    let s = job.scale.clamp(1.0, 4.0);
    let mut lease = WorkerLease::acquire();
    let (font_system, swash_cache) = lease.parts_mut();

    let canvas_pad = (6.0 * s).round();
    let avatar_size = (40.0 * s).round();
    let avatar_gap = (9.0 * s).round();
    let bubble_pad_x = (12.0 * s).round();
    let bubble_pad_y = (6.0 * s).round();
    let max_bubble_w = (368.0 * s).round();
    let min_bubble_w = (128.0 * s).round();
    let max_content_w = max_bubble_w - 2.0 * bubble_pad_x;
    let group_gap_same = (3.0 * s).round();
    let group_gap_diff = (7.0 * s).round();

    let topic_font_size = 11.5 * s;
    let topic_line_h = 14.0 * s;
    let header_font_size = 14.5 * s;
    let header_line_h = 17.5 * s;
    let badge_font_size = 11.5 * s;
    let badge_line_h = 14.5 * s;
    let body_font_size = 15.0 * s;
    let body_line_h = 18.5 * s;
    let reply_font_size = 13.0 * s;
    let reply_line_h = 15.5 * s;
    let meta_font_size = 12.0 * s;
    let meta_line_h = 15.5 * s;

    let mut prepared: Vec<PreparedBubble<'_>> = Vec::with_capacity(job.messages.len());
    let mut cur_y = canvas_pad;

    for (idx, msg) in job.messages.iter().enumerate() {
        let is_service = matches!(msg.special, Some(QuoteSpecialCard::Service { .. }));
        let prev_is_service = idx > 0
            && matches!(
                job.messages[idx - 1].special,
                Some(QuoteSpecialCard::Service { .. })
            );
        let next_is_service = idx + 1 < job.messages.len()
            && matches!(
                job.messages[idx + 1].special,
                Some(QuoteSpecialCard::Service { .. })
            );

        let is_first = is_service
            || idx == 0
            || prev_is_service
            || job.messages[idx - 1].sender_id != msg.sender_id;
        let is_last = is_service
            || idx + 1 == job.messages.len()
            || next_is_service
            || job.messages[idx + 1].sender_id != msg.sender_id;

        if idx > 0 {
            cur_y += if is_first {
                group_gap_diff
            } else {
                group_gap_same
            };
        }

        // Fast-path centered service pill (no avatar, no normal bubble chrome)
        if let Some(QuoteSpecialCard::Service { ref text }) = msg.special {
            let mut inline_assets = Vec::new();
            let mut tb = Buffer::new(font_system, Metrics::new(reply_font_size, reply_line_h));
            tb.set_wrap(Wrap::WordOrGlyph);
            tb.set_size(Some(max_bubble_w - 24.0 * s), None);
            let col = CtColor::rgba(232, 232, 246, 242);
            let spans = build_plain_emoji_spans(text, 0, col, &job.twemoji_map, &mut inline_assets);
            let refs: Vec<(&str, Attrs<'_>)> = spans
                .iter()
                .map(|(t, st, c, a)| (t.as_str(), attrs_from_style(*st, *c, *a)))
                .collect();
            let default_attrs = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .weight(Weight::MEDIUM)
                .color(col);
            tb.set_rich_text(refs, &default_attrs, Shaping::Advanced, None);
            tb.shape_until_scroll(font_system, false);
            let tw = measure_buffer_width(&tb);
            let lines = tb.layout_runs().count().max(1);
            let pill_w = (tw + 24.0 * s).clamp(80.0 * s, max_bubble_w);
            let pill_h = (lines as f32 * reply_line_h + 12.0 * s).ceil();
            prepared.push(PreparedBubble {
                input: msg,
                is_service: true,
                is_first_in_group: true,
                is_last_in_group: true,
                topic_buf: None,
                topic_w: 0.0,
                header_buf: None,
                badge_buf: None,
                badge_w: 0.0,
                header_name_w: 0.0,
                status_sz: 0.0,
                status_gap: 0.0,
                reply_author_buf: None,
                reply_text_buf: None,
                reply_h: 0.0,
                album_pixmap: None,
                album_overflow_buf: None,
                album_h: 0.0,
                media_img: None,
                media_h: 0.0,
                special: Some(PreparedSpecial::Service {
                    text_buf: tb,
                    pill_w,
                    pill_h,
                }),
                special_h: pill_h,
                partial_quote_buf: None,
                partial_quote_h: 0.0,
                body_buf: None,
                body_h: 0.0,
                inline_assets,
                bubble_w: pill_w,
                bubble_h: pill_h,
                y_offset: cur_y,
            });
            cur_y += pill_h;
            continue;
        }

        let mut inline_assets: Vec<Arc<RgbaImage>> = Vec::new();
        let mut content_w = 0.0f32;
        let mut content_h = 0.0f32;

        // 0. Optional Forum topic pill (# Тема) on first bubble
        let (topic_buf, topic_w) = if is_first
            && job.show_topic_badge
            && let Some(tname) = msg.topic_name.as_deref().filter(|t| !t.trim().is_empty())
        {
            let label = format!("# {}", truncate_single_line(tname, 30));
            let mut tb = Buffer::new(font_system, Metrics::new(topic_font_size, topic_line_h));
            tb.set_wrap(Wrap::None);
            tb.set_size(Some(max_content_w), Some(topic_line_h));
            let col = CtColor::rgba(198, 186, 255, 245);
            let spans = build_plain_emoji_spans(
                &label,
                STYLE_BOLD,
                col,
                &job.twemoji_map,
                &mut inline_assets,
            );
            let refs: Vec<(&str, Attrs<'_>)> = spans
                .iter()
                .map(|(t, st, c, a)| (t.as_str(), attrs_from_style(*st, *c, *a)))
                .collect();
            let def = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .weight(Weight::MEDIUM)
                .color(col);
            tb.set_rich_text(refs, &def, Shaping::Advanced, None);
            tb.shape_until_scroll(font_system, false);
            let tw = (measure_buffer_width(&tb) + 14.0 * s).min(max_content_w);
            content_w = content_w.max(tw);
            content_h += topic_line_h + 4.0 * s;
            (Some(tb), tw)
        } else {
            (None, 0.0)
        };

        // 1. Author header + optional role badge (+ Premium emoji status icon)
        let mut status_sz = 0.0f32;
        let mut status_gap = 0.0f32;
        let (header_buf, badge_buf, badge_w, header_name_w) = if is_first {
            let (badge_buf, bw) = if job.show_role_badge {
                if let Some(badge) = msg.role_badge.as_deref().filter(|b| !b.trim().is_empty()) {
                    let mut b =
                        Buffer::new(font_system, Metrics::new(badge_font_size, badge_line_h));
                    b.set_wrap(Wrap::None);
                    b.set_size(Some(max_content_w * 0.45), Some(badge_line_h));
                    let attrs = Attrs::new()
                        .family(Family::Name("Noto Sans"))
                        .weight(Weight::MEDIUM)
                        .color(CtColor::rgba(206, 198, 232, 238));
                    b.set_text(badge.trim(), &attrs, Shaping::Advanced, None);
                    b.shape_until_scroll(font_system, false);
                    let w = measure_buffer_width(&b) + 12.0 * s;
                    (Some(b), w)
                } else {
                    (None, 0.0)
                }
            } else {
                (None, 0.0)
            };

            let (ar, ag, ab) = author_color_rgb(msg.sender_id);
            let header_color = CtColor::rgba(ar, ag, ab, 255);
            let mut hb = Buffer::new(font_system, Metrics::new(header_font_size, header_line_h));
            hb.set_wrap(Wrap::None);

            if msg.emoji_status.is_some() {
                status_sz = (16.0 * s).round().max(10.0);
                status_gap = (4.0 * s).round();
            }
            let status_extra = status_gap + status_sz;
            let badge_extra = if bw > 0.0 { 10.0 * s + bw } else { 0.0 };
            let max_name_w = (max_content_w - badge_extra - status_extra).max(40.0 * s);

            hb.set_size(Some(max_name_w), Some(header_line_h * 1.2));
            let default_attrs = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .weight(Weight::SEMIBOLD)
                .color(header_color);

            let assets_base = inline_assets.len();
            let name_spans = build_plain_emoji_spans(
                &msg.sender_name,
                STYLE_BOLD,
                header_color,
                &job.twemoji_map,
                &mut inline_assets,
            );
            let rich_refs: Vec<(&str, Attrs<'_>)> = name_spans
                .iter()
                .map(|(txt, style, color, asset_idx)| {
                    (txt.as_str(), attrs_from_style(*style, *color, *asset_idx))
                })
                .collect();
            hb.set_rich_text(
                rich_refs,
                &default_attrs,
                Shaping::Advanced,
                Some(cosmic_text::Align::Left),
            );
            hb.shape_until_scroll(font_system, false);
            let mut nw = measure_buffer_width(&hb);

            if nw > max_name_w {
                // Имя шире строки: режем по графемам с '…'. Ассеты каждой
                // черновой версии срезаются truncate-ом до следующей итерации,
                // поэтому в inline_assets попадают только индексы финальной
                // версии (индексы span-ов остаются валидными).
                let graphemes: Vec<&str> = msg.sender_name.graphemes(true).collect();
                let mut keep = graphemes.len();
                while keep > 0 {
                    keep -= 1;
                    inline_assets.truncate(assets_base);
                    let mut cand = String::new();
                    for g in &graphemes[..keep] {
                        cand.push_str(g);
                    }
                    cand.push('…');
                    let cand_spans = build_plain_emoji_spans(
                        &cand,
                        STYLE_BOLD,
                        header_color,
                        &job.twemoji_map,
                        &mut inline_assets,
                    );
                    let cand_refs: Vec<(&str, Attrs<'_>)> = cand_spans
                        .iter()
                        .map(|(txt, style, color, asset_idx)| {
                            (txt.as_str(), attrs_from_style(*style, *color, *asset_idx))
                        })
                        .collect();
                    let mut tb =
                        Buffer::new(font_system, Metrics::new(header_font_size, header_line_h));
                    tb.set_wrap(Wrap::None);
                    tb.set_size(Some(max_name_w), Some(header_line_h * 1.2));
                    tb.set_rich_text(
                        cand_refs,
                        &default_attrs,
                        Shaping::Advanced,
                        Some(cosmic_text::Align::Left),
                    );
                    tb.shape_until_scroll(font_system, false);
                    let cw = measure_buffer_width(&tb);
                    if cw <= max_name_w || keep <= 1 {
                        hb = tb;
                        nw = cw;
                        break;
                    }
                }
            }

            let row_w = nw + status_extra + badge_extra;
            content_w = content_w.max(row_w);
            content_h += header_line_h + 1.5 * s;
            (Some(hb), badge_buf, bw, nw)
        } else {
            (None, None, 0.0, 0.0)
        };

        // 2. Reply preview bar (/q r)
        let (reply_author_buf, reply_text_buf, reply_h) = if let Some(ref rep) = msg.reply {
            let (rr, rg, rb) = author_color_rgb(rep.author_id);
            let avail_w = (max_content_w - 16.0 * s).max(60.0 * s);

            let mut ra = Buffer::new(font_system, Metrics::new(reply_font_size, reply_line_h));
            ra.set_wrap(Wrap::None);
            ra.set_size(Some(avail_w), Some(reply_line_h));
            let ra_attrs = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .weight(Weight::SEMIBOLD)
                .color(CtColor::rgba(rr, rg, rb, 255));
            ra.set_text(&rep.author_name, &ra_attrs, Shaping::Advanced, None);
            ra.shape_until_scroll(font_system, false);

            let snippet = truncate_single_line(&rep.snippet, 48);
            let mut rt = Buffer::new(font_system, Metrics::new(reply_font_size, reply_line_h));
            rt.set_wrap(Wrap::None);
            rt.set_size(Some(avail_w), Some(reply_line_h * 1.2));
            let rt_color = CtColor::rgba(202, 198, 220, 238);
            let rt_spans = build_plain_emoji_spans(
                &snippet,
                0,
                rt_color,
                &job.twemoji_map,
                &mut inline_assets,
            );
            let rt_refs: Vec<(&str, Attrs<'_>)> = rt_spans
                .iter()
                .map(|(txt, style, color, asset_idx)| {
                    (txt.as_str(), attrs_from_style(*style, *color, *asset_idx))
                })
                .collect();
            let rt_attrs = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .color(rt_color);
            rt.set_rich_text(rt_refs, &rt_attrs, Shaping::Advanced, None);
            rt.shape_until_scroll(font_system, false);

            let rw = measure_buffer_width(&ra).max(measure_buffer_width(&rt)) + 20.0 * s;
            let rh = reply_line_h * 2.0 + 7.0 * s;
            content_w = content_w.max(rw.min(max_content_w));
            content_h += rh + 4.0 * s;
            (Some(ra), Some(rt), rh)
        } else {
            (None, None, 0.0)
        };

        // 3a. Media album collage (2..=10 items grouped by media_group_id)
        let is_video_note = matches!(msg.special, Some(QuoteSpecialCard::VideoNote { .. }));
        let (album_pixmap, album_overflow_buf, album_h) = if msg.album_media.len() >= 2 {
            let (pm, overflow) = compose_album_collage(&msg.album_media, max_content_w, s)?;
            let ah = pm.height() as f32;
            let aw = pm.width() as f32;
            let ov_buf = if overflow > 0 {
                let mut ob = Buffer::new(font_system, Metrics::new(20.0 * s, 26.0 * s));
                ob.set_wrap(Wrap::None);
                ob.set_size(Some(80.0 * s), Some(28.0 * s));
                let attrs = Attrs::new()
                    .family(Family::Name("Noto Sans"))
                    .weight(Weight::BOLD)
                    .color(CtColor::rgba(255, 255, 255, 252));
                ob.set_text(&format!("+{overflow}"), &attrs, Shaping::Advanced, None);
                ob.shape_until_scroll(font_system, false);
                Some(ob)
            } else {
                None
            };
            content_w = content_w.max(aw);
            content_h += ah
                + if !msg.text.is_empty() || msg.quoted_fragment.is_some() {
                    5.0 * s
                } else {
                    1.0 * s
                };
            (Some(pm), ov_buf, ah)
        } else {
            (None, None, 0.0)
        };

        // 3b. Single embedded media (/q m), skipped for VideoNote (which draws its own circular frame)
        let (media_img, media_h) = if album_pixmap.is_none()
            && !is_video_note
            && let Some(ref raw_media) = msg.media_rgba
        {
            let is_sticker = msg.media_kind == QuoteMediaKind::Sticker;
            // Stickers are never smart-cropped: keep the full silhouette
            let crop_rect = if job.smart_crop && !is_sticker {
                Some(focal_crop_rect(raw_media, 2.2))
            } else {
                None
            };
            let (src_w, src_h) = match crop_rect {
                Some((_, _, cw, ch)) => (cw, ch),
                None => (raw_media.width(), raw_media.height()),
            };
            let (mw, mh) = if is_sticker {
                // Cap the long edge at 192*s and upscale tiny fallbacks (e.g. 72x72 Twemoji)
                let max_sticker_edge = (192.0 * s).min(max_content_w);
                let min_upscale_edge = (128.0 * s).min(max_sticker_edge);
                let longest = src_w.max(src_h).max(1) as f32;
                let scale_f = if longest < min_upscale_edge {
                    min_upscale_edge / longest
                } else {
                    (max_sticker_edge / longest).min(1.0)
                };
                (
                    ((src_w as f32 * scale_f).round() as u32).max(1),
                    ((src_h as f32 * scale_f).round() as u32).max(1),
                )
            } else {
                let max_mw = max_content_w;
                let max_mh = if job.smart_crop { 150.0 * s } else { 240.0 * s };
                let scale_f = (max_mw / src_w.max(1) as f32)
                    .min(max_mh / src_h.max(1) as f32)
                    .min(1.0);
                (
                    ((src_w as f32 * scale_f).round() as u32).max(1),
                    ((src_h as f32 * scale_f).round() as u32).max(1),
                )
            };
            let resized = resize_rgba(
                raw_media,
                crop_rect,
                mw,
                mh,
                ResizeAlg::Convolution(FirFilterType::CatmullRom),
            )?;
            content_w = content_w.max(mw as f32);
            content_h += mh as f32
                + if !msg.text.is_empty() || msg.quoted_fragment.is_some() {
                    5.0 * s
                } else {
                    1.0 * s
                };
            (Some(resized), mh as f32)
        } else {
            (None, 0.0)
        };

        // 3c. Special rich card (Poll, Voice, Audio, VideoNote, Contact, Location, Document, Giveaway, Story)
        let (special, special_h) = if let Some(ref spec) = msg.special {
            let prepared_spec = prepare_special_card(
                font_system,
                spec,
                max_content_w,
                s,
                meta_font_size,
                meta_line_h,
                reply_font_size,
                reply_line_h,
                body_font_size,
                body_line_h,
                &job.twemoji_map,
                &mut inline_assets,
            );
            let (sw, sh) = match &prepared_spec {
                PreparedSpecial::Poll { card_w, card_h, .. }
                | PreparedSpecial::Voice { card_w, card_h, .. }
                | PreparedSpecial::Audio { card_w, card_h, .. }
                | PreparedSpecial::Contact { card_w, card_h, .. }
                | PreparedSpecial::Document { card_w, card_h, .. }
                | PreparedSpecial::Banner { card_w, card_h, .. } => (*card_w, *card_h),
                PreparedSpecial::VideoNote { diameter, .. } => (*diameter, *diameter),
                PreparedSpecial::Location { map_w, card_h, .. } => (*map_w, *card_h),
                PreparedSpecial::Service { pill_w, pill_h, .. } => (*pill_w, *pill_h),
            };
            content_w = content_w.max(sw);
            content_h += sh
                + if !msg.text.is_empty() || msg.quoted_fragment.is_some() {
                    5.0 * s
                } else {
                    1.0 * s
                };
            (Some(prepared_spec), sh)
        } else {
            (None, 0.0)
        };

        // 4a. Framed Partial Quote (TextQuote from Telegram's highlighted reply)
        let (partial_quote_buf, partial_quote_h) = if let Some(ref frag) = msg.quoted_fragment
            && !frag.text.trim().is_empty()
        {
            let inner_w = (max_content_w - 28.0 * s).max(80.0 * s);
            let spans = build_rich_spans(
                &frag.text,
                &frag.entities,
                &job.twemoji_map,
                &msg.custom_emojis,
                &mut inline_assets,
            );
            let mut qb = Buffer::new(font_system, Metrics::new(body_font_size, body_line_h));
            qb.set_wrap(Wrap::WordOrGlyph);
            qb.set_size(Some(inner_w), None);
            let default_attrs = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .color(CtColor::rgba(246, 246, 254, 255));
            let rich_refs: Vec<(&str, Attrs<'_>)> = spans
                .iter()
                .map(|(txt, style, color, asset_idx)| {
                    (txt.as_str(), attrs_from_style(*style, *color, *asset_idx))
                })
                .collect();
            qb.set_rich_text(rich_refs, &default_attrs, Shaping::Advanced, None);
            qb.shape_until_scroll(font_system, false);

            let qw = measure_buffer_width(&qb) + 28.0 * s;
            let lines = qb.layout_runs().count().max(1);
            let qh = lines as f32 * body_line_h + 9.0 * s;
            content_w = content_w.max(qw.min(max_content_w));
            content_h += qh + if !msg.text.is_empty() { 4.0 * s } else { 0.0 };
            (Some(qb), qh)
        } else {
            (None, 0.0)
        };

        // 4b. Rich message body with UTF-16 Telegram entities + inline Twemoji/CustomEmoji
        let (body_buf, body_h) = if !msg.text.is_empty() {
            let spans = build_rich_spans(
                &msg.text,
                &msg.entities,
                &job.twemoji_map,
                &msg.custom_emojis,
                &mut inline_assets,
            );
            let mut bb = Buffer::new(font_system, Metrics::new(body_font_size, body_line_h));
            bb.set_wrap(Wrap::WordOrGlyph);
            bb.set_size(Some(max_content_w), None);
            let default_attrs = Attrs::new()
                .family(Family::Name("Noto Sans"))
                .color(CtColor::rgba(244, 244, 250, 255));
            let rich_refs: Vec<(&str, Attrs<'_>)> = spans
                .iter()
                .map(|(txt, style, color, asset_idx)| {
                    (txt.as_str(), attrs_from_style(*style, *color, *asset_idx))
                })
                .collect();
            bb.set_rich_text(rich_refs, &default_attrs, Shaping::Advanced, None);
            bb.shape_until_scroll(font_system, false);

            let bw = measure_buffer_width(&bb);
            let lines = bb.layout_runs().count().max(1);
            let bh = lines as f32 * body_line_h;
            content_w = content_w.max(bw);
            content_h += bh;
            (Some(bb), bh)
        } else {
            (None, 0.0)
        };

        let bubble_w = (content_w + 2.0 * bubble_pad_x).clamp(min_bubble_w, max_bubble_w);
        let bubble_h = (content_h + 2.0 * bubble_pad_y).max(avatar_size);

        prepared.push(PreparedBubble {
            input: msg,
            is_service: false,
            is_first_in_group: is_first,
            is_last_in_group: is_last,
            topic_buf,
            topic_w,
            header_buf,
            badge_buf,
            badge_w,
            header_name_w,
            status_sz,
            status_gap,
            reply_author_buf,
            reply_text_buf,
            reply_h,
            album_pixmap,
            album_overflow_buf,
            album_h,
            media_img,
            media_h,
            special,
            special_h,
            partial_quote_buf,
            partial_quote_h,
            body_buf,
            body_h,
            inline_assets,
            bubble_w,
            bubble_h,
            y_offset: cur_y,
        });

        cur_y += bubble_h;
    }

    let has_non_service = prepared.iter().any(|b| !b.is_service);
    let max_bw = prepared
        .iter()
        .map(|b| b.bubble_w)
        .fold(min_bubble_w, f32::max);
    let message_width = prepared
        .iter()
        .filter(|bubble| !bubble.is_service)
        .map(|bubble| bubble.bubble_w)
        .fold(min_bubble_w, f32::max);
    let total_w = if has_non_service {
        (canvas_pad * 2.0 + avatar_size + avatar_gap + max_bw).ceil() as u32
    } else {
        (canvas_pad * 2.0 + max_bw).ceil() as u32
    };
    let total_h = (cur_y + canvas_pad).ceil() as u32;

    const MAX_CANVAS_HEIGHT: u32 = 8192;
    const MAX_CANVAS_PIXELS: u64 = 16_000_000;
    if total_h > MAX_CANVAS_HEIGHT || u64::from(total_w) * u64::from(total_h) > MAX_CANVAS_PIXELS {
        return Err(AppError::Render(format!(
            "quote canvas too large ({total_w}x{total_h}); reduce message count or scale"
        )));
    }

    let mut pixmap = Pixmap::new(total_w.max(1), total_h.max(1))
        .ok_or_else(|| AppError::Render(format!("invalid pixmap size {total_w}x{total_h}")))?;

    let bubble_x = if has_non_service {
        canvas_pad + avatar_size + avatar_gap
    } else {
        canvas_pad
    };
    let mut emoji_pixmap_cache: HashMap<(usize, u32), Option<Pixmap>> = HashMap::new();

    for pb in &prepared {
        if pb.is_service {
            if let Some(PreparedSpecial::Service {
                ref text_buf,
                pill_w,
                pill_h,
            }) = pb.special
            {
                let px = ((total_w as f32) - pill_w) * 0.5;
                let py = pb.y_offset;
                let rad = pill_h * 0.5;
                if let Some(path) = rounded_rect_path(px, py, pill_w, pill_h, rad, rad, rad, rad) {
                    let mut fill = Paint::default();
                    fill.set_color_rgba8(24, 22, 42, 198);
                    fill.anti_alias = true;
                    pixmap.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                    let mut border = Paint::default();
                    border.set_color_rgba8(255, 255, 255, 42);
                    border.anti_alias = true;
                    pixmap.stroke_path(
                        &path,
                        &border,
                        &Stroke {
                            width: (1.0 * s).max(1.0),
                            ..Stroke::default()
                        },
                        Transform::identity(),
                        None,
                    );
                }
                draw_text_buffer(
                    &mut pixmap,
                    font_system,
                    swash_cache,
                    text_buf,
                    px + 12.0 * s,
                    py + 6.0 * s,
                    s,
                    &pb.inline_assets,
                    &mut emoji_pixmap_cache,
                );
            }
            continue;
        }

        let bx = bubble_x;
        let by = pb.y_offset;
        let bw = message_width;
        let bh = pb.bubble_h;
        let accent = author_color_rgb(pb.input.sender_id);

        // 1. Bubble surface (Telegram / QuotLy geometry: uniform corners + smooth speech tail in Glass)
        let r = 16.0 * s;
        let r_grouped = 6.0 * s;
        let (r_tl, r_tr, r_br, r_bl, tail_size) = match job.style {
            QuoteBubbleStyle::Glass => (
                if pb.is_first_in_group { r } else { r_grouped },
                r,
                r,
                if pb.is_last_in_group { r } else { r_grouped },
                if pb.is_last_in_group { 7.5 * s } else { 0.0 },
            ),
            QuoteBubbleStyle::Classic => (r, r, r, r, 0.0),
        };

        draw_bubble_chrome(
            &mut pixmap,
            bx,
            by,
            bw,
            bh,
            r_tl,
            r_tr,
            r_br,
            r_bl,
            tail_size,
            s,
            job.style,
        );

        // 2. Bottom-aligned circular avatar on the last bubble of each author group
        if pb.is_last_in_group {
            let ax = canvas_pad;
            let ay = by + bh - avatar_size;
            draw_avatar(
                &mut pixmap,
                font_system,
                swash_cache,
                &mut emoji_pixmap_cache,
                ax,
                ay,
                avatar_size,
                pb.input.sender_id,
                &pb.input.sender_name,
                pb.input.avatar_rgba.as_deref(),
            );
        }

        // 3. Inner bubble content cursor
        let cx = bx + bubble_pad_x;
        let mut cy = by + bubble_pad_y;

        // 3a. Optional Forum topic pill
        if let Some(ref tb) = pb.topic_buf {
            let ph = topic_line_h + 3.0 * s;
            let pw = pb.topic_w;
            let rad = ph * 0.5;
            if let Some(pill) = rounded_rect_path(cx, cy, pw, ph, rad, rad, rad, rad) {
                let mut fill = Paint::default();
                fill.set_color_rgba8(148, 130, 255, 38);
                fill.anti_alias = true;
                pixmap.fill_path(&pill, &fill, FillRule::Winding, Transform::identity(), None);
                let mut rim = Paint::default();
                rim.set_color_rgba8(184, 168, 255, 76);
                rim.anti_alias = true;
                pixmap.stroke_path(
                    &pill,
                    &rim,
                    &Stroke {
                        width: (0.9 * s).max(1.0),
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
            draw_text_buffer(
                &mut pixmap,
                font_system,
                swash_cache,
                tb,
                cx + 7.0 * s,
                cy + 1.5 * s,
                s,
                &pb.inline_assets,
                &mut emoji_pixmap_cache,
            );
            cy += topic_line_h + 4.0 * s;
        }

        // 3b. Author header & role badge pill
        if let Some(ref hb) = pb.header_buf {
            draw_text_buffer(
                &mut pixmap,
                font_system,
                swash_cache,
                hb,
                cx,
                cy,
                s,
                &pb.inline_assets,
                &mut emoji_pixmap_cache,
            );

            // Premium emoji status: иконка справа от имени, по вертикали
            // центрована в строке заголовка. max_name_w уже вычел
            // badge_extra и status_extra, поэтому на плашку роли иконка
            // не заезжает.
            if let Some(ref status) = pb.input.emoji_status {
                let target_sz = pb.status_sz.round().max(8.0) as u32;
                if let Ok(resized) = resize_rgba(
                    &status.image,
                    None,
                    target_sz,
                    target_sz,
                    ResizeAlg::Convolution(FirFilterType::CatmullRom),
                ) {
                    let status_img = if status.needs_repainting {
                        repaint_if_alpha_mask(&resized, accent).unwrap_or(resized)
                    } else {
                        resized
                    };
                    if let Some(status_pm) = straight_rgba_to_pixmap(&status_img) {
                        let sx = (cx + pb.header_name_w + pb.status_gap).round() as i32;
                        let sy = (cy + (header_line_h - pb.status_sz) * 0.5).round() as i32;
                        pixmap.draw_pixmap(
                            sx,
                            sy,
                            status_pm.as_ref(),
                            &PixmapPaint::default(),
                            Transform::identity(),
                            None,
                        );
                    }
                }
            }

            if let Some(ref badge_b) = pb.badge_buf {
                let pill_w = pb.badge_w;
                let pill_h = badge_line_h + 4.0 * s;
                let pill_x = bx + bw - bubble_pad_x - pill_w;
                let pill_y = cy + (header_line_h - pill_h) * 0.5;
                if let Some(pill_path) = rounded_rect_path(
                    pill_x,
                    pill_y,
                    pill_w,
                    pill_h,
                    pill_h * 0.5,
                    pill_h * 0.5,
                    pill_h * 0.5,
                    pill_h * 0.5,
                ) {
                    let mut pp = Paint::default();
                    pp.set_color_rgba8(255, 255, 255, 28);
                    pp.anti_alias = true;
                    pixmap.fill_path(
                        &pill_path,
                        &pp,
                        FillRule::Winding,
                        Transform::identity(),
                        None,
                    );
                }
                draw_text_buffer(
                    &mut pixmap,
                    font_system,
                    swash_cache,
                    badge_b,
                    pill_x + 6.0 * s,
                    pill_y + 2.0 * s,
                    s,
                    &[],
                    &mut emoji_pixmap_cache,
                );
            }

            cy += header_line_h + 1.5 * s;
        }

        // 3c. Reply preview bar
        if let (Some(rep), Some(ra), Some(rt)) = (
            pb.input.reply.as_ref(),
            pb.reply_author_buf.as_ref(),
            pb.reply_text_buf.as_ref(),
        ) {
            let (rr, rg, rb) = author_color_rgb(rep.author_id);
            let box_w = bw - 2.0 * bubble_pad_x;
            let box_h = pb.reply_h;
            let rad = 8.0 * s;
            if let Some(rbox) = rounded_rect_path(cx, cy, box_w, box_h, rad, rad, rad, rad) {
                let mut rp = Paint::default();
                rp.set_color_rgba8(rr, rg, rb, 28);
                rp.anti_alias = true;
                pixmap.fill_path(&rbox, &rp, FillRule::Winding, Transform::identity(), None);
            }
            fill_clipped_accent_bar(
                &mut pixmap,
                cx,
                cy,
                box_w,
                box_h,
                rad,
                3.5 * s,
                (rr, rg, rb, 238),
            );
            draw_text_buffer(
                &mut pixmap,
                font_system,
                swash_cache,
                ra,
                cx + 10.0 * s,
                cy + 3.0 * s,
                s,
                &[],
                &mut emoji_pixmap_cache,
            );
            draw_text_buffer(
                &mut pixmap,
                font_system,
                swash_cache,
                rt,
                cx + 10.0 * s,
                cy + 3.0 * s + reply_line_h,
                s,
                &pb.inline_assets,
                &mut emoji_pixmap_cache,
            );
            cy += box_h + 4.0 * s;
        }

        // 3d. Album collage grid
        if let Some(ref album_pm) = pb.album_pixmap {
            pixmap.draw_pixmap(
                cx.round() as i32,
                cy.round() as i32,
                album_pm.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            if let Some(ref ov) = pb.album_overflow_buf {
                let ov_w = measure_buffer_width(ov);
                let tile_cx = cx + album_pm.width() as f32 * 0.75;
                let tile_cy = cy + album_pm.height() as f32 * 0.75;
                draw_text_buffer(
                    &mut pixmap,
                    font_system,
                    swash_cache,
                    ov,
                    tile_cx - ov_w * 0.5,
                    tile_cy - 13.0 * s,
                    s,
                    &[],
                    &mut emoji_pixmap_cache,
                );
            }
            cy += pb.album_h
                + if pb.body_buf.is_some() || pb.partial_quote_buf.is_some() {
                    5.0 * s
                } else {
                    1.0 * s
                };
        }

        // 3e. Single embedded media (/q m)
        if let Some(ref media_rgba) = pb.media_img {
            if let Some(media_pm) = straight_rgba_to_pixmap(media_rgba) {
                let mw = media_pm.width();
                let mh = media_pm.height();
                if pb.input.media_kind == QuoteMediaKind::Sticker {
                    // Stickers keep their silhouette and transparent corners without clipping.
                    pixmap.draw_pixmap(
                        cx.round() as i32,
                        cy.round() as i32,
                        media_pm.as_ref(),
                        &PixmapPaint::default(),
                        Transform::identity(),
                        None,
                    );
                } else {
                    let rad = 10.0 * s;
                    if let Some(clip_path) =
                        rounded_rect_path(0.0, 0.0, mw as f32, mh as f32, rad, rad, rad, rad)
                        && let Some(mut local_pm) = Pixmap::new(mw, mh)
                        && let Some(mut mask) = Mask::new(mw, mh)
                    {
                        mask.fill_path(&clip_path, FillRule::Winding, true, Transform::identity());
                        local_pm.draw_pixmap(
                            0,
                            0,
                            media_pm.as_ref(),
                            &PixmapPaint::default(),
                            Transform::identity(),
                            Some(&mask),
                        );
                        pixmap.draw_pixmap(
                            cx.round() as i32,
                            cy.round() as i32,
                            local_pm.as_ref(),
                            &PixmapPaint::default(),
                            Transform::identity(),
                            None,
                        );
                    }
                }
                if pb.input.media_kind == QuoteMediaKind::Gif {
                    let gif_font_size = 10.5 * s;
                    let gif_line_h = 13.0 * s;
                    let mut gif_buf =
                        Buffer::new(font_system, Metrics::new(gif_font_size, gif_line_h));
                    gif_buf.set_wrap(Wrap::None);
                    gif_buf.set_size(Some(mw as f32), Some(gif_line_h * 1.2));
                    let gif_attrs = Attrs::new()
                        .family(Family::Name("Noto Sans"))
                        .weight(Weight::BOLD)
                        .color(CtColor::rgba(255, 255, 255, 245));
                    gif_buf.set_text("GIF", &gif_attrs, Shaping::Advanced, None);
                    gif_buf.shape_until_scroll(font_system, false);
                    let text_w = measure_buffer_width(&gif_buf);
                    let pill_w = text_w + 12.0 * s;
                    let pill_h = 16.0 * s;
                    // Капсулу рисуем только если она с отступом 7*s со всех сторон
                    // помещается в медиа: иначе на мелких GIF бейдж переполняет кадр.
                    if mw as f32 >= pill_w + 14.0 * s && mh as f32 >= pill_h + 14.0 * s {
                        let px = cx + 7.0 * s;
                        let py = cy + 7.0 * s;
                        let rad = pill_h * 0.5;
                        if let Some(pill_path) =
                            rounded_rect_path(px, py, pill_w, pill_h, rad, rad, rad, rad)
                        {
                            let mut bg_paint = Paint::default();
                            bg_paint.set_color_rgba8(14, 14, 22, 188);
                            bg_paint.anti_alias = true;
                            pixmap.fill_path(
                                &pill_path,
                                &bg_paint,
                                FillRule::Winding,
                                Transform::identity(),
                                None,
                            );
                            let mut border_paint = Paint::default();
                            border_paint.set_color_rgba8(255, 255, 255, 52);
                            border_paint.anti_alias = true;
                            pixmap.stroke_path(
                                &pill_path,
                                &border_paint,
                                &Stroke {
                                    width: (1.0 * s).max(1.0),
                                    ..Stroke::default()
                                },
                                Transform::identity(),
                                None,
                            );
                            let tx = px + (pill_w - text_w) * 0.5;
                            let ty = py + (pill_h - gif_line_h) * 0.5;
                            draw_text_buffer(
                                &mut pixmap,
                                font_system,
                                swash_cache,
                                &gif_buf,
                                tx,
                                ty,
                                s,
                                &[],
                                &mut emoji_pixmap_cache,
                            );
                        }
                    }
                }
            }
            cy += pb.media_h
                + if pb.body_buf.is_some() || pb.partial_quote_buf.is_some() {
                    5.0 * s
                } else {
                    1.0 * s
                };
        }

        // 3f. Rich special card (Poll, Voice, Audio, VideoNote, Contact, Location, Document, Giveaway, Story)
        if let Some(ref spec) = pb.special {
            let inner_w = bw - 2.0 * bubble_pad_x;
            draw_special_card(
                &mut pixmap,
                font_system,
                swash_cache,
                spec,
                cx,
                cy,
                inner_w,
                s,
                accent,
                pb.input.media_rgba.as_deref(),
                &pb.inline_assets,
                &mut emoji_pixmap_cache,
            );
            cy += pb.special_h
                + if pb.body_buf.is_some() || pb.partial_quote_buf.is_some() {
                    5.0 * s
                } else {
                    1.0 * s
                };
        }

        // 3g. Framed Partial Quote (highlighted Telegram quote block)
        if let Some(ref qb) = pb.partial_quote_buf {
            let box_w = bw - 2.0 * bubble_pad_x;
            let box_h = pb.partial_quote_h;
            let rad = 8.0 * s;
            if let Some(qbox) = rounded_rect_path(cx, cy, box_w, box_h, rad, rad, rad, rad) {
                let mut fill = Paint::default();
                fill.set_color_rgba8(accent.0, accent.1, accent.2, 34);
                fill.anti_alias = true;
                pixmap.fill_path(&qbox, &fill, FillRule::Winding, Transform::identity(), None);

                let mut rim = Paint::default();
                rim.set_color_rgba8(accent.0, accent.1, accent.2, 72);
                rim.anti_alias = true;
                pixmap.stroke_path(
                    &qbox,
                    &rim,
                    &Stroke {
                        width: (1.0 * s).max(1.0),
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }
            fill_clipped_accent_bar(
                &mut pixmap,
                cx,
                cy,
                box_w,
                box_h,
                rad,
                3.5 * s,
                (accent.0, accent.1, accent.2, 245),
            );
            // Small decorative double-quote bars in top-right corner of the quote frame
            let qmx = cx + box_w - 13.0 * s;
            let qmy = cy + 6.0 * s;
            let mut qmp = Paint::default();
            qmp.set_color_rgba8(accent.0, accent.1, accent.2, 185);
            qmp.anti_alias = true;
            for dx in [0.0f32, 4.5 * s] {
                if let Some(mark) = rounded_rect_path(qmx + dx, qmy, 2.4 * s, 6.2 * s, s, s, s, s) {
                    pixmap.fill_path(&mark, &qmp, FillRule::Winding, Transform::identity(), None);
                }
            }
            draw_text_buffer(
                &mut pixmap,
                font_system,
                swash_cache,
                qb,
                cx + 12.0 * s,
                cy + 4.5 * s,
                s,
                &pb.inline_assets,
                &mut emoji_pixmap_cache,
            );
            cy += box_h + 4.0 * s;
        }

        // 3h. Message body (3-pass rich text + inline Twemoji & CustomEmoji)
        if let Some(ref bb) = pb.body_buf {
            let _ = pb.body_h;
            draw_text_buffer(
                &mut pixmap,
                font_system,
                swash_cache,
                bb,
                cx,
                cy,
                s,
                &pb.inline_assets,
                &mut emoji_pixmap_cache,
            );
        }
    }

    drop(lease);

    // Optional decorative backdrop composition for `/q i` (BackdropPhoto)
    match job.output_format {
        QuoteOutputFormat::BackdropPhoto { backdrop } => {
            let pad_x = (42.0 * s).round() as u32;
            let pad_y = (38.0 * s).round() as u32;
            let out_w = (pixmap.width() + pad_x * 2).max(520);
            let out_h = (pixmap.height() + pad_y * 2).max(320);
            let mut composed = Pixmap::new(out_w, out_h)
                .ok_or_else(|| AppError::Render("invalid backdrop pixmap".to_owned()))?;
            paint_backdrop(&mut composed, backdrop);
            let ox = ((out_w - pixmap.width()) / 2) as i32;
            let oy = ((out_h - pixmap.height()) / 2) as i32;
            composed.draw_pixmap(
                ox,
                oy,
                pixmap.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                None,
            );
            Ok(pixmap_to_straight_rgba(&composed))
        }
        QuoteOutputFormat::WebpSticker { .. } => Ok(pixmap_to_straight_rgba(&pixmap)),
    }
}
