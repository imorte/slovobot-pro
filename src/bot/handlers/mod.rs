mod commands;
#[cfg(feature = "daily")]
pub(crate) mod daily_games;
mod ingest;
mod lifecycle;

pub use ingest::{
    handle_edited_message, handle_message, handle_message_reaction, handle_message_reaction_count,
};
pub(crate) use lifecycle::handle_chat_migration;
pub use lifecycle::{PendingBotMembership, handle_my_chat_member};

use std::sync::Arc;
#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
use std::time::Instant;

#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
use futures_util::FutureExt;
use teloxide::prelude::*;
#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
use tracing::error;
#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
use tracing::instrument::WithSubscriber;
use tracing::{Instrument, Span, field, info_span, warn};

#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
use crate::bot::commands::BotCommand;
#[cfg(feature = "quotes")]
use crate::bot::quote_handler::{
    handle_qpack_callback, handle_qsettings_callback, handle_qtop_callback,
    handle_quote_action_callback,
};
use crate::bot::telegram::{chat_type_str, is_forum_chat};
use crate::bot::{AppBot, AppState, dm_settings, modules};
use crate::config::ChatCooldownSettings;
#[cfg(feature = "reputation")]
use crate::db::rep::ChatRepTriggers;
#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
use crate::error::AppError;
use crate::error::AppResult;
use crate::observability::{HandlerKind, UpdateKind, record_span_error};

// Keep tracing filters on the original module target.
const LOG_TARGET: &str = module_path!();

pub async fn handle_callback_query(
    bot: AppBot,
    q: CallbackQuery,
    state: AppState,
) -> ResponseResult<()> {
    state.metrics.record_poll_ok();
    state.metrics.record_update(UpdateKind::CallbackQuery);
    let span = update_span("callback_query", q.regular_message().map(|msg| &msg.chat));
    async {
        let data = q.data.as_deref().unwrap_or("");
        let prefix = data.split(':').next().unwrap_or_default();
        // Interactive panels extend their cleanup TTL on button clicks instead of cancelling forever;
        // self-managed admin/utility callbacks manage their own lifecycle; content callbacks preserve the message.
        if let Some(msg) = q.regular_message()
            && crate::bot::telegram::is_group_chat(&msg.chat)
        {
            if matches!(
                prefix,
                "nm" | "st" | "tp" | "daystats" | "qtop" | "wt" | "mat"
            ) {
                let _ = crate::bot::telegram::refresh_interactive_panel_cleanup(
                    &bot,
                    &state,
                    msg.chat.id,
                    msg.id,
                )
                .await;
            } else if !matches!(
                prefix,
                "cfg" | "cfg_th" | "del" | "fm" | "h1" | "hrun" | "qpack" | "qset" | "sh"
            ) && !data.starts_with("dg:badges:")
            {
                let _ =
                    crate::bot::telegram::cancel_message_cleanup(&state, msg.chat.id, msg.id).await;
            }
        }
        let res: AppResult<()> = async {
            match prefix {
                "cfg" => {
                    let _ = dm_settings::handle_dm_settings_callback(&bot, &state, &q).await?;
                    Ok(())
                }
                "cfg_th" => dm_settings::handle_set_home_thread_callback(&bot, &state, &q).await,
                "del" => crate::bot::telegram::handle_delete_callback(&bot, &state, &q).await,
                "fm" => {
                    let _ = dm_settings::handle_dm_forget_me_callback(&bot, &state, &q).await?;
                    Ok(())
                }
                "h1" => modules::handle_help_callback(&bot, &state, &q).await,
                "hrun" => commands::handle_help_launcher_callback(&bot, &state, &q).await,
                "sh" => crate::bot::telegram::handle_share_callback(&bot, &state, &q).await,
                #[cfg(feature = "fun")]
                "md" => commands::handle_media_callback(&bot, &state, &q).await,
                #[cfg(feature = "challenges")]
                "nm" => commands::handle_nomat_callback(&bot, &state, &q).await,
                #[cfg(feature = "reputation")]
                "tagv" => {
                    crate::bot::tag_votes::handle_tag_vote_callback(&bot, &state, &q, data).await
                }
                #[cfg(feature = "challenges")]
                "wt" => crate::bot::taboo::handle_words_top_callback(&bot, &state, &q, data).await,
                #[cfg(feature = "challenges")]
                "taboo" => crate::bot::taboo::handle_taboo_callback(&bot, &state, &q, data).await,
                #[cfg(feature = "stats")]
                "st" | "tp" | "me_card" | "mat" => {
                    if callback_module_enabled(&state, &q, modules::FeatureModule::Stats).await? {
                        match data.split(':').next() {
                            Some("st") => commands::handle_stat_callback(&bot, &state, &q).await,
                            Some("tp") => commands::handle_top_callback(&bot, &state, &q).await,
                            Some("mat") => {
                                crate::bot::mat::handle_mat_callback(&bot, &state, &q, data).await
                            }
                            #[cfg(feature = "renderer")]
                            Some("me_card") => {
                                commands::handle_me_card_callback(&bot, &state, &q).await
                            }
                            _ => bot
                                .answer_callback_query(q.id.clone())
                                .await
                                .map(|_| ())
                                .map_err(Into::into),
                        }
                    } else {
                        bot.answer_callback_query(q.id.clone())
                            .await
                            .map(|_| ())
                            .map_err(Into::into)
                    }
                }
                #[cfg(feature = "quotes")]
                "qpack" | "qtop" | "qset" | "qt" => {
                    if callback_module_enabled(&state, &q, modules::FeatureModule::Quotes).await? {
                        match data.split(':').next() {
                            Some("qpack") => handle_qpack_callback(&bot, &state, &q).await,
                            Some("qtop") => handle_qtop_callback(&bot, &state, &q).await,
                            Some("qt") => handle_quote_action_callback(&bot, &state, &q).await,
                            _ => handle_qsettings_callback(&bot, &state, &q).await,
                        }
                    } else {
                        bot.answer_callback_query(q.id.clone())
                            .await
                            .map(|_| ())
                            .map_err(Into::into)
                    }
                }
                #[cfg(feature = "daily")]
                "daystats" | "dg" => {
                    if callback_module_enabled(&state, &q, modules::FeatureModule::Daily).await? {
                        if data.starts_with("dg:") {
                            daily_games::handle_daily_reg_callback(&bot, &state, &q).await
                        } else {
                            daily_games::handle_daystats_callback(&bot, &state, &q).await
                        }
                    } else {
                        bot.answer_callback_query(q.id.clone())
                            .await
                            .map(|_| ())
                            .map_err(Into::into)
                    }
                }
                _ => bot
                    .answer_callback_query(q.id.clone())
                    .await
                    .map(|_| ())
                    .map_err(Into::into),
            }
        }
        .await;
        if let Err(err) = res {
            record_span_error(&err);
            state
                .metrics
                .record_handler_error(HandlerKind::CallbackQuery, &err);
            warn!(error = %err, "error handling callback query");
        }
        Ok(())
    }
    .instrument(span)
    .await
}

#[cfg(any(feature = "quotes", feature = "daily", feature = "stats"))]
async fn callback_module_enabled(
    state: &AppState,
    q: &CallbackQuery,
    module: modules::FeatureModule,
) -> AppResult<bool> {
    let Some(msg) = q.regular_message() else {
        return Ok(true);
    };
    if !crate::bot::telegram::is_group_chat(&msg.chat) {
        return Ok(true);
    }
    Ok(state
        .chat_settings()
        .chat_modules(msg.chat.id.0)
        .await?
        .is_enabled(module))
}

fn update_span(kind: &'static str, chat: Option<&teloxide::types::Chat>) -> Span {
    info_span!(
        "tg.update",
        otel.kind = "server",
        telegram.update_kind = kind,
        telegram.chat_type = chat.map_or("unknown", chat_type_str),
        telegram.is_forum = chat.is_some_and(is_forum_chat),
        error.kind = field::Empty,
    )
}

#[cfg(any(
    feature = "stats",
    feature = "quotes",
    feature = "fun",
    feature = "daily"
))]
fn spawn_heavy_command<F>(
    state: &AppState,
    cmd: BotCommand,
    chat_id: i64,
    msg_id: i32,
    started: &mut Option<Instant>,
    fut: F,
) where
    F: std::future::Future<Output = AppResult<()>> + Send + 'static,
{
    let span = Span::current();
    span.record("slovobot.offloaded", true);
    let started = started
        .take()
        .expect("a command dispatches at most one future");
    let metrics = Arc::clone(&state.metrics);
    state.command_tasks.spawn(
        async move {
            async move {
                let result = match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
                    Ok(res) => res,
                    Err(_) => {
                        error!(
                            chat_id,
                            msg_id,
                            command = cmd.metric_name(),
                            "offloaded command task panicked; isolated from process"
                        );
                        Err(AppError::Other(anyhow::anyhow!(
                            "offloaded command panicked"
                        )))
                    }
                };
                metrics.record_command_duration_for(cmd, started.elapsed().as_millis() as u64);
                if let Err(err) = result {
                    record_span_error(&err);
                    metrics.record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(error = %err, chat_id, msg_id, "error handling offloaded command");
                }
            }
            .instrument(span)
            .await;
        }
        .with_current_subscriber(),
    );
}

#[cfg(feature = "reputation")]
async fn get_cached_rep_triggers(
    state: &AppState,
    chat_id: i64,
) -> AppResult<Arc<ChatRepTriggers>> {
    state.reputation().triggers(chat_id).await
}

#[cfg(feature = "reputation")]
async fn get_cached_rating_enabled(state: &AppState, chat_id: i64) -> AppResult<bool> {
    state.reputation().notifications_enabled(chat_id).await
}

#[cfg(feature = "fun")]
async fn get_cached_gif_enabled(state: &AppState, chat_id: i64) -> AppResult<bool> {
    state.chat_settings().gif_enabled(chat_id).await
}

async fn get_cached_chat_cooldowns(
    state: &AppState,
    chat_id: i64,
) -> AppResult<Arc<ChatCooldownSettings>> {
    state.chat_settings().chat_cooldowns(chat_id).await
}

async fn get_cached_archive_texts(state: &AppState, chat_id: i64) -> AppResult<bool> {
    state.chat_settings().archive_texts_enabled(chat_id).await
}

fn user_display_name(u: &teloxide::types::User) -> String {
    let base = match &u.last_name {
        Some(l) if !l.trim().is_empty() => format!("{} {}", u.first_name, l),
        _ => u.first_name.clone(),
    };
    let clean = if !base.trim().is_empty() {
        base
    } else if let Some(un) = u.username.as_deref().filter(|un| !un.trim().is_empty()) {
        un.to_owned()
    } else {
        format!("id:{}", u.id.0)
    };
    clean.replace('@', "＠")
}

#[cfg(test)]
mod tests {
    use super::user_display_name;
    use teloxide::types::{User, UserId};

    #[test]
    fn user_display_name_neutralizes_at_mentions() {
        let user = User {
            id: UserId(77),
            is_bot: false,
            first_name: "@channel".to_owned(),
            last_name: Some("via @admin".to_owned()),
            username: Some("handle".to_owned()),
            language_code: None,
            is_premium: false,
            added_to_attachment_menu: false,
        };
        let rendered = user_display_name(&user);
        assert_eq!(rendered, "＠channel via ＠admin");
        assert!(!rendered.contains('@'));
    }
}
