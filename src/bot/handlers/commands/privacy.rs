#[allow(unused_imports)]
use super::*;

pub(super) async fn handle_privacy_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        let retention = if state.cfg.storage.message_text_retention_days > 0 {
            format!(
                "Тексты сообщений автоматически очищаются через {} дн.",
                state.cfg.storage.message_text_retention_days
            )
        } else {
            "Автоочистка текстов по сроку не включена.".to_owned()
        };
        let gif_scope = if state.cfg.storage.is_global_gif_pool() {
            "общий для сервера (стикеры хранятся отдельно по чатам)"
        } else {
            "отдельно по чатам"
        };
        state.outbound.enqueue_html(
            bot,
            state,
            chat_id,
            None,
            Some(msg.id),
            format!(
                "🔒 <b>Приватность данных</b>\n\n\
                 Бот хранит счетчики активности, словарь, репутацию и (если включено в группе) архив текстов сообщений для цитат и пересчета статистики.\n\
                 • GIF-пул: <b>{gif_scope}</b>\n\
                 {retention}\n\n\
                 Выполните /forget_me в ЛС или в группе, чтобы удалить свои сохраненные тексты сообщений. Администраторы управляют режимом архива через /settings или /privacy."
            ),
        );
        return Ok(());
    }

    let trimmed = args.trim();
    if trimmed.is_empty() {
        if !acquire_command_cooldown(bot, state, msg, BotCommand::Privacy).await? {
            return Ok(());
        }
        let privacy = archive::get_chat_privacy(state.db.pool(), chat_id.0).await?;
        let archive_status = if privacy.archive_texts {
            "включен (сохраняются тексты для архива и цитат)"
        } else {
            "выключен (только статистика, тексты сообщений не сохраняются)"
        };
        let leave_status = if privacy.delete_archive_on_leave {
            "включено (тексты очищаются при удалении бота из чата)"
        } else {
            "выключено"
        };
        let retention = if state.cfg.storage.message_text_retention_days > 0 {
            format!("{} дн.", state.cfg.storage.message_text_retention_days)
        } else {
            "бессрочно".to_owned()
        };
        let gif_scope = if state.cfg.storage.is_global_gif_pool() {
            "общий для сервера (стикеры хранятся отдельно по чатам)"
        } else {
            "отдельно по чатам"
        };
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            format!(
                "🔒 <b>Приватность этого чата</b>\n\n\
                 • Архив текстов: <b>{archive_status}</b>\n\
                 • Очистка при выходе бота: <b>{leave_status}</b>\n\
                 • Хранение текстов: <b>{retention}</b>\n\
                 • GIF-пул: <b>{gif_scope}</b>\n\n\
                 <b>Команды для участников:</b>\n\
                 <code>/forget_me</code> удалить свои сохраненные тексты в этом чате\n\n\
                 <b>Команды для администраторов:</b>\n\
                 <code>/privacy archive on|off</code> включить или выключить сохранение текстов\n\
                 <code>/privacy delete_on_leave on|off</code> автоочистка архива при выходе бота\n\
                 <code>/privacy purge confirm</code> очистить все сохраненные тексты в этом чате"
            ),
        );
        return Ok(());
    }

    if !is_message_from_chat_admin_cached(bot, state, msg).await {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Менять настройки приватности могут только администраторы чата.",
        );
        return Ok(());
    }

    let tokens: Vec<String> = trimmed
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .collect();
    let parse_toggle = |v: &str| match v {
        "on" | "1" | "true" | "вкл" | "да" => Some(true),
        "off" | "0" | "false" | "выкл" | "нет" => Some(false),
        _ => None,
    };

    match tokens.as_slice() {
        [sub, val] if matches!(sub.as_str(), "archive" | "архив") => {
            if let Some(enabled) = parse_toggle(val) {
                archive::set_chat_archive_texts(state.db.pool(), chat_id.0, enabled).await?;
                state.archive_texts.insert(chat_id.0, enabled);
                let reply = if enabled {
                    "✅ Сохранение текстов сообщений в архиве включено."
                } else {
                    "✅ Режим только статистики включен: новые тексты сообщений больше не сохраняются в архив (счетчики слов, репутация и вызов «Без мата» продолжают работать)."
                };
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    reply,
                );
                return Ok(());
            }
        }
        [sub, val] if matches!(sub.as_str(), "delete_on_leave" | "leave_delete") => {
            if let Some(enabled) = parse_toggle(val) {
                archive::set_chat_delete_archive_on_leave(state.db.pool(), chat_id.0, enabled)
                    .await?;
                let reply = if enabled {
                    "✅ Автоочистка архива текстов при удалении бота из чата включена."
                } else {
                    "✅ Автоочистка архива текстов при удалении бота из чата выключена."
                };
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    reply,
                );
                return Ok(());
            }
        }
        [sub, confirm]
            if matches!(sub.as_str(), "purge" | "purge_archive")
                && matches!(confirm.as_str(), "confirm" | "подтвердить") =>
        {
            let cleared = archive::redact_chat_texts(state.db.pool(), chat_id.0).await?;
            state.outbound.enqueue_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                format!(
                    "✅ Архив текстов этого чата очищен (обезличено сообщений: <b>{cleared}</b>). Счетчики статистики и репутация сохранены."
                ),
            );
            return Ok(());
        }
        _ => {}
    }

    state.outbound.enqueue_ephemeral_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        "Использование:\n\
         <code>/privacy</code> показать текущие настройки\n\
         <code>/privacy archive on|off</code> включить или выключить сохранение текстов\n\
         <code>/privacy delete_on_leave on|off</code> очистка текстов при выходе бота\n\
         <code>/privacy purge confirm</code> очистить сохраненные тексты в чате",
    );
    Ok(())
}

pub(super) async fn handle_forget_me_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    if !is_group_chat(&msg.chat) {
        return dm_settings::handle_dm_forget_me_entry(bot, state, msg).await;
    }
    if !acquire_command_cooldown(bot, state, msg, BotCommand::ForgetMe).await? {
        return Ok(());
    }
    let cleared =
        archive::redact_user_texts_in_chat(state.db.pool(), chat_id.0, user.id.0 as i64).await?;
    let label = user_display_name(user).replace('@', "＠");
    state.outbound.enqueue_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        format!(
            "✅ Готово, <b>{}</b>: ваши сохраненные тексты сообщений в этом чате удалены (обработано записей: <b>{cleared}</b>). Персональная статистика, счетчики слов и уже созданные цитаты-стикеры сохранены; сбор новых сообщений не отключается.",
            escape_html(&label)
        ),
    );
    Ok(())
}
