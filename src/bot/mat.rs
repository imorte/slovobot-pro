//! Profanity leaderboard (`/mat`), personal ephemeral card (`/mat me`), and
//! Bot API 10.x native quiz polls (`/mat quiz` via `sendPoll` with legacy fallback).

use std::fmt::Write as _;

use teloxide::payloads::SendPollSetters;
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, CopyTextButton, InlineKeyboardButton, InlineKeyboardMarkup,
    InputPollOption, Message, PollType, ThreadId,
};
use tg_raw::payloads::SendPollExtSetters as _;
use tg_raw::{BotApi10Ext, InputPollOptionExt, TableColumn, TableSpec};
use tracing::warn;

use crate::bot::telegram::{
    create_shareable_snapshot, edit_table_spec_public, is_chat_admin_cached, send_content_html,
    send_table_spec_public, send_user_only_html, set_share_snapshot_ephemeral_id,
    share_to_chat_button,
};
use crate::bot::{AppBot, AppState};
use crate::db::profanity::{
    BAYESIAN_PRIOR_WORDS, ChatProfanityLeaderboard, ProfanitySort, get_chat_profanity_leaderboard,
    get_user_profanity_profile, get_weekly_mat_quiz_data, plural_mat, plural_word,
    profanity_tier_ru,
};
use crate::db::stats::StatsPeriod;
use crate::error::AppResult;
use crate::features::text::{escape_html, format_number};

const MAT_TOP_LIMIT: usize = 12;

fn period_label_ru(period: StatsPeriod) -> &'static str {
    match period {
        StatsPeriod::Today => "сегодня (UTC)",
        StatsPeriod::Days7 => "7 дней",
        StatsPeriod::Days30 => "30 дней",
        StatsPeriod::All => "все время",
    }
}

fn parse_period_token(tok: &str) -> Option<StatsPeriod> {
    match tok.trim().to_ascii_lowercase().as_str() {
        "today" | "day" | "1d" | "сегодня" | "день" => Some(StatsPeriod::Today),
        "7d" | "7" | "week" | "неделя" | "7д" => Some(StatsPeriod::Days7),
        "30d" | "30" | "month" | "месяц" | "30д" => Some(StatsPeriod::Days30),
        "all" | "все" | "всё" => Some(StatsPeriod::All),
        _ => None,
    }
}

fn neutralize_name(raw: &str) -> String {
    raw.replace('@', "＠")
}

fn build_mat_table_spec(board: &ChatProfanityLeaderboard) -> TableSpec {
    let title = format!(
        "🤬 Рейтинг матершинников ({}, {})",
        board.sort.label_ru().to_lowercase(),
        period_label_ru(board.period)
    );
    let delta_suffix = board
        .prev_chat_pct
        .map(|prev| {
            let diff = board.chat_pct - prev;
            if diff.abs() < 0.05 {
                " · без изменений к прошлому периоду".to_owned()
            } else if diff > 0.0 {
                format!(" · +{diff:.1} п.п. к прошлому периоду")
            } else {
                format!(" · {diff:.1} п.п. к прошлому периоду")
            }
        })
        .unwrap_or_default();
    let subtitle = format!(
        "Всего по чату: {} {} из {} {} ({:.1}%){}",
        format_number(board.total_swears),
        plural_mat(board.total_swears),
        format_number(board.total_words),
        plural_word(board.total_words),
        board.chat_pct,
        delta_suffix
    );

    let columns = vec![
        TableColumn::right("#", 2),
        TableColumn::left("Участник", 14),
        TableColumn::right("Мат", 5),
        TableColumn::right("%", 5),
        TableColumn::left("Титул", 14),
    ];

    let rows: Vec<Vec<String>> = board
        .rows
        .iter()
        .enumerate()
        .map(|(idx, r)| {
            vec![
                (idx + 1).to_string(),
                neutralize_name(&r.display_name),
                r.swear_count.to_string(),
                format!("{:.1}%", r.swear_pct),
                profanity_tier_ru(r.swear_pct).to_owned(),
            ]
        })
        .collect();

    let footer = if let Some(saint) = &board.cleanest {
        let label = if saint.swear_pct <= 0.0 {
            "😇 Святой чата"
        } else {
            "🧼 Самый чистый"
        };
        format!(
            "{label}: {} ({:.2}%, {} {})",
            neutralize_name(&saint.display_name),
            saint.swear_pct,
            format_number(saint.tracked_words),
            plural_word(saint.tracked_words)
        )
    } else if board.rows.is_empty() {
        format!(
            "Пока мало данных (нужно от {} {} за период).",
            board.min_words,
            plural_word(board.min_words)
        )
    } else {
        format!(
            "Порог для % и «Святых»: от {} {} за период.",
            board.min_words,
            plural_word(board.min_words)
        )
    };

    let details_body = format!(
        "Для вкладок «По %» и «Святые» нужен минимум {} {} за период. \
         Рейтинг по % сглаживается к среднему по чату (вес k = {} слов), \
         чтобы новичок с 2 словами не обгонял активных участников. \
         В одном сообщении засчитывается не более 10 матов; код, ссылки, команды и пересылки не учитываются.",
        board.min_words,
        plural_word(board.min_words),
        BAYESIAN_PRIOR_WORDS as i64
    );

    TableSpec {
        title: Some(title),
        subtitle: Some(subtitle),
        columns,
        rows,
        details_summary: Some("Как считаем рейтинг".to_owned()),
        details_body: Some(details_body),
        footer: Some(footer),
        is_striped: true,
        is_compact: true,
    }
}

fn build_copy_summary(board: &ChatProfanityLeaderboard) -> String {
    let mut s = format!(
        "Рейтинг матершинников ({}, {}): {:.1}% по чату\n",
        board.sort.label_ru(),
        period_label_ru(board.period),
        board.chat_pct
    );
    for (idx, r) in board.rows.iter().take(5).enumerate() {
        let _ = writeln!(
            s,
            "{}. {} - {} ({:.1}%, {})",
            idx + 1,
            neutralize_name(&r.display_name),
            r.swear_count,
            r.swear_pct,
            profanity_tier_ru(r.swear_pct)
        );
    }
    s.trim().chars().take(250).collect()
}

fn build_mat_keyboard(board: &ChatProfanityLeaderboard) -> InlineKeyboardMarkup {
    let sort_btn = |target: ProfanitySort| {
        let active = board.sort == target;
        let label = if active {
            format!("• {}", target.label_ru())
        } else {
            target.label_ru().to_owned()
        };
        InlineKeyboardButton::callback(
            label,
            format!("mat:{}:{}", target.as_code(), board.period.as_code()),
        )
    };
    let period_btn = |target: StatsPeriod, short: &str| {
        let active = board.period == target;
        let label = if active {
            format!("• {short}")
        } else {
            short.to_owned()
        };
        InlineKeyboardButton::callback(
            label,
            format!("mat:{}:{}", board.sort.as_code(), target.as_code()),
        )
    };

    let copy_text = build_copy_summary(board);
    let mut rows = vec![
        vec![
            sort_btn(ProfanitySort::Pct),
            sort_btn(ProfanitySort::Count),
            sort_btn(ProfanitySort::Clean),
        ],
        vec![
            period_btn(StatsPeriod::Today, "День"),
            period_btn(StatsPeriod::Days7, "7д"),
            period_btn(StatsPeriod::Days30, "30д"),
            period_btn(StatsPeriod::All, "Все"),
        ],
    ];
    if !copy_text.is_empty() {
        rows.push(vec![InlineKeyboardButton::copy_text_button(
            "📋 Копировать топ",
            CopyTextButton { text: copy_text },
        )]);
    }
    InlineKeyboardMarkup::new(rows)
}

/// Handles `/mat [me|quiz|pct|cnt|clean] [today|7d|30d|all]`.
pub async fn handle_mat_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    args: &str,
) -> AppResult<()> {
    if msg.chat.is_private() {
        send_content_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            "Команда <code>/mat</code> работает в групповых чатах.",
        )
        .await?;
        return Ok(());
    }

    let tokens: Vec<&str> = args.split_whitespace().collect();
    if tokens
        .first()
        .is_some_and(|t| matches!(t.to_ascii_lowercase().as_str(), "me" | "я" | "мой"))
    {
        return handle_mat_me(bot, state, msg).await;
    }

    if tokens
        .first()
        .is_some_and(|t| matches!(t.to_ascii_lowercase().as_str(), "quiz" | "квиз" | "опрос"))
    {
        let caller_is_admin = match msg.from.as_ref() {
            Some(u) => is_chat_admin_cached(bot, state, msg.chat.id, u.id).await,
            None => false,
        };
        if !caller_is_admin {
            send_content_html(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                Some(msg.id),
                "Запускать <code>/mat quiz</code> могут только администраторы чата.",
            )
            .await?;
            return Ok(());
        }
        match send_weekly_mat_quiz(bot, state, msg.chat.id, msg.thread_id).await {
            Ok(true) => {}
            Ok(false) => {
                send_content_html(
                    bot,
                    state,
                    msg.chat.id,
                    msg.thread_id,
                    Some(msg.id),
                    "Для квиза «Кто главный сапожник недели?» нужно минимум 3 активных участника с матом за последние 7 дней.",
                )
                .await?;
            }
            Err(err) => {
                warn!(chat_id = msg.chat.id.0, error = %err, "manual /mat quiz failed");
                send_content_html(
                    bot,
                    state,
                    msg.chat.id,
                    msg.thread_id,
                    Some(msg.id),
                    "Не удалось отправить опрос: проверьте, что боту разрешено создавать опросы в этом чате.",
                )
                .await?;
            }
        }
        return Ok(());
    }

    let mut sort = ProfanitySort::Pct;
    let mut period = StatsPeriod::Days7;
    for tok in &tokens {
        if let Some(s) = ProfanitySort::from_code(tok) {
            sort = s;
        } else if let Some(p) = parse_period_token(tok) {
            period = p;
        }
    }

    let board =
        get_chat_profanity_leaderboard(state.db.pool(), msg.chat.id.0, period, sort, MAT_TOP_LIMIT)
            .await?;
    let spec = build_mat_table_spec(&board);
    let kb = build_mat_keyboard(&board);
    let _ = send_table_spec_public(
        bot,
        state,
        msg.chat.id,
        msg.thread_id,
        Some(msg.id),
        &spec,
        kb,
    )
    .await?;
    Ok(())
}

/// Ephemeral personal profanity card (`/mat me`) with «📢 Показать в чат» and Copy button.
async fn handle_mat_me(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let profile =
        get_user_profanity_profile(state.db.pool(), msg.chat.id.0, user.id.0 as i64).await?;
    let Some(p) = profile else {
        let empty_msg = "По вам пока нет данных по мату в этом чате. Пишите сообщения, статистика собирается автоматически.";
        match send_user_only_html(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            user.id.0,
            empty_msg,
            None,
        )
        .await
        {
            Ok(Some(_)) => {}
            Ok(None) => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    msg.chat.id,
                    msg.thread_id,
                    Some(msg.id),
                    empty_msg.to_owned(),
                );
            }
            Err(err) => {
                warn!(chat_id = msg.chat.id.0, error = %err, "ephemeral /mat me empty notice failed");
            }
        }
        return Ok(());
    };

    let tier = profanity_tier_ru(p.swear_pct);
    let rank_str = p
        .rank_by_count
        .map(|r| format!(" · #{r} по количеству"))
        .unwrap_or_default();
    let clean_str = match p.clean_days {
        Some(0) => "менее суток без мата".to_owned(),
        Some(d) => format!("чистый уже {d} дн."),
        None => "ни одного мата за все время".to_owned(),
    };
    let safe_author = neutralize_name(&user.full_name());
    let body = format!(
        "Матерных вхождений: <b>{}</b> из {} {} ({:.1}% слов, {:.1}% сообщений){rank_str}\n\
         Титул: <b>{tier}</b> · Мат-комбо: <b>{}</b> за сообщение\n\
         Серия: <i>{clean_str}</i>",
        format_number(p.swear_count),
        format_number(p.tracked_words),
        plural_word(p.tracked_words),
        p.swear_pct,
        p.swear_msg_pct,
        p.max_swear_in_msg
    );
    let private_html = format!("🤬 <b>Ваш мат-профиль</b>\n{body}");
    let public_html = format!(
        "🤬 <b>Мат-профиль: {}</b>\n{body}",
        escape_html(&safe_author)
    );

    let share_id = create_shareable_snapshot(
        state,
        msg.chat.id,
        user.id.0,
        &safe_author,
        &public_html,
        None,
    );
    let copy_line = format!(
        "Мой мат-рейтинг: {:.1}% ({} {}, {tier})",
        p.swear_pct,
        p.swear_count,
        plural_mat(p.swear_count)
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![
        share_to_chat_button(&share_id),
        InlineKeyboardButton::copy_text_button("📋 Копировать", CopyTextButton { text: copy_line }),
    ]]);

    match send_user_only_html(
        bot,
        state,
        msg.chat.id,
        msg.thread_id,
        user.id.0,
        &private_html,
        Some(kb),
    )
    .await
    {
        Ok(Some(sent_id)) => {
            set_share_snapshot_ephemeral_id(
                state,
                &share_id,
                tg_raw::EphemeralMessageId(sent_id.0),
            );
        }
        Ok(None) => {
            state.share_snapshots.remove(&share_id);
            if let Err(err) = send_content_html(
                bot,
                state,
                msg.chat.id,
                msg.thread_id,
                Some(msg.id),
                &public_html,
            )
            .await
            {
                warn!(chat_id = msg.chat.id.0, error = %err, "public /mat me fallback failed");
            }
        }
        Err(err) => {
            warn!(chat_id = msg.chat.id.0, error = %err, "ephemeral /mat me send failed");
            state.share_snapshots.remove(&share_id);
        }
    }
    Ok(())
}

/// Callback handler for `mat:<sort>:<period>`.
pub async fn handle_mat_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
    data: &str,
) -> AppResult<()> {
    let _ = bot.answer_callback_query(q.id.clone()).await;
    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 3 {
        return Ok(());
    }
    let Some(msg) = q.regular_message() else {
        return Ok(());
    };
    if msg.chat.id.0 >= 0 {
        return Ok(());
    }
    if msg
        .from
        .as_ref()
        .is_some_and(|u| !u.is_bot || u.id.0 as i64 != state.bot_user_id)
    {
        return Ok(());
    }

    let sort = ProfanitySort::from_code(parts[1]).unwrap_or(ProfanitySort::Pct);
    let period = parse_period_token(parts[2]).unwrap_or(StatsPeriod::Days7);
    let board =
        get_chat_profanity_leaderboard(state.db.pool(), msg.chat.id.0, period, sort, MAT_TOP_LIMIT)
            .await?;
    let spec = build_mat_table_spec(&board);
    let kb = build_mat_keyboard(&board);
    edit_table_spec_public(bot, state, msg.chat.id, msg.id, &spec, kb).await?;
    Ok(())
}

/// Sends a Bot API 10.x native quiz poll «Кто главный сапожник недели?» using `sendPoll`,
/// falling back cleanly to standard `teloxide` `send_poll` (single `correct_option_id`)
/// if the Bot API rejects 10.x poll extensions.
pub async fn send_weekly_mat_quiz(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
) -> AppResult<bool> {
    let Some(data) = get_weekly_mat_quiz_data(state.db.pool(), chat_id.0).await? else {
        return Ok(false);
    };
    let ext_options: Vec<InputPollOptionExt> = data
        .option_labels
        .iter()
        .map(|l| InputPollOptionExt::from(l.as_str()))
        .collect();

    let mut req = bot
        .send_poll_ext(chat_id, "🤬 Кто главный сапожник недели?", ext_options)
        .type_(PollType::Quiz)
        .is_anonymous(false)
        .shuffle_options(true)
        .hide_results_until_closes(true)
        .correct_option_ids(data.winner_indices.clone())
        .description("Итоги рейтинга /mat за последние 7 дней. Угадайте лидера!")
        .explanation(data.winner_explanation.clone())
        .open_period(300);
    if let Some(tid) = thread_id {
        req = req.message_thread_id(tid);
    }

    match req.await {
        Ok(_) => Ok(true),
        Err(err) if matches!(err.request_error, teloxide::RequestError::Api(_)) => {
            warn!(
                chat_id = chat_id.0,
                error = %err.request_error,
                "sendPoll 10.x rejected, falling back to legacy send_poll"
            );
            use rand::seq::SliceRandom as _;
            let target_orig_idx = usize::from(data.winner_indices[0]);
            let mut indexed: Vec<(usize, String)> =
                data.option_labels.iter().cloned().enumerate().collect();
            indexed.shuffle(&mut rand::rng());
            let correct_id = indexed
                .iter()
                .position(|(orig_idx, _)| *orig_idx == target_orig_idx)
                .unwrap_or(0) as u8;
            let legacy_options: Vec<InputPollOption> = indexed
                .iter()
                .map(|(_, l)| InputPollOption::new(l.clone()))
                .collect();
            let legacy_explanation: String = if data.winner_indices.len() > 1 {
                data.winner_explanation
                    .replace("засчитаны все лидеры!", "при ничьей засчитан первый лидер.")
                    .chars()
                    .take(200)
                    .collect()
            } else {
                data.winner_explanation.chars().take(200).collect()
            };
            let mut fallback = bot
                .send_poll(chat_id, "🤬 Кто главный сапожник недели?", legacy_options)
                .type_(PollType::Quiz)
                .is_anonymous(false)
                .correct_option_id(correct_id)
                .explanation(legacy_explanation.clone())
                .open_period(300);
            if let Some(tid) = thread_id {
                fallback = fallback.message_thread_id(tid);
            }
            match fallback.await {
                Ok(_) => Ok(true),
                Err(teloxide::RequestError::Api(_)) if thread_id.is_some() => {
                    let retry_options: Vec<InputPollOption> = indexed
                        .iter()
                        .map(|(_, l)| InputPollOption::new(l.clone()))
                        .collect();
                    bot.send_poll(chat_id, "🤬 Кто главный сапожник недели?", retry_options)
                        .type_(PollType::Quiz)
                        .is_anonymous(false)
                        .correct_option_id(correct_id)
                        .explanation(legacy_explanation)
                        .open_period(300)
                        .await?;
                    Ok(true)
                }
                Err(fallback_err) => Err(fallback_err.into()),
            }
        }
        Err(err) => Err(err.request_error.into()),
    }
}
