#[allow(unused_imports)]
use super::*;

#[cfg(feature = "challenges")]
pub(super) async fn handle_nofuck_pardon_command(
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
            "Команда /pardon работает только в группах.",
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
            "Отменять сброс вызова «Без мата» могут только администраторы чата.",
        );
        return Ok(());
    }
    let real_reply = msg
        .reply_to_message()
        .filter(|r| !(msg.is_topic_message && Some(r.id.0) == msg.thread_id.map(|t| t.0.0)));
    let replied_user = real_reply.and_then(|r| r.from.as_ref().filter(|u| !u.is_bot));
    let trimmed = args.trim();
    let target = if let Some(first_token) = trimmed.split_whitespace().next() {
        if first_token.starts_with('@') || replied_user.is_none() {
            let cleaned = first_token.trim_start_matches('@');
            if cleaned.is_empty() {
                None
            } else {
                Some(CooldownTargetUser::Username(cleaned.to_owned()))
            }
        } else {
            // Admin replied to a message and added a free-text note (e.g. `/nofuck_pardon ложное`).
            Some(CooldownTargetUser::Replied)
        }
    } else if replied_user.is_some() {
        Some(CooldownTargetUser::Replied)
    } else {
        None
    };

    let Some(target) = target else {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Ответьте командой <code>/pardon</code> на сообщение участника или укажите <code>/pardon @ник</code>, чтобы отменить последний ложный сброс вызова «Без мата».",
        );
        return Ok(());
    };

    let Some(target_uid) =
        resolve_cooldown_target(state, msg, chat_id.0, replied_user, &target).await?
    else {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Не удалось найти этого участника в текущем чате. Ответьте на его сообщение или укажите @ник участника, который уже писал в этом чате.",
        );
        return Ok(());
    };

    let target_label = if let Some(u) = replied_user.filter(|u| u.id.0 as i64 == target_uid) {
        user_display_name(u).replace('@', "＠")
    } else {
        archive::get_user(state.db.pool(), target_uid)
            .await?
            .map(|u| u.safe_display_name())
            .unwrap_or_else(|| format!("id:{target_uid}"))
    };

    match nofuck::pardon_last_violation(state.db.pool(), chat_id.0, target_uid, Utc::now()).await? {
        PardonOutcome::Restored {
            restored_secs,
            rule_id,
        } => {
            state.active_nofuck.insert((chat_id.0, target_uid));
            let dur = format_ru_duration(restored_secs);
            let rule_note = rule_id
                .as_deref()
                .map(|r| format!(" (срабатывание: <code>{}</code>)", escape_html(r)))
                .unwrap_or_default();
            state.outbound.enqueue_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                format!(
                    "✅ Сброс вызова «Без мата» для <b>{}</b> отменен.\n\
                     Стрик восстановлен: <b>{}</b>{}.",
                    escape_html(&target_label),
                    escape_html(&dur),
                    rule_note,
                ),
            );
        }
        PardonOutcome::AlreadyActive => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                format!(
                    "ℹ️ У <b>{}</b> вызов «Без мата» уже активен.",
                    escape_html(&target_label)
                ),
            );
        }
        PardonOutcome::Expired => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                format!(
                    "ℹ️ Для <b>{}</b> окно помилования истекло (сброс можно отменить только в течение 48 часов).",
                    escape_html(&target_label)
                ),
            );
        }
        PardonOutcome::NothingToPardon => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                format!(
                    "ℹ️ У <b>{}</b> нет последнего сброса вызова «Без мата», который можно отменить.",
                    escape_html(&target_label)
                ),
            );
        }
    }
    Ok(())
}

#[cfg(feature = "challenges")]
pub(in crate::bot::handlers) async fn handle_toxic_nomination(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    actor: &teloxide::types::User,
    target: &teloxide::types::User,
) -> AppResult<()> {
    let roll_backfire = {
        let mut rng = rand::rng();
        rng.random_range(0u16..10_000)
    };
    let outcome = toxic::apply_toxic_nomination(
        state.db.pool(),
        msg.chat.id.0,
        actor.id.0 as i64,
        target.id.0 as i64,
        roll_backfire,
        &state.cfg.toxic,
        Utc::now(),
    )
    .await?;
    state
        .metrics
        .toxic_events_total
        .fetch_add(1, Ordering::Relaxed);

    let mut tag_sync_new_holder: Option<Option<i64>> = None;
    match &outcome {
        toxic::ToxicNominationOutcome::SelfNominated { .. }
        | toxic::ToxicNominationOutcome::Backfired { .. } => {
            state
                .toxic_holders
                .insert(msg.chat.id.0, Some(actor.id.0 as i64));
            tag_sync_new_holder = Some(Some(actor.id.0 as i64));
        }
        toxic::ToxicNominationOutcome::Assigned { target_id }
        | toxic::ToxicNominationOutcome::Stolen { target_id, .. } => {
            state.toxic_holders.insert(msg.chat.id.0, Some(*target_id));
            tag_sync_new_holder = Some(Some(*target_id));
        }
        toxic::ToxicNominationOutcome::TargetIsAlreadyToxic { target_id } => {
            state.toxic_holders.insert(msg.chat.id.0, Some(*target_id));
        }
        toxic::ToxicNominationOutcome::ActorIsAlreadyToxic => {
            state
                .toxic_holders
                .insert(msg.chat.id.0, Some(actor.id.0 as i64));
        }
        toxic::ToxicNominationOutcome::Cooldown { .. } => {}
    }
    #[cfg(all(feature = "reputation", feature = "challenges"))]
    if let Some(new_holder) = tag_sync_new_holder {
        crate::bot::tag_votes::sync_toxic_member_tags(bot, state, msg.chat.id.0, new_holder).await;
    }
    #[cfg(not(all(feature = "reputation", feature = "challenges")))]
    let _ = tag_sync_new_holder;

    let prev_mention = match &outcome {
        toxic::ToxicNominationOutcome::Stolen { prev_toxic_id, .. } => {
            archive::get_user(state.db.pool(), *prev_toxic_id)
                .await?
                .map(|u| u.safe_display_name())
        }
        _ => None,
    };

    let reply = format_nomination_outcome(
        &user_display_name(actor),
        &user_display_name(target),
        prev_mention.as_deref(),
        &outcome,
    );
    let kind = match outcome {
        toxic::ToxicNominationOutcome::ActorIsAlreadyToxic
        | toxic::ToxicNominationOutcome::TargetIsAlreadyToxic { .. }
        | toxic::ToxicNominationOutcome::Cooldown { .. } => EventNotice::ToxicRejected,
        _ => EventNotice::Toxic,
    };
    state.outbound.enqueue_event_notice(
        bot,
        state,
        msg.chat.id,
        msg.thread_id,
        Some(msg.id),
        kind,
        reply,
    );
    Ok(())
}

#[cfg(feature = "challenges")]
pub(super) fn nomat_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("Начать серию", "nm:start"),
        InlineKeyboardButton::callback("Выйти", "nm:stop"),
    ]])
}

#[cfg(feature = "challenges")]
pub(super) fn render_nomat_board(
    header: Option<&str>,
    board: &[nofuck::NofuckLeaderboardEntry],
    now: chrono::DateTime<Utc>,
) -> String {
    let mut text = String::new();
    if let Some(h) = header {
        text.push_str(h);
    }
    let mut active: Vec<_> = board.iter().filter(|e| e.active).collect();
    active.sort_by_key(|e| {
        let current = e
            .started_at
            .map(|s| (now - s).num_seconds().max(0))
            .unwrap_or(0);
        std::cmp::Reverse(current)
    });
    if !active.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("<b>🟢 Сейчас держатся</b>");
        for (i, entry) in active.iter().enumerate() {
            let current = entry
                .started_at
                .map(|s| (now - s).num_seconds().max(0))
                .unwrap_or(0);
            text.push_str(&format!(
                "\n{}. {} · {}",
                i + 1,
                escape_html(&entry.display_name()),
                format_ru_duration(current),
            ));
        }
    }
    if !board.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str("<b>🏆 Рекорды чата</b>");
        for (i, entry) in board.iter().enumerate() {
            let dur = format_ru_duration(entry.effective_best_secs(now));
            let marker = if entry.active { "🟢" } else { "⚪" };
            text.push_str(&format!(
                "\n{}. {marker} {} · {} (попыток: {})",
                i + 1,
                escape_html(&entry.display_name()),
                dur,
                entry.attempts
            ));
        }
    } else if text.is_empty() {
        text.push_str(
            "В вызове «Без мата» пока никто не участвует. Нажмите кнопку ниже, чтобы начать первую серию.",
        );
    }
    text
}

#[cfg(feature = "challenges")]
pub(in crate::bot::handlers) async fn handle_nomat_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let Some(msg) = q.regular_message() else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    if !is_group_chat(&msg.chat) {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let chat_id = msg.chat.id;
    if !state
        .chat_settings()
        .chat_modules(chat_id.0)
        .await?
        .is_enabled(modules::FeatureModule::Challenges)
    {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Модуль «Челленджи» отключен в этом чате.")
            .show_alert(true)
            .await;
        return Ok(());
    }
    let uid = q.from.id.0 as i64;
    let now = Utc::now();
    let toast = match data {
        "nm:start" => {
            let outcome = nofuck::start_or_status(state.db.pool(), chat_id.0, uid, now).await?;
            state.active_nofuck.insert((chat_id.0, uid));
            match outcome {
                ChallengeStartOutcome::Started { .. } => {
                    "Вы начали серию «Без мата»! Удачи.".to_owned()
                }
                ChallengeStartOutcome::AlreadyActive { current_secs, .. } => {
                    format!("Серия уже идет: {}", format_ru_duration(current_secs))
                }
            }
        }
        "nm:stop" => match nofuck::stop_challenge(state.db.pool(), chat_id.0, uid, now).await? {
            nofuck::StopChallengeOutcome::Stopped { streak_secs, .. } => {
                state.active_nofuck.remove(&(chat_id.0, uid));
                format!(
                    "Вы вышли из челленджа (серия: {}).",
                    format_ru_duration(streak_secs)
                )
            }
            nofuck::StopChallengeOutcome::NotActive => {
                "Вы сейчас не участвуете в челлендже.".to_owned()
            }
        },
        _ => {
            let _ = bot.answer_callback_query(q.id.clone()).await;
            return Ok(());
        }
    };
    let board = nofuck::get_leaderboard(state.db.pool(), chat_id.0, 15).await?;
    let text = render_nomat_board(Some("<b>Без мата 👮‍♂️</b>"), &board, now);
    let _ = bot
        .edit_message_text(chat_id, msg.id, text)
        .parse_mode(ParseMode::Html)
        .reply_markup(nomat_keyboard())
        .await
        .inspect_err(|err| {
            if !matches!(
                err,
                teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)
            ) {
                state.metrics.record_telegram_error(err);
            }
        });
    let _ = bot.answer_callback_query(q.id.clone()).text(toast).await;
    Ok(())
}
