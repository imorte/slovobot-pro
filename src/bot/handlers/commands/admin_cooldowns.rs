#[allow(unused_imports)]
use super::*;

pub(super) async fn handle_cleanup_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    if !(msg.chat.is_group() || msg.chat.is_supergroup()) {
        state.outbound.enqueue_html(
            bot,
            state,
            chat_id,
            None,
            Some(msg.id),
            "Команда /cleanup работает только в группах.",
        );
        return Ok(());
    }

    const USAGE: &str = "Для администраторов: /cleanup 60 задает срок в секундах (от 10 до 3600), /cleanup off выключает, /cleanup reset возвращает значение по умолчанию.";
    let reply = |text| {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            msg.thread_id,
            Some(msg.id),
            text,
        );
    };
    let settings = state.chat_settings();
    let trimmed = args.trim();
    if !trimmed.is_empty() {
        if !is_message_from_chat_admin_cached(bot, state, msg).await {
            reply("Настраивать автоочистку могут только администраторы чата.".to_owned());
            return Ok(());
        }
        let seconds = match trimmed.to_ascii_lowercase().as_str() {
            "off" => Some(0),
            "reset" => None,
            raw => match raw.parse::<i32>() {
                Ok(seconds @ 10..=3600) => Some(seconds),
                _ => {
                    reply(USAGE.to_owned());
                    return Ok(());
                }
            },
        };
        settings.set_auto_cleanup_secs(chat_id.0, seconds).await?;
    }
    let status = match settings.auto_cleanup_secs(chat_id.0).await? {
        0 => "выключена".to_owned(),
        seconds => format!("{seconds} сек"),
    };
    let mut text = format!("Автоочистка служебных сообщений: {status}");
    if trimmed.is_empty() {
        text.push_str(
            "

",
        );
        text.push_str(USAGE);
    }
    reply(text);
    Ok(())
}

pub(in crate::bot::handlers) async fn acquire_command_cooldown(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    cmd: BotCommand,
) -> AppResult<bool> {
    let chat_id = msg.chat.id;
    let is_group = is_group_chat(&msg.chat);
    let chat_settings = if is_group {
        Some(get_cached_chat_cooldowns(state, chat_id.0).await?)
    } else {
        None
    };
    let user_id = msg
        .from
        .as_ref()
        .map(|u| u.id.0 as i64)
        .unwrap_or(chat_id.0);
    match state.command_cooldowns.check_and_record(
        &state.cfg.cooldowns,
        chat_settings.as_deref(),
        chat_id.0,
        user_id,
        cmd,
    ) {
        Ok(()) => Ok(true),
        Err(rejection) => {
            Box::pin(handle_cooldown_rejection(bot, state, msg, cmd, rejection)).await?;
            Ok(false)
        }
    }
}

pub(super) async fn handle_cooldown_rejection(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    cmd: BotCommand,
    rejection: CooldownRejection,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if rejection.action == CooldownNoticeAction::ChatAutoDelete {
        // Standalone message with plain name (no reply, no @mention) so nobody is pinged.
        let user_label = msg
            .from
            .as_ref()
            .map(|u| user_display_name(u).replace('@', "＠"))
            .unwrap_or_else(|| "Участник".to_owned());
        let reply = format_chat_cooldown_notice(&user_label, cmd, rejection.hit);
        let remaining_secs = match rejection.hit {
            CooldownHit::User { remaining_secs } | CooldownHit::Global { remaining_secs } => {
                remaining_secs
            }
        };
        let configured_delay = state.cfg.cooldowns.notice_delete_secs;
        if configured_delay > 0 {
            let delay_secs = configured_delay.min(remaining_secs.max(2));
            state.outbound.enqueue_auto_delete_html_with_trigger(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                reply,
                Duration::from_secs(delay_secs),
            );
        } else {
            state
                .outbound
                .enqueue_html(bot, state, chat_id, thread_id, None, reply);
        }
    }
    Ok(())
}

pub(super) async fn handle_cooldown_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            None,
            Some(msg.id),
            "Команда /cooldown работает только в группах.",
        );
        return Ok(());
    }
    let real_reply = msg
        .reply_to_message()
        .filter(|r| !(msg.is_topic_message && Some(r.id.0) == msg.thread_id.map(|t| t.0.0)));
    let (reply_target_kind, replied_user) = match real_reply {
        None => (ReplyTargetKind::None, None),
        Some(r) => match r.from.as_ref().filter(|u| !u.is_bot) {
            Some(user) => (ReplyTargetKind::Human, Some(user)),
            None => (ReplyTargetKind::BotOrChannel, None),
        },
    };
    let action = parse_cooldown_args(args, reply_target_kind);
    match action {
        CooldownCommandAction::Show => {
            if !acquire_command_cooldown(bot, state, msg, BotCommand::Cooldown).await? {
                return Ok(());
            }
            let chat_cd = get_cached_chat_cooldowns(state, chat_id.0).await?;
            let labels = load_cooldown_user_labels(state, &chat_cd).await?;
            let text = format_cooldown_settings(&state.cfg.cooldowns, &chat_cd, &labels, false);
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                text,
            );
        }
        CooldownCommandAction::UnsupportedReplyTarget => {
            if !is_message_from_chat_admin_cached(bot, state, msg).await {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Настраивать кулдауны могут только администраторы чата.",
                );
                return Ok(());
            }
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Нельзя задать или сбросить персональный кулдаун для бота или канала.",
            );
        }
        CooldownCommandAction::InvalidUsage => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Использование:\n\
                 <code>/cooldown</code> показать текущие кулдауны\n\
                 <code>/cooldown user 15</code> личный кулдаун (0 = выкл, можно 2m / 1h)\n\
                 <code>/cooldown global 5</code> общий кулдаун в чате\n\
                 <code>/cooldown gif 30 10</code> личный и общий для команды (0 0 = выкл)\n\
                 <code>/cooldown @ник 60</code> или <code>/cooldown @ник gif 120</code> персонально для участника (либо ответом <code>/cooldown 60</code>)\n\
                 <code>/cooldown reset [команда|@ник]</code> сбросить к умолчанию",
            );
        }
        edit_action => {
            if !is_message_from_chat_admin_cached(bot, state, msg).await {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Настраивать кулдауны могут только администраторы чата.",
                );
                return Ok(());
            }
            let resolved_target = match &edit_action {
                CooldownCommandAction::SetTargetUser { target, .. }
                | CooldownCommandAction::ResetTargetUser { target, .. } => {
                    let Some(uid) =
                        resolve_cooldown_target(state, msg, chat_id.0, replied_user, target)
                            .await?
                    else {
                        state.outbound.enqueue_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Не удалось найти этого участника в текущем чате. Он должен написать хотя бы одно сообщение в этом чате, либо ответьте на его сообщение.",
                        );
                        return Ok(());
                    };
                    Some(uid)
                }
                _ => None,
            };

            let mut user_limit_exceeded = false;
            let updated =
                db_cooldowns::update_chat_cooldowns(state.db.pool(), chat_id.0, |settings| {
                    match &edit_action {
                        CooldownCommandAction::SetUser(secs) => {
                            settings.user_secs = Some(*secs);
                        }
                        CooldownCommandAction::SetGlobal(secs) => {
                            settings.global_secs = Some(*secs);
                        }
                        CooldownCommandAction::SetCommand {
                            cmd: target_cmd,
                            user_secs,
                            global_secs,
                        } => {
                            let entry = settings
                                .commands
                                .entry(target_cmd.metric_name().to_owned())
                                .or_insert_with(CommandCooldownOverride::default);
                            entry.user_secs = Some(*user_secs);
                            if let Some(g) = global_secs {
                                entry.global_secs = Some(*g);
                            }
                        }
                        CooldownCommandAction::SetTargetUser {
                            cmd: target_cmd,
                            secs,
                            ..
                        } => {
                            if let Some(target_uid) = resolved_target {
                                if !settings.users.contains_key(&target_uid)
                                    && settings.users.len() >= MAX_CHAT_USER_COOLDOWN_OVERRIDES
                                {
                                    user_limit_exceeded = true;
                                    return;
                                }
                                let entry = settings.users.entry(target_uid).or_default();
                                match target_cmd {
                                    Some(c) => {
                                        entry.commands.insert(c.metric_name().to_owned(), *secs);
                                    }
                                    None => {
                                        entry.default_secs = Some(*secs);
                                    }
                                }
                            }
                        }
                        CooldownCommandAction::ResetAll => {
                            *settings = Default::default();
                        }
                        CooldownCommandAction::ResetCommand(target_cmd) => {
                            settings.commands.remove(target_cmd.metric_name());
                        }
                        CooldownCommandAction::ResetTargetUser {
                            cmd: target_cmd, ..
                        } => {
                            if let Some(target_uid) = resolved_target {
                                match target_cmd {
                                    Some(c) => {
                                        if let Some(entry) = settings.users.get_mut(&target_uid) {
                                            entry.commands.remove(c.metric_name());
                                            if entry.is_empty() {
                                                settings.users.remove(&target_uid);
                                            }
                                        }
                                    }
                                    None => {
                                        settings.users.remove(&target_uid);
                                    }
                                }
                            }
                        }
                        CooldownCommandAction::Show
                        | CooldownCommandAction::UnsupportedReplyTarget
                        | CooldownCommandAction::InvalidUsage => {}
                    }
                })
                .await?;
            if user_limit_exceeded {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    format!(
                        "Достигнут лимит персональных кулдаунов в этом чате (максимум {MAX_CHAT_USER_COOLDOWN_OVERRIDES}). Сбросьте ненужные через <code>/cooldown reset @ник</code>."
                    ),
                );
                return Ok(());
            }
            state
                .chat_cooldowns
                .insert(chat_id.0, Arc::new(updated.clone()));
            match &edit_action {
                CooldownCommandAction::ResetAll => {
                    state.command_cooldowns.clear_chat(chat_id.0);
                }
                CooldownCommandAction::ResetCommand(target_cmd) => {
                    state
                        .command_cooldowns
                        .clear_command(chat_id.0, *target_cmd);
                }
                CooldownCommandAction::ResetTargetUser {
                    cmd: target_cmd, ..
                } => {
                    if let Some(target_uid) = resolved_target {
                        state
                            .command_cooldowns
                            .clear_user(chat_id.0, target_uid, *target_cmd);
                    }
                }
                _ => {}
            }
            let labels = load_cooldown_user_labels(state, &updated).await?;
            let text = format_cooldown_settings(&state.cfg.cooldowns, &updated, &labels, true);
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                text,
            );
        }
    }
    Ok(())
}

pub(super) async fn handle_delete_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        state.outbound.enqueue_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "В личном чате можно удалить любое сообщение напрямую в Telegram.",
        );
        return Ok(());
    }

    let caller_id = crate::bot::telegram::human_sender_user_id(msg);
    let mut from_last_cache = false;

    let explicit_reply = msg
        .reply_to_message()
        .filter(|r| !(msg.is_topic_message && Some(r.id.0) == msg.thread_id.map(|t| t.0.0)));
    let target_id = if let Some(replied) = explicit_reply {
        let is_our_bot = replied
            .from
            .as_ref()
            .and_then(|u| i64::try_from(u.id.0).ok())
            == Some(state.bot_user_id);
        if !is_our_bot {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Команда /del удаляет только сообщения бота.",
            );
            return Ok(());
        }
        let known_owner = state
            .bot_message_owners
            .get(&(chat_id.0, replied.id.0))
            .or_else(|| crate::bot::telegram::extract_delete_owner(replied));
        let is_owner = caller_id.is_some() && known_owner == caller_id;
        let allowed = is_owner || is_message_from_chat_admin_cached(bot, state, msg).await;
        if !allowed {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Удалить ответ бота может автор команды или администратор чата.",
            );
            return Ok(());
        }
        replied.id
    } else if let Some(uid) = caller_id
        && let Some(last_id) = state.last_user_bot_msg.get(&(chat_id.0, uid))
    {
        from_last_cache = true;
        teloxide::types::MessageId(last_id)
    } else {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Ответьте /del на сообщение бота, которое нужно удалить.",
        );
        return Ok(());
    };

    match crate::bot::telegram::delete_bot_message_group_with_trigger(
        bot, state, chat_id, target_id, None, None,
    )
    .await
    {
        Ok(crate::bot::telegram::DeleteBotMessageOutcome::Deleted) => {
            if let Some(uid) = caller_id
                && state.last_user_bot_msg.get(&(chat_id.0, uid)) == Some(target_id.0)
            {
                state.last_user_bot_msg.remove(&(chat_id.0, uid));
            }
            let _ = bot.delete_message(chat_id, msg.id).await;
        }
        Ok(crate::bot::telegram::DeleteBotMessageOutcome::NotFound) => {
            if let Some(uid) = caller_id
                && state.last_user_bot_msg.get(&(chat_id.0, uid)) == Some(target_id.0)
            {
                state.last_user_bot_msg.remove(&(chat_id.0, uid));
            }
            if from_last_cache {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Последний ответ бота уже удален. Ответьте /del на конкретное сообщение бота.",
                );
            }
        }
        Ok(crate::bot::telegram::DeleteBotMessageOutcome::CantBeDeleted) => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Telegram не позволяет удалить сообщения старше 48 часов или без прав администратора.",
            );
        }
        Err(err) => {
            tracing::warn!(
                chat_id = chat_id.0,
                message_id = target_id.0,
                error_kind = err.kind_str(),
                "failed deleting bot message via /del"
            );
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Не удалось удалить сообщение. Проверьте права бота на удаление сообщений.",
            );
        }
    }
    Ok(())
}

pub(super) async fn resolve_cooldown_target(
    state: &AppState,
    msg: &Message,
    chat_id: i64,
    replied_user: Option<&teloxide::types::User>,
    target: &CooldownTargetUser,
) -> AppResult<Option<i64>> {
    match target {
        CooldownTargetUser::Replied => Ok(replied_user.map(|u| u.id.0 as i64)),
        CooldownTargetUser::Username(username) => {
            if let Some(sender) = msg.from.as_ref().filter(|u| !u.is_bot)
                && sender
                    .username
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(username))
            {
                return Ok(Some(sender.id.0 as i64));
            }
            if let Some(replied) = replied_user.filter(|u| !u.is_bot)
                && replied
                    .username
                    .as_deref()
                    .is_some_and(|u| u.eq_ignore_ascii_case(username))
            {
                return Ok(Some(replied.id.0 as i64));
            }
            Ok(
                archive::find_user_by_username_in_chat(state.db.pool(), chat_id, username)
                    .await?
                    .map(|u| u.user_id),
            )
        }
    }
}

pub(super) async fn load_cooldown_user_labels(
    state: &AppState,
    settings: &crate::config::ChatCooldownSettings,
) -> AppResult<std::collections::HashMap<i64, String>> {
    if settings.users.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut ids: Vec<i64> = settings.users.keys().copied().collect();
    ids.sort_unstable();
    ids.dedup();
    let users = archive::get_users_map(state.db.pool(), &ids).await?;
    Ok(users
        .into_iter()
        .map(|(uid, row)| (uid, row.display_name().replace('@', "＠")))
        .collect())
}

pub(super) async fn handle_quiz_off_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Команда /quiz_off работает в групповых чатах.",
        );
        return Ok(());
    }
    let Some(from) = msg.from.as_ref() else {
        return Ok(());
    };
    let uid = from.id.0 as i64;
    let deleted = sqlx::query("DELETE FROM quote_game_opt_out WHERE chat_id = $1 AND user_id = $2")
        .bind(chat_id.0)
        .bind(uid)
        .execute(state.db.pool())
        .await?
        .rows_affected();
    let html = if deleted > 0 {
        "🎮 Вы снова участвуете в «Угадай цитату» в этом чате. Повторный /quiz_off снова исключит ваши сообщения."
    } else {
        sqlx::query(
            "INSERT INTO quote_game_opt_out (chat_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
        )
        .bind(chat_id.0)
        .bind(uid)
        .execute(state.db.pool())
        .await?;
        let _ = sqlx::query(
            r#"
            DELETE FROM quote_game_daily_rounds r
            WHERE r.chat_id = $1
              AND EXISTS (
                  SELECT 1 FROM jsonb_array_elements(r.questions_json) AS q
                  WHERE (q->>'correct_user_id')::BIGINT = $2
              )
            "#,
        )
        .bind(chat_id.0)
        .bind(uid)
        .execute(state.db.pool())
        .await;
        "🙈 Ваши сообщения исключены из игры «Угадай цитату» в этом чате (ни как вопросы, ни как варианты ответа). Повторный /quiz_off вернет участие."
    };
    state
        .outbound
        .enqueue_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), html);
    Ok(())
}
