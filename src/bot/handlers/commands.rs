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

#[cfg(feature = "fun")]
const AI_NOT_CONFIGURED_REPLY: &str = "ИИ-анекдоты еще не настроены. Пока можно попробовать /anek.";
#[cfg(feature = "fun")]
const AI_UPSTREAM_ERROR_REPLIES: &[&str] = &[
    "ИИ решил устроить глобальный шатдаун, лишь бы не придумывать этот анекдот.",
    "Нейросеть увидела запрос и выдернула вилку из розетки. Попробуйте позже.",
    "ИИ притворился, что его нет дома. Постучите еще раз попозже.",
    "Нейросеть ушла на перекур вместо того, чтобы шутить. Попробуйте чуть позже.",
    "Нейросеть предпочла упасть, но не рассказывать этот анекдот. Попробуйте еще раз.",
];

pub(super) async fn dispatch_command(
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
                state.toxic_holders.insert(chat_id.0, holder);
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
            let (task_bot, task_state, task_msg) = (bot.clone(), state.clone(), msg.clone());
            spawn_heavy_command(state, cmd, chat_id.0, msg.id.0, started, async move {
                let (bot, state, msg) = (&task_bot, &task_state, &task_msg);
                let now = Utc::now();
                let outcome = nofuck::start_or_status(state.db.pool(), chat_id.0, uid, now).await?;
                state.active_nofuck.insert((chat_id.0, uid));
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

fn send_private_help(bot: &AppBot, state: &AppState, msg: &Message) {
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

async fn handle_cleanup_command(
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

pub(super) async fn acquire_command_cooldown(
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

async fn handle_cooldown_rejection(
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

async fn handle_cooldown_command(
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

#[cfg(feature = "challenges")]
async fn handle_nofuck_pardon_command(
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

async fn handle_privacy_command(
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

async fn handle_forget_me_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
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

async fn handle_delete_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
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

#[cfg(feature = "stats")]
async fn resolve_chat_activity_rank(state: &AppState, chat_id: i64) -> AppResult<i64> {
    state.analytics().chat_activity_rank(chat_id).await
}

async fn resolve_cooldown_target(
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

async fn load_cooldown_user_labels(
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

#[cfg(feature = "stats")]
async fn handle_me_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    if !acquire_command_cooldown(bot, state, msg, BotCommand::Me).await? {
        return Ok(());
    }
    if is_group_chat(&msg.chat) {
        match db_stats::get_user_chat_stats(state.db.pool(), chat_id.0, user.id.0 as i64).await? {
            Some(stat) => {
                let mut html =
                    format_user_chat_me(&user_display_name(user), &stat, &state.bot_username);
                if let Ok(Some(prof)) = crate::db::profanity::get_user_profanity_profile(
                    state.db.pool(),
                    chat_id.0,
                    user.id.0 as i64,
                )
                .await
                {
                    let tier = crate::db::profanity::profanity_tier_ru(prof.swear_pct);
                    let rank = prof
                        .rank_by_count
                        .map(|r| format!(" · #{r} по количеству"))
                        .unwrap_or_default();
                    let clean = match prof.clean_days {
                        Some(0) => "сегодня уже ругались".to_owned(),
                        Some(d) => format!("чистый {d} дн."),
                        None => "ни одного мата".to_owned(),
                    };
                    html.push_str(&format!(
                        "\n\n🤬 <b>Мат:</b> {} ({:.1}% слов{rank}) · <b>{tier}</b>\n\
                         Комбо: {} за сообщение · <i>{clean}</i>",
                        crate::features::text::format_number(prof.swear_count),
                        prof.swear_pct,
                        prof.max_swear_in_msg
                    ));
                }
                #[cfg(feature = "renderer")]
                {
                    state.outbound.enqueue_markup_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        html,
                        me_card_keyboard(chat_id.0, user.id.0 as i64),
                    );
                }
                #[cfg(not(feature = "renderer"))]
                {
                    state
                        .outbound
                        .enqueue_html(bot, state, chat_id, thread_id, Some(msg.id), html);
                }
            }
            None => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Информации о вашей активности в этом чате пока недостаточно. Напишите пару сообщений и попробуйте позже 🕓",
                );
            }
        }
    } else {
        let stat = db_stats::get_user_global_stats(state.db.pool(), user.id.0 as i64).await?;
        let html = format_user_dm_me(&user_display_name(user), &stat);
        #[cfg(feature = "renderer")]
        {
            if stat.total_messages > 0 {
                state.outbound.enqueue_markup_html(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    html,
                    me_card_keyboard(0, user.id.0 as i64),
                );
            } else {
                state
                    .outbound
                    .enqueue_html(bot, state, chat_id, None, Some(msg.id), html);
            }
        }
        #[cfg(not(feature = "renderer"))]
        {
            state
                .outbound
                .enqueue_html(bot, state, chat_id, None, Some(msg.id), html);
        }
    }
    Ok(())
}

#[cfg(feature = "fun")]
fn collapse_thresholds(state: &AppState) -> CollapseThresholds {
    CollapseThresholds {
        max_chars: state.cfg.telegram.collapse_max_chars,
        max_lines: state.cfg.telegram.collapse_max_lines,
    }
}

#[cfg(feature = "challenges")]
pub(super) async fn handle_toxic_nomination(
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

#[cfg(feature = "fun")]
fn anek_more_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "🎲 Еще",
        "md:a:r",
    )]])
}

#[cfg(feature = "fun")]
fn parse_gif_args(args: &str) -> (bool, i64) {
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
fn parse_sticker_args(args: &str) -> (bool, i64) {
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
async fn dispatch_gif_fetch(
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
async fn dispatch_sticker_fetch(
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
pub(super) async fn handle_media_callback(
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

#[cfg(feature = "challenges")]
fn nomat_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("Начать серию", "nm:start"),
        InlineKeyboardButton::callback("Выйти", "nm:stop"),
    ]])
}

#[cfg(feature = "challenges")]
fn render_nomat_board(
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
pub(super) async fn handle_nomat_callback(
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

/// Обрабатывает кнопки быстрого запуска команд из карточек `/help` (`hrun:<cmd>`).
pub(super) async fn handle_help_launcher_callback(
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

#[cfg(feature = "stats")]
fn stat_keyboard(active: StatsPeriod, members_view: bool) -> InlineKeyboardMarkup {
    let view_code = if members_view { "mb" } else { "ov" };
    let periods = [
        StatsPeriod::Today,
        StatsPeriod::Days7,
        StatsPeriod::Days30,
        StatsPeriod::All,
    ];
    let period_row = periods
        .into_iter()
        .map(|p| {
            let label = if p == active {
                format!("• {}", p.tab_label())
            } else {
                p.tab_label().to_owned()
            };
            InlineKeyboardButton::callback(label, format!("st:{}:{view_code}", p.as_code()))
        })
        .collect();
    let toggle_btn = if members_view {
        InlineKeyboardButton::callback("📊 Обзор чата", format!("st:{}:ov", active.as_code()))
    } else {
        InlineKeyboardButton::callback("👥 Топ участников", format!("st:{}:mb", active.as_code()))
    };
    InlineKeyboardMarkup::new(vec![period_row, vec![toggle_btn]])
}

#[cfg(feature = "stats")]
fn top_words_keyboard(active: StatsPeriod) -> InlineKeyboardMarkup {
    let periods = [
        StatsPeriod::Today,
        StatsPeriod::Days7,
        StatsPeriod::Days30,
        StatsPeriod::All,
    ];
    let row: Vec<InlineKeyboardButton> = periods
        .into_iter()
        .map(|p| {
            let label = if p == active {
                format!("• {}", p.tab_label())
            } else {
                p.tab_label().to_owned()
            };
            InlineKeyboardButton::callback(label, format!("tp:{}", p.as_code()))
        })
        .collect();
    InlineKeyboardMarkup::new(vec![row])
}

#[cfg(all(feature = "stats", feature = "renderer"))]
fn me_card_keyboard(scope_chat_id: i64, user_id: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "🖼 Карточка",
        format!("me_card:{scope_chat_id}:{user_id}"),
    )]])
}

#[cfg(feature = "stats")]
pub(super) async fn handle_stat_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    if !is_group_chat(&msg.chat) {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let parts: Vec<&str> = q.data.as_deref().unwrap_or("").split(':').collect();
    let Some(period) = parts.get(1).and_then(|c| StatsPeriod::from_code(c)) else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let members_view = parts.get(2).copied() == Some("mb");
    let chat_id = msg.chat.id;
    let html = if members_view {
        let title = msg.chat.title().unwrap_or("Этот чат");
        let members =
            db_stats::get_chat_top_members(state.db.pool(), chat_id.0, period, 10).await?;
        format_chat_top_members(title, period, &members)
    } else {
        let rank = if period == StatsPeriod::All {
            Some(resolve_chat_activity_rank(state, chat_id.0).await?)
        } else {
            None
        };
        let summary =
            db_stats::get_chat_stats_for_period(state.db.pool(), chat_id.0, period, rank).await?;
        format_chat_stat_for_period(&summary, period)
    };
    let _ = bot
        .edit_message_text(chat_id, msg.id, html)
        .parse_mode(ParseMode::Html)
        .reply_markup(stat_keyboard(period, members_view))
        .await
        .inspect_err(|err| {
            if !matches!(
                err,
                teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)
            ) {
                state.metrics.record_telegram_error(err);
            }
        });
    let _ = bot.answer_callback_query(q.id.clone()).await;
    Ok(())
}

#[cfg(feature = "stats")]
pub(super) async fn handle_top_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    if !is_group_chat(&msg.chat) {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let Some(period) = q
        .data
        .as_deref()
        .and_then(|d| d.strip_prefix("tp:"))
        .and_then(StatsPeriod::from_code)
    else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let archive_texts = state
        .chat_settings()
        .archive_texts_enabled(chat_id.0)
        .await
        .unwrap_or(true);
    let words = db_stats::get_chat_top_words_for_period(
        state.db.pool(),
        chat_id.0,
        period,
        state.cfg.analytics.min_word_len,
        20,
    )
    .await?;
    let title = format!("Топ-20 слов чата {}", msg.chat.title().unwrap_or(""));
    let html = format_top_words_for_period(&title, period, &words, archive_texts);
    let _ = bot
        .edit_message_text(chat_id, msg.id, html)
        .parse_mode(ParseMode::Html)
        .reply_markup(top_words_keyboard(period))
        .await
        .inspect_err(|err| {
            if !matches!(
                err,
                teloxide::RequestError::Api(teloxide::ApiError::MessageNotModified)
            ) {
                state.metrics.record_telegram_error(err);
            }
        });
    let _ = bot.answer_callback_query(q.id.clone()).await;
    Ok(())
}

#[cfg(all(feature = "stats", feature = "renderer"))]
pub(super) async fn handle_me_card_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let parts: Vec<&str> = q.data.as_deref().unwrap_or("").split(':').collect();
    let (Some(scope_chat_id), Some(target_user_id)) = (
        parts.get(1).and_then(|v| v.parse::<i64>().ok()),
        parts.get(2).and_then(|v| v.parse::<i64>().ok()),
    ) else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };

    let is_group = is_group_chat(&msg.chat);
    if is_group && scope_chat_id != msg.chat.id.0 {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    if !is_group && (scope_chat_id != 0 || target_user_id != q.from.id.0 as i64) {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }

    let display_name = if target_user_id == q.from.id.0 as i64 {
        user_display_name(&q.from)
    } else {
        let users = archive::get_users_map(state.db.pool(), &[target_user_id])
            .await
            .unwrap_or_default();
        users
            .get(&target_user_id)
            .map(|u| u.display_name().replace('@', "＠"))
            .unwrap_or_else(|| format!("id:{target_user_id}"))
    };

    let card_input = if is_group {
        let Some(stat) =
            db_stats::get_user_chat_stats(state.db.pool(), scope_chat_id, target_user_id).await?
        else {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Недостаточно данных для карточки статистики.")
                .show_alert(true)
                .await;
            return Ok(());
        };
        let avatar_rgba = crate::bot::avatar::fetch_user_avatar(bot, state, target_user_id).await;
        let share_pct = if stat.chat_messages > 0 {
            ((stat.user_messages as f64 / stat.chat_messages as f64) * 100.0).round() as i64
        } else {
            0
        };
        let top_word = stat
            .top_words
            .first()
            .map(|w| {
                format!(
                    "{} ({})",
                    crate::features::text::capitalize_first(&w.word),
                    crate::features::text::format_number(w.cnt)
                )
            })
            .unwrap_or_else(|| "Пока нет".to_owned());
        let fav_clean = crate::features::stats::favorite_media_label(&stat)
            .trim_end_matches(|c: char| !c.is_alphabetic() && !c.is_ascii_alphanumeric())
            .trim()
            .to_owned();
        crate::render::StatCardInput {
            user_id: target_user_id,
            display_name,
            subtitle: msg.chat.title().unwrap_or("Статистика в чате").to_owned(),
            avatar_rgba,
            metric_1_label: "Сообщений в чате".to_owned(),
            metric_1_value: format!(
                "{} ({share_pct}%)",
                crate::features::text::format_number(stat.user_messages)
            ),
            metric_2_label: "Словарный запас".to_owned(),
            metric_2_value: format!(
                "{} {}",
                crate::features::text::format_number(stat.lexicon_size),
                crate::features::text::plural_ru(stat.lexicon_size, "слово", "слова", "слов")
            ),
            metric_3_label: "Любимый формат".to_owned(),
            metric_3_value: if fav_clean.is_empty() {
                "Текст".to_owned()
            } else {
                fav_clean
            },
            metric_4_label: "Главное слово".to_owned(),
            metric_4_value: top_word,
            top_words: stat
                .top_words
                .iter()
                .map(|w| crate::features::text::capitalize_first(&w.word))
                .collect(),
        }
    } else {
        let stat = db_stats::get_user_global_stats(state.db.pool(), target_user_id).await?;
        let avatar_rgba = crate::bot::avatar::fetch_user_avatar(bot, state, target_user_id).await;
        let avg_words = if stat.total_messages > 0 {
            stat.total_words / stat.total_messages
        } else {
            0
        };
        let top_word = stat
            .top_words
            .first()
            .map(|w| {
                format!(
                    "{} ({})",
                    crate::features::text::capitalize_first(&w.word),
                    crate::features::text::format_number(w.cnt)
                )
            })
            .unwrap_or_else(|| "Пока нет".to_owned());
        crate::render::StatCardInput {
            user_id: target_user_id,
            display_name,
            subtitle: format!(
                "Общая статистика ({} {})",
                stat.common_chats,
                crate::features::text::plural_ru(stat.common_chats, "чат", "чата", "чатов")
            ),
            avatar_rgba,
            metric_1_label: "Всего сообщений".to_owned(),
            metric_1_value: crate::features::text::format_number(stat.total_messages),
            metric_2_label: "Словарный запас".to_owned(),
            metric_2_value: format!(
                "{} {}",
                crate::features::text::format_number(stat.lexicon_size),
                crate::features::text::plural_ru(stat.lexicon_size, "слово", "слова", "слов")
            ),
            metric_3_label: "Средняя длина".to_owned(),
            metric_3_value: format!("{avg_words} слов/сообщ."),
            metric_4_label: "Главное слово".to_owned(),
            metric_4_value: top_word,
            top_words: stat
                .top_words
                .iter()
                .map(|w| crate::features::text::capitalize_first(&w.word))
                .collect(),
        }
    };

    let png = {
        let Ok(_permit) = state.renderer.try_admit() else {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Рендерер занят, попробуйте через пару секунд.")
                .await;
            return Ok(());
        };
        let _ = bot.answer_callback_query(q.id.clone()).await;
        state.renderer.render_stat_card(card_input).await?
    };
    let markup = if is_group {
        Some(crate::bot::telegram::delete_button_markup(
            q.from.id.0 as i64,
            None,
        ))
    } else {
        None
    };
    let sent = crate::bot::telegram::send_png_photo_with_markup(
        bot,
        &state.metrics,
        msg.chat.id,
        msg.thread_id,
        Some(msg.id),
        png,
        markup,
    )
    .await?;
    if is_group {
        crate::bot::telegram::record_bot_message_owner(
            state,
            msg.chat.id,
            sent.id,
            Some(q.from.id.0 as i64),
        );
        let _ = crate::bot::telegram::schedule_content_message_cleanup(
            bot,
            state,
            msg.chat.id,
            sent.id,
            None,
            Some(sent.id),
        )
        .await;
    }
    Ok(())
}

async fn handle_app_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;

    #[cfg(not(feature = "miniapp"))]
    {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Модуль Mini App отключен в этой сборке бота.",
        );
        Ok(())
    }

    #[cfg(feature = "miniapp")]
    {
        if !state.cfg.webapp.enabled {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(msg.id),
                "Mini App сейчас не включен на сервере (нужен <code>WEBAPP_ENABLED=true</code> и домен с HTTPS).",
            );
            return Ok(());
        }
        let secret = state.cfg.webapp.effective_secret(&state.cfg.telegram.token);
        let short_name = state.cfg.webapp.short_name.trim();
        let url_str = if is_group_chat(&msg.chat) {
            crate::webapp::build_direct_link(
                &state.bot_username,
                short_name,
                &secret,
                chat_id.0,
                crate::webapp::auth::LaunchTab::Hub,
            )
        } else {
            format!("https://t.me/{}/{short_name}", state.bot_username)
        };
        let Ok(url) = url::Url::parse(&url_str) else {
            return Ok(());
        };
        let kb = teloxide::types::InlineKeyboardMarkup::new(vec![vec![
            teloxide::types::InlineKeyboardButton::url("🚀 Открыть Словобот App", url.clone()),
        ]]);
        let html = if is_group_chat(&msg.chat) {
            "🚀 <b>Словобот App</b>\n\n\
             Откройте приложение поверх чата: сводка дня, статистика, игры, стикерпаки, приватность и настройки."
        } else {
            "🚀 <b>Словобот App</b>\n\n\
             Выберите любой из ваших чатов внутри приложения."
        };
        if let Some(user) = msg.from.as_ref()
            && is_group_chat(&msg.chat)
        {
            let share_id = crate::bot::telegram::create_shareable_snapshot(
                state,
                chat_id,
                user.id.0,
                &user.first_name,
                html,
                None,
            );
            let kb_with_share = teloxide::types::InlineKeyboardMarkup::new(vec![
                vec![teloxide::types::InlineKeyboardButton::url(
                    "🚀 Открыть Словобот App",
                    url.clone(),
                )],
                vec![crate::bot::telegram::share_to_chat_button(&share_id)],
            ]);
            match crate::bot::telegram::send_user_only_html(
                bot,
                state,
                chat_id,
                thread_id,
                user.id.0,
                html,
                Some(kb_with_share),
            )
            .await
            {
                Ok(Some(id)) => {
                    crate::bot::telegram::set_share_snapshot_ephemeral_id(
                        state,
                        &share_id,
                        tg_raw::EphemeralMessageId(id.0),
                    );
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
                Ok(None) => {
                    state.share_snapshots.remove(&share_id);
                }
                Err(err) => {
                    tracing::warn!(chat_id = chat_id.0, error = %err, "ephemeral /app delivery failed");
                    state.share_snapshots.remove(&share_id);
                    return Ok(());
                }
            }
        }
        state.outbound.enqueue_ephemeral_markup_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            html.to_owned(),
            kb,
        );
        Ok(())
    }
}

async fn handle_summary_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Команда /summary работает в групповых чатах и показывает последнее вечернее саммари."
                .to_owned(),
        );
        return Ok(());
    }

    let enabled: bool = sqlx::query_scalar(
        "SELECT COALESCE(daily_summary_enabled, TRUE) FROM chats WHERE chat_id = $1",
    )
    .bind(chat_id.0)
    .fetch_optional(state.db.pool())
    .await?
    .unwrap_or(true);

    let saved =
        crate::features::ai_summary::load_latest_daily_summary(state.db.pool(), chat_id.0).await?;
    let Some(saved) = saved else {
        let reply = if enabled {
            "Сохраненных саммари для этого чата пока нет. Первое выйдет в 21:55, если за день наберется от 5 сообщений."
        } else {
            "Вечерние саммари выключены в /settings, а сохраненных выпусков пока нет."
        };
        if let Some(user) = msg.from.as_ref() {
            match crate::bot::telegram::send_user_only_html(
                bot, state, chat_id, thread_id, user.id.0, reply, None,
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
                        Duration::from_secs(
                            crate::bot::telegram::TRIGGER_CLEANUP_DELAY_SECS as u64,
                        ),
                    )
                    .await;
                    return Ok(());
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(chat_id = chat_id.0, error = %err, "ephemeral /summary empty notice failed");
                    return Ok(());
                }
            }
        }
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            reply.to_owned(),
        );
        return Ok(());
    };

    let date_label = saved.summary_date.format("%d.%m.%Y");
    let header = if enabled {
        format!("<i>Сохраненная сводка за {date_label}</i>\n\n")
    } else {
        format!("<i>Автосаммари выключено в /settings. Последняя сводка за {date_label}</i>\n\n")
    };
    let full_html = format!("{header}{}", saved.html);
    let chunks = crate::bot::telegram::split_telegram_html(
        &full_html,
        crate::bot::telegram::MAX_TELEGRAM_HTML_UTF16,
    );

    if let Some(user) = msg.from.as_ref() {
        let share_id = crate::bot::telegram::create_shareable_snapshot(
            state,
            chat_id,
            user.id.0,
            &user.first_name,
            &header,
            Some(&saved),
        );
        let kb = teloxide::types::InlineKeyboardMarkup::new(vec![vec![
            crate::bot::telegram::share_to_chat_button(&share_id),
        ]]);
        let total_chunks = chunks.len();
        let mut all_ok = total_chunks > 0;
        let mut any_sent = false;
        let mut transport_err = false;
        for (idx, chunk) in chunks.iter().enumerate() {
            let chunk_kb = if idx + 1 == total_chunks {
                Some(kb.clone())
            } else {
                None
            };
            match crate::bot::telegram::send_user_only_html(
                bot, state, chat_id, thread_id, user.id.0, chunk, chunk_kb,
            )
            .await
            {
                Ok(Some(id)) => {
                    any_sent = true;
                    if idx + 1 == total_chunks {
                        crate::bot::telegram::set_share_snapshot_ephemeral_id(
                            state,
                            &share_id,
                            tg_raw::EphemeralMessageId(id.0),
                        );
                    }
                }
                Ok(None) => {
                    state.share_snapshots.remove(&share_id);
                    all_ok = false;
                    break;
                }
                Err(err) => {
                    tracing::warn!(chat_id = chat_id.0, error = %err, "ephemeral /summary delivery failed");
                    state.share_snapshots.remove(&share_id);
                    all_ok = false;
                    transport_err = true;
                    break;
                }
            }
        }
        if all_ok || any_sent || transport_err {
            if all_ok {
                let _ = crate::bot::telegram::schedule_trigger_cleanup(
                    bot,
                    state,
                    chat_id,
                    None,
                    Some(msg.id),
                    Duration::from_secs(crate::bot::telegram::TRIGGER_CLEANUP_DELAY_SECS as u64),
                )
                .await;
            }
            return Ok(());
        }
    }

    if let Err(err) = crate::bot::telegram::send_content_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        &full_html,
    )
    .await
    {
        tracing::warn!(chat_id = chat_id.0, error = %err, "public /summary fallback send failed");
    }
    Ok(())
}

async fn handle_quiz_off_command(bot: &AppBot, state: &AppState, msg: &Message) -> AppResult<()> {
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
