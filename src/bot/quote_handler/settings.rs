use teloxide::payloads::{AnswerCallbackQuerySetters, EditMessageTextSetters};
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, ParseMode};

use crate::bot::telegram::{
    delete_bot_message_group_with_trigger, fallback_reply_trigger_id, is_chat_admin_cached,
    is_forum_chat, is_group_chat, is_message_from_chat_admin_cached,
    refresh_interactive_panel_cleanup, send_ephemeral_html,
};
use crate::bot::{AppBot, AppState};
use crate::db::quotes::{self, QuoteSettings};
use crate::error::AppResult;
use crate::render::{PartialQuoteMode, QuoteBackdrop, QuoteBubbleStyle};

/// Interactive `/qsettings` inline keyboard menu.
pub async fn handle_qsettings_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    if !is_message_from_chat_admin_cached(bot, state, msg).await {
        send_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Менять настройки цитат в группе могут только администраторы.",
        )
        .await?;
        return Ok(());
    }

    let settings =
        quotes::get_or_default_settings(state.db.pool(), chat_id.0, state.cfg.quotes.default_scale)
            .await?;
    let (text, kb) = render_qsettings_ui(
        &settings,
        is_group_chat(&msg.chat),
        is_forum_chat(&msg.chat),
    );

    state.outbound.enqueue_ephemeral_markup_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        text,
        kb,
    );
    Ok(())
}

pub async fn handle_qsettings_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(data) = q.data.as_deref() else {
        return Ok(());
    };
    let Some(rest) = data.strip_prefix("qset:") else {
        return Ok(());
    };
    let Some((scope_str, action)) = rest.split_once(':') else {
        return Ok(());
    };
    let Ok(scope_id) = scope_str.parse::<i64>() else {
        return Ok(());
    };

    let Some(msg) = q.regular_message() else {
        return Ok(());
    };
    if msg.chat.id.0 != scope_id {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта панель настроек относится к другому чату.")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    if scope_id > 0 && (q.from.id.0 as i64) != scope_id {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Нельзя менять чужие личные настройки цитат.")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    if scope_id < 0 && !is_chat_admin_cached(bot, state, ChatId(scope_id), q.from.id).await {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Менять настройки цитат могут только администраторы чата.")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    if action == "close" {
        match delete_bot_message_group_with_trigger(
            bot,
            state,
            msg.chat.id,
            msg.id,
            None,
            fallback_reply_trigger_id(msg),
        )
        .await
        {
            Ok(crate::bot::telegram::DeleteBotMessageOutcome::CantBeDeleted) => {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Telegram не позволяет удалить сообщения старше 48 часов или без прав администратора.")
                    .show_alert(true)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
            }
            Ok(_) => {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
            }
            Err(err) => {
                tracing::warn!(
                    chat_id = msg.chat.id.0,
                    message_id = msg.id.0,
                    error_kind = err.kind_str(),
                    "failed closing qsettings panel"
                );
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Не удалось закрыть панель.")
                    .show_alert(true)
                    .await
                    .inspect_err(|err| state.metrics.record_telegram_error(err));
            }
        }
        return Ok(());
    }

    if action == "scale" {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Настройка масштаба отключена")
            .show_alert(true)
            .await
            .inspect_err(|err| state.metrics.record_telegram_error(err));
        return Ok(());
    }

    let mut settings =
        quotes::get_or_default_settings(state.db.pool(), scope_id, state.cfg.quotes.default_scale)
            .await?;

    match action {
        "fmt" => {
            settings.output_format = match settings.output_format.as_str() {
                "webp" => "img".to_owned(),
                _ => "webp".to_owned(),
            };
        }
        "style" => {
            settings.bubble_style = if settings.bubble_style.eq_ignore_ascii_case("classic") {
                "glass".to_owned()
            } else {
                "classic".to_owned()
            };
        }
        "bg" => {
            settings.backdrop_style = match settings.backdrop_style.as_str() {
                "aurora" => "mesh".to_owned(),
                "mesh" => "doodle".to_owned(),
                _ => "aurora".to_owned(),
            };
        }
        "partial" => {
            settings.partial_quote_mode = match settings.partial_quote_mode.as_str() {
                "framed" => "plain".to_owned(),
                "plain" => "off".to_owned(),
                _ => "framed".to_owned(),
            };
        }
        "topic" => settings.show_topic_badge = !settings.show_topic_badge,
        "reply" => settings.include_reply = !settings.include_reply,
        "media" => settings.include_media = !settings.include_media,
        "crop" => settings.smart_crop = !settings.smart_crop,
        "role" => settings.show_role_badge = !settings.show_role_badge,
        "emoji" if scope_id < 0 => cycle_pack_emoji(&mut settings),
        "reset" => {
            settings = QuoteSettings::default_for(scope_id, state.cfg.quotes.default_scale);
        }
        _ => return Ok(()),
    }

    refresh_interactive_panel_cleanup(bot, state, msg.chat.id, msg.id).await?;
    quotes::upsert_settings(state.db.pool(), &settings).await?;
    let (text, kb) = render_qsettings_ui(
        &settings,
        is_group_chat(&msg.chat),
        is_forum_chat(&msg.chat),
    );

    let _ = bot
        .edit_message_text(msg.chat.id, msg.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(kb)
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err));
    let _ = bot
        .answer_callback_query(q.id.clone())
        .text("Сохранено")
        .await
        .inspect_err(|err| state.metrics.record_telegram_error(err));
    Ok(())
}

pub(super) fn cycle_pack_emoji(settings: &mut QuoteSettings) {
    const EMOJIS: &[&str] = &["💜", "💬", "🔥", "😂", "⭐", "🗿"];
    let next = EMOJIS
        .iter()
        .position(|&emoji| emoji == settings.sticker_emoji)
        .map_or(0, |i| (i + 1) % EMOJIS.len());
    settings.sticker_emoji = EMOJIS[next].to_owned();
}

fn render_qsettings_ui(
    s: &QuoteSettings,
    is_group: bool,
    is_forum: bool,
) -> (String, InlineKeyboardMarkup) {
    let on_off = |b: bool| if b { "Вкл." } else { "Выкл." };
    let fmt_label = match s.output_format.as_str() {
        "img" | "image" => "Фото на фоне",
        _ => "Стикер",
    };
    let style_label = match QuoteBubbleStyle::from_db(&s.bubble_style) {
        QuoteBubbleStyle::Glass => "Стекло",
        QuoteBubbleStyle::Classic => "Классика",
    };
    let bg_label = match QuoteBackdrop::from_db(&s.backdrop_style) {
        QuoteBackdrop::Aurora => "Аврора",
        QuoteBackdrop::Mesh => "Меш",
        QuoteBackdrop::Doodle => "Дудл",
    };
    let partial_label = match PartialQuoteMode::from_db(&s.partial_quote_mode) {
        PartialQuoteMode::Framed => "В рамке",
        PartialQuoteMode::Plain => "Текст",
        PartialQuoteMode::Off => "Выкл.",
    };
    let scope_note = if is_group {
        "Действуют на новые цитаты в этом чате."
    } else {
        "Действуют на ваши личные цитаты."
    };
    let text = format!(
        "⚙️ <b>Настройки цитат</b>\n\
         <i>{scope_note}</i>\n\n\
         <b>Формат:</b> {fmt_label}\n\
         <b>Стиль:</b> {style_label}\n\
         <b>Фон</b> (<code>/q i</code>): {bg_label}"
    );

    let sc = s.scope_id;
    let button =
        |label, action| InlineKeyboardButton::callback(label, format!("qset:{sc}:{action}"));
    let mut rows = vec![
        vec![button(format!("🖥 Формат: {fmt_label}"), "fmt")],
        vec![
            button(format!("✨ Стиль: {style_label}"), "style"),
            button(format!("🎨 Фон: {bg_label}"), "bg"),
        ],
        vec![button(format!("❝ Цитата: {partial_label}"), "partial")],
        vec![
            button(format!("💬 Ответ: {}", on_off(s.include_reply)), "reply"),
            button(format!("📎 Медиа: {}", on_off(s.include_media)), "media"),
        ],
        vec![button(
            format!("🖼 Умная обрезка: {}", on_off(s.smart_crop)),
            "crop",
        )],
        vec![button("↩️ Сбросить".to_owned(), "reset")],
    ];
    if is_group {
        rows[2].push(button(
            format!("🏷 Роль автора: {}", on_off(s.show_role_badge)),
            "role",
        ));
        if is_forum {
            rows.insert(
                3,
                vec![button(
                    format!("📌 Тема форума: {}", on_off(s.show_topic_badge)),
                    "topic",
                )],
            );
        }
        rows.push(vec![button("❌ Закрыть".to_owned(), "close")]);
    }
    (text, InlineKeyboardMarkup::new(rows))
}
