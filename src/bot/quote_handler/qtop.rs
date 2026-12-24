use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{Duration as ChronoDuration, Utc};
use dashmap::DashMap;
use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters, SendStickerSetters};
use teloxide::prelude::*;
use teloxide::types::{FileId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, ParseMode};
use tracing::debug;

use crate::bot::telegram::{is_thread_not_found, send_html};
use crate::bot::{AppBot, AppState};
use crate::db::quotes::{self, StickerUsageRow, TopPackUsageRow};
use crate::error::AppResult;
use crate::features::text::escape_html;

use super::send_html_kb_message;

const QTOP_SEND_COOLDOWN_SECS: u64 = 15;

static QTOP_SEND_COOLDOWNS: OnceLock<DashMap<i64, Instant>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StickerTopFilter {
    All,
    Days7,
    Days30,
    ChatPacks,
    Packs,
}

impl StickerTopFilter {
    fn as_code(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::ChatPacks => "pack",
            Self::Packs => "packs",
        }
    }
}

pub(super) fn parse_qtop_filter(raw: &str) -> StickerTopFilter {
    match raw
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_lowercase()
        .as_str()
    {
        "7d" | "7" | "week" | "неделя" => StickerTopFilter::Days7,
        "30d" | "30" | "month" | "месяц" => StickerTopFilter::Days30,
        "pack" | "chat" | "наш" | "пак" => StickerTopFilter::ChatPacks,
        "packs" | "sets" | "паки" => StickerTopFilter::Packs,
        _ => StickerTopFilter::All,
    }
}

/// Handle `/qtop [7d|30d|pack|packs]` (aliases `/stickertop`, `/top_stickers`) —
/// strictly usage-based top stickers & packs in a group (zero ratings/voting).
pub async fn handle_sticker_top_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if chat_id.0 > 0 {
        send_html(
            bot,
            &state.metrics,
            chat_id,
            thread_id,
            Some(msg.id),
            "Команда <code>/qtop</code> работает только в группах.",
        )
        .await?;
        return Ok(());
    }

    let filter = parse_qtop_filter(args);
    let (html, kb) = build_qtop_ui(state, chat_id.0, filter).await?;
    let is_group = crate::bot::telegram::is_group_chat(&msg.chat);
    let owner_uid = if is_group {
        crate::bot::telegram::human_sender_user_id(msg)
    } else {
        None
    };
    let kb = if is_group {
        crate::bot::telegram::append_delete_button(kb, owner_uid.unwrap_or(0), None)
    } else {
        kb
    };
    let sent = send_html_kb_message(
        bot,
        &state.metrics,
        chat_id,
        thread_id,
        Some(msg.id),
        &html,
        kb,
    )
    .await?;
    if is_group {
        crate::bot::telegram::record_bot_message_owner(state, chat_id, sent.id, owner_uid);
        crate::bot::telegram::record_bot_message_trigger(state, chat_id, sent.id, Some(msg.id));
        let seconds = state
            .chat_settings()
            .auto_cleanup_secs(chat_id.0)
            .await
            .unwrap_or(0);
        let ttl = crate::bot::telegram::interactive_panel_cleanup_ttl(seconds);
        if !ttl.is_zero() {
            let _ = crate::bot::telegram::schedule_linked_message_cleanup(
                bot,
                state,
                chat_id,
                sent.id,
                ttl,
                Some(msg.id),
                Some(msg.id),
            )
            .await;
        }
        let _ = crate::bot::telegram::replace_slot_message(
            bot,
            state,
            chat_id,
            sent.thread_id,
            thread_id,
            "panel:qtop",
            sent.id,
            0,
        )
        .await;
    }
    Ok(())
}

/// Handle `qtop:<chat_id>:<filter>:<view|send3|send5>` inline callbacks.
pub async fn handle_qtop_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(data) = q.data.as_deref() else {
        return Ok(());
    };
    let Some(rest) = data.strip_prefix("qtop:") else {
        return Ok(());
    };
    let mut parts = rest.splitn(3, ':');
    let (Some(scope_str), Some(filter_str), Some(action)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Ok(());
    };
    let Ok(scope_id) = scope_str.parse::<i64>() else {
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if chat_id.0 != scope_id {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта панель относится к другому чату.")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    let filter = parse_qtop_filter(filter_str);

    match action {
        "view" => {
            let (html, kb) = build_qtop_ui(state, scope_id, filter).await?;
            let kb = if chat_id.0 < 0 {
                let owner_uid = crate::bot::telegram::extract_delete_owner(msg)
                    .or_else(|| state.bot_message_owners.get(&(chat_id.0, msg.id.0)))
                    .unwrap_or(0);
                crate::bot::telegram::append_delete_button(kb, owner_uid, None)
            } else {
                kb
            };
            let _ = bot
                .edit_message_text(chat_id, msg.id, html)
                .parse_mode(ParseMode::Html)
                .reply_markup(kb)
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
            let _ = bot
                .answer_callback_query(q.id.clone())
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));
        }
        "send3" | "send5" => {
            let count = if action == "send5" { 5 } else { 3 };
            let cooldowns = QTOP_SEND_COOLDOWNS.get_or_init(DashMap::new);
            let now = Instant::now();
            if let Some(prev) = cooldowns.get(&scope_id)
                && now.duration_since(*prev) < Duration::from_secs(QTOP_SEND_COOLDOWN_SECS)
            {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Подождите несколько секунд перед повторной отправкой топа стикеров.")
                    .show_alert(true)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
                return Ok(());
            }
            cooldowns.insert(scope_id, now);

            let rows = fetch_qtop_stickers(state, scope_id, filter, count).await?;
            if rows.is_empty() {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Нет стикеров для отправки в выбранном периоде.")
                    .show_alert(true)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
                return Ok(());
            }

            let _ = bot
                .answer_callback_query(q.id.clone())
                .text(format!("Отправляю топ-{}...", rows.len()))
                .await
                .inspect_err(|err| state.metrics.record_telegram_error(err));

            let bot_c = bot.clone();
            let state_c = state.clone();
            let metrics = state.metrics.clone();
            state.tasks.spawn(async move {
                for (idx, row) in rows.into_iter().enumerate() {
                    if row.file_id.is_empty() {
                        continue;
                    }
                    if idx > 0 {
                        tokio::time::sleep(Duration::from_millis(220)).await;
                    }
                    let mut req = bot_c
                        .send_sticker(chat_id, InputFile::file_id(FileId(row.file_id.clone())));
                    if let Some(tid) = thread_id {
                        req = req.message_thread_id(tid);
                    }
                    let sent_res = match req.await {
                        Ok(sent) => Ok(sent),
                        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
                            metrics.record_telegram_error(&err);
                            bot_c
                                .send_sticker(chat_id, InputFile::file_id(FileId(row.file_id)))
                                .await
                                .inspect_err(|err| metrics.record_telegram_error(err))
                        }
                        Err(err) => {
                            metrics.record_telegram_error(&err);
                            debug!(
                                target: super::LOG_TARGET,
                                error = %err,
                                chat_id = chat_id.0,
                                "failed sending qtop sticker"
                            );
                            Err(err)
                        }
                    };
                    if let Ok(sent) = sent_res {
                        let _ = crate::bot::telegram::schedule_content_message_cleanup(
                            &bot_c,
                            &state_c,
                            chat_id,
                            sent.id,
                            None,
                            Some(sent.id),
                        )
                        .await;
                    }
                }
            });
        }
        _ => {}
    }

    Ok(())
}

async fn fetch_qtop_stickers(
    state: &AppState,
    chat_id: i64,
    filter: StickerTopFilter,
    limit: i64,
) -> AppResult<Vec<StickerUsageRow>> {
    let (since, pack_only) = match filter {
        StickerTopFilter::All => (None, false),
        StickerTopFilter::Days7 => (Some(Utc::now() - ChronoDuration::days(7)), false),
        StickerTopFilter::Days30 => (Some(Utc::now() - ChronoDuration::days(30)), false),
        StickerTopFilter::ChatPacks => (None, true),
        StickerTopFilter::Packs => return Ok(Vec::new()),
    };
    quotes::get_top_used_stickers(state.db.pool(), chat_id, since, pack_only, limit).await
}

async fn build_qtop_ui(
    state: &AppState,
    chat_id: i64,
    filter: StickerTopFilter,
) -> AppResult<(String, InlineKeyboardMarkup)> {
    let (html, sticker_count) = match filter {
        StickerTopFilter::Packs => {
            let packs = quotes::get_top_used_packs(state.db.pool(), chat_id, 10).await?;
            (render_qtop_packs_html(&packs), 0usize)
        }
        other => {
            let rows = fetch_qtop_stickers(state, chat_id, other, 10).await?;
            let cnt = rows.len();
            (render_qtop_stickers_html(other, &rows), cnt)
        }
    };

    let tab = |f: StickerTopFilter, label: &str| {
        let caption = if f == filter {
            format!("• {label}")
        } else {
            label.to_owned()
        };
        InlineKeyboardButton::callback(caption, format!("qtop:{chat_id}:{}:view", f.as_code()))
    };

    let mut rows = vec![
        vec![
            tab(StickerTopFilter::All, "Все время"),
            tab(StickerTopFilter::Days7, "7 дней"),
            tab(StickerTopFilter::Days30, "30 дней"),
        ],
        vec![
            tab(StickerTopFilter::ChatPacks, "Паки чата"),
            tab(StickerTopFilter::Packs, "Топ паков"),
        ],
    ];

    if filter != StickerTopFilter::Packs && sticker_count > 0 {
        let mut send_row = vec![InlineKeyboardButton::callback(
            format!("📤 Показать топ-{}", sticker_count.min(3)),
            format!("qtop:{chat_id}:{}:send3", filter.as_code()),
        )];
        if sticker_count >= 5 {
            send_row.push(InlineKeyboardButton::callback(
                "📤 Показать топ-5",
                format!("qtop:{chat_id}:{}:send5", filter.as_code()),
            ));
        }
        rows.push(send_row);
    }

    Ok((html, InlineKeyboardMarkup::new(rows)))
}

fn render_qtop_stickers_html(filter: StickerTopFilter, rows: &[StickerUsageRow]) -> String {
    let title = match filter {
        StickerTopFilter::All => "📊 <b>Топ стикеров чата (за все время)</b>",
        StickerTopFilter::Days7 => "📊 <b>Топ стикеров чата (за 7 дней)</b>",
        StickerTopFilter::Days30 => "📊 <b>Топ стикеров чата (за 30 дней)</b>",
        StickerTopFilter::ChatPacks => "📊 <b>Топ стикеров из паков чата</b>",
        StickerTopFilter::Packs => "📦 <b>Топ стикерпаков чата</b>",
    };

    if rows.is_empty() {
        let empty = if filter == StickerTopFilter::ChatPacks {
            "Стикеры из паков этого чата пока не отправляли. Сохраните стикеры через <code>/qs</code> и используйте их в группе."
        } else {
            "За выбранный период в этом чате еще не отправляли стикеры."
        };
        return format!("{title}\n\n{empty}");
    }

    let mut out = format!("{title}\n<i>По числу отправок в чате</i>\n\n");
    for (idx, row) in rows.iter().enumerate() {
        let rank = match idx {
            0 => "🥇".to_owned(),
            1 => "🥈".to_owned(),
            2 => "🥉".to_owned(),
            n => format!("<b>{}.</b>", n + 1),
        };
        let emoji = row
            .emoji
            .as_deref()
            .filter(|e| !e.trim().is_empty())
            .unwrap_or("🏷");
        let pack_label = match row.set_name.as_deref().filter(|s| !s.trim().is_empty()) {
            Some(sn) => {
                let display = row
                    .pack_title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(sn);
                format!(
                    "<a href=\"https://t.me/addstickers/{}\">{}</a>",
                    escape_html(sn),
                    escape_html(display),
                )
            }
            None => "без пака".to_owned(),
        };
        out.push_str(&format!(
            "{rank} {} {pack_label} · {}\n",
            escape_html(emoji),
            format_ru_uses(row.use_count),
        ));
    }
    out
}

fn render_qtop_packs_html(packs: &[TopPackUsageRow]) -> String {
    let title = "📦 <b>Топ стикерпаков чата по использованию</b>";
    if packs.is_empty() {
        return format!(
            "{title}\n\nСтатистика по стикерпакам появится после первых отправленных стикеров."
        );
    }

    let mut out = format!("{title}\n<i>Суммарное число отправок из каждого пака</i>\n\n");
    for (idx, p) in packs.iter().enumerate() {
        let rank = match idx {
            0 => "🥇".to_owned(),
            1 => "🥈".to_owned(),
            2 => "🥉".to_owned(),
            n => format!("<b>{}.</b>", n + 1),
        };
        let display = p
            .pack_title
            .as_deref()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or(&p.set_name);
        out.push_str(&format!(
            "{rank} <a href=\"https://t.me/addstickers/{}\">{}</a> · {} ({} шт.)\n",
            escape_html(&p.set_name),
            escape_html(display),
            format_ru_uses(p.total_uses),
            p.unique_stickers,
        ));
    }
    out
}

pub(super) fn format_ru_uses(n: i64) -> String {
    let abs = n.unsigned_abs();
    let rem100 = abs % 100;
    let rem10 = abs % 10;
    let word = if (11..=14).contains(&rem100) {
        "раз"
    } else if matches!(rem10, 2..=4) {
        "раза"
    } else {
        "раз"
    };
    format!("{n} {word}")
}
