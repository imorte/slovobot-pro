use std::time::{Duration, Instant};

use chrono::{NaiveDate, Utc};
use rand::RngExt;
use rand::seq::SliceRandom;
use teloxide::ApiError;
use teloxide::payloads::{
    AnswerCallbackQuerySetters, EditMessageReplyMarkupSetters, EditMessageTextSetters,
    SendStickerSetters,
};
use teloxide::prelude::*;
use teloxide::types::{
    CallbackQuery, ChatId, ChatMemberKind, InlineKeyboardButton, InlineKeyboardButtonKind,
    InlineKeyboardMarkup, InputFile, LinkPreviewOptions, Message, ParseMode, ThreadId, UserId,
};
use tg_raw::{BotApi10Ext, EphemeralMessageId};
use tracing::{debug, warn};

use crate::bot::avatar::fetch_user_avatar;
use crate::bot::commands::BotCommand;
use crate::bot::telegram::{
    is_group_chat, is_message_from_chat_admin_cached, is_thread_not_found,
    schedule_chat_message_cleanup, schedule_content_message_cleanup, send_content_html,
    send_content_html_with_optional_markup, send_user_only_html,
};
use crate::bot::{AppBot, AppState};
use crate::db::archive::UserRow;
use crate::db::daily_games::{
    self as db_daily, CallerParticipation, CommitRollOutcome, DailyGameSettings, DailyRollRecord,
    PrepareRollOutcome, RegisterOutcome, RevealedRollBadge, UnregisterOutcome,
};
use crate::error::{AppError, AppResult};
use crate::features::daily_games::{
    DailyGameKind, DailyPoolMode, DailyStatsPeriod, MIN_PLAYERS, format_already_rolled,
    format_combo_callout, format_daily_records, format_daily_stats, format_date_ru,
    format_final_reveal, format_timezone_label, normalize_timezone_alias, pick_suspense_script,
};
use crate::features::text::{escape_html, plural_ru};
use crate::observability::HandlerKind;
use crate::render::DailyBadgeInput;

use super::commands::acquire_command_cooldown;
use super::{spawn_heavy_command, user_display_name};

const MAX_MEMBERSHIP_PROBES: usize = 6;
const MEMBERSHIP_PROBE_BUDGET: Duration = Duration::from_secs(5);
const SEND_STEP_TIMEOUT: Duration = Duration::from_secs(8);
const BADGE_WAIT_TIMEOUT: Duration = Duration::from_secs(8);
const DAYSTATS_DEBOUNCE: Duration = Duration::from_secs(1);

struct ActiveRollGuard {
    set: std::sync::Arc<dashmap::DashSet<(i64, &'static str)>>,
    key: (i64, &'static str),
}

impl Drop for ActiveRollGuard {
    fn drop(&mut self) {
        self.set.remove(&self.key);
    }
}

struct AbortOnDrop<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
}

impl<T> AbortOnDrop<T> {
    fn new(handle: tokio::task::JoinHandle<T>) -> Self {
        Self {
            handle: Some(handle),
        }
    }

    fn abort(&mut self) {
        if let Some(h) = self.handle.take() {
            h.abort();
        }
    }

    async fn join_with_timeout(
        mut self,
        timeout: Duration,
        shutdown: &tokio_util::sync::CancellationToken,
    ) -> Option<T> {
        // Keep the `JoinHandle` inside `self.handle` while awaiting so external cancellation
        // of this future still aborts the spawned task via `Drop`.
        let res = {
            let handle = self.handle.as_mut()?;
            tokio::select! {
                _ = shutdown.cancelled() => {
                    self.abort();
                    return None;
                }
                r = tokio::time::timeout(timeout, handle) => r,
            }
        };
        match res {
            Ok(Ok(val)) => {
                self.handle = None;
                Some(val)
            }
            Ok(Err(err)) => {
                self.handle = None;
                warn!(error = %err, "daily badge render task panicked or cancelled");
                None
            }
            Err(_) => {
                self.abort();
                warn!("timed out waiting for daily badge sticker render; skipping sticker");
                None
            }
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

pub(super) async fn handle_daily_roll_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    cmd: BotCommand,
    kind: DailyGameKind,
    started: &mut Option<Instant>,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        state.outbound.enqueue_html(
            bot,
            state,
            chat_id,
            None,
            Some(msg.id),
            format!("Игра «{}» работает только в групповых чатах.", kind.title()),
        );
        return Ok(());
    }
    if !acquire_command_cooldown(bot, state, msg, cmd).await? {
        return Ok(());
    }

    let lock_key = (chat_id.0, kind.as_db());
    if !state.daily_rolls_in_progress.insert(lock_key) {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            format!(
                "🥁 Розыгрыш «{}» уже идет, подождите пару секунд!",
                kind.title()
            ),
        );
        return Ok(());
    }
    let roll_guard = ActiveRollGuard {
        set: std::sync::Arc::clone(&state.daily_rolls_in_progress),
        key: lock_key,
    };

    let caller_user_id = msg
        .from
        .as_ref()
        .filter(|u| !u.is_bot)
        .map(|u| u.id.0 as i64);

    let bot_c = bot.clone();
    let state_c = state.clone();
    let msg_id = msg.id;
    spawn_heavy_command(state, cmd, chat_id.0, msg_id.0, started, async move {
        let _guard = roll_guard;
        run_daily_roll(
            &bot_c,
            &state_c,
            chat_id,
            thread_id,
            msg_id,
            kind,
            caller_user_id,
        )
        .await
    });
    Ok(())
}

async fn run_daily_roll(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: teloxide::types::MessageId,
    kind: DailyGameKind,
    caller_user_id: Option<i64>,
) -> AppResult<()> {
    let now = Utc::now();

    for attempt in 0..2 {
        let prepared =
            db_daily::prepare_daily_roll(state.db.pool(), chat_id.0, kind, caller_user_id, now)
                .await?;

        let candidates = match prepared {
            PrepareRollOutcome::Disabled => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    format!(
                        "Игра «{}» отключена администратором этого чата. Включить: <code>/day_settings {} on</code>",
                        kind.title(),
                        kind.as_db()
                    ),
                );
                return Ok(());
            }
            PrepareRollOutcome::AlreadyRolled(rec) => {
                announce_already_rolled(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    reply_to,
                    kind,
                    &rec,
                    caller_user_id,
                )
                .await;
                return Ok(());
            }
            PrepareRollOutcome::InProgress => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    format!(
                        "🥁 Розыгрыш «{}» уже идет, подождите пару секунд!",
                        kind.title()
                    ),
                );
                return Ok(());
            }
            PrepareRollOutcome::PendingReveal {
                record,
                sticker_enabled,
                lease_token,
            } => {
                let _ = deliver_roll_announcement(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    kind,
                    record,
                    sticker_enabled,
                    &lease_token,
                    caller_user_id,
                )
                .await?;
                return Ok(());
            }
            PrepareRollOutcome::NotEnoughPlayers {
                have,
                need,
                pool_mode,
                active_days,
                caller_opted_out,
            } => {
                let mut text = match pool_mode {
                    DailyPoolMode::Reg => format!(
                        "Для розыгрыша «{}» нужно минимум {need} участника (сейчас в пуле: <b>{have}</b>).\n\
                         Нажмите кнопку ниже или /reg, чтобы присоединиться к игре.",
                        kind.title()
                    ),
                    DailyPoolMode::Active => format!(
                        "Для розыгрыша «{}» нужно минимум {need} активных участника за последние {active_days} дн. (сейчас: <b>{have}</b>).\n\
                         Можно также зарегистрироваться кнопкой ниже или через /reg.",
                        kind.title()
                    ),
                };
                if caller_opted_out {
                    text.push_str("\n\nℹ️ Вы ранее вышли из розыгрышей (/unreg). Вернуться можно кнопкой ниже.");
                }
                state.outbound.enqueue_ephemeral_markup_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    text,
                    daily_join_keyboard(),
                );
                return Ok(());
            }
            PrepareRollOutcome::Candidates {
                candidates,
                opposite_winner_id,
                ..
            } => (candidates, opposite_winner_id),
        };
        let (mut candidates, opposite_winner_id) = candidates;

        // Weighted shuffle with 3x penalty for today's opposite-title winner so dual-title combos
        // stay possible but 3x rarer, then verify at least MIN_PLAYERS living members in the chat.
        {
            let mut rng = rand::rng();
            weighted_shuffle_candidates(&mut candidates, opposite_winner_id, &mut rng);
        }

        let chosen_user = match select_verified_winner(bot, chat_id, &candidates).await {
            VerifiedWinnerOutcome::Selected(user) => user,
            VerifiedWinnerOutcome::InsufficientMembers => {
                state.outbound.enqueue_ephemeral_markup_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    format!(
                        "В чате осталось меньше {MIN_PLAYERS} действующих участников для «{}». Попросите участников нажать кнопку ниже или /reg.",
                        kind.title()
                    ),
                    daily_join_keyboard(),
                );
                return Ok(());
            }
            VerifiedWinnerOutcome::TransientCheckError => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    format!(
                        "Не удалось проверить состав участников «{}» из-за временной ошибки Telegram. Попробуйте запустить команду еще раз через пару секунд.",
                        kind.title()
                    ),
                );
                return Ok(());
            }
        };

        // Atomically commit under per-chat advisory lock (re-verifying eligibility & min pool).
        let committed = db_daily::commit_daily_roll(
            state.db.pool(),
            chat_id.0,
            kind,
            chosen_user.user_id,
            caller_user_id,
            now,
        )
        .await?;

        match committed {
            CommitRollOutcome::Disabled => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    format!("Игра «{}» отключена администратором чата.", kind.title()),
                );
                return Ok(());
            }
            CommitRollOutcome::AlreadyRolled(rec) => {
                announce_already_rolled(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    reply_to,
                    kind,
                    &rec,
                    caller_user_id,
                )
                .await;
                return Ok(());
            }
            CommitRollOutcome::RetryNeeded if attempt == 0 => {
                debug!(
                    chat_id = chat_id.0,
                    game_kind = kind.as_db(),
                    "daily roll pool changed between prepare and commit; retrying once"
                );
                continue;
            }
            CommitRollOutcome::RetryNeeded => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    "Состав участников изменился во время розыгрыша, попробуйте запустить команду еще раз.",
                );
                return Ok(());
            }
            CommitRollOutcome::InProgress => {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    format!(
                        "🥁 Розыгрыш «{}» уже идет, подождите пару секунд!",
                        kind.title()
                    ),
                );
                return Ok(());
            }
            CommitRollOutcome::PendingReveal {
                record,
                sticker_enabled,
                lease_token,
            }
            | CommitRollOutcome::Rolled {
                record,
                sticker_enabled,
                lease_token,
            } => {
                let _ = deliver_roll_announcement(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(reply_to),
                    kind,
                    record,
                    sticker_enabled,
                    &lease_token,
                    caller_user_id,
                )
                .await?;
                return Ok(());
            }
        }
    }

    Ok(())
}

enum VerifiedWinnerOutcome {
    Selected(crate::db::archive::UserRow),
    InsufficientMembers,
    TransientCheckError,
}

/// Fail-closed membership verification: probes up to `MAX_MEMBERSHIP_PROBES` shuffled candidates
/// within `MEMBERSHIP_PROBE_BUDGET`, requiring strictly `>= MIN_PLAYERS` (2) confirmed active
/// members before returning the first verified candidate. Transient Telegram errors and budget
/// exhaustion NEVER count as confirmed alive.
async fn select_verified_winner(
    bot: &AppBot,
    chat_id: ChatId,
    shuffled_candidates: &[crate::db::archive::UserRow],
) -> VerifiedWinnerOutcome {
    let deadline = Instant::now() + MEMBERSHIP_PROBE_BUDGET;
    let mut first_alive: Option<crate::db::archive::UserRow> = None;
    let mut verified_alive = 0usize;
    let mut saw_transient_or_budget = false;

    for cand in shuffled_candidates.iter().take(MAX_MEMBERSHIP_PROBES) {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            saw_transient_or_budget = true;
            break;
        }
        match tokio::time::timeout(
            rem,
            bot.get_chat_member(chat_id, UserId(cand.user_id as u64)),
        )
        .await
        {
            Ok(Ok(member)) => {
                let is_alive = !matches!(
                    member.kind,
                    ChatMemberKind::Left
                        | ChatMemberKind::Banned(_)
                        | ChatMemberKind::Restricted(teloxide::types::Restricted {
                            is_member: false,
                            ..
                        })
                );
                if is_alive {
                    verified_alive += 1;
                    if first_alive.is_none() {
                        first_alive = Some(cand.clone());
                    }
                    if verified_alive >= MIN_PLAYERS {
                        return VerifiedWinnerOutcome::Selected(
                            first_alive.expect("verified_alive >= MIN_PLAYERS implies first_alive"),
                        );
                    }
                } else {
                    debug!(
                        chat_id = chat_id.0,
                        user_id = cand.user_id,
                        "skipping departed user in daily game roll"
                    );
                }
            }
            Ok(Err(err)) if is_deterministic_missing_member_error(&err) => {
                debug!(
                    chat_id = chat_id.0,
                    user_id = cand.user_id,
                    "skipping missing user in daily game roll"
                );
            }
            Ok(Err(err)) => {
                saw_transient_or_budget = true;
                debug!(
                    chat_id = chat_id.0,
                    user_id = cand.user_id,
                    error = %err,
                    "transient getChatMember error during daily roll; not counting candidate as confirmed"
                );
            }
            Err(_) => {
                saw_transient_or_budget = true;
                debug!(
                    chat_id = chat_id.0,
                    "membership probe budget exhausted during daily roll"
                );
                break;
            }
        }
    }

    if saw_transient_or_budget || shuffled_candidates.len() > MAX_MEMBERSHIP_PROBES {
        VerifiedWinnerOutcome::TransientCheckError
    } else {
        VerifiedWinnerOutcome::InsufficientMembers
    }
}

fn is_deterministic_missing_member_error(err: &teloxide::RequestError) -> bool {
    match err {
        teloxide::RequestError::Api(ApiError::UserNotFound) => true,
        teloxide::RequestError::Api(other) => {
            let s = other.to_string().to_ascii_lowercase();
            s.contains("user not found")
                || s.contains("participant_id_invalid")
                || s.contains("user_id_invalid")
        }
        _ => false,
    }
}

fn is_fatal_chat_delivery_error(err: &AppError) -> bool {
    matches!(
        err,
        AppError::Telegram(teloxide::RequestError::Api(
            ApiError::BotKicked
                | ApiError::BotKickedFromSupergroup
                | ApiError::BotKickedFromChannel
                | ApiError::ChatNotFound
                | ApiError::GroupDeactivated
                | ApiError::NotEnoughRightsToPostMessages
        ))
    )
}

/// Запускает тихий авторозыгрыш из фонового планировщика без спама при нехватке игроков.
pub(crate) async fn run_scheduled_daily_roll(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    kind: DailyGameKind,
    now: chrono::DateTime<Utc>,
) -> AppResult<bool> {
    let lock_key = (chat_id.0, kind.as_db());
    if !state.daily_rolls_in_progress.insert(lock_key) {
        return Ok(false);
    }
    let _guard = ActiveRollGuard {
        set: std::sync::Arc::clone(&state.daily_rolls_in_progress),
        key: lock_key,
    };
    for attempt in 0..2 {
        let prepared =
            db_daily::prepare_daily_roll(state.db.pool(), chat_id.0, kind, None, now).await?;
        let candidates = match prepared {
            PrepareRollOutcome::Disabled
            | PrepareRollOutcome::AlreadyRolled(_)
            | PrepareRollOutcome::InProgress
            | PrepareRollOutcome::NotEnoughPlayers { .. } => return Ok(false),
            PrepareRollOutcome::PendingReveal {
                record,
                sticker_enabled,
                lease_token,
            } => {
                return deliver_roll_announcement(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    None,
                    kind,
                    record,
                    sticker_enabled,
                    &lease_token,
                    None,
                )
                .await;
            }
            PrepareRollOutcome::Candidates {
                candidates,
                opposite_winner_id,
                ..
            } => (candidates, opposite_winner_id),
        };
        let (mut candidates, opposite_winner_id) = candidates;
        {
            let mut rng = rand::rng();
            weighted_shuffle_candidates(&mut candidates, opposite_winner_id, &mut rng);
        }
        let VerifiedWinnerOutcome::Selected(chosen_user) =
            select_verified_winner(bot, chat_id, &candidates).await
        else {
            return Ok(false);
        };
        match db_daily::commit_daily_roll(
            state.db.pool(),
            chat_id.0,
            kind,
            chosen_user.user_id,
            None,
            now,
        )
        .await?
        {
            CommitRollOutcome::Disabled
            | CommitRollOutcome::AlreadyRolled(_)
            | CommitRollOutcome::InProgress => return Ok(false),
            CommitRollOutcome::RetryNeeded if attempt == 0 => continue,
            CommitRollOutcome::RetryNeeded => return Ok(false),
            CommitRollOutcome::PendingReveal {
                record,
                sticker_enabled,
                lease_token,
            }
            | CommitRollOutcome::Rolled {
                record,
                sticker_enabled,
                lease_token,
            } => {
                return deliver_roll_announcement(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    None,
                    kind,
                    record,
                    sticker_enabled,
                    &lease_token,
                    None,
                )
                .await;
            }
        }
    }
    Ok(false)
}

#[allow(clippy::too_many_arguments)]
async fn deliver_roll_announcement(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: Option<teloxide::types::MessageId>,
    kind: DailyGameKind,
    record: DailyRollRecord,
    sticker_enabled: bool,
    lease_token: &str,
    caller_user_id: Option<i64>,
) -> AppResult<bool> {
    // Render the 512x512 WebP badge sticker concurrently while suspense plays out (~4.5s).
    // Tracked in `state.tasks` with `AbortOnDrop` so cancellation never leaks background work.
    let mut badge_task = if sticker_enabled {
        Some(spawn_daily_badge_task(
            bot,
            state,
            kind,
            &record,
            record.is_combo,
        ))
    } else {
        None
    };

    let script = pick_suspense_script(kind);
    let step_delay = state.daily_suspense_delay;
    let mut interrupted_by_shutdown = false;
    let mut suspense_message: Option<Message> = None;

    for (idx, step) in script.steps.iter().enumerate() {
        if idx == 0 || suspense_message.is_none() {
            let reply = if idx == 0 { reply_to } else { None };
            match tokio::time::timeout(
                SEND_STEP_TIMEOUT,
                send_content_html(bot, state, chat_id, thread_id, reply, step),
            )
            .await
            {
                Ok(Ok(sent)) => suspense_message = Some(sent),
                Ok(Err(err)) => {
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(chat_id = chat_id.0, step = idx, error = %err, "daily game suspense step failed");
                    if is_fatal_chat_delivery_error(&err) {
                        if let Some(mut task) = badge_task {
                            task.abort();
                        }
                        let _ = db_daily::release_daily_roll_lease(
                            state.db.pool(),
                            chat_id.0,
                            kind,
                            record.roll_date,
                            lease_token,
                        )
                        .await;
                        return Ok(false);
                    }
                }
                Err(_) => {
                    warn!(
                        chat_id = chat_id.0,
                        step = idx,
                        "daily game suspense step timed out"
                    );
                }
            }
        } else if let Some(ref sent) = suspense_message {
            match tokio::time::timeout(
                SEND_STEP_TIMEOUT,
                bot.edit_message_text(chat_id, sent.id, *step)
                    .parse_mode(ParseMode::Html),
            )
            .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    if !matches!(
                        err,
                        teloxide::RequestError::Api(ApiError::MessageNotModified)
                    ) {
                        state.metrics.record_telegram_error(&err);
                        warn!(chat_id = chat_id.0, step = idx, error = %err, "daily game suspense edit failed");
                    }
                }
                Err(_) => {
                    warn!(
                        chat_id = chat_id.0,
                        step = idx,
                        "daily game suspense edit timed out"
                    );
                }
            }
        }
        if step_delay > Duration::ZERO {
            tokio::select! {
                () = tokio::time::sleep(step_delay) => {}
                () = state.shutdown.cancelled() => {
                    interrupted_by_shutdown = true;
                    break;
                }
            }
        }
    }

    // Fence and renew our exclusive reveal lease right before sending the final winner ping.
    // If our lease expired and another worker took over, abort without sending a duplicate ping.
    match db_daily::renew_daily_roll_lease(
        state.db.pool(),
        chat_id.0,
        kind,
        record.roll_date,
        lease_token,
    )
    .await
    {
        Ok(true) => {}
        Ok(false) => {
            if let Some(mut task) = badge_task {
                task.abort();
            }
            warn!(
                chat_id = chat_id.0,
                game_kind = kind.as_db(),
                "daily game reveal lease lost before final announcement; aborting to avoid duplicate ping"
            );
            return Ok(false);
        }
        Err(err) => {
            if let Some(mut task) = badge_task {
                task.abort();
            }
            state
                .metrics
                .record_handler_error(HandlerKind::OffloadedCommand, &err);
            warn!(chat_id = chat_id.0, error = %err, "failed to renew daily roll reveal lease; aborting reveal");
            return Ok(false);
        }
    }

    let reveal = format_final_reveal(
        kind,
        script,
        &record.winner,
        record.total_wins,
        record.streak_len,
        record.is_combo,
    );
    let pool_settings = db_daily::get_settings(state.db.pool(), chat_id.0)
        .await
        .unwrap_or_default();
    let reg_mode = pool_settings.pool_mode == DailyPoolMode::Reg;
    let reg_count = if reg_mode {
        db_daily::count_registered(state.db.pool(), chat_id.0)
            .await
            .unwrap_or(0)
    } else {
        0
    };
    let reveal_markup = if reg_mode {
        Some(daily_join_cta_keyboard(reg_count))
    } else {
        None
    };
    // Only confirmed Telegram API delivery marks `revealed = TRUE` and unlocks the badge sticker.
    let mut reveal_msg: Option<Message> = None;
    let reveal_owner_uid = (chat_id.0 < 0 && reply_to.is_some())
        .then(|| crate::bot::telegram::lookup_command_owner(state, chat_id, reply_to).unwrap_or(0));
    let reveal_edited = if let Some(ref sent) = suspense_message {
        let markup = match reveal_owner_uid {
            Some(owner_uid) => Some(crate::bot::telegram::append_delete_button(
                reveal_markup.clone().unwrap_or_default(),
                owner_uid,
                None,
            )),
            None => reveal_markup.clone(),
        };
        let mut edit = bot
            .edit_message_text(chat_id, sent.id, reveal.as_str())
            .parse_mode(ParseMode::Html)
            .link_preview_options(LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            });
        if let Some(markup) = markup {
            edit = edit.reply_markup(markup);
        }
        match tokio::time::timeout(SEND_STEP_TIMEOUT, edit).await {
            Ok(Ok(_)) | Ok(Err(teloxide::RequestError::Api(ApiError::MessageNotModified))) => {
                reveal_msg = Some(sent.clone());
                true
            }
            Ok(Err(err)) => {
                state.metrics.record_telegram_error(&err);
                warn!(chat_id = chat_id.0, error = %err, "daily game reveal edit failed; sending separately");
                false
            }
            Err(_) => {
                warn!(
                    chat_id = chat_id.0,
                    "daily game reveal edit timed out; sending separately"
                );
                false
            }
        }
    } else {
        false
    };
    if reveal_edited && let Some(ref sent) = suspense_message {
        if let Err(err) = crate::bot::telegram::schedule_content_message_cleanup(
            bot,
            state,
            chat_id,
            sent.id,
            reply_to,
            reply_to.or(Some(sent.id)),
        )
        .await
        {
            warn!(
                chat_id = chat_id.0,
                error_kind = err.kind_str(),
                "could not schedule daily game reveal cleanup"
            );
        }
    } else if !reveal_edited && suspense_message.is_some() {
        // Re-fence the 30s reveal lease before falling back to a separate send so
        // edit timeout + fallback + retry cannot exceed the original lease window.
        match db_daily::renew_daily_roll_lease(
            state.db.pool(),
            chat_id.0,
            kind,
            record.roll_date,
            lease_token,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                if let Some(mut task) = badge_task {
                    task.abort();
                }
                warn!(
                    chat_id = chat_id.0,
                    game_kind = kind.as_db(),
                    "daily game reveal lease lost before fallback send; aborting"
                );
                return Ok(false);
            }
            Err(err) => {
                if let Some(mut task) = badge_task {
                    task.abort();
                }
                state
                    .metrics
                    .record_handler_error(HandlerKind::OffloadedCommand, &err);
                warn!(chat_id = chat_id.0, error = %err, "failed to renew daily roll lease before fallback send");
                return Ok(false);
            }
        }
    }
    let reveal_delivered = reveal_edited
        || match tokio::time::timeout(
            SEND_STEP_TIMEOUT,
            send_content_html_with_optional_markup(
                bot,
                state,
                chat_id,
                thread_id,
                None,
                &reveal,
                reveal_markup.clone(),
            ),
        )
        .await
        {
            Ok(Ok(m)) => {
                reveal_msg = Some(m);
                true
            }
            Ok(Err(err)) => {
                state
                    .metrics
                    .record_handler_error(HandlerKind::OffloadedCommand, &err);
                if is_fatal_chat_delivery_error(&err) {
                    warn!(chat_id = chat_id.0, error = %err, "daily game reveal hit fatal chat error");
                    false
                } else {
                    warn!(chat_id = chat_id.0, error = %err, "daily game reveal send failed; retrying once directly");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    match tokio::time::timeout(
                        SEND_STEP_TIMEOUT,
                        send_content_html_with_optional_markup(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            None,
                            &reveal,
                            reveal_markup.clone(),
                        ),
                    )
                    .await
                    {
                        Ok(Ok(m)) => {
                            reveal_msg = Some(m);
                            true
                        }
                        Ok(Err(retry_err)) => {
                            state
                                .metrics
                                .record_handler_error(HandlerKind::OffloadedCommand, &retry_err);
                            warn!(chat_id = chat_id.0, error = %retry_err, "daily game reveal retry failed; releasing lease for PendingReveal recovery");
                            false
                        }
                        Err(_) => {
                            warn!(
                                chat_id = chat_id.0,
                                "daily game reveal retry timed out; releasing lease"
                            );
                            false
                        }
                    }
                }
            }
            Err(_) => {
                warn!(
                    chat_id = chat_id.0,
                    "daily game reveal timed out; releasing lease"
                );
                false
            }
        };

    if !reveal_delivered {
        if let Some(mut task) = badge_task {
            task.abort();
        }
        if let Err(err) = db_daily::release_daily_roll_lease(
            state.db.pool(),
            chat_id.0,
            kind,
            record.roll_date,
            lease_token,
        )
        .await
        {
            warn!(chat_id = chat_id.0, error = %err, "failed to release daily roll reveal lease");
        }
        return Ok(false);
    }
    crate::bot::mark_active_command_delivered(&state.metrics);

    let newly_completed_combo = match db_daily::mark_daily_roll_revealed(
        state.db.pool(),
        chat_id.0,
        kind,
        record.roll_date,
        lease_token,
    )
    .await
    {
        Ok(combo) => combo,
        Err(err) => {
            state
                .metrics
                .record_handler_error(HandlerKind::OffloadedCommand, &err);
            warn!(chat_id = chat_id.0, error = %err, "failed to mark daily roll as revealed");
            false
        }
    };

    // Lease safety and a fresh participation re-check right after the reveal is confirmed:
    // only offer the join invite while the caller is still unregistered. A DB error fails
    // closed (no invite, no public edit), so a stale lease never re-prompts a joined user.
    if reveal_delivered
        && reg_mode
        && !interrupted_by_shutdown
        && let Some(uid) = caller_user_id
        && matches!(
            db_daily::get_caller_participation(state.db.pool(), chat_id.0, uid).await,
            Ok(CallerParticipation::Unregistered)
        )
    {
        let needs_fallback =
            try_send_ephemeral_join_invite(bot, state, chat_id, thread_id, uid, kind).await;
        if needs_fallback && let Some(msg) = reveal_msg.as_ref() {
            let fresh_count = db_daily::count_registered(state.db.pool(), chat_id.0)
                .await
                .unwrap_or(reg_count);
            let markup = daily_join_cta_keyboard(fresh_count);
            let markup = match reveal_owner_uid {
                Some(owner_uid) => {
                    crate::bot::telegram::append_delete_button(markup, owner_uid, None)
                }
                None => markup,
            };
            let no_preview = LinkPreviewOptions {
                is_disabled: true,
                url: None,
                prefer_small_media: false,
                prefer_large_media: false,
                show_above_text: false,
            };
            let _ = tokio::time::timeout(
                SEND_STEP_TIMEOUT,
                bot.edit_message_text(
                    chat_id,
                    msg.id,
                    format!("{reveal}\n\n<i>Еще не в игре? Присоединиться можно кнопкой ниже.</i>"),
                )
                .parse_mode(ParseMode::Html)
                .link_preview_options(no_preview)
                .reply_markup(markup),
            )
            .await;
        }
    }

    if !reveal_edited
        && let Some(sent) = suspense_message
        && let Err(err) = schedule_chat_message_cleanup(bot, state, &sent).await
    {
        warn!(
            chat_id = chat_id.0,
            error_kind = err.kind_str(),
            "could not schedule daily game suspense cleanup"
        );
    }

    // When both games ran concurrently and finished with the same winner, start rendering the
    // dedicated combo badge immediately in parallel with waiting for the regular title sticker.
    let mut combo_badge_task =
        if newly_completed_combo && !record.is_combo && sticker_enabled && !interrupted_by_shutdown
        {
            Some(spawn_daily_badge_task(bot, state, kind, &record, true))
        } else {
            None
        };

    if interrupted_by_shutdown {
        if let Some(mut task) = badge_task {
            task.abort();
        }
        if let Some(mut task) = combo_badge_task {
            task.abort();
        }
        if newly_completed_combo && !record.is_combo {
            let combo_msg = format_combo_callout(&record.winner.safe_display_name());
            state
                .outbound
                .enqueue_html(bot, state, chat_id, thread_id, None, combo_msg);
        }
        return Ok(true);
    }

    if let Some(task) = badge_task.take()
        && let Some(render_res) = task
            .join_with_timeout(BADGE_WAIT_TIMEOUT, &state.shutdown)
            .await
    {
        match render_res {
            Ok(webp_bytes) => {
                if let Some((msg_id, file_id)) =
                    send_daily_badge_sticker(bot, state, chat_id, thread_id, webp_bytes).await
                {
                    replace_previous_badge_messages(bot, state, chat_id, kind, record.roll_date)
                        .await;
                    if let Err(err) = db_daily::record_roll_badge(
                        state.db.pool(),
                        chat_id.0,
                        kind,
                        record.roll_date,
                        false,
                        msg_id,
                        file_id.as_deref(),
                    )
                    .await
                    {
                        warn!(
                            chat_id = chat_id.0,
                            error = %err,
                            "failed to record daily game badge sticker"
                        );
                    }
                }
            }
            Err(err) => {
                warn!(chat_id = chat_id.0, error = %err, "failed to render daily game badge sticker");
            }
        }
    }

    if newly_completed_combo && !record.is_combo {
        let combo_msg = format_combo_callout(&record.winner.safe_display_name());
        match tokio::time::timeout(
            SEND_STEP_TIMEOUT,
            send_content_html(bot, state, chat_id, thread_id, None, &combo_msg),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(chat_id = chat_id.0, error = %err, "combo callout send_html failed; falling back to outbound queue");
                state
                    .outbound
                    .enqueue_html(bot, state, chat_id, thread_id, None, combo_msg);
            }
            Err(_) => {
                warn!(
                    chat_id = chat_id.0,
                    "combo callout send_html timed out; falling back to outbound queue"
                );
                state
                    .outbound
                    .enqueue_html(bot, state, chat_id, thread_id, None, combo_msg);
            }
        }

        if let Some(task) = combo_badge_task.take()
            && let Some(render_res) = task
                .join_with_timeout(BADGE_WAIT_TIMEOUT, &state.shutdown)
                .await
        {
            match render_res {
                Ok(webp_bytes) => {
                    if let Some((msg_id, file_id)) =
                        send_daily_badge_sticker(bot, state, chat_id, thread_id, webp_bytes).await
                    {
                        replace_previous_badge_messages(
                            bot,
                            state,
                            chat_id,
                            kind,
                            record.roll_date,
                        )
                        .await;
                        if let Err(err) = db_daily::record_roll_badge(
                            state.db.pool(),
                            chat_id.0,
                            kind,
                            record.roll_date,
                            true,
                            msg_id,
                            file_id.as_deref(),
                        )
                        .await
                        {
                            warn!(
                                chat_id = chat_id.0,
                                error = %err,
                                "failed to record daily game combo badge sticker"
                            );
                        }
                    }
                }
                Err(err) => {
                    warn!(chat_id = chat_id.0, error = %err, "failed to render daily game combo badge sticker");
                }
            }
        }
    }

    Ok(true)
}

const NORMAL_CANDIDATE_WEIGHT: u64 = 3;
const OPPOSITE_WINNER_WEIGHT: u64 = 1;

fn candidate_weight(user_id: i64, penalized_user_id: i64) -> u64 {
    if user_id == penalized_user_id {
        OPPOSITE_WINNER_WEIGHT
    } else {
        NORMAL_CANDIDATE_WEIGHT
    }
}

/// Weighted shuffle without replacement: today's winner of the opposite daily title gets
/// weight 1 vs 3 for everyone else (3x lower chance to win the second title on the same day).
fn weighted_shuffle_candidates<R: rand::Rng>(
    candidates: &mut Vec<UserRow>,
    penalized_user_id: Option<i64>,
    rng: &mut R,
) {
    let penalized = penalized_user_id.filter(|id| candidates.iter().any(|c| c.user_id == *id));
    let Some(penalized_user_id) = penalized else {
        candidates.shuffle(rng);
        return;
    };

    let mut remaining = std::mem::take(candidates);
    let mut ordered = Vec::with_capacity(remaining.len());

    while !remaining.is_empty() {
        let total_weight: u64 = remaining
            .iter()
            .map(|c| candidate_weight(c.user_id, penalized_user_id))
            .sum();
        let pick = rng.random_range(0..total_weight);

        let mut acc = 0u64;
        let mut idx = remaining.len() - 1;
        for (i, c) in remaining.iter().enumerate() {
            acc += candidate_weight(c.user_id, penalized_user_id);
            if pick < acc {
                idx = i;
                break;
            }
        }
        ordered.push(remaining.swap_remove(idx));
    }

    *candidates = ordered;
}

fn spawn_daily_badge_task(
    bot: &AppBot,
    state: &AppState,
    kind: DailyGameKind,
    record: &DailyRollRecord,
    is_combo: bool,
) -> AbortOnDrop<AppResult<Vec<u8>>> {
    let bot_bg = bot.clone();
    let state_bg = state.clone();
    let winner_id = record.winner.user_id;
    let winner_name = record.winner.safe_display_name();
    let date_label = format_date_ru(record.roll_date);
    let total_wins = record.total_wins;
    let streak_len = record.streak_len;
    AbortOnDrop::new(state.tasks.spawn(async move {
        let (avatar_rgba, twemoji_map) = tokio::join!(
            fetch_user_avatar(&bot_bg, &state_bg, winner_id),
            state_bg
                .assets
                .prefetch_twemojis_for_texts([winner_name.as_str()]),
        );
        let input = DailyBadgeInput {
            game_kind: kind,
            winner_user_id: winner_id,
            winner_name,
            avatar_rgba,
            date_label,
            total_wins,
            streak_len,
            is_combo,
            twemoji_map,
        };
        state_bg.renderer.render_daily_badge(input).await
    }))
}

/// Sends the winner badge sticker without scheduling 7-minute auto-cleanup (it lives until
/// replaced by the next day's draw) and returns `(message_id, file_id)` for retention.
async fn send_daily_badge_sticker(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    webp_bytes: Vec<u8>,
) -> Option<(i32, Option<String>)> {
    let started = Instant::now();
    let build = |tid: Option<ThreadId>, bytes: Vec<u8>| {
        let mut req = bot.send_sticker(
            chat_id,
            InputFile::memory(bytes).file_name("daily_badge.webp"),
        );
        if let Some(t) = tid {
            req = req.message_thread_id(t);
        }
        req
    };
    let res = match build(thread_id, webp_bytes.clone()).await {
        Ok(m) => Ok(m),
        Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
            state.metrics.record_telegram_error(&err);
            build(None, webp_bytes).await
        }
        Err(err) => Err(err),
    };
    state
        .metrics
        .record_telegram_send_duration_ms(started.elapsed().as_millis() as u64);
    match res {
        Ok(sent) => Some((sent.id.0, sent.sticker().map(|s| s.file.id.0.clone()))),
        Err(err) => {
            state.metrics.record_telegram_error(&err);
            warn!(chat_id = chat_id.0, error = %err, "failed to send daily game badge sticker");
            None
        }
    }
}

async fn replace_previous_badge_messages(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    kind: DailyGameKind,
    roll_date: NaiveDate,
) {
    let old_ids = match db_daily::take_previous_badge_message_ids(
        state.db.pool(),
        chat_id.0,
        kind,
        roll_date,
    )
    .await
    {
        Ok(ids) => ids,
        Err(err) => {
            warn!(
                chat_id = chat_id.0,
                game_kind = kind.as_db(),
                error = %err,
                "failed to take previous daily badge message ids"
            );
            return;
        }
    };
    for old_id in old_ids {
        if let Err(err) = bot
            .delete_message(chat_id, teloxide::types::MessageId(old_id))
            .await
        {
            tracing::debug!(
                chat_id = chat_id.0,
                message_id = old_id,
                error = %err,
                "failed deleting previous daily badge sticker"
            );
        }
    }
}

pub(super) async fn handle_reg_command(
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
            None,
            Some(msg.id),
            "Регистрация /reg работает только в групповых чатах.",
        );
        return Ok(());
    }
    let Some(user) = msg.from.as_ref().filter(|u| !u.is_bot) else {
        return Ok(());
    };
    if !acquire_command_cooldown(bot, state, msg, BotCommand::Reg).await? {
        return Ok(());
    }

    let outcome =
        db_daily::register_participant(state.db.pool(), chat_id.0, user.id.0 as i64).await?;
    let total = db_daily::count_registered(state.db.pool(), chat_id.0).await?;
    // `user_display_name` already replaces '@' with '＠' to prevent mention injection.
    let display = user_display_name(user);
    let name = escape_html(&display);
    let players_unit = plural_ru(total, "участник", "участника", "участников");
    let line = match outcome {
        RegisterOutcome::Registered => {
            format!("✅ <b>{name}</b> теперь в списке «Пидор дня» и «Человек дня»!")
        }
        RegisterOutcome::Rejoined => {
            format!("✅ <b>{name}</b> снова в игре «Пидор дня» и «Человек дня»!")
        }
        RegisterOutcome::AlreadyRegistered => {
            format!("ℹ️ <b>{name}</b> уже в списке участников.")
        }
    };
    let footer = format!("Всего в пуле: <b>{total}</b> {players_unit}.");
    state.outbound.enqueue_aggregated_notice(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        crate::bot::telegram::EventNotice::DailyReg,
        line,
        Some(footer),
        60,
        5,
        8,
        Some(5),
    );
    Ok(())
}

pub(super) async fn handle_unreg_command(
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
            None,
            Some(msg.id),
            "Команда /unreg работает только в групповых чатах.",
        );
        return Ok(());
    }
    let Some(user) = msg.from.as_ref().filter(|u| !u.is_bot) else {
        return Ok(());
    };
    if !acquire_command_cooldown(bot, state, msg, BotCommand::Unreg).await? {
        return Ok(());
    }

    let outcome =
        db_daily::unregister_participant(state.db.pool(), chat_id.0, user.id.0 as i64).await?;
    let display = user_display_name(user);
    let name = escape_html(&display);
    let total = db_daily::count_registered(state.db.pool(), chat_id.0).await?;
    let players_unit = plural_ru(total, "участник", "участника", "участников");
    let line = match outcome {
        UnregisterOutcome::Unregistered => format!(
            "👋 <b>{name}</b> больше не участвует в розыгрышах «Пидор дня» и «Человек дня» (история сохранена, вернуться: /reg)."
        ),
        UnregisterOutcome::AlreadyUnregistered => {
            format!("ℹ️ <b>{name}</b> уже вне списка розыгрышей в этом чате.")
        }
    };
    let footer = format!("Всего в пуле: <b>{total}</b> {players_unit}.");
    state.outbound.enqueue_aggregated_notice(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        crate::bot::telegram::EventNotice::DailyReg,
        line,
        Some(footer),
        60,
        5,
        8,
        Some(5),
    );
    Ok(())
}

pub(super) async fn handle_daily_stats_command(
    bot: &AppBot,
    state: &AppState,
    msg: &Message,
    cmd: BotCommand,
    kind: DailyGameKind,
    args: &str,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    if !is_group_chat(&msg.chat) {
        state.outbound.enqueue_html(
            bot,
            state,
            chat_id,
            None,
            Some(msg.id),
            format!(
                "Статистика {} работает только в групповых чатах.",
                kind.stats_command()
            ),
        );
        return Ok(());
    }
    if !acquire_command_cooldown(bot, state, msg, cmd).await? {
        return Ok(());
    }

    let period = args
        .split_whitespace()
        .next()
        .and_then(DailyStatsPeriod::from_cb)
        .unwrap_or(DailyStatsPeriod::Year);
    let chat_title = msg.chat.title().unwrap_or("Чат");
    let text = render_stats_text(state, chat_id.0, chat_title, kind, period).await?;
    let markup = build_stats_keyboard(chat_id.0, kind, period);
    state.outbound.enqueue_panel_markup_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        text,
        markup,
        "panel:day_stats",
    );
    Ok(())
}

fn is_daystats_panel_message(msg: &Message) -> bool {
    msg.reply_markup().is_some_and(|kb| {
        kb.inline_keyboard.iter().flatten().any(|btn| {
            matches!(
                &btn.kind,
                InlineKeyboardButtonKind::CallbackData(d) if d.starts_with("daystats:")
            )
        })
    })
}

pub(crate) async fn handle_daystats_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let data = q.data.as_deref().unwrap_or("");
    let parts: Vec<&str> = data.split(':').collect();
    if parts.len() != 4 || parts[0] != "daystats" {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let Ok(target_chat_id) = parts[1].parse::<i64>() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let Some(kind) = DailyGameKind::from_db(parts[2]) else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    let Some(period) = DailyStatsPeriod::from_cb(parts[3]) else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };

    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    // Fail-closed chat binding and panel-type verification.
    if msg.chat.id.0 != target_chat_id || !is_daystats_panel_message(msg) {
        let _ = bot
            .answer_callback_query(q.id.clone())
            .text("Эта кнопка не относится к этой панели статистики.")
            .show_alert(true)
            .await;
        return Ok(());
    }

    // Per-(panel, game, tab) debounce so rapid clicks on the same tab cannot flood PostgreSQL
    // while allowing instant switches between games or tabs.
    let now = Instant::now();
    let debounce_key = (msg.chat.id.0, msg.id.0, kind.as_db(), period.as_cb());
    if let Some(prev) = state.daystats_debounce.get(&debounce_key)
        && now.saturating_duration_since(prev) < DAYSTATS_DEBOUNCE
    {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    state.daystats_debounce.insert(debounce_key, now);

    let chat_title = msg.chat.title().unwrap_or("Чат");
    let text = match render_stats_text(state, target_chat_id, chat_title, kind, period).await {
        Ok(t) => t,
        Err(err) => {
            let _ = bot
                .answer_callback_query(q.id.clone())
                .text("Не удалось загрузить статистику, попробуйте позже.")
                .await;
            return Err(err);
        }
    };
    let markup = build_stats_keyboard(target_chat_id, kind, period);

    let no_preview = LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    };
    let edit_res = bot
        .edit_message_text(msg.chat.id, msg.id, text)
        .parse_mode(ParseMode::Html)
        .link_preview_options(no_preview)
        .reply_markup(markup)
        .await;
    if let Err(err) = edit_res {
        let msg_str = err.to_string();
        if !msg_str.contains("message is not modified") {
            state.metrics.record_telegram_error(&err);
            warn!(chat_id = target_chat_id, error = %err, "failed to edit daily stats message");
        }
    }
    let _ = bot.answer_callback_query(q.id.clone()).await;
    Ok(())
}

async fn render_stats_text(
    state: &AppState,
    chat_id: i64,
    chat_title: &str,
    kind: DailyGameKind,
    period: DailyStatsPeriod,
) -> AppResult<String> {
    if period == DailyStatsPeriod::Records {
        let summary = db_daily::get_records(state.db.pool(), chat_id, kind).await?;
        Ok(format_daily_records(kind, chat_title, &summary))
    } else {
        let stats = db_daily::get_stats(state.db.pool(), chat_id, kind, period, Utc::now()).await?;
        Ok(format_daily_stats(
            kind,
            chat_title,
            &stats.period_title,
            &stats.entries,
            stats.total_rolls,
            &stats.pool_label,
        ))
    }
}

fn daily_join_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("🙋 Участвовать", "dg:reg"),
        InlineKeyboardButton::callback("🚪 Выйти", "dg:unreg"),
    ]])
}

/// Single-button CTA with a live participant counter, pinned under reveals and "already rolled".
fn daily_join_cta_keyboard(count: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        format!("🙋 Участвовать · {count}"),
        "dg:reg",
    )]])
}

/// Two-button ephemeral invite shown only to the unregistered caller who triggered the roll.
/// Callback data carries the caller's user id so the handler can reject clicks from anyone else.
fn daily_ephemeral_invite_keyboard(caller_user_id: i64) -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("🙋 Участвовать", format!("dg:eph_reg:{caller_user_id}")),
        InlineKeyboardButton::callback("Скрыть", format!("dg:eph_hide:{caller_user_id}")),
    ]])
}

/// Sends a private (user-only) join invite. Returns `true` only when the ephemeral send came back
/// `Ok(None)` (ephemeral messages unavailable), meaning the caller needs the public-message hint.
async fn try_send_ephemeral_join_invite(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    caller_user_id: i64,
    kind: DailyGameKind,
) -> bool {
    let prompt_html = format!(
        "🎲 Вы запустили «{}», но сами пока не в списке участников.\n\
         Присоединиться одним тапом (это сообщение видите только вы):",
        kind.title()
    );
    match send_user_only_html(
        bot,
        state,
        chat_id,
        thread_id,
        caller_user_id as u64,
        &prompt_html,
        Some(daily_ephemeral_invite_keyboard(caller_user_id)),
    )
    .await
    {
        Ok(Some(_)) => false,
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Deletes an ephemeral message when the chat supports it. Only a `400` API rejection (for
/// example unsupported ephemeral messages or `BOT_NOT_ADMIN`) combined with a markup that
/// actually carries a `dg:eph_reg` / `dg:eph_hide` button falls back to a regular delete.
/// Timeouts, network errors and 5xx never fall back, so arbitrary messages are not deleted.
async fn delete_ephemeral_or_regular(bot: &AppBot, msg: &Message, user_id: i64) {
    let chat_id = msg.chat.id;
    let msg_id = msg.id;
    let has_eph_button = msg.reply_markup().is_some_and(|kb| {
        kb.inline_keyboard.iter().flatten().any(|btn| {
            matches!(
                &btn.kind,
                InlineKeyboardButtonKind::CallbackData(d)
                    if d.starts_with("dg:eph_reg") || d.starts_with("dg:eph_hide")
            )
        })
    });
    let res = bot
        .delete_ephemeral_message(
            chat_id,
            UserId(user_id as u64),
            EphemeralMessageId(msg_id.0),
        )
        .timeout(Duration::from_secs(5))
        .await;
    if let Err(err) = res
        && has_eph_button
        && matches!(err.request_error, teloxide::RequestError::Api(_))
    {
        let _ = bot.delete_message(chat_id, msg_id).await;
    }
}

/// "Already rolled" notice: plain ephemeral in Active mode; in Reg mode adds the CTA keyboard and,
/// for an unregistered caller whose invite could not be delivered, a fallback hint line.
#[allow(clippy::too_many_arguments)]
async fn announce_already_rolled(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    reply_to: teloxide::types::MessageId,
    kind: DailyGameKind,
    rec: &DailyRollRecord,
    caller_user_id: Option<i64>,
) {
    let mut text = format_already_rolled(
        kind,
        &rec.winner,
        rec.total_wins,
        rec.streak_len,
        rec.is_combo,
        rec.roll_date,
    );
    let settings = match db_daily::get_settings(state.db.pool(), chat_id.0).await {
        Ok(s) => s,
        Err(_) => {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                thread_id,
                Some(reply_to),
                text,
            );
            return;
        }
    };
    if settings.pool_mode != DailyPoolMode::Reg {
        state
            .outbound
            .enqueue_ephemeral_html(bot, state, chat_id, thread_id, Some(reply_to), text);
        return;
    }
    let count = db_daily::count_registered(state.db.pool(), chat_id.0)
        .await
        .unwrap_or(0);
    if let Some(uid) = caller_user_id
        && matches!(
            db_daily::get_caller_participation(state.db.pool(), chat_id.0, uid).await,
            Ok(CallerParticipation::Unregistered)
        )
    {
        let needs_fallback =
            try_send_ephemeral_join_invite(bot, state, chat_id, thread_id, uid, kind).await;
        if needs_fallback {
            text.push_str("\n\n<i>Еще не в игре? Присоединиться можно кнопкой ниже.</i>");
        }
    }
    state.outbound.enqueue_ephemeral_markup_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(reply_to),
        text,
        daily_join_cta_keyboard(count),
    );
}

/// Parsed `dg:eph_reg` / `dg:eph_hide` ephemeral invite action.
enum EphemeralInviteAction {
    Register,
    Hide,
}

/// Parses `dg:eph_reg` / `dg:eph_reg:{target_uid}` and `dg:eph_hide` /
/// `dg:eph_hide:{target_uid}` callback data into an action plus an optional target user id.
/// Returns `None` when the data is malformed (a suffix that is not `:{i64}`), so the caller
/// can reject the click safely without touching the DB or the message.
fn parse_ephemeral_invite_data(data: &str) -> Option<(EphemeralInviteAction, Option<i64>)> {
    let (action, rest) = if let Some(rest) = data.strip_prefix("dg:eph_reg") {
        (EphemeralInviteAction::Register, rest)
    } else {
        let rest = data.strip_prefix("dg:eph_hide")?;
        (EphemeralInviteAction::Hide, rest)
    };
    if rest.is_empty() {
        return Some((action, None));
    }
    let target = rest.strip_prefix(':')?.parse::<i64>().ok()?;
    Some((action, Some(target)))
}

pub(crate) async fn handle_daily_reg_callback(
    bot: &AppBot,
    state: &AppState,
    q: &CallbackQuery,
) -> AppResult<()> {
    let Some(msg) = q.regular_message() else {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    };
    if !is_group_chat(&msg.chat) || q.from.is_bot {
        let _ = bot.answer_callback_query(q.id.clone()).await;
        return Ok(());
    }
    let chat_id = msg.chat.id.0;
    let uid = q.from.id.0 as i64;
    let thread_id = msg.thread_id;
    // Ensure user row exists before registering into daily_game_participants.
    let _ = crate::db::archive::upsert_user(
        state.db.pool(),
        uid,
        q.from.username.as_deref(),
        &q.from.first_name,
        q.from.last_name.as_deref(),
        false,
    )
    .await;

    let mut revealed_badges: Vec<RevealedRollBadge> = Vec::new();
    let toast = match q.data.as_deref() {
        Some("dg:reg") => {
            let outcome = db_daily::register_participant(state.db.pool(), chat_id, uid).await?;
            let total = db_daily::count_registered(state.db.pool(), chat_id).await?;
            let unit = plural_ru(total, "участник", "участника", "участников");
            match outcome {
                RegisterOutcome::Registered | RegisterOutcome::Rejoined => {
                    let is_cta = msg.reply_markup().is_some_and(|kb| {
                        kb.inline_keyboard.len() == 1
                            && kb.inline_keyboard[0].len() == 1
                            && matches!(
                                &kb.inline_keyboard[0][0].kind,
                                InlineKeyboardButtonKind::CallbackData(d) if d == "dg:reg"
                            )
                    });
                    if is_cta {
                        let _ = bot
                            .edit_message_reply_markup(msg.chat.id, msg.id)
                            .reply_markup(daily_join_cta_keyboard(total))
                            .await;
                    }
                    format!("✅ Вы в списке участников (всего: {total} {unit})!")
                }
                RegisterOutcome::AlreadyRegistered => {
                    format!("ℹ️ Вы уже в списке (всего: {total} {unit}).")
                }
            }
        }
        Some(d) if d.starts_with("dg:eph_reg") || d.starts_with("dg:eph_hide") => {
            let (action, target) = match parse_ephemeral_invite_data(d) {
                Some(parsed) => parsed,
                None => {
                    let _ = bot
                        .answer_callback_query(q.id.clone())
                        .text("Это приглашение адресовано другому участнику.")
                        .show_alert(true)
                        .await;
                    return Ok(());
                }
            };
            if let Some(target) = target
                && target != uid
            {
                let _ = bot
                    .answer_callback_query(q.id.clone())
                    .text("Это приглашение адресовано другому участнику.")
                    .show_alert(true)
                    .await;
                return Ok(());
            }
            match action {
                EphemeralInviteAction::Register => {
                    db_daily::register_participant(state.db.pool(), chat_id, uid).await?;
                    let total = db_daily::count_registered(state.db.pool(), chat_id).await?;
                    let unit = plural_ru(total, "участник", "участника", "участников");
                    delete_ephemeral_or_regular(bot, msg, uid).await;
                    format!("✅ Вы в списке участников (всего: {total} {unit})!")
                }
                EphemeralInviteAction::Hide => {
                    delete_ephemeral_or_regular(bot, msg, uid).await;
                    let _ = bot.answer_callback_query(q.id.clone()).await;
                    return Ok(());
                }
            }
        }
        Some("dg:unreg") => match db_daily::unregister_participant(state.db.pool(), chat_id, uid)
            .await?
        {
            UnregisterOutcome::Unregistered => {
                "👋 Вы вышли из ежедневных розыгрышей в этом чате.".to_owned()
            }
            UnregisterOutcome::AlreadyUnregistered => "ℹ️ Вы уже вне списка розыгрышей.".to_owned(),
        },
        Some("dg:badges") => match daily_badges_today(state.db.pool(), chat_id).await {
            Ok(target_date) => {
                if !claim_badge_resend_cooldown(chat_id, target_date) {
                    "Бейджи дня уже отправлялись недавно, прокрутите чуть выше.".to_owned()
                } else {
                    match db_daily::list_date_revealed_badges(state.db.pool(), chat_id, target_date)
                        .await
                    {
                        Ok(badges) if badges.is_empty() => {
                            release_badge_resend_cooldown(chat_id, target_date);
                            "Сегодня бейджей еще не было.".to_owned()
                        }
                        Ok(badges) => {
                            revealed_badges = badges;
                            "Отправляю бейджи дня...".to_owned()
                        }
                        Err(err) => {
                            release_badge_resend_cooldown(chat_id, target_date);
                            warn!(chat_id, error = %err, "failed loading daily badges");
                            "Не удалось загрузить бейджи дня.".to_owned()
                        }
                    }
                }
            }
            Err(err) => {
                warn!(chat_id, error = %err, "failed resolving daily badges date");
                "Не удалось определить дату розыгрыша.".to_owned()
            }
        },
        Some(d) if d.starts_with("dg:badges:") => {
            let raw_date = &d["dg:badges:".len()..];
            let target_date = match NaiveDate::parse_from_str(raw_date, "%Y-%m-%d") {
                Ok(dt) => Ok(dt),
                Err(_) => daily_badges_today(state.db.pool(), chat_id).await,
            };
            match target_date {
                Ok(target_date) => {
                    if !claim_badge_resend_cooldown(chat_id, target_date) {
                        "Бейджи дня уже отправлялись недавно, прокрутите чуть выше.".to_owned()
                    } else {
                        match db_daily::list_date_revealed_badges(
                            state.db.pool(),
                            chat_id,
                            target_date,
                        )
                        .await
                        {
                            Ok(badges) if badges.is_empty() => {
                                release_badge_resend_cooldown(chat_id, target_date);
                                "Бейджей за эту дату еще не было.".to_owned()
                            }
                            Ok(badges) => {
                                revealed_badges = badges;
                                "Отправляю бейджи дня...".to_owned()
                            }
                            Err(err) => {
                                release_badge_resend_cooldown(chat_id, target_date);
                                warn!(chat_id, error = %err, "failed loading daily badges");
                                "Не удалось загрузить бейджи дня.".to_owned()
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(chat_id, error = %err, "failed resolving daily badges date");
                    "Не удалось определить дату розыгрыша.".to_owned()
                }
            }
        }
        _ => {
            let _ = bot.answer_callback_query(q.id.clone()).await;
            return Ok(());
        }
    };
    let _ = bot.answer_callback_query(q.id.clone()).text(toast).await;
    if !revealed_badges.is_empty() {
        resend_daily_badges_with_fallback(bot, state, ChatId(chat_id), thread_id, revealed_badges)
            .await;
    }
    Ok(())
}

fn badge_resend_cooldown_cache() -> &'static moka::sync::Cache<(i64, NaiveDate), ()> {
    static CACHE: std::sync::LazyLock<moka::sync::Cache<(i64, NaiveDate), ()>> =
        std::sync::LazyLock::new(|| {
            moka::sync::Cache::builder()
                .max_capacity(4_096)
                .time_to_live(Duration::from_secs(7 * 60))
                .build()
        });
    &CACHE
}

fn claim_badge_resend_cooldown(chat_id: i64, date: NaiveDate) -> bool {
    let mut claimed = false;
    badge_resend_cooldown_cache()
        .entry((chat_id, date))
        .and_compute_with(|existing| {
            if existing.is_some() {
                moka::ops::compute::Op::Nop
            } else {
                claimed = true;
                moka::ops::compute::Op::Put(())
            }
        });
    claimed
}

fn release_badge_resend_cooldown(chat_id: i64, date: NaiveDate) {
    badge_resend_cooldown_cache().invalidate(&(chat_id, date));
}

async fn daily_badges_today(pool: &sqlx::PgPool, chat_id: i64) -> AppResult<NaiveDate> {
    let settings = db_daily::get_settings(pool, chat_id).await?;
    sqlx::query_scalar::<_, NaiveDate>("SELECT ($1::timestamptz AT TIME ZONE $2)::date")
        .bind(Utc::now())
        .bind(settings.timezone.as_str())
        .fetch_one(pool)
        .await
        .map_err(Into::into)
}

/// Re-sends revealed badge stickers on demand with an on-the-fly re-render fallback for
/// expired/invalid stored file ids. Every re-sent copy is scheduled for 7-minute cleanup;
/// stored `badge_message_id` / `combo_badge_message_id` are never overwritten.
async fn resend_daily_badges_with_fallback(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: Option<ThreadId>,
    revealed_badges: Vec<RevealedRollBadge>,
) {
    let shared_combo_fid = revealed_badges
        .iter()
        .find_map(|x| x.combo_badge_file_id.clone());
    let mut sent_combo = false;
    for b in revealed_badges {
        // (is_combo, stored file_id); on a dual-title day both rolls may carry
        // `is_combo = true`, but the combo badge is delivered at most ONCE per day.
        let badges_to_send: Vec<(bool, Option<String>)> = {
            let mut v = vec![(false, b.badge_file_id.clone())];
            if b.record.is_combo && !sent_combo {
                v.push((
                    true,
                    b.combo_badge_file_id
                        .clone()
                        .or_else(|| shared_combo_fid.clone()),
                ));
            }
            v
        };

        for (is_combo, stored_fid) in badges_to_send {
            // 1. Prefer the stored Telegram file_id (with forum-thread fallback).
            let mut sent: Option<Message> = None;
            let mut rendered_fresh = false;
            if let Some(fid) = stored_fid.as_deref() {
                let build = |tid: Option<ThreadId>| {
                    let mut req = bot.send_sticker(
                        chat_id,
                        InputFile::file_id(teloxide::types::FileId(fid.to_owned())),
                    );
                    if let Some(t) = tid {
                        req = req.message_thread_id(t);
                    }
                    req
                };
                match build(thread_id).await {
                    Ok(m) => sent = Some(m),
                    Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
                        state.metrics.record_telegram_error(&err);
                        match build(None).await {
                            Ok(m) => sent = Some(m),
                            Err(retry_err) => {
                                state.metrics.record_telegram_error(&retry_err);
                                if !is_rerenderable_badge_api_error(&retry_err) {
                                    warn!(
                                        chat_id = chat_id.0,
                                        error = %retry_err,
                                        "failed re-sending daily badge sticker"
                                    );
                                    continue;
                                }
                                // API error (expired/invalid file_id) -> re-render below.
                            }
                        }
                    }
                    Err(err) => {
                        state.metrics.record_telegram_error(&err);
                        if !is_rerenderable_badge_api_error(&err) {
                            warn!(
                                chat_id = chat_id.0,
                                error = %err,
                                "failed re-sending daily badge sticker"
                            );
                            continue;
                        }
                    }
                }
            }

            // 2. No stored file_id, or it failed with an API error: re-render on the fly.
            if sent.is_none() {
                let render = spawn_daily_badge_task(bot, state, b.kind, &b.record, is_combo);
                let webp_bytes = match render
                    .join_with_timeout(BADGE_WAIT_TIMEOUT, &state.shutdown)
                    .await
                {
                    Some(Ok(bytes)) => bytes,
                    Some(Err(err)) => {
                        warn!(
                            chat_id = chat_id.0,
                            error = %err,
                            "failed to render daily badge sticker on the fly"
                        );
                        continue;
                    }
                    None => continue,
                };

                let build = |tid: Option<ThreadId>| {
                    let mut req = bot.send_sticker(
                        chat_id,
                        InputFile::memory(webp_bytes.clone()).file_name("daily_badge.webp"),
                    );
                    if let Some(t) = tid {
                        req = req.message_thread_id(t);
                    }
                    req
                };
                match build(thread_id).await {
                    Ok(m) => {
                        sent = Some(m);
                        rendered_fresh = true;
                    }
                    Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
                        state.metrics.record_telegram_error(&err);
                        match build(None).await {
                            Ok(m) => {
                                sent = Some(m);
                                rendered_fresh = true;
                            }
                            Err(retry_err) => {
                                state.metrics.record_telegram_error(&retry_err);
                                warn!(
                                    chat_id = chat_id.0,
                                    error = %retry_err,
                                    "failed to send re-rendered daily badge sticker"
                                );
                                continue;
                            }
                        }
                    }
                    Err(err) => {
                        state.metrics.record_telegram_error(&err);
                        warn!(
                            chat_id = chat_id.0,
                            error = %err,
                            "failed to send re-rendered daily badge sticker"
                        );
                        continue;
                    }
                }
            }

            let Some(sent) = sent else {
                continue;
            };

            // 3. Persist the fresh file_id from the re-render path (message ids untouched)
            //    and schedule 7-minute cleanup for this copy.
            if rendered_fresh
                && let Some(new_fid) = sent.sticker().map(|s| s.file.id.0.clone())
                && let Err(err) = db_daily::update_roll_badge_file_id(
                    state.db.pool(),
                    chat_id.0,
                    b.kind,
                    b.record.roll_date,
                    is_combo,
                    &new_fid,
                )
                .await
            {
                warn!(
                    chat_id = chat_id.0,
                    error = %err,
                    "failed to persist re-rendered daily badge file id"
                );
            }
            if is_combo {
                sent_combo = true;
            }
            let _ =
                schedule_content_message_cleanup(bot, state, chat_id, sent.id, None, Some(sent.id))
                    .await;
        }
    }
}

fn is_rerenderable_badge_api_error(err: &teloxide::RequestError) -> bool {
    match err {
        teloxide::RequestError::Api(
            ApiError::BotKicked
            | ApiError::BotKickedFromSupergroup
            | ApiError::BotKickedFromChannel
            | ApiError::BotBlocked
            | ApiError::ChatNotFound
            | ApiError::GroupDeactivated
            | ApiError::UserDeactivated,
        ) => false,
        teloxide::RequestError::Api(ApiError::Unknown(msg)) => {
            !msg.to_ascii_lowercase().contains("not enough rights")
        }
        teloxide::RequestError::Api(_) => true,
        _ => false,
    }
}

fn build_stats_keyboard(
    chat_id: i64,
    kind: DailyGameKind,
    active: DailyStatsPeriod,
) -> InlineKeyboardMarkup {
    let game_row = [DailyGameKind::Human, DailyGameKind::Pidor]
        .into_iter()
        .map(|g| {
            let label = if g == kind {
                format!("• {} {}", g.emoji(), g.title())
            } else {
                format!("{} {}", g.emoji(), g.title())
            };
            InlineKeyboardButton::callback(
                label,
                format!("daystats:{}:{}:{}", chat_id, g.as_db(), active.as_cb()),
            )
        })
        .collect::<Vec<_>>();
    let period_row = [
        DailyStatsPeriod::Month,
        DailyStatsPeriod::Year,
        DailyStatsPeriod::All,
        DailyStatsPeriod::Records,
    ]
    .into_iter()
    .map(|p| {
        let label = if p == active {
            format!("• {}", p.button_label())
        } else {
            p.button_label().to_owned()
        };
        InlineKeyboardButton::callback(
            label,
            format!("daystats:{}:{}:{}", chat_id, kind.as_db(), p.as_cb()),
        )
    })
    .collect::<Vec<_>>();
    let reg_row = vec![
        InlineKeyboardButton::callback("🙋 Участвовать", "dg:reg"),
        InlineKeyboardButton::callback("🚪 Выйти", "dg:unreg"),
    ];
    let badges_row = vec![InlineKeyboardButton::callback("🏅 Бейджи дня", "dg:badges")];
    InlineKeyboardMarkup::new(vec![game_row, period_row, reg_row, badges_row])
}

pub(super) async fn handle_day_settings_command(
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
            "Настройки /day_settings работают только в групповых чатах.",
        );
        return Ok(());
    }

    let trimmed = args.trim();
    if trimmed.is_empty() {
        if !acquire_command_cooldown(bot, state, msg, BotCommand::DaySettings).await? {
            return Ok(());
        }
        let settings = db_daily::get_settings(state.db.pool(), chat_id.0).await?;
        let registered = db_daily::count_registered(state.db.pool(), chat_id.0).await?;
        let (autodraw_enabled, autodraw_hour): (bool, i16) = sqlx::query_as(
            "SELECT daily_autodraw_enabled, daily_autodraw_hour FROM chats WHERE chat_id = $1",
        )
        .bind(chat_id.0)
        .fetch_optional(state.db.pool())
        .await?
        .unwrap_or((true, 12));
        let text = format_settings_summary(&settings, registered, autodraw_enabled, autodraw_hour);
        state
            .outbound
            .enqueue_ephemeral_html(bot, state, chat_id, thread_id, Some(msg.id), text);
        return Ok(());
    }

    if !is_message_from_chat_admin_cached(bot, state, msg).await {
        state.outbound.enqueue_ephemeral_html(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            "Менять настройки ежедневных игр могут только администраторы чата.",
        );
        return Ok(());
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let parse_toggle = |v: &str| match v.to_lowercase().as_str() {
        "on" | "1" | "true" | "вкл" | "да" => Some(true),
        "off" | "0" | "false" | "выкл" | "нет" => Some(false),
        _ => None,
    };

    match tokens.as_slice() {
        [sub, val] | [sub, val, _] if sub.eq_ignore_ascii_case("mode") => {
            let Some(mode) = DailyPoolMode::parse_arg(val) else {
                state.outbound.enqueue_ephemeral_html(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    "Укажите режим: <code>/day_settings mode reg</code> или <code>/day_settings mode active [дни]</code>.",
                );
                return Ok(());
            };
            let days = if let Some(raw_days) = tokens.get(2) {
                match raw_days.parse::<i32>() {
                    Ok(d) if (1..=365).contains(&d) => Some(d),
                    _ => {
                        state.outbound.enqueue_ephemeral_html(
                            bot,
                            state,
                            chat_id,
                            thread_id,
                            Some(msg.id),
                            "Количество дней для режима active должно быть от 1 до 365.",
                        );
                        return Ok(());
                    }
                }
            } else {
                None
            };
            let updated = db_daily::set_pool_mode(state.db.pool(), chat_id.0, mode, days).await?;
            let reply = match updated.pool_mode {
                DailyPoolMode::Reg => {
                    "✅ Режим пула: <b>регистрация (/reg)</b>. Участвуют зарегистрированные участники (присоединиться можно кнопкой «Участвовать» или /reg)."
                        .to_owned()
                }
                DailyPoolMode::Active => format!(
                    "✅ Режим пула: <b>активные за {} дн.</b> (участники, нажавшие /unreg, все равно исключаются).",
                    updated.active_days
                ),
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
        [sub, raw_tz] if sub.eq_ignore_ascii_case("tz") || sub.eq_ignore_ascii_case("timezone") => {
            let normalized = normalize_timezone_alias(raw_tz);
            match db_daily::set_timezone(state.db.pool(), chat_id.0, &normalized).await? {
                Some(updated) => {
                    let tz_label = format_timezone_label(&updated.timezone);
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        format!(
                            "✅ Часовой пояс розыгрышей установлен: <b>{}</b> (новые сутки начинаются в 00:00 по этому времени).",
                            escape_html(&tz_label)
                        ),
                    );
                }
                None => {
                    state.outbound.enqueue_ephemeral_html(
                        bot,
                        state,
                        chat_id,
                        thread_id,
                        Some(msg.id),
                        "Неизвестный часовой пояс. Примеры: <code>Europe/Moscow</code>, <code>Asia/Almaty</code>, <code>UTC</code>, <code>msk</code>, <code>UTC+3</code>.",
                    );
                }
            }
            return Ok(());
        }
        [sub, val] if sub.eq_ignore_ascii_case("sticker") => {
            if let Some(enabled) = parse_toggle(val) {
                db_daily::set_sticker_enabled(state.db.pool(), chat_id.0, enabled).await?;
                let reply = if enabled {
                    "✅ Фирменный стикер-бейдж победителя включен."
                } else {
                    "✅ Фирменный стикер-бейдж отключен (останется только текстовый розыгрыш)."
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
        [sub, val] if sub.eq_ignore_ascii_case("pidor") => {
            if let Some(enabled) = parse_toggle(val) {
                db_daily::set_game_enabled(
                    state.db.pool(),
                    chat_id.0,
                    DailyGameKind::Pidor,
                    enabled,
                )
                .await?;
                let reply = if enabled {
                    "✅ Игра «Пидор дня» (/pidor) включена."
                } else {
                    "✅ Игра «Пидор дня» (/pidor) отключена в этом чате."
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
        [sub, val] if sub.eq_ignore_ascii_case("human") => {
            if let Some(enabled) = parse_toggle(val) {
                db_daily::set_game_enabled(
                    state.db.pool(),
                    chat_id.0,
                    DailyGameKind::Human,
                    enabled,
                )
                .await?;
                let reply = if enabled {
                    "✅ Игра «Человек дня» (/human) включена."
                } else {
                    "✅ Игра «Человек дня» (/human) отключена в этом чате."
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
        [sub, val] | [sub, val, _] if sub.eq_ignore_ascii_case("autodraw") => {
            if let Some(enabled) = parse_toggle(val) {
                let hour = if let Some(raw_h) = tokens.get(2) {
                    match raw_h.parse::<i16>() {
                        Ok(h) if (0..=23).contains(&h) => Some(h),
                        _ => {
                            state.outbound.enqueue_ephemeral_html(
                                bot,
                                state,
                                chat_id,
                                thread_id,
                                Some(msg.id),
                                "Час авторозыгрыша должен быть от 0 до 23.",
                            );
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                sqlx::query(
                    "UPDATE chats
                     SET daily_autodraw_enabled = $2,
                         daily_autodraw_hour = COALESCE($3, daily_autodraw_hour)
                     WHERE chat_id = $1",
                )
                .bind(chat_id.0)
                .bind(enabled)
                .bind(hour)
                .execute(state.db.pool())
                .await?;
                let effective_hour: i16 =
                    sqlx::query_scalar("SELECT daily_autodraw_hour FROM chats WHERE chat_id = $1")
                        .bind(chat_id.0)
                        .fetch_optional(state.db.pool())
                        .await?
                        .unwrap_or(12);
                let reply = if enabled {
                    format!(
                        "✅ Авторозыгрыш включен (ежедневно в <b>{:02}:00</b> по времени чата).",
                        effective_hour
                    )
                } else {
                    "✅ Авторозыгрыш отключен (розыгрыши запускаются вручную).".to_owned()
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
        _ => {}
    }

    state.outbound.enqueue_ephemeral_html(
        bot,
        state,
        chat_id,
        thread_id,
        Some(msg.id),
        "Использование:\n\
         <code>/day_settings</code> текущие настройки\n\
         <code>/day_settings mode reg</code> пул по регистрации (/reg)\n\
         <code>/day_settings mode active [дни]</code> пул активных участников (1-365 дн.)\n\
         <code>/day_settings tz Europe/Moscow</code> часовой пояс суток\n\
         <code>/day_settings sticker on|off</code> стикер-бейдж победителя\n\
         <code>/day_settings pidor on|off</code> включить или выключить /pidor\n\
         <code>/day_settings human on|off</code> включить или выключить /human\n\
         <code>/day_settings autodraw on|off [час]</code> авторозыгрыш (0-23)",
    );
    Ok(())
}

fn format_settings_summary(
    settings: &DailyGameSettings,
    registered: i64,
    autodraw_enabled: bool,
    autodraw_hour: i16,
) -> String {
    let mode_text = match settings.pool_mode {
        DailyPoolMode::Reg => format!("по регистрации (/reg, участников: {registered})"),
        DailyPoolMode::Active => format!(
            "активные за {} дн. (+ /reg: {registered})",
            settings.active_days
        ),
    };
    let tz_label = format_timezone_label(&settings.timezone);
    let on_off = |b: bool| {
        if b {
            "включен"
        } else {
            "выключен"
        }
    };
    let on_off_f = |b: bool| {
        if b {
            "включена"
        } else {
            "выключена"
        }
    };
    let autodraw_text = if autodraw_enabled {
        format!("включен (в {:02}:00)", autodraw_hour)
    } else {
        "выключен".to_owned()
    };
    format!(
        "🎲 <b>Настройки ежедневных игр</b>\n\n\
         • Пул участников: <b>{mode_text}</b>\n\
         • Часовой пояс: <b>{}</b>\n\
         • Стикер-бейдж победителя: <b>{}</b>\n\
         • Авторозыгрыш: <b>{autodraw_text}</b>\n\
         • Игра «Пидор дня» (/pidor): <b>{}</b>\n\
         • Игра «Человек дня» (/human): <b>{}</b>\n\n\
         <b>Команды для администраторов:</b>\n\
         <code>/day_settings mode reg</code> или <code>mode active 30</code>\n\
         <code>/day_settings tz Europe/Moscow</code> (или <code>msk</code>, <code>UTC+3</code>)\n\
         <code>/day_settings sticker on|off</code>\n\
         <code>/day_settings autodraw on|off 12</code>\n\
         <code>/day_settings pidor on|off</code> · <code>human on|off</code>",
        escape_html(&tz_label),
        on_off(settings.sticker_enabled),
        on_off_f(settings.pidor_enabled),
        on_off_f(settings.human_enabled),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    fn mk_user(user_id: i64) -> UserRow {
        UserRow {
            user_id,
            username: None,
            first_name: format!("User{user_id}"),
            last_name: None,
            is_bot: false,
        }
    }

    #[test]
    fn weighted_shuffle_preserves_all_candidates_and_penalizes_opposite_winner() {
        let mut rng = StdRng::seed_from_u64(2026_1215);
        let penalized_id: i64 = 4;
        let ids: Vec<i64> = vec![1, 2, 3, 4];
        let runs = 3000u32;
        let mut penalized_first = 0u32;

        for _ in 0..runs {
            let mut candidates: Vec<UserRow> = ids.iter().map(|id| mk_user(*id)).collect();
            candidates.shuffle(&mut rng);
            weighted_shuffle_candidates(&mut candidates, Some(penalized_id), &mut rng);

            let mut got: Vec<i64> = candidates.iter().map(|c| c.user_id).collect();
            got.sort_unstable();
            assert_eq!(got, ids);

            if candidates.first().map(|c| c.user_id) == Some(penalized_id) {
                penalized_first += 1;
            }
        }

        // Expected share: 1 / (3 + 3 + 3 + 1) = 10% (vs 25% uniform).
        let share = penalized_first as f64 / runs as f64;
        assert!(
            (0.06..0.15).contains(&share),
            "penalized candidate share {share:.3} outside 0.06..0.15"
        );
    }

    #[test]
    fn weighted_shuffle_handles_none_and_single_candidate() {
        let mut rng = StdRng::seed_from_u64(7);

        let mut candidates = vec![mk_user(1), mk_user(2), mk_user(3)];
        weighted_shuffle_candidates(&mut candidates, None, &mut rng);
        let mut ids: Vec<i64> = candidates.iter().map(|c| c.user_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);

        weighted_shuffle_candidates(&mut candidates, Some(999), &mut rng);
        let mut ids: Vec<i64> = candidates.iter().map(|c| c.user_id).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3]);

        let mut single = vec![mk_user(5)];
        for penalized in [None, Some(5), Some(999)] {
            weighted_shuffle_candidates(&mut single, penalized, &mut rng);
            assert_eq!(single.len(), 1);
            assert_eq!(single[0].user_id, 5);
        }

        let mut empty: Vec<UserRow> = Vec::new();
        weighted_shuffle_candidates(&mut empty, Some(1), &mut rng);
        assert!(empty.is_empty());
    }
}
