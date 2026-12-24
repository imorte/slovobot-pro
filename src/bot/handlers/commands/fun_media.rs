#[allow(unused_imports)]
use super::*;

#[cfg(feature = "fun")]
pub(super) const AI_NOT_CONFIGURED_REPLY: &str =
    "ИИ-анекдоты еще не настроены. Пока можно попробовать /anek.";
#[cfg(feature = "fun")]
pub(super) const AI_UPSTREAM_ERROR_REPLIES: &[&str] = &[
    "ИИ решил устроить глобальный шатдаун, лишь бы не придумывать этот анекдот.",
    "Нейросеть увидела запрос и выдернула вилку из розетки. Попробуйте позже.",
    "ИИ притворился, что его нет дома. Постучите еще раз попозже.",
    "Нейросеть ушла на перекур вместо того, чтобы шутить. Попробуйте чуть позже.",
    "Нейросеть предпочла упасть, но не рассказывать этот анекдот. Попробуйте еще раз.",
];

#[cfg(feature = "fun")]
pub(super) fn anek_more_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "🎲 Еще",
        "md:a:r",
    )]])
}

#[cfg(feature = "fun")]
pub(super) fn parse_gif_args(args: &str) -> (bool, i64) {
    let mut approved_only = true;
    let mut count = 1i64;
    for tok in args.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "new" | "vote" | "новые") {
            approved_only = false;
        } else if let Ok(n) = lower.parse::<i64>() {
            count = n.clamp(1, 12);
        }
    }
    (approved_only, count)
}

#[cfg(feature = "fun")]
pub(super) fn parse_sticker_args(args: &str) -> (bool, i64) {
    let mut frequent = false;
    let mut count = 1i64;
    for tok in args.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "top" | "freq" | "частые") {
            frequent = true;
        } else if let Ok(n) = lower.parse::<i64>() {
            count = n.clamp(1, 12);
        }
    }
    (frequent, count)
}

#[cfg(feature = "fun")]
pub(super) async fn dispatch_gif_fetch(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    approved_only: bool,
    count: i64,
) -> AppResult<()> {
    let pool_scope = (!state.cfg.storage.is_global_gif_pool()).then_some(chat_id.0);
    let items = media_pool::fetch_gifs(state.db.pool(), pool_scope, approved_only, count).await?;
    if items.is_empty() {
        let (empty_msg, btn_label, btn_cb) = if approved_only {
            (
                "Одобренных гифок пока нет. Нажмите «Новые», чтобы оценить гифки из очереди, или отправьте пару GIF в чат.",
                "🗳 Новые на оценку",
                "md:g:n",
            )
        } else {
            (
                "Новых гифок на оценку пока нет: все уже оценены или пул пуст. Отправьте любую GIF в чат, чтобы пополнить очередь.",
                "🎲 Показать одобренные",
                "md:g:a",
            )
        };
        state.outbound.enqueue_ephemeral_markup_html(
            bot,
            state,
            chat_id,
            thread_id,
            reply_to,
            empty_msg,
            InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                btn_label, btn_cb,
            )]]),
        );
        return Ok(());
    }
    let batch = items.into_iter().map(|i| (i.id, i.file_id)).collect();
    state
        .outbound
        .enqueue_media_batch(bot, state, chat_id, thread_id, reply_to, true, batch);
    Ok(())
}

#[cfg(feature = "fun")]
pub(super) async fn dispatch_sticker_fetch(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<teloxide::types::ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    frequent: bool,
    count: i64,
) -> AppResult<()> {
    let pool_scope = (!state.cfg.storage.is_global_sticker_pool()).then_some(chat_id.0);
    let items = media_pool::fetch_stickers(state.db.pool(), pool_scope, frequent, count).await?;
    if items.is_empty() {
        if frequent {
            state.outbound.enqueue_ephemeral_markup_html(
                bot,
                state,
                chat_id,
                thread_id,
                reply_to,
                "Частых стикеров в этом чате пока не накопилось. Отправляйте любимые стикеры в чат или нажмите «Случайный».",
                InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                    "🎲 Случайный стикер",
                    "md:s:r",
                )]]),
            );
        } else {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                reply_to,
                "Стикеров в пуле этого чата пока нет. Отправляйте стикеры в чат, чтобы пополнить пул.",
            );
        }
        return Ok(());
    }
    let batch = items.into_iter().map(|i| (i.id, i.file_id)).collect();
    state
        .outbound
        .enqueue_media_batch(bot, state, chat_id, thread_id, reply_to, false, batch);
    Ok(())
}

#[cfg(feature = "fun")]
pub(in crate::bot::handlers) async fn handle_media_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let Some(msg) = q.regular_message() else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    let is_group = is_group_chat(&msg.chat);

    if is_group
        && !state
            .chat_settings()
            .chat_modules(chat_id.0)
            .await?
            .is_enabled(modules::FeatureModule::Fun)
    {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Модуль «Анекдоты и мемы» отключен в этом чате.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    match data {
        "md:v:1" | "md:v:-1" => {
            if !is_group {
                let _ = bot.answer_callback_query(q.id.clone()).await;
                return Ok(());
            }
            let vote = if data == "md:v:1" { 1i16 } else { -1i16 };
            if let Some(outcome) = media_pool::vote_on_sent_media(
                state.db.pool(),
                chat_id.0,
                msg.id.0,
                q.from.id.0 as i64,
                vote,
                state.cfg.storage.gif_approval_score,
            )
            .await?
            {
                if vote > 0 {
                    state.gif_cleanup.keep(chat_id, msg.id);
                }
                let label = match outcome.new_status.as_str() {
                    "approved" => "Одобрена",
                    "banned" => "Скрыта",
                    _ => "На голосовании",
                };
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text(format!("Гифка: {label} (рейтинг: {})", outcome.score))
                    .await;
            } else {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Эта гифка уже не в очереди голосования.")
                    .await;
            }
            return Ok(());
        }
        "md:g:a" | "md:g:n" => {
            if !is_group {
                let _ = bot.answer_callback_query(q.id.clone()).await;
                return Ok(());
            }
            if !get_cached_gif_enabled(state, chat_id.0).await? {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Гифки отключены в этом чате.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            let uid = q.from.id.0 as i64;
            let chat_cd = get_cached_chat_cooldowns(state, chat_id.0).await?;
            if let Err(rej) = state.command_cooldowns.check_and_record(
                &state.cfg.cooldowns,
                Some(&chat_cd),
                chat_id.0,
                uid,
                BotCommand::Gif,
            ) {
                let secs = match rej.hit {
                    CooldownHit::User { remaining_secs }
                    | CooldownHit::Global { remaining_secs } => remaining_secs,
                };
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text(format!("Подождите {secs} сек."))
                    .await;
                return Ok(());
            }
            let _ = bot.answer_callback_query(q.id.clone()).await;
            let approved_only = data == "md:g:a";
            let bot_c = bot.clone();
            let state_c = state.clone();
            state.command_tasks.spawn(async move {
                let _ = dispatch_gif_fetch(
                    &bot_c,
                    &state_c,
                    chat_id,
                    thread_id,
                    None,
                    approved_only,
                    1,
                )
                .await;
            });
            return Ok(());
        }
        "md:s:r" | "md:s:f" => {
            if !is_group {
                let _ = bot.answer_callback_query(q.id.clone()).await;
                return Ok(());
            }
            let uid = q.from.id.0 as i64;
            let chat_cd = get_cached_chat_cooldowns(state, chat_id.0).await?;
            if let Err(rej) = state.command_cooldowns.check_and_record(
                &state.cfg.cooldowns,
                Some(&chat_cd),
                chat_id.0,
                uid,
                BotCommand::Sticker,
            ) {
                let secs = match rej.hit {
                    CooldownHit::User { remaining_secs }
                    | CooldownHit::Global { remaining_secs } => remaining_secs,
                };
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text(format!("Подождите {secs} сек."))
                    .await;
                return Ok(());
            }
            let _ = bot.answer_callback_query(q.id.clone()).await;
            let frequent = data == "md:s:f";
            let bot_c = bot.clone();
            let state_c = state.clone();
            state.command_tasks.spawn(async move {
                let _ =
                    dispatch_sticker_fetch(&bot_c, &state_c, chat_id, thread_id, None, frequent, 1)
                        .await;
            });
            return Ok(());
        }
        "md:a:r" => {
            let uid = q.from.id.0 as i64;
            let chat_cd = if is_group {
                Some(get_cached_chat_cooldowns(state, chat_id.0).await?)
            } else {
                None
            };
            if let Err(rej) = state.command_cooldowns.check_and_record(
                &state.cfg.cooldowns,
                chat_cd.as_deref(),
                chat_id.0,
                uid,
                BotCommand::Anek,
            ) {
                let secs = match rej.hit {
                    CooldownHit::User { remaining_secs }
                    | CooldownHit::Global { remaining_secs } => remaining_secs,
                };
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text(format!("Подождите {secs} сек."))
                    .await;
                return Ok(());
            }
            let _ = bot.answer_callback_query(q.id.clone()).await;
            let bot_c = bot.clone();
            let state_c = state.clone();
            state.command_tasks.spawn(async move {
                let result = jokes::get_anekdot(
                    state_c.db.pool(),
                    &state_c.http,
                    &state_c.metrics,
                    &state_c.tasks,
                    &state_c.anek_searches,
                    &state_c.anekdot_base_url,
                    AnekRequest::Category(jokes::AnekCategory::Random),
                )
                .await;
                match result {
                    Ok(Some(joke)) => {
                        state_c.outbound.enqueue_collapsible_markup_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            None,
                            jokes::format_anekdot_html(&joke),
                            anek_more_keyboard(),
                            Some("Анекдот:"),
                            collapse_thresholds(&state_c),
                        );
                    }
                    _ => {
                        state_c.outbound.enqueue_ephemeral_markup_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            None,
                            "Не удалось загрузить анекдот. Попробуйте чуть позже.",
                            InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                                "🔄 Повторить",
                                "md:a:r",
                            )]]),
                        );
                    }
                }
            });
            return Ok(());
        }
        _ => {}
    }
    let _ = bot.answer_callback_query(q.id.clone()).await;
    Ok(())
}
