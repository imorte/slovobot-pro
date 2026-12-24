#[allow(unused_imports)]
use std::sync::Arc;
#[cfg(any(feature = "challenges", feature = "fun"))]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

#[cfg(any(feature = "challenges", feature = "fun"))]
use chrono::Utc;
#[cfg(any(feature = "challenges", feature = "fun"))]
use rand::RngExt;
#[cfg(any(
    feature = "challenges",
    feature = "fun",
    all(feature = "stats", feature = "renderer")
))]
use teloxide::payloads::AnswerCallbackQuerySetters;
#[cfg(any(feature = "challenges", feature = "stats"))]
use teloxide::payloads::EditMessageTextSetters;
use teloxide::prelude::*;
#[cfg(any(feature = "quotes", feature = "fun"))]
use teloxide::types::ChatAction;
#[cfg(any(feature = "challenges", feature = "stats"))]
use teloxide::types::ParseMode;
#[cfg(any(feature = "challenges", feature = "fun", feature = "stats"))]
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};
#[cfg(feature = "fun")]
use tg_raw::payloads::SendMessageDraftSetters as _;
#[cfg(feature = "fun")]
use tg_raw::{BotApi10Ext, DraftId};
#[cfg(feature = "fun")]
use tracing::warn;
use tracing::{Instrument, field, info_span};

use crate::bot::commands::BotCommand;
use crate::bot::cooldowns::{
    CooldownCommandAction, CooldownHit, CooldownNoticeAction, CooldownRejection,
    CooldownTargetUser, ReplyTargetKind, format_chat_cooldown_notice, format_cooldown_settings,
    parse_cooldown_args,
};
use crate::bot::modules::{self, ChatModules, HelpPage};
#[cfg(feature = "quotes")]
use crate::bot::quote_handler::{
    handle_qsettings_command, handle_quote_command, handle_quote_delete, handle_quote_pack_command,
    handle_quote_position, handle_quote_save, handle_sticker_top_command,
};
#[cfg(feature = "fun")]
use crate::bot::telegram::CollapseThresholds;
use crate::bot::telegram::EventNotice;
#[cfg(any(feature = "quotes", feature = "fun"))]
use crate::bot::telegram::spawn_chat_action;
use crate::bot::telegram::{
    is_chat_admin_cached, is_group_chat, is_message_from_chat_admin_cached,
};
use crate::bot::{AppBot, AppState, dm_settings, releases};
use crate::config::{CommandCooldownOverride, MAX_CHAT_USER_COOLDOWN_OVERRIDES};
use crate::db::archive;
use crate::db::cooldowns as db_cooldowns;
#[cfg(feature = "fun")]
use crate::db::media_pool;
#[cfg(feature = "challenges")]
use crate::db::nofuck::{self, ChallengeStartOutcome, PardonOutcome};
#[cfg(feature = "reputation")]
use crate::db::rep;
#[cfg(feature = "stats")]
use crate::db::stats::{self as db_stats, StatsPeriod};
#[cfg(feature = "challenges")]
use crate::db::toxic;
use crate::error::AppResult;
#[cfg(feature = "fun")]
use crate::features::jokes::{self, AiJokeOutcome, AnekRequest};
#[cfg(feature = "reputation")]
use crate::features::reputation::{
    RatingCommandsAction, format_leaderboard, format_triggers_message, parse_rating_commands_args,
};
#[cfg(feature = "stats")]
use crate::features::stats::{
    format_chat_stat_for_period, format_chat_top_members, format_top_words,
    format_top_words_for_period, format_user_chat_me, format_user_dm_me,
};
use crate::features::text::escape_html;
#[cfg(feature = "challenges")]
use crate::features::text::format_ru_duration;
#[cfg(feature = "fun")]
use crate::features::text::format_ru_duration_accusative;
#[cfg(feature = "challenges")]
use crate::features::toxic::format_nomination_outcome;
use crate::observability::record_span_error;

use super::get_cached_chat_cooldowns;
#[cfg(feature = "fun")]
use super::get_cached_gif_enabled;
#[cfg(feature = "reputation")]
use super::get_cached_rep_triggers;
use super::spawn_heavy_command;
use super::user_display_name;

mod admin_cooldowns;
#[cfg(feature = "challenges")]
mod challenges;
#[cfg(feature = "fun")]
mod fun_media;
mod privacy;
mod stats_app;

pub(in crate::bot::handlers) use admin_cooldowns::acquire_command_cooldown;
use admin_cooldowns::*;
#[cfg(feature = "challenges")]
use challenges::*;
#[cfg(feature = "challenges")]
pub(in crate::bot::handlers) use challenges::{handle_nomat_callback, handle_toxic_nomination};
#[cfg(feature = "fun")]
pub(in crate::bot::handlers) use fun_media::handle_media_callback;
#[cfg(feature = "fun")]
use fun_media::*;
use privacy::*;
#[cfg(all(feature = "stats", feature = "renderer"))]
pub(in crate::bot::handlers) use stats_app::handle_me_card_callback;
use stats_app::*;
#[cfg(feature = "stats")]
pub(in crate::bot::handlers) use stats_app::{handle_stat_callback, handle_top_callback};

pub(in crate::bot::handlers) async fn dispatch_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    cmd: BotCommand,
    args: &str,
    modules: ChatModules,
    received_at: Instant,
) -> AppResult<()> {
    let feature = cmd.feature_module();
    if !feature.is_compiled() {
        return Ok(());
    }
    if is_group_chat(&msg.chat) && !modules.is_enabled(feature) {
        state.outbound.enqueue_event_notice(
            bot,
            state,
            msg.chat.id,
            msg.thread_id,
            Some(msg.id),
            EventNotice::Hint,
            modules::disabled_module_message(feature),
        );
        return Ok(());
    }

    if is_group_chat(&msg.chat)
        && cmd != BotCommand::Delete
        && let Some(uid) = crate::bot::telegram::human_sender_user_id(msg)
    {
        state.command_authors.insert((msg.chat.id.0, msg.id.0), uid);
    }

    let mut started = Some(Instant::now());
    let probe = Arc::new(crate::bot::CommandDeliveryProbe::new(cmd, received_at));
    state.metrics.record_command(&cmd);
    let span = info_span!(
        "tg.command",
        otel.kind = "internal",
        slovobot.command = cmd.metric_name(),
        slovobot.offloaded = false,
        error.kind = field::Empty,
    );
    crate::bot::ACTIVE_COMMAND_PROBE
        .scope(
            probe,
            async {
                let result = Box::pin(run_command(
                    bot,
                    state,
                    msg,
                    cmd,
                    args,
                    modules,
                    &mut started,
                ))
                .await;
                // The offloaded future owns the start time once it has been dispatched.
                if let Some(started) = started {
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    state.metrics.record_command_duration_for(cmd, elapsed_ms);
                    state
                        .metrics
                        .record_handler_op_ms(crate::observability::HandlerOp::Command, elapsed_ms);
                }
                let ok = result.is_ok();
                let pool_ev = state.db.pool().clone();
                let day_ev = chrono::Utc::now().date_naive();
                let cid_ev = msg.chat.id.0;
                let feat_ev = cmd.metric_name();
                tokio::spawn(async move {
                    let _ = crate::features::ai_summary::record_feature_event(
                        &pool_ev, day_ev, cid_ev, feat_ev, "command", ok,
                    )
                    .await;
                });
                if let Err(err) = &result {
                    record_span_error(err);
                }
                result
            }
            .instrument(span),
        )
        .await
}

async fn run_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    cmd: BotCommand,
    args: &str,
    modules: ChatModules,
    started: &mut Option<Instant>,
) -> AppResult<()> {
    #[cfg(not(any(
        feature = "stats",
        feature = "quotes",
        feature = "fun",
        feature = "daily"
    )))]
    let _ = started;
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    let is_group = msg.chat.is_group() || msg.chat.is_supergroup();

    match cmd {
        BotCommand::Start => {
            if is_group {
                let mut bot_is_admin = sqlx::query_scalar::<_, bool>(
                    "SELECT bot_is_admin FROM chats WHERE chat_id = $1",
                )
                .bind(chat_id.0)
                .fetch_optional(state.db.pool())
                .await?
                .unwrap_or(false);
                if !bot_is_admin
                    && let Ok(bot_uid) = u64::try_from(state.bot_user_id)
                    && is_chat_admin_cached(bot, state, chat_id, UserId(bot_uid)).await
                {
                    bot_is_admin = true;
                    let _ = sqlx::query("UPDATE chats SET bot_is_admin = TRUE WHERE chat_id = $1")
                        .bind(chat_id.0)
                        .execute(state.db.pool())
                        .await;
                }
                let archive_texts = state
                    .chat_settings()
                    .archive_texts_enabled(chat_id.0)
                    .await?;
                let (text, markup) = modules::render_group_welcome(
                    chat_id.0,
                    bot_is_admin,
                    archive_texts,
                    &state.bot_username,
                    modules,
                );
                state.outbound.enqueue_welcome_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    text,
                    markup,
                );
            } else {
                if let Some(target_chat) = args
                    .trim()
                    .strip_prefix("cfg_")
                    .and_then(|raw| raw.parse::<i64>().ok())
                {
                    return dm_settings::handle_dm_settings_entry(
                        bot,
                        state,
                        msg,
                        Some(target_chat),
                    )
                    .await;
                }
                #[cfg(feature = "stats")]
                if args.eq_ignore_ascii_case("me") {
                    return handle_me_command(bot, state, msg).await;
                }
                send_private_help(bot, state, msg);
            }
        }
        BotCommand::Help | BotCommand::Settings => {
            let messages = &state.cfg.messages;
            if cmd == BotCommand::Settings {
                if !is_group {
                    return dm_settings::handle_dm_settings_entry(bot, state, msg, None).await;
                }
                if !is_message_from_chat_admin_cached(bot, state, msg).await {
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        "Только для администраторов чата",
                    );
                    return Ok(());
                }
                if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                    return Ok(());
                }
                let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
                spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                    let (bot, state, msg) = (&task_bot, &task_state, &task_msg);
                    let messages = &state.cfg.messages;
                    if !messages.uses_default_group_service() {
                        state.outbound.enqueue_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            &messages.group_service,
                        );
                        return Ok(());
                    }

                    #[cfg(feature = "miniapp")]
                    if state.cfg.webapp.enabled
                        && let Some(uid) = msg.from.as_ref().map(|u| u.id.0)
                    {
                        let secret = state.cfg.webapp.effective_secret(&state.cfg.telegram.token);
                        let short_name = state.cfg.webapp.short_name.trim();
                        let url_str = crate::webapp::build_direct_link(
                            &state.bot_username,
                            short_name,
                            &secret,
                            chat_id.0,
                            crate::webapp::auth::LaunchTab::Admin,
                        );
                        if let Ok(url) = url::Url::parse(&url_str) {
                            let kb = teloxide::types::InlineKeyboardMarkup::new(vec![vec![
                                teloxide::types::InlineKeyboardButton::url(
                                    "⚙️ Открыть настройки чата в App",
                                    url,
                                ),
                            ]]);
                            match crate::bot::telegram::send_user_only_html(
                                bot,
                                state,
                                chat_id,
                                thread_id,
                                uid,
                                "⚙️ <b>Настройки чата</b>\n\nОткройте панель администратора прямо в Словобот App.",
                                Some(kb),
                            )
                            .await
                            {
                                Ok(Some(_)) => {
                                    let _ = crate::bot::telegram::schedule_trigger_cleanup(
                                        bot,
                                        state,
                                        chat_id,
                                        None,
                                        Some(msg.id),
                                        std::time::Duration::from_secs(
                                            crate::bot::telegram::TRIGGER_CLEANUP_DELAY_SECS as u64,
                                        ),
                                    )
                                    .await;
                                    return Ok(());
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    tracing::warn!(chat_id = chat_id.0, error = %err, "ephemeral /settings delivery failed");
                                    return Ok(());
                                }
                            }
                        }
                    }
                    let (text, markup) = dm_settings::group_settings_bridge(
                        chat_id.0,
                        thread_id,
                        &state.bot_username,
                    );
                    state.outbound.enqueue_ephemeral_markup_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        text,
                        markup,
                    );
                    Ok(())
                });
                return Ok(());
            }

            let page = HelpPage::from_arg(args).unwrap_or(HelpPage::Hub);
            let custom_text = (!messages.uses_default_group_help()).then_some(&messages.group_help);
            if is_group
                && custom_text.is_none()
                && page.requires_admin()
                && !is_message_from_chat_admin_cached(bot, state, msg).await
            {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Только для администраторов чата",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            if is_group {
                if let Some(text) = custom_text {
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        text,
                    );
                } else {
                    let owner = msg.from.as_ref().map_or(0, |user| user.id.0);
                    modules::enqueue_help_page(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        owner,
                        page,
                        modules,
                    );
                }
            } else if messages.uses_default_private_help() {
                modules::enqueue_help_page(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    0,
                    page,
                    ChatModules::all_compiled(),
                );
            } else {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    &messages.private_help,
                );
            }
        }
        BotCommand::Cleanup => {
            handle_cleanup_command(bot, state, msg, args).await?;
        }
        BotCommand::App => {
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_app_command(&task_bot, &task_state, &task_msg).await?;
                Ok(())
            });
        }
        BotCommand::Summary => {
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_summary_command(&task_bot, &task_state, &task_msg).await?;
                Ok(())
            });
        }
        BotCommand::QuizOff => {
            handle_quiz_off_command(bot, state, msg).await?;
        }
        BotCommand::Tag => {
            #[cfg(feature = "reputation")]
            crate::bot::tag_votes::handle_tag_command(bot, state, msg, args).await?;
        }
        BotCommand::Untag => {
            #[cfg(feature = "reputation")]
            crate::bot::tag_votes::handle_untag_command(bot, state, msg).await?;
        }
        BotCommand::WordsTop => {
            #[cfg(feature = "challenges")]
            {
                let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
                let args = args.to_owned();
                spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                    crate::bot::taboo::handle_words_top_command(
                        &task_bot,
                        &task_state,
                        &task_msg,
                        &args,
                    )
                    .await?;
                    Ok(())
                });
            }
        }
        BotCommand::WordsDict => {
            #[cfg(feature = "challenges")]
            crate::bot::taboo::handle_words_dict_command(bot, state, msg, args).await?;
        }
        BotCommand::Taboo => {
            #[cfg(feature = "challenges")]
            crate::bot::taboo::handle_taboo_command(bot, state, msg, args).await?;
        }
        BotCommand::ChangelogPost | BotCommand::ChangelogStatus => {
            let text = if !is_group {
                state.cfg.messages.release_group_only.as_str()
            } else if cmd == BotCommand::ChangelogStatus {
                match releases::subscription_enabled(state.db.pool(), chat_id).await? {
                    true => state.cfg.messages.release_enabled.as_str(),
                    false => state.cfg.messages.release_disabled.as_str(),
                }
            } else if !is_message_from_chat_admin_cached(bot, state, msg).await {
                state.cfg.messages.release_admin_only.as_str()
            } else if !args.is_empty() {
                state.cfg.messages.release_usage.as_str()
            } else {
                match releases::toggle_subscription(state.db.pool(), chat_id, msg.id).await? {
                    Some(true) => state.cfg.messages.release_subscribed.as_str(),
                    Some(false) => state.cfg.messages.release_disabled.as_str(),
                    None => return Ok(()),
                }
            };
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                text,
            );
        }
        BotCommand::Changelog => {
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            state.outbound.enqueue_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                releases::changelog_reply(),
            );
        }
        #[cfg(feature = "stats")]
        BotCommand::Stat => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /stat работает только в группах. В ЛС используйте /me и /top.",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_id = msg.id;
            spawn_heavy_command(state, cmd, chat_id.0, msg_id.0, started, async move {
                let rank = resolve_chat_activity_rank(&state_c, chat_id.0).await?;
                let summary =
                    db_stats::get_chat_stats_with_rank(state_c.db.pool(), chat_id.0, Some(rank))
                        .await?;
                state_c.outbound.enqueue_panel_markup_html(
                    &bot_c,
                    &state_c,
                    chat_id,
                    thread_id,
                    Some(msg_id),
                    format_chat_stat_for_period(&summary, StatsPeriod::All),
                    stat_keyboard(StatsPeriod::All, false),
                    "panel:stat",
                );
                Ok(())
            });
        }
        #[cfg(feature = "stats")]
        BotCommand::Me => {
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_me_command(&task_bot, &task_state, &task_msg).await?;
                Ok(())
            });
        }
        #[cfg(feature = "stats")]
        BotCommand::Mat => {
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            let args = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                crate::bot::mat::handle_mat_command(&task_bot, &task_state, &task_msg, &args)
                    .await?;
                Ok(())
            });
        }
        #[cfg(feature = "stats")]
        BotCommand::Top => {
            if !is_group && msg.from.is_none() {
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                let (bot, state, msg) = (&task_bot, &task_state, &task_msg);
                if is_group {
                    let words =
                        db_stats::get_chat_top_words(state.db.pool(), chat_id.0, 20).await?;
                    let title = format!("Топ-20 слов чата {}", msg.chat.title().unwrap_or(""));
                    let html = format_top_words_for_period(&title, StatsPeriod::All, &words, true);
                    if words.is_empty() {
                        state.outbound.enqueue_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            html,
                        );
                    } else {
                        state.outbound.enqueue_panel_markup_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            html,
                            top_words_keyboard(StatsPeriod::All),
                            "panel:top",
                        );
                    }
                } else if let Some(user) = msg.from.as_ref() {
                    let words =
                        db_stats::get_user_top_words(state.db.pool(), user.id.0 as i64, 20).await?;
                    state.outbound.enqueue_html(
                        bot,
                        state,
                        chat_id,
                        None,
                        Some(msg.id),
                        format_top_words("Топ-20 ваших самых частых слов", &words),
                    );
                }
                Ok(())
            });
        }
        #[cfg(feature = "challenges")]
        BotCommand::Toxic => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /toxic работает только в группах.",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                let (bot, state, msg) = (&task_bot, &task_state, &task_msg);
                if let (Some(actor), Some(replied)) = (msg.from.as_ref(), msg.reply_to_message())
                    && !(msg.is_topic_message && Some(replied.id.0) == msg.thread_id.map(|t| t.0.0))
                    && let Some(target) = replied.from.as_ref()
                    && !target.is_bot
                {
                    return handle_toxic_nomination(bot, state, msg, actor, target).await;
                }
                let curr = toxic::get_toxic_state(state.db.pool(), chat_id.0).await?;
                let holder = curr.as_ref().and_then(|s| s.current_user_id);
                let assigned_at = curr.as_ref().and_then(|s| s.assigned_at);
                let mut reply = match holder {
                    Some(uid) => {
                        let mention = match archive::get_user(state.db.pool(), uid).await? {
                            Some(u) => u.safe_display_name(),
                            None => format!("id:{uid}"),
                        };
                        let held = assigned_at
                            .map(|at| {
                                let secs = (Utc::now() - at).num_seconds().max(0);
                                format!(" (держит уже {})", format_ru_duration(secs))
                            })
                            .unwrap_or_default();
                        format!("Токсик чата: <b>{}</b> 🙊{held}", escape_html(&mention))
                    }
                    None => {
                        "Сейчас в чате нет токсика 😇\nОтветьте словом «Токсик» или командой /toxic на сообщение участника, чтобы вручить корону."
                            .to_owned()
                    }
                };
                let hof = toxic::get_toxic_hall_of_fame(state.db.pool(), chat_id.0, 5).await?;
                if !hof.is_empty() {
                    reply.push_str("\n\n<b>🏆 Зал славы токсиков</b>");
                    for (idx, entry) in hof.iter().enumerate() {
                        let mut extra = Vec::new();
                        if entry.steals > 0 {
                            extra.push(format!("краж: {}", entry.steals));
                        }
                        if entry.backfires > 0 {
                            extra.push(format!("обраток: {}", entry.backfires));
                        }
                        let extra_str = if extra.is_empty() {
                            String::new()
                        } else {
                            format!(" ({})", extra.join(", "))
                        };
                        reply.push_str(&format!(
                            "\n{}. {} · корон: {}{extra_str}",
                            idx + 1,
                            escape_html(&entry.display_name()),
                            entry.times_crowned,
                        ));
                    }
                }
                state
                    .outbound
                    .enqueue_html(bot, state, chat_id, thread_id, Some(msg.id), reply);
                Ok(())
            });
        }
        #[cfg(feature = "challenges")]
        BotCommand::Nomat => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Вызов «Без мата» работает только в группах (уведомления приходят в чат, без спама в ЛС).",
                );
                return Ok(());
            }
            let Some(user) = msg.from.as_ref() else {
                return Ok(());
            };
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let uid = user.id.0 as i64;
            let now = Utc::now();
            let outcome = nofuck::start_or_status(state.db.pool(), chat_id.0, uid, now).await?;
            if matches!(outcome, ChallengeStartOutcome::Started { .. }) {
                state.active_nofuck.insert((chat_id.0, uid));
            }
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                let (bot, state, msg) = (&task_bot, &task_state, &task_msg);
                let board = nofuck::get_leaderboard(state.db.pool(), chat_id.0, 15).await?;
                let header = match outcome {
                    ChallengeStartOutcome::Started { best_secs, .. } => {
                        if best_secs > 0 {
                            format!(
                                "Вы начали новую серию в вызове «Без мата» 👮‍♂️\n\
                                 Ваш лучший результат: {}.\n\
                                 Удачи 😉",
                                format_ru_duration(best_secs)
                            )
                        } else {
                            "Вы начали новую серию в вызове «Без мата» 👮‍♂️\nУдачи 😉".to_owned()
                        }
                    }
                    ChallengeStartOutcome::AlreadyActive {
                        current_secs,
                        best_secs,
                    } => {
                        format!(
                            "Ваш вызов «Без мата» активен 👮‍♂️\n\
                             Текущая серия: {}\n\
                             Лучший результат: {}",
                            format_ru_duration(current_secs),
                            format_ru_duration(best_secs)
                        )
                    }
                };
                let text = render_nomat_board(Some(&header), &board, now);
                state.outbound.enqueue_panel_markup_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    text,
                    nomat_keyboard(),
                    "panel:nomat",
                );
                Ok(())
            });
        }
        #[cfg(feature = "challenges")]
        BotCommand::Pardon => {
            handle_nofuck_pardon_command(bot, state, msg, args).await?;
        }
        #[cfg(feature = "reputation")]
        BotCommand::Rating => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /rating работает только в группах.",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                let (bot, state, msg) = (&task_bot, &task_state, &task_msg);
                let entries = rep::get_rating_leaderboard(state.db.pool(), chat_id.0, 25).await?;
                let title = msg.chat.title().unwrap_or("чата");
                if entries.is_empty() {
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format_leaderboard(title, &entries),
                    );
                } else {
                    state.outbound.enqueue_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format_leaderboard(title, &entries),
                    );
                }
                Ok(())
            });
        }
        #[cfg(feature = "reputation")]
        BotCommand::RatingSwitch => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /rating_switch работает только в группах.",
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
                    "Переключать уведомления о репутации могут только администраторы чата.",
                );
                return Ok(());
            }
            let enabled = rep::toggle_rating_switch(state.db.pool(), chat_id.0).await?;
            state.rating_enabled.insert(chat_id.0, enabled);
            let reply = if enabled {
                "Уведомления об изменении репутации включены 🔔"
            } else {
                "Уведомления об изменении репутации выключены 🔕 (баллы продолжают начисляться)."
            };
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                reply,
            );
        }
        #[cfg(feature = "challenges")]
        BotCommand::NofuckHardcore => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /nofuck_hardcore работает только в группах.",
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
                    "Переключать хардкор-режим «Без мата» могут только администраторы чата.",
                );
                return Ok(());
            }
            let enabled = nofuck::toggle_hardcore(state.db.pool(), chat_id.0).await?;
            let reply = if enabled {
                "Хардкор-режим «Без мата» включен 💀 Мат в правке прерывает серию, даже если сообщение отправлено до ее начала."
            } else {
                "Хардкор-режим «Без мата» выключен. Правки сообщений, отправленных до начала серии, ее не прерывают."
            };
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                reply,
            );
        }
        #[cfg(feature = "reputation")]
        BotCommand::RatingCommands => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /rating_commands работает только в группах.",
                );
                return Ok(());
            }
            let action = parse_rating_commands_args(args);
            match action {
                RatingCommandsAction::Show => {
                    if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                        return Ok(());
                    }
                    let triggers = get_cached_rep_triggers(state, chat_id.0).await?;
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format_triggers_message(&triggers, false),
                    );
                }
                RatingCommandsAction::InvalidUsage => {
                    let triggers = get_cached_rep_triggers(state, chat_id.0).await?;
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format!(
                            "Неверный формат команды.\n\n{}",
                            format_triggers_message(&triggers, false)
                        ),
                    );
                }
                RatingCommandsAction::Edit {
                    is_emoji,
                    delta,
                    op,
                    items,
                } => {
                    if !is_message_from_chat_admin_cached(bot, state, msg).await {
                        state.outbound.enqueue_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Менять команды и эмодзи рейтинга могут только администраторы чата.",
                        );
                        return Ok(());
                    }
                    let updated = rep::edit_chat_triggers(
                        state.db.pool(),
                        chat_id.0,
                        is_emoji,
                        delta,
                        op,
                        &items,
                    )
                    .await?;
                    state
                        .rep_triggers
                        .insert(chat_id.0, Arc::new(updated.clone()));
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format_triggers_message(&updated, true),
                    );
                }
                RatingCommandsAction::Reset { delta } => {
                    if !is_message_from_chat_admin_cached(bot, state, msg).await {
                        state.outbound.enqueue_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Менять команды и эмодзи рейтинга могут только администраторы чата.",
                        );
                        return Ok(());
                    }
                    let updated =
                        rep::reset_chat_triggers(state.db.pool(), chat_id.0, delta).await?;
                    state
                        .rep_triggers
                        .insert(chat_id.0, Arc::new(updated.clone()));
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format_triggers_message(&updated, true),
                    );
                }
            }
        }
        #[cfg(feature = "fun")]
        BotCommand::Anek => {
            let request = jokes::parse_anek_request(args);
            if request == AnekRequest::QueryTooLong {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Введите тему длиной до 120 символов.",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_id = msg.id;
            spawn_heavy_command(state, cmd, chat_id.0, msg_id.0, started, async move {
                spawn_chat_action(&bot_c, &state_c, chat_id, thread_id, ChatAction::Typing);
                let is_search = matches!(request, AnekRequest::Search(_));
                let result = jokes::get_anekdot(
                    state_c.db.pool(),
                    &state_c.http,
                    &state_c.metrics,
                    &state_c.tasks,
                    &state_c.anek_searches,
                    &state_c.anekdot_base_url,
                    request,
                )
                .await;
                let reply = match result {
                    Ok(Some(joke)) => {
                        state_c.outbound.enqueue_collapsible_markup_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            Some(msg_id),
                            jokes::format_anekdot_html(&joke),
                            anek_more_keyboard(),
                            Some("Анекдот:"),
                            collapse_thresholds(&state_c),
                        );
                        return Ok(());
                    }
                    Ok(None) if is_search => (
                        "По этой теме анекдотов не нашлось. Попробуйте другое слово или нажмите кнопку ниже для случайного.",
                        "🎲 Случайный анекдот",
                    ),
                    Ok(None) => (
                        "Не удалось загрузить анекдот. Попробуйте чуть позже.",
                        "🔄 Повторить",
                    ),
                    Err(err) => {
                        record_span_error(&err);
                        warn!(error_kind = err.kind_str(), "failed to get anekdot");
                        (
                            "Не удалось загрузить анекдот. Попробуйте чуть позже.",
                            "🔄 Повторить",
                        )
                    }
                };
                state_c.outbound.enqueue_ephemeral_markup_html(
                    &bot_c,
                    &state_c,
                    chat_id,
                    thread_id,
                    Some(msg_id),
                    reply.0,
                    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
                        reply.1, "md:a:r",
                    )]]),
                );
                Ok(())
            });
        }
        #[cfg(feature = "fun")]
        BotCommand::AiAnek => {
            let uid = msg
                .from
                .as_ref()
                .map(|u| u.id.0 as i64)
                .unwrap_or(chat_id.0);
            if !jokes::is_llm_configured(&state.cfg.llm) {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    AI_NOT_CONFIGURED_REPLY,
                );
                return Ok(());
            }
            let daily_limit = state.cfg.llm.daily_chat_limit;
            let today = Utc::now().date_naive();
            let ia_provider = jokes::infer_llm_provider(&state.cfg.llm.base_url);
            if state
                .ai_cost
                .is_budget_exceeded_for(today, ia_provider, &state.cfg.llm.model)
            {
                state.metrics.record_ai_feature_run(
                    crate::observability::AiFeature::Ia,
                    crate::observability::AiFeatureOutcome::Quota,
                );
                let pool_ia = state.db.pool().clone();
                let provider_ia = jokes::infer_llm_provider(&state.cfg.llm.base_url);
                let model_ia = state.cfg.llm.model.clone();
                let has_topic_ia = !args.trim().is_empty();
                tokio::spawn(async move {
                    let _ = crate::db::llm_cost::record_quota_denial(
                        &pool_ia,
                        today,
                        crate::db::llm_cost::QUOTA_SCOPE_GLOBAL,
                        0,
                        "ia",
                    )
                    .await;
                    let _ = crate::features::ai_summary::record_ai_joke_run(
                        &pool_ia,
                        crate::features::ai_summary::AiJokeRunRecord {
                            chat_id: chat_id.0,
                            provider: provider_ia,
                            model: &model_ia,
                            status: "quota_exceeded",
                            has_topic: has_topic_ia,
                            latency_ms: 0,
                            tokens_in: 0,
                            tokens_out: 0,
                            error_class: Some("daily_budget"),
                        },
                    )
                    .await;
                });
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Дневной бюджет ИИ-запросов исчерпан. Попробуйте завтра или используйте /anek."
                        .to_owned(),
                );
                return Ok(());
            }
            // Check per-user LLM cooldown BEFORE claiming chat command cooldown or DB quota so a
            // rejected /ia call never pollutes cooldowns or quota counters.
            if let Some(secs) =
                jokes::llm_cooldown_remaining(&state.llm_cooldowns, &state.cfg.llm, uid)
            {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    format!(
                        "Подождите еще {} перед следующим ИИ-анекдотом. ⏳",
                        format_ru_duration_accusative(secs as i64)
                    ),
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            if daily_limit > 0
                && !crate::db::llm_cost::try_reserve_quota(
                    state.db.pool(),
                    today,
                    crate::db::llm_cost::QUOTA_SCOPE_CHAT,
                    chat_id.0,
                    "ia",
                    daily_limit,
                )
                .await?
            {
                state.metrics.record_ai_feature_run(
                    crate::observability::AiFeature::Ia,
                    crate::observability::AiFeatureOutcome::Quota,
                );
                let pool_ia = state.db.pool().clone();
                let provider_ia = jokes::infer_llm_provider(&state.cfg.llm.base_url);
                let model_ia = state.cfg.llm.model.clone();
                let has_topic_ia = !args.trim().is_empty();
                tokio::spawn(async move {
                    let _ = crate::features::ai_summary::record_ai_joke_run(
                        &pool_ia,
                        crate::features::ai_summary::AiJokeRunRecord {
                            chat_id: chat_id.0,
                            provider: provider_ia,
                            model: &model_ia,
                            status: "quota_exceeded",
                            has_topic: has_topic_ia,
                            latency_ms: 0,
                            tokens_in: 0,
                            tokens_out: 0,
                            error_class: Some("daily_chat_limit"),
                        },
                    )
                    .await;
                });
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    format!(
                        "Дневной лимит ИИ-анекдотов в этом чате ({daily_limit}) исчерпан. Попробуйте завтра или используйте /anek."
                    ),
                );
                return Ok(());
            }
            state
                .metrics
                .llm_requests_total
                .fetch_add(1, Ordering::Relaxed);
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_id = msg.id;
            let is_private_chat = msg.chat.is_private();
            let topic = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg_id.0, started, async move {
                static DRAFT_UNSUPPORTED: std::sync::atomic::AtomicBool =
                    std::sync::atomic::AtomicBool::new(false);
                let refund_daily_quota = || {
                    if daily_limit > 0 {
                        let pool_ref = state_c.db.pool().clone();
                        tokio::spawn(async move {
                            crate::db::llm_cost::refund_quota(
                                &pool_ref,
                                today,
                                crate::db::llm_cost::QUOTA_SCOPE_CHAT,
                                chat_id.0,
                                "ia",
                            )
                            .await;
                        });
                    }
                };
                let mut draft_req = if is_private_chat && !DRAFT_UNSUPPORTED.load(Ordering::Relaxed)
                {
                    let draft_id = DraftId::new(i64::from(msg_id.0))
                        .unwrap_or(DraftId(std::num::NonZeroI64::MIN));
                    let mut req = bot_c
                        .send_message_draft(chat_id, draft_id)
                        .text("")
                        .timeout(Duration::from_secs(4));
                    if let Some(tid) = thread_id {
                        req = req.message_thread_id(tid);
                    }
                    match req.send_ref().await {
                        Ok(_) => Some(req),
                        Err(err) => {
                            if err.is_unsupported_method() {
                                DRAFT_UNSUPPORTED.store(true, Ordering::Relaxed);
                            }
                            None
                        }
                    }
                } else {
                    None
                };
                if draft_req.is_none() {
                    spawn_chat_action(&bot_c, &state_c, chat_id, thread_id, ChatAction::Typing);
                }
                let (outcome, meta) = if let Some(req) = draft_req.take() {
                    let gen_fut = jokes::generate_ai_joke_with_meta(
                        &state_c.llm_http,
                        &state_c.cfg.llm,
                        &state_c.llm_cooldowns,
                        uid,
                        Some(&topic),
                    );
                    tokio::pin!(gen_fut);
                    let mut refreshes_left = 2_u8;
                    let mut refresh_interval = tokio::time::interval(Duration::from_secs(20));
                    refresh_interval
                        .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    // Skip the immediate first tick since we just sent the initial draft.
                    refresh_interval.tick().await;
                    loop {
                        tokio::select! {
                            biased;
                            res = &mut gen_fut => break res,
                            _ = refresh_interval.tick(), if refreshes_left > 0 => {
                                refreshes_left -= 1;
                                if let Err(err) = req.send_ref().await {
                                    if err.is_unsupported_method() {
                                        DRAFT_UNSUPPORTED.store(true, Ordering::Relaxed);
                                    }
                                    refreshes_left = 0;
                                }
                            }
                        }
                    }
                } else {
                    jokes::generate_ai_joke_with_meta(
                        &state_c.llm_http,
                        &state_c.cfg.llm,
                        &state_c.llm_cooldowns,
                        uid,
                        Some(&topic),
                    )
                    .await
                };
                let provider_metric = match meta.provider {
                    "openai" => crate::observability::AiProvider::OpenAi,
                    "zai" => crate::observability::AiProvider::Zai,
                    "gemini" => crate::observability::AiProvider::Gemini,
                    _ => crate::observability::AiProvider::Custom,
                };
                if meta.status != "cooldown" && meta.status != "not_configured" {
                    let result_metric = match meta.status {
                        "ok" => crate::observability::AiResult::Ok,
                        _ if meta.error_class.as_deref() == Some("ratelimit") => {
                            crate::observability::AiResult::Ratelimit
                        }
                        _ if meta.error_class.as_deref() == Some("timeout") => {
                            crate::observability::AiResult::Timeout
                        }
                        _ => crate::observability::AiResult::Error,
                    };
                    state_c
                        .metrics
                        .record_ai_request(provider_metric, result_metric);
                    state_c.metrics.record_ai_request_duration_ms(
                        provider_metric,
                        meta.latency_ms.max(0) as u64,
                    );
                    state_c.metrics.record_ai_tokens(
                        provider_metric,
                        meta.tokens_in.max(0) as u64,
                        meta.tokens_out.max(0) as u64,
                    );
                    state_c.metrics.record_handler_op_ms(
                        crate::observability::HandlerOp::Ia,
                        meta.latency_ms.max(0) as u64,
                    );
                    let ia_outcome = if meta.status == "ok" {
                        crate::observability::AiFeatureOutcome::Ok
                    } else {
                        crate::observability::AiFeatureOutcome::Error
                    };
                    state_c
                        .metrics
                        .record_ai_feature_run(crate::observability::AiFeature::Ia, ia_outcome);
                }
                let pool_ia = state_c.db.pool().clone();
                let cost_ia = Arc::clone(&state_c.ai_cost);
                let model_ia = state_c.cfg.llm.model.clone();
                let has_topic_ia = !topic.trim().is_empty();
                let meta_for_db = meta.clone();
                tokio::spawn(async move {
                    let _ = crate::features::ai_summary::record_ai_joke_run(
                        &pool_ia,
                        crate::features::ai_summary::AiJokeRunRecord {
                            chat_id: chat_id.0,
                            provider: meta_for_db.provider,
                            model: &model_ia,
                            status: meta_for_db.status,
                            has_topic: has_topic_ia,
                            latency_ms: meta_for_db.latency_ms,
                            tokens_in: meta_for_db.tokens_in,
                            tokens_out: meta_for_db.tokens_out,
                            error_class: meta_for_db.error_class.as_deref(),
                        },
                    )
                    .await;
                    if meta_for_db.status != "cooldown" && meta_for_db.status != "not_configured" {
                        let cost_outcome = match meta_for_db.status {
                            "ok" => "ok",
                            "filtered" => "filtered",
                            _ if meta_for_db.error_class.as_deref() == Some("timeout") => "timeout",
                            _ if meta_for_db.error_class.as_deref() == Some("ratelimit") => {
                                "ratelimit"
                            }
                            _ => "error",
                        };
                        let _ = crate::db::llm_cost::record_llm_call(
                            &pool_ia,
                            &cost_ia,
                            crate::db::llm_cost::LlmCallUsage {
                                day: Utc::now().date_naive(),
                                chat_id: chat_id.0,
                                feature: "ia",
                                provider: meta_for_db.provider,
                                model: &model_ia,
                                outcome: cost_outcome,
                                plan: "free",
                                input_tokens: i64::from(meta_for_db.tokens_in),
                                cached_tokens: 0,
                                output_tokens: i64::from(meta_for_db.tokens_out),
                                latency_ms: i64::from(meta_for_db.latency_ms),
                            },
                        )
                        .await;
                    }
                });
                match outcome {
                    AiJokeOutcome::Joke(j) => {
                        state_c.outbound.enqueue_collapsible_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            Some(msg_id),
                            escape_html(&j).into_owned(),
                            Some("ИИ-анекдот"),
                            collapse_thresholds(&state_c),
                        );
                    }
                    AiJokeOutcome::NotConfigured => {
                        refund_daily_quota();
                        state_c.outbound.enqueue_ephemeral_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            Some(msg_id),
                            AI_NOT_CONFIGURED_REPLY,
                        );
                    }
                    AiJokeOutcome::Cooldown(secs) => {
                        refund_daily_quota();
                        state_c.outbound.enqueue_ephemeral_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            Some(msg_id),
                            format!(
                                "Подождите еще {} перед следующим ИИ-анекдотом. ⏳",
                                format_ru_duration_accusative(secs as i64)
                            ),
                        );
                    }
                    AiJokeOutcome::UpstreamError(err) => {
                        // Only refund daily chat quota when the provider did NOT bill tokens
                        // (e.g. transport error / timeout / 5xx). Prompt-triggered truncated,
                        // filtered, or too-long responses consumed real tokens and keep quota.
                        if meta.tokens_in <= 0 && meta.tokens_out <= 0 {
                            refund_daily_quota();
                        }
                        state_c
                            .metrics
                            .llm_errors_total
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(target: super::LOG_TARGET, error = %err, "LLM joke request failed");
                        let reply = AI_UPSTREAM_ERROR_REPLIES
                            [rand::rng().random_range(0..AI_UPSTREAM_ERROR_REPLIES.len())];
                        state_c.outbound.enqueue_ephemeral_html(
                            &bot_c,
                            &state_c,
                            chat_id,
                            thread_id,
                            Some(msg_id),
                            reply,
                        );
                    }
                }
                Ok(())
            });
        }
        #[cfg(feature = "fun")]
        BotCommand::Gif => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /gif работает только в группах.",
                );
                return Ok(());
            }
            if !get_cached_gif_enabled(state, chat_id.0).await? {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Гифки отключены в этом чате. Администратор может включить их через /gif_off или /settings.",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let (approved_only, count) = parse_gif_args(args);
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_id = msg.id;
            spawn_heavy_command(state, cmd, chat_id.0, msg_id.0, started, async move {
                dispatch_gif_fetch(
                    &bot_c,
                    &state_c,
                    chat_id,
                    thread_id,
                    Some(msg_id),
                    approved_only,
                    count,
                )
                .await
            });
        }
        #[cfg(feature = "fun")]
        BotCommand::GifOff => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /gif_off работает только в группах.",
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
                    "Управлять гифками могут только администраторы чата.",
                );
                return Ok(());
            }
            let enabled = media_pool::toggle_gif_enabled(state.db.pool(), chat_id.0).await?;
            state.gif_enabled.insert(chat_id.0, enabled);
            let reply = if enabled {
                "Гифки в этом чате снова включены 🎬"
            } else {
                "Гифки в этом чате отключены 🚫"
            };
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                reply,
            );
        }
        #[cfg(feature = "fun")]
        BotCommand::Sticker => {
            if !is_group {
                state.outbound.enqueue_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    "Команда /sticker работает только в группах.",
                );
                return Ok(());
            }
            if !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let (frequent, count) = parse_sticker_args(args);
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_id = msg.id;
            spawn_heavy_command(state, cmd, chat_id.0, msg_id.0, started, async move {
                dispatch_sticker_fetch(
                    &bot_c,
                    &state_c,
                    chat_id,
                    thread_id,
                    Some(msg_id),
                    frequent,
                    count,
                )
                .await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::Quote => {
            let has_real_reply = msg
                .reply_to_message()
                .filter(|r| !(msg.is_topic_message && Some(r.id.0) == msg.thread_id.map(|t| t.0.0)))
                .is_some();
            if has_real_reply && !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            let args_c = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                if has_real_reply {
                    spawn_chat_action(
                        &bot_c,
                        &state_c,
                        chat_id,
                        thread_id,
                        ChatAction::UploadPhoto,
                    );
                }
                handle_quote_command(&bot_c, &state_c, &msg_c, &args_c).await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::QuoteSave => {
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            let args_c = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                if msg_c.reply_to_message().is_some() {
                    spawn_chat_action(
                        &bot_c,
                        &state_c,
                        chat_id,
                        thread_id,
                        ChatAction::UploadPhoto,
                    );
                }
                handle_quote_save(&bot_c, &state_c, &msg_c, &args_c).await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::QuoteDelete => {
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_quote_delete(&bot_c, &state_c, &msg_c).await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::QuotePack => {
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            let args_c = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_quote_pack_command(&bot_c, &state_c, &msg_c, &args_c).await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::QuotePosition => {
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            let args_c = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_quote_position(&bot_c, &state_c, &msg_c, &args_c).await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::QuoteTop => {
            if is_group && !acquire_command_cooldown(bot, state, msg, cmd).await? {
                return Ok(());
            }
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            let args_c = args.to_owned();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_sticker_top_command(&bot_c, &state_c, &msg_c, &args_c).await
            });
        }
        #[cfg(feature = "quotes")]
        BotCommand::QuoteSettings => {
            let bot_c = bot.clone();
            let state_c = state.clone();
            let msg_c = msg.clone();
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_qsettings_command(&bot_c, &state_c, &msg_c).await
            });
        }
        BotCommand::Cooldown => {
            Box::pin(handle_cooldown_command(bot, state, msg, args)).await?;
        }
        BotCommand::Privacy => {
            handle_privacy_command(bot, state, msg, args).await?;
        }
        BotCommand::ForgetMe => {
            handle_forget_me_command(bot, state, msg).await?;
        }
        BotCommand::Delete => {
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                handle_delete_command(&task_bot, &task_state, &task_msg).await?;
                Ok(())
            });
        }
        #[cfg(feature = "daily")]
        BotCommand::Pidor => {
            super::daily_games::handle_daily_roll_command(
                bot,
                state,
                msg,
                cmd,
                crate::features::daily_games::DailyGameKind::Pidor,
                started,
            )
            .await?;
        }
        #[cfg(feature = "daily")]
        BotCommand::Human => {
            super::daily_games::handle_daily_roll_command(
                bot,
                state,
                msg,
                cmd,
                crate::features::daily_games::DailyGameKind::Human,
                started,
            )
            .await?;
        }
        #[cfg(feature = "daily")]
        BotCommand::Reg => {
            super::daily_games::handle_reg_command(bot, state, msg).await?;
        }
        #[cfg(feature = "daily")]
        BotCommand::Unreg => {
            super::daily_games::handle_unreg_command(bot, state, msg).await?;
        }
        #[cfg(feature = "daily")]
        BotCommand::DayStats => {
            let mut parts = args.split_whitespace();
            let (kind, rest_args) = match parts.next().map(str::to_ascii_lowercase).as_deref() {
                Some("pidor" | "пидор") => (
                    crate::features::daily_games::DailyGameKind::Pidor,
                    parts.collect::<Vec<_>>().join(" "),
                ),
                Some("human" | "человек") => (
                    crate::features::daily_games::DailyGameKind::Human,
                    parts.collect::<Vec<_>>().join(" "),
                ),
                _ => (
                    crate::features::daily_games::DailyGameKind::Human,
                    args.to_owned(),
                ),
            };
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                super::daily_games::handle_daily_stats_command(
                    &task_bot,
                    &task_state,
                    &task_msg,
                    cmd,
                    kind,
                    &rest_args,
                )
                .await?;
                Ok(())
            });
        }
        #[cfg(feature = "daily")]
        BotCommand::DaySettings => {
            super::daily_games::handle_day_settings_command(bot, state, msg, args).await?;
        }
        #[cfg(not(all(
            feature = "stats",
            feature = "reputation",
            feature = "quotes",
            feature = "daily",
            feature = "challenges",
            feature = "fun"
        )))]
        _ => unreachable!("command feature checked before dispatch"),
    }

    Ok(())
}

pub(super) fn send_private_help(bot: &AppBot, state: &AppState, msg: &Message) {
    state.outbound.enqueue_markup_html(
        bot,
        state,
        msg.chat.id,
        msg.thread_id,
        Some(msg.id),
        state.cfg.messages.private_help.as_str(),
        modules::private_help_keyboard(&state.bot_username),
    );
}

#[cfg(feature = "fun")]
pub(super) fn collapse_thresholds(state: &AppState) -> CollapseThresholds {
    CollapseThresholds {
        max_chars: state.cfg.telegram.collapse_max_chars,
        max_lines: state.cfg.telegram.collapse_max_lines,
    }
}

/// Обрабатывает кнопки быстрого запуска команд из карточек `/help` (`hrun:<cmd>`).
pub(in crate::bot::handlers) async fn handle_help_launcher_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(cmd_name) = q.data.as_deref().and_then(|d| d.strip_prefix("hrun:")) else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    let Some(cmd) = BotCommand::parse_name(cmd_name) else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    let Some(msg) = q.regular_message() else {
        bot.answer_callback_query(q.id.clone()).await?;
        return Ok(());
    };
    let mut synthetic = msg.clone();
    synthetic.from = Some(q.from.clone());
    let modules = if is_group_chat(&msg.chat) {
        state.chat_settings().chat_modules(msg.chat.id.0).await?
    } else {
        ChatModules::all_compiled()
    };
    let _ = bot.answer_callback_query(q.id.clone()).await;
    dispatch_command(bot, state, &synthetic, cmd, "", modules, Instant::now()).await
}
