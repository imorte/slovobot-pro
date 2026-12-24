use std::sync::atomic::Ordering;
use std::time::Instant;

use chrono::{DateTime, Utc};
#[cfg(all(feature = "reputation", feature = "challenges"))]
use rand::RngExt;
use teloxide::prelude::*;
#[cfg(feature = "challenges")]
use teloxide::types::MessageEntityKind;
use teloxide::types::MessageReactionUpdated;
#[cfg(feature = "reputation")]
use teloxide::types::{Chat, CustomEmojiId, MessageId, ReactionType, ThreadId, User};
#[cfg(feature = "challenges")]
use tracing::info;
use tracing::{Instrument, Span, field, info_span, warn};

use crate::bot::commands::{deprecated_alias_redirect, parse_command};
use crate::bot::modules::{self, ChatModules, FeatureModule};
#[cfg(feature = "quotes")]
use crate::bot::quote_handler::enqueue_dm_forwarded_quote;
#[cfg(any(feature = "reputation", feature = "fun", feature = "challenges"))]
use crate::bot::telegram::EventNotice;
#[cfg(feature = "reputation")]
use crate::bot::telegram::{NoticeBlock, append_rating_context};
use crate::bot::telegram::{
    chat_type_str, extract_forward_json, extract_media_info, extract_profanity_skip_ranges,
    extract_quote_entities, extract_special_card, extract_sticker_meta_json, is_forum_chat,
    is_group_chat,
};
use crate::bot::{AppBot, AppState, ChatMeta, UserMeta};
use crate::db::archive::{self, EditedMessage, NewMessage};
#[cfg(feature = "fun")]
use crate::db::media_pool;
#[cfg(feature = "challenges")]
use crate::db::nofuck;
#[cfg(feature = "quotes")]
use crate::db::quotes;
#[cfg(feature = "reputation")]
use crate::db::rep;
use crate::db::stats::{self as db_stats, CounterIncrement};
#[cfg(all(feature = "reputation", feature = "challenges"))]
use crate::db::toxic;
use crate::error::AppResult;
use crate::features::profanity::analyze_profanity;
#[cfg(feature = "challenges")]
use crate::features::profanity::detect_profanity;
#[cfg(feature = "reputation")]
use crate::features::reputation::{
    RatingNotice, RatingVote, format_rep_rejection, match_rep_emoji, match_rep_trigger,
};
use crate::features::text::extract_text_stats;
#[cfg(feature = "challenges")]
use crate::features::text::{escape_html, format_ru_duration};
#[cfg(all(feature = "reputation", feature = "challenges"))]
use crate::features::toxic::format_passive_outcome;
#[cfg(feature = "challenges")]
use crate::features::toxic::is_toxic_reply_trigger;
use crate::observability::{HandlerKind, UpdateKind, record_span_error};
use crate::render::{QuoteEntity, QuoteSpecialCard};

use super::commands::dispatch_command;
#[cfg(feature = "challenges")]
use super::commands::handle_toxic_nomination;
use super::lifecycle::{handle_chat_migration, retry_bot_membership_with_lock};
use super::{get_cached_archive_texts, update_span, user_display_name};
#[cfg(feature = "reputation")]
use super::{get_cached_rating_enabled, get_cached_rep_triggers};

fn sanitize_special_card_for_archive(card: QuoteSpecialCard) -> Option<QuoteSpecialCard> {
    // Strip PII (phone numbers and exact GPS coordinates) before persisting to PostgreSQL.
    // Live `/q` replies still render directly from the incoming Telegram `Message`.
    match card {
        QuoteSpecialCard::Contact { .. } | QuoteSpecialCard::Location { .. } => None,
        other => Some(other),
    }
}

pub async fn handle_message(bot: AppBot, msg: Message, state: AppState) -> ResponseResult<()> {
    let received_at = Instant::now();
    state.metrics.record_poll_ok();
    state.metrics.record_update(UpdateKind::Message);
    let lag_secs = Utc::now()
        .signed_duration_since(msg.date)
        .num_seconds()
        .max(0) as u64;
    state.metrics.record_update_lag_secs(lag_secs);
    let span = update_span("message", Some(&msg.chat));
    async {
        if let Err(err) = process_message(&bot, &msg, &state, received_at).await {
            record_span_error(&err);
            state
                .metrics
                .record_handler_error(HandlerKind::Message, &err);
            warn!(
                target: super::LOG_TARGET,
                error = %err,
                chat_id = msg.chat.id.0,
                msg_id = msg.id.0,
                "error handling incoming message"
            );
        }
        Ok(())
    }
    .instrument(span)
    .await
}

pub async fn handle_edited_message(
    bot: AppBot,
    msg: Message,
    state: AppState,
) -> ResponseResult<()> {
    state.metrics.record_poll_ok();
    state.metrics.record_update(UpdateKind::EditedMessage);
    let span = update_span("edited_message", Some(&msg.chat));
    async {
        if let Err(err) = process_edited_message(&bot, &msg, &state).await {
            record_span_error(&err);
            state
                .metrics
                .record_handler_error(HandlerKind::EditedMessage, &err);
            warn!(
                target: super::LOG_TARGET,
                error = %err,
                chat_id = msg.chat.id.0,
                msg_id = msg.id.0,
                "error handling message edit"
            );
        }
        Ok(())
    }
    .instrument(span)
    .await
}

async fn process_message(
    bot: &AppBot,
    msg: &Message,
    state: &AppState,
    received_at: Instant,
) -> AppResult<()> {
    // 0. Handle Telegram group -> supergroup chat_id migration BEFORE ingesting the message!
    if let Some(new_chat_id) = msg.migrate_to_chat_id() {
        handle_chat_migration(state, msg.chat.id.0, new_chat_id.0).await?;
        return Ok(());
    }
    if let Some(old_chat_id) = msg.migrate_from_chat_id() {
        handle_chat_migration(state, old_chat_id.0, msg.chat.id.0).await?;
    }

    let chat_id = msg.chat.id;
    #[cfg(any(feature = "reputation", feature = "fun"))]
    let thread_id = msg.thread_id;
    let is_group = is_group_chat(&msg.chat);
    // Any user (including anonymous group admins) reply or quote to a bot message (or trigger command) preserves it.
    // Fast-path filter: skip DB round-trip for ordinary human-to-human replies that cannot be in the cleanup queue.
    if is_group
        && msg
            .from
            .as_ref()
            .is_none_or(|u| !u.is_bot || u.id.0 == crate::bot::telegram::GROUP_ANONYMOUS_BOT_ID)
        && let Some(replied) = msg.reply_to_message()
        && !(msg.is_topic_message && Some(replied.id.0) == msg.thread_id.map(|t| t.0.0))
        && (replied
            .from
            .as_ref()
            .is_some_and(|u| u.id.0 == state.bot_user_id as u64)
            || replied
                .text()
                .or_else(|| replied.caption())
                .is_some_and(|t| t.trim_start().starts_with('/')))
    {
        let _ = crate::bot::telegram::cancel_message_cleanup(state, chat_id, replied.id).await;
    }
    let text_opt = msg.text().or_else(|| msg.caption());
    let entities = extract_quote_entities(msg);

    let modules = ingest_message(msg, text_opt, &entities, None, state).await?;
    if is_group
        && state.synced_chat_commands.get(&chat_id.0) != Some(modules)
        && state.syncing_chat_commands.insert(chat_id.0)
    {
        struct SyncGuard {
            set: std::sync::Arc<dashmap::DashSet<i64>>,
            chat_id: i64,
        }

        impl Drop for SyncGuard {
            fn drop(&mut self) {
                self.set.remove(&self.chat_id);
            }
        }

        let guard = SyncGuard {
            set: std::sync::Arc::clone(&state.syncing_chat_commands),
            chat_id: chat_id.0,
        };
        let bot = bot.clone();
        let task_state = state.clone();
        state.command_tasks.spawn(async move {
            let _guard = guard;
            if let Err(err) = modules::sync_chat_commands(&bot, &task_state, chat_id, modules).await
            {
                warn!(
                    chat_id = chat_id.0,
                    error_kind = err.kind_str(),
                    "could not sync chat commands"
                );
            }
        });
    }

    #[cfg(feature = "challenges")]
    if modules.is_enabled(FeatureModule::Challenges)
        && let Some(text) = text_opt
    {
        check_nofuck_violation(bot, msg, text, &entities, state).await?;
        crate::bot::taboo::record_word_categories_and_taboo(bot, state, msg, text, false).await?;
    }

    // 3. DM forwarded messages -> debounced multi-bubble quote sticker!
    #[cfg(feature = "quotes")]
    if msg.chat.is_private() && msg.forward_origin().is_some() {
        return enqueue_dm_forwarded_quote(bot.clone(), state.clone(), msg).await;
    }

    // 4. Unified canonical command dispatch + 1-release soft deprecation hint for retired aliases
    if let Some(text) = text_opt {
        if let Some(cmd) = parse_command(text, &state.bot_username) {
            return dispatch_command(bot, state, msg, cmd.kind, &cmd.args, modules, received_at)
                .await;
        }
        if let Some((old_cmd, canonical_cmd)) = deprecated_alias_redirect(text, &state.bot_username)
        {
            state.outbound.enqueue_ephemeral_html(
                bot,
                state,
                chat_id,
                msg.thread_id,
                Some(msg.id),
                format!(
                    "Команда <code>{old_cmd}</code> переехала на <code>{canonical_cmd}</code>."
                ),
            );
            return Ok(());
        }
    }

    // 5. Group non-command reply triggers: media rating (+/-), toxic nomination, reputation, passive toxic RNG
    #[cfg(any(feature = "reputation", feature = "fun", feature = "challenges"))]
    if is_group
        && let (Some(actor), Some(replied), Some(text)) =
            (msg.from.as_ref(), msg.reply_to_message(), text_opt)
        && !actor.is_bot
    {
        // Ignore Telegram Forum's implicit topic-root pointer
        if msg.is_topic_message && Some(replied.id.0) == msg.thread_id.map(|t| t.0.0) {
            return Ok(());
        }

        // 5a. Rating a bot-sent GIF or sticker with "+" / "-"
        #[cfg(feature = "fun")]
        if modules.is_enabled(FeatureModule::Fun)
            && replied.from.as_ref().map(|u| u.id.0 as i64) == Some(state.bot_user_id)
        {
            let t = text.trim();
            let vote = match t {
                "+" | "👍" => Some(1i16),
                "-" | "👎" => Some(-1i16),
                _ => None,
            };
            if let Some(v) = vote
                && let Some(outcome) = media_pool::vote_on_sent_media(
                    state.db.pool(),
                    chat_id.0,
                    replied.id.0,
                    actor.id.0 as i64,
                    v,
                    state.cfg.storage.gif_approval_score,
                )
                .await?
            {
                let status_ru = media_rating_status(&outcome.pool_kind, &outcome.new_status);
                let kind = if outcome.pool_kind == "gif" {
                    EventNotice::GifVote
                } else {
                    EventNotice::StickerVote
                };
                state.outbound.enqueue_event_notice(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    Some(msg.id),
                    kind,
                    format!("{status_ru} (рейтинг: {})", outcome.score),
                );
                return Ok(());
            }
        }

        // 5b. Toxic plain-text trigger: reply "Токсик" / "Токсик."
        #[cfg(feature = "challenges")]
        if modules.is_enabled(FeatureModule::Challenges) && is_toxic_reply_trigger(text) {
            if let Some(target) = replied.from.as_ref() {
                if target.is_bot {
                    return Ok(());
                }
                return handle_toxic_nomination(bot, state, msg, actor, target).await;
            }
            return Ok(());
        }

        // 5c. Reputation reply triggers (+ / -, -10..10, custom words & emojis)
        #[cfg(feature = "reputation")]
        if modules.is_enabled(FeatureModule::Reputation)
            && let Some(target) = replied.from.as_ref()
            && !target.is_bot
            && target.id != actor.id
        {
            let triggers = get_cached_rep_triggers(state, chat_id.0).await?;
            if let Some((delta, matched_trigger)) =
                match_rep_trigger(text, &triggers, state.cfg.reputation.max_delta)
            {
                let outcome = rep::apply_reputation_change(
                    state.db.pool(),
                    chat_id.0,
                    actor.id.0 as i64,
                    target.id.0 as i64,
                    msg.id.0,
                    Some(replied.id.0),
                    delta,
                    &matched_trigger,
                    &state.cfg.reputation,
                    Utc::now(),
                )
                .await?;
                report_rating(
                    bot,
                    state,
                    RatingContext {
                        chat: &msg.chat,
                        thread_id,
                        reply_to: Some(msg.id),
                        rated_id: replied.id,
                        rated_text: replied.text().or_else(|| replied.caption()),
                    },
                    actor,
                    target,
                    outcome,
                )
                .await?;
            }
        }
    }

    Ok(())
}

pub async fn handle_message_reaction(
    bot: AppBot,
    reaction: MessageReactionUpdated,
    state: AppState,
) -> ResponseResult<()> {
    state.metrics.record_poll_ok();
    state.metrics.record_update(UpdateKind::MessageReaction);
    async {
        if let Err(err) = process_message_reaction(&bot, &reaction, &state).await {
            record_span_error(&err);
            state
                .metrics
                .record_handler_error(HandlerKind::MessageReaction, &err);
            warn!(
                chat_id = reaction.chat.id.0,
                msg_id = reaction.message_id.0,
                error_kind = err.kind_str(),
                "error handling message reaction"
            );
        }
        Ok(())
    }
    .instrument(update_span("message_reaction", Some(&reaction.chat)))
    .await
}

pub async fn handle_message_reaction_count(
    reaction: teloxide::types::MessageReactionCountUpdated,
    state: AppState,
) -> ResponseResult<()> {
    state.metrics.record_poll_ok();
    state.metrics.record_update(UpdateKind::MessageReaction);
    if is_group_chat(&reaction.chat) && reaction.reactions.iter().any(|r| r.total_count > 0) {
        let _ = crate::bot::telegram::cancel_message_cleanup(
            &state,
            reaction.chat.id,
            reaction.message_id,
        )
        .await;
    }
    #[cfg(feature = "fun")]
    match state.chat_settings().chat_modules(reaction.chat.id.0).await {
        Ok(modules) if modules.is_enabled(FeatureModule::Fun) => {
            state
                .gif_cleanup
                .keep(reaction.chat.id, reaction.message_id);
        }
        Ok(_) => {}
        Err(err) => {
            state
                .metrics
                .record_handler_error(HandlerKind::MessageReaction, &err);
            warn!(
                chat_id = reaction.chat.id.0,
                error_kind = err.kind_str(),
                "error handling reaction count"
            );
        }
    }
    #[cfg(not(feature = "fun"))]
    let _ = reaction;
    Ok(())
}

async fn process_message_reaction(
    bot: &AppBot,
    reaction: &MessageReactionUpdated,
    state: &AppState,
) -> AppResult<()> {
    if !is_group_chat(&reaction.chat) {
        return Ok(());
    }
    if reaction.user().is_none_or(|u| !u.is_bot) && !reaction.new_reaction.is_empty() {
        let _ = crate::bot::telegram::cancel_message_cleanup(
            state,
            reaction.chat.id,
            reaction.message_id,
        )
        .await;
    }

    #[cfg(any(feature = "fun", feature = "reputation"))]
    let modules = state
        .chat_settings()
        .chat_modules(reaction.chat.id.0)
        .await?;
    #[cfg(feature = "fun")]
    if modules.is_enabled(FeatureModule::Fun)
        && (!reaction.new_reaction.is_empty() || !reaction.old_reaction.is_empty())
    {
        state
            .gif_cleanup
            .keep(reaction.chat.id, reaction.message_id);
    }
    #[cfg(feature = "reputation")]
    if modules.is_enabled(FeatureModule::Reputation) {
        return apply_reaction_reputation(bot, reaction, state).await;
    }
    #[cfg(not(feature = "reputation"))]
    let _ = (bot, state);
    Ok(())
}

#[cfg(feature = "reputation")]
async fn resolve_custom_emoji_aliases(
    bot: &AppBot,
    state: &AppState,
    custom_ids: &[CustomEmojiId],
) -> Vec<String> {
    let mut resolved: Vec<String> = Vec::new();
    let mut missing: Vec<CustomEmojiId> = Vec::new();
    for id in custom_ids {
        if let Some(cached) = state.custom_emoji_aliases.get(&id.0) {
            if let Some(alias) = cached {
                resolved.push(alias);
            }
        } else if !missing.iter().any(|m| m.0 == id.0) {
            missing.push(id.clone());
        }
    }

    if !missing.is_empty() {
        for chunk in missing.chunks(200) {
            match bot.get_custom_emoji_stickers(chunk.to_vec()).await {
                Ok(stickers) => {
                    let mut returned = std::collections::HashMap::with_capacity(stickers.len());
                    for st in stickers {
                        if let Some(cid) = st.custom_emoji_id() {
                            let alias = st
                                .emoji
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            returned.insert(cid.0.clone(), alias);
                        }
                    }
                    for id in chunk {
                        let alias = returned.remove(&id.0).flatten();
                        state
                            .custom_emoji_aliases
                            .insert(id.0.clone(), alias.clone());
                        if let Some(a) = alias {
                            resolved.push(a);
                        }
                    }
                }
                Err(err) => {
                    state.metrics.record_telegram_error(&err);
                    warn!(
                        error = %err,
                        count = chunk.len(),
                        "failed resolving custom emoji stickers for reputation reaction"
                    );
                }
            }
        }
    }

    resolved
}

#[cfg(feature = "reputation")]
async fn apply_reaction_reputation(
    bot: &AppBot,
    reaction: &MessageReactionUpdated,
    state: &AppState,
) -> AppResult<()> {
    let Some(actor) = reaction.user().filter(|actor| !actor.is_bot) else {
        return Ok(());
    };
    let mut added_standard: Vec<&str> = Vec::new();
    let mut added_custom: Vec<CustomEmojiId> = Vec::new();
    for kind in &reaction.new_reaction {
        if reaction.old_reaction.contains(kind) {
            continue;
        }
        match kind {
            ReactionType::Emoji { emoji } => added_standard.push(emoji.as_str()),
            ReactionType::CustomEmoji { custom_emoji_id } => {
                added_custom.push(custom_emoji_id.clone());
            }
            _ => {}
        }
    }
    if added_standard.is_empty() && added_custom.is_empty() {
        return Ok(());
    }
    let chat_id = reaction.chat.id;
    let triggers = get_cached_rep_triggers(state, chat_id.0).await?;
    let matched = added_standard
        .into_iter()
        .find_map(|emoji| match_rep_emoji(emoji, &triggers));
    let matched = match matched {
        Some(m) => Some(m),
        None if !added_custom.is_empty()
            && (!triggers.pos_emojis.is_empty() || !triggers.neg_emojis.is_empty()) =>
        {
            let aliases = resolve_custom_emoji_aliases(bot, state, &added_custom).await;
            aliases
                .iter()
                .find_map(|alias| match_rep_emoji(alias, &triggers))
        }
        None => None,
    };
    let Some((delta, trigger)) = matched else {
        return Ok(());
    };
    let pool = state.db.pool();
    let Some(rated) = sqlx::query_as::<_, ReactionTarget>(
        "SELECT u.user_id, u.first_name, u.last_name, u.username, m.message_thread_id, m.text
         FROM messages m JOIN users u ON u.user_id = m.user_id
         WHERE m.chat_id = $1 AND m.message_id = $2 AND m.sender_chat_id IS NULL
         AND NOT m.migrated_history AND NOT u.is_bot AND u.user_id <> $3",
    )
    .bind(chat_id.0)
    .bind(reaction.message_id.0)
    .bind(actor.id.0 as i64)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(());
    };
    let target = User {
        id: UserId(rated.user_id as u64),
        first_name: rated.first_name,
        last_name: rated.last_name,
        username: rated.username,
        is_bot: false,
        language_code: None,
        is_premium: false,
        added_to_attachment_menu: false,
    };
    archive::upsert_user(
        pool,
        actor.id.0 as i64,
        actor.username.as_deref(),
        &actor.first_name,
        actor.last_name.as_deref(),
        false,
    )
    .await?;
    let outcome = rep::apply_reaction_reputation_change(
        pool,
        chat_id.0,
        actor.id.0 as i64,
        rated.user_id,
        reaction.message_id.0,
        delta,
        trigger,
        &state.cfg.reputation,
        Utc::now(),
    )
    .await?;
    if let Some(outcome) = outcome {
        report_rating(
            bot,
            state,
            RatingContext {
                chat: &reaction.chat,
                thread_id: rated.message_thread_id.map(|id| ThreadId(MessageId(id))),
                reply_to: None,
                rated_id: reaction.message_id,
                rated_text: rated.text.as_deref(),
            },
            actor,
            &target,
            outcome,
        )
        .await?;
    }
    Ok(())
}

#[cfg(feature = "reputation")]
#[derive(sqlx::FromRow)]
struct ReactionTarget {
    user_id: i64,
    first_name: String,
    last_name: Option<String>,
    username: Option<String>,
    message_thread_id: Option<i32>,
    text: Option<String>,
}

#[cfg(feature = "reputation")]
struct RatingContext<'a> {
    chat: &'a Chat,
    thread_id: Option<ThreadId>,
    // Reply-based rejections and passive toxic events reply to the voter's message;
    // reaction-based events stay standalone so they never ping the rated message author.
    reply_to: Option<MessageId>,
    rated_id: MessageId,
    rated_text: Option<&'a str>,
}

#[cfg(feature = "reputation")]
async fn report_rating(
    bot: &AppBot,
    state: &AppState,
    context: RatingContext<'_>,
    actor: &User,
    target: &User,
    outcome: rep::RepChangeOutcome,
) -> AppResult<()> {
    let applied = matches!(outcome, rep::RepChangeOutcome::Applied { .. });
    if applied {
        state
            .metrics
            .rep_changes_total
            .fetch_add(1, Ordering::Relaxed);
    }
    let chat_id = context.chat.id;
    let thread_id = context.thread_id;
    if get_cached_rating_enabled(state, chat_id.0).await? {
        // Reputation notices never ping either participant via @mentions or Telegram replies.
        let target_label = user_display_name(target);
        if let rep::RepChangeOutcome::Applied {
            giver_balance,
            target_balance,
            delta,
            self_cost,
            ..
        } = outcome
        {
            let mut context_html = String::new();
            append_rating_context(
                &mut context_html,
                context.chat,
                context.rated_id,
                context.rated_text,
            );
            state.outbound.enqueue_aggregated_notice(
                bot,
                state,
                chat_id,
                thread_id,
                context.reply_to,
                EventNotice::Reputation,
                NoticeBlock::Rating(RatingNotice {
                    rated_id: context.rated_id.0,
                    target: target_label,
                    target_balance,
                    votes: vec![RatingVote {
                        giver: user_display_name(actor),
                        giver_balance,
                        delta,
                        self_cost,
                    }],
                    context_html,
                }),
                None,
                15,
                3,
                8,
                None,
            );
        } else if let Some(text) = format_rep_rejection(&target_label, &outcome) {
            state.outbound.enqueue_event_notice(
                bot,
                state,
                chat_id,
                thread_id,
                context.reply_to,
                EventNotice::ReputationRejected,
                text,
            );
        }
    }
    #[cfg(feature = "challenges")]
    if matches!(outcome, rep::RepChangeOutcome::Applied { delta, .. } if delta < 0)
        && state
            .chat_settings()
            .chat_modules(chat_id.0)
            .await?
            .is_enabled(FeatureModule::Challenges)
    {
        apply_passive_toxic(bot, state, context, actor, target).await?;
    }
    Ok(())
}

#[cfg(all(feature = "reputation", feature = "challenges"))]
async fn apply_passive_toxic(
    bot: &AppBot,
    state: &AppState,
    context: RatingContext<'_>,
    actor: &User,
    target: &User,
) -> AppResult<()> {
    let chat_id = context.chat.id;
    let thread_id = context.thread_id;
    let target_id = target.id.0 as i64;
    let actor_id = actor.id.0 as i64;
    if let Some(cached_holder) = state.toxic_holders.get(&chat_id.0)
        && cached_holder != Some(target_id)
    {
        return Ok(());
    }

    let (roll_knockoff, roll_contagion) = {
        let mut rng = rand::rng();
        (
            rng.random_range(0u16..10_000),
            rng.random_range(0u16..10_000),
        )
    };

    // Roll RNG before hitting PostgreSQL on cache miss (skips ~89% of replies outright)
    let could_knockoff = roll_knockoff < state.cfg.toxic.knockoff_bps;
    let could_contagion = roll_contagion < state.cfg.toxic.contagion_bps;
    if !could_knockoff && !could_contagion {
        return Ok(());
    }

    let passive = toxic::try_passive_toxic_interaction(
        state.db.pool(),
        chat_id.0,
        actor_id,
        target_id,
        roll_knockoff,
        roll_contagion,
        &state.cfg.toxic,
        Utc::now(),
    )
    .await?;

    match &passive {
        toxic::PassiveToxicOutcome::KnockedOff { .. } => {
            state.toxic_holders.insert(chat_id.0, None);
            #[cfg(all(feature = "reputation", feature = "challenges"))]
            crate::bot::tag_votes::sync_toxic_member_tags(bot, state, chat_id.0, None).await;
        }
        toxic::PassiveToxicOutcome::Contagion { new_toxic_id, .. } => {
            state.toxic_holders.insert(chat_id.0, Some(*new_toxic_id));
            #[cfg(all(feature = "reputation", feature = "challenges"))]
            crate::bot::tag_votes::sync_toxic_member_tags(
                bot,
                state,
                chat_id.0,
                Some(*new_toxic_id),
            )
            .await;
        }
        toxic::PassiveToxicOutcome::None => {}
    }

    if let Some(text) = format_passive_outcome(
        &user_display_name(actor),
        &user_display_name(target),
        &passive,
        &state.cfg.toxic,
    ) {
        state
            .metrics
            .toxic_events_total
            .fetch_add(1, Ordering::Relaxed);
        state.outbound.enqueue_event_notice(
            bot,
            state,
            chat_id,
            thread_id,
            context.reply_to,
            EventNotice::Toxic,
            text,
        );
    }
    Ok(())
}

#[cfg(feature = "fun")]
fn media_rating_status(pool_kind: &str, status: &str) -> &'static str {
    match (pool_kind == "gif", status) {
        (true, "approved") => "Гифка одобрена ✅",
        (true, "banned") => "Гифка скрыта из пула 🚫",
        (true, _) => "Гифка оценена",
        (false, "approved") => "Стикер одобрен ✅",
        (false, "banned") => "Стикер скрыт из пула 🚫",
        (false, _) => "Стикер оценен",
    }
}

#[cfg(feature = "challenges")]
async fn check_nofuck_violation(
    bot: &AppBot,
    msg: &Message,
    text: &str,
    entities: &[QuoteEntity],
    state: &AppState,
) -> AppResult<()> {
    let chat_id = msg.chat.id;
    let thread_id = msg.thread_id;
    let Some(user) = msg.from.as_ref().filter(|user| !user.is_bot) else {
        return Ok(());
    };
    let uid = user.id.0 as i64;
    if !is_group_chat(&msg.chat) {
        return Ok(());
    }
    if !state.active_nofuck.contains(&(chat_id.0, uid))
        || msg.forward_origin().is_some()
        || is_slash_command(msg, text)
    {
        return Ok(());
    }
    let Some(rule_id) = detect_profanity(text, &extract_profanity_skip_ranges(text, entities))
    else {
        return Ok(());
    };

    let violation = nofuck::record_violation(
        state.db.pool(),
        chat_id.0,
        uid,
        msg.date,
        msg.edit_date().copied(),
        Utc::now(),
        Some(rule_id),
    )
    .await?;
    if let Some(violation) = violation {
        info!(
            chat_id = chat_id.0,
            user_id = uid,
            rule_id,
            "nofuck profanity violation detected"
        );
        state.metrics.record_profanity_rule(rule_id);
        state.active_nofuck.remove(&(chat_id.0, uid));
        state
            .metrics
            .nofuck_violations_total
            .fetch_add(1, Ordering::Relaxed);
        let label = user_display_name(user);
        let dur = format_ru_duration(violation.streak_secs);
        let record_note = if violation.is_new_record && violation.streak_secs >= 60 {
            "\nНовый личный рекорд! 🏆"
        } else {
            ""
        };
        let alert = format!(
            "{} нарушил условия вызова «Без мата» ⚡️\n\
                 Результат: {} без нецензурной лексики.{record_note}\n\n\
                 Рейтинги /nomat обновлены ✨",
            escape_html(&label),
            dur,
        );
        state.outbound.enqueue_event_notice(
            bot,
            state,
            chat_id,
            thread_id,
            Some(msg.id),
            EventNotice::NoFuck,
            alert,
        );
    }
    Ok(())
}

#[cfg(feature = "challenges")]
fn is_slash_command(msg: &Message, text: &str) -> bool {
    let trimmed = text.trim_start();
    if !trimmed.starts_with('/') {
        return false;
    }
    let offset = text[..text.len() - trimmed.len()].encode_utf16().count();
    parse_command(text, "").is_some()
        || msg
            .entities()
            .or_else(|| msg.caption_entities())
            .is_some_and(|entities| {
                entities.iter().any(|entity| {
                    entity.offset == offset && matches!(entity.kind, MessageEntityKind::BotCommand)
                })
            })
}

async fn process_edited_message(bot: &AppBot, msg: &Message, state: &AppState) -> AppResult<()> {
    let text_opt = msg.text().or_else(|| msg.caption());
    let entities = extract_quote_entities(msg);
    let edited_at = msg.edit_date().copied().unwrap_or_else(Utc::now);

    let modules = ingest_message(msg, text_opt, &entities, Some(edited_at), state).await?;
    #[cfg(feature = "challenges")]
    if modules.is_enabled(FeatureModule::Challenges)
        && let Some(text) = text_opt
    {
        check_nofuck_violation(bot, msg, text, &entities, state).await?;
        crate::bot::taboo::record_word_categories_and_taboo(bot, state, msg, text, true).await?;
    }
    #[cfg(not(feature = "challenges"))]
    let _ = (bot, modules);
    Ok(())
}

async fn ingest_message(
    msg: &Message,
    text: Option<&str>,
    entities: &[QuoteEntity],
    edited_at: Option<DateTime<Utc>>,
    state: &AppState,
) -> AppResult<ChatModules> {
    let started = Instant::now();
    let span = info_span!(
        "db.ingest",
        otel.kind = "client",
        db.system = "postgresql",
        db.operation = if edited_at.is_some() {
            "update"
        } else {
            "insert"
        },
        telegram.media_type = field::Empty,
        error.kind = field::Empty,
    );
    async {
        let result = persist_message(msg, text, entities, edited_at, state).await;
        state
            .metrics
            .record_db_ingest_duration_ms(started.elapsed().as_millis() as u64);
        if let Err(err) = &result {
            record_span_error(err);
        }
        result
    }
    .instrument(span)
    .await
}

async fn persist_message(
    msg: &Message,
    text: Option<&str>,
    entities: &[QuoteEntity],
    edited_at: Option<DateTime<Utc>>,
    state: &AppState,
) -> AppResult<ChatModules> {
    let (media_type, file_id, file_unique_id) = extract_media_info(msg);
    Span::current().record("telegram.media_type", media_type);
    let pool = state.db.pool();
    let chat_id = msg.chat.id.0;
    if state.pending_bot_memberships.contains_key(&chat_id) {
        retry_bot_membership_with_lock(state, chat_id, None).await?;
    }

    // Dirty-checked chat metadata upsert (skips steady-state redundant writes)
    let chat_meta = ChatMeta {
        chat_type: chat_type_str(&msg.chat),
        title: msg.chat.title().map(str::to_owned),
        username: msg.chat.username().map(str::to_owned),
        is_forum: is_forum_chat(&msg.chat),
    };
    let heal_inactive_bot_status = !msg
        .left_chat_member()
        .is_some_and(|user| user.id.0 as i64 == state.bot_user_id)
        && msg.migrate_to_chat_id().is_none();
    let chat_dirty = state
        .known_chats
        .get(&chat_id)
        .is_none_or(|prev| prev != chat_meta);
    if chat_dirty {
        let active_participants = archive::upsert_chat(
            pool,
            chat_id,
            chat_meta.chat_type,
            chat_meta.title.as_deref(),
            chat_meta.username.as_deref(),
            chat_meta.is_forum,
            heal_inactive_bot_status,
        )
        .await?;
        for user_id in active_participants {
            state.active_nofuck.insert((chat_id, user_id));
        }
    }
    if !heal_inactive_bot_status {
        state.known_chats.invalidate(&chat_id);
    } else if chat_dirty {
        state.known_chats.insert(chat_id, chat_meta);
    }

    let is_group = is_group_chat(&msg.chat);
    let modules = if is_group {
        state.chat_settings().chat_modules(chat_id).await?
    } else {
        ChatModules::all_compiled()
    };
    #[cfg(feature = "fun")]
    if modules.is_enabled(FeatureModule::Fun)
        && let Some(replied) = msg.reply_to_message()
    {
        state.gif_cleanup.keep(msg.chat.id, replied.id);
    }

    let mut sender_name_cache = None;
    if let Some(user) = msg.from.as_ref() {
        let uid = user.id.0 as i64;
        let user_meta = UserMeta {
            username: user.username.clone(),
            first_name: user.first_name.clone(),
            last_name: user.last_name.clone(),
            is_bot: user.is_bot,
        };
        let user_dirty = state
            .known_users
            .get(&uid)
            .is_none_or(|prev| prev != user_meta);
        if user_dirty {
            archive::upsert_user(
                pool,
                uid,
                user_meta.username.as_deref(),
                &user_meta.first_name,
                user_meta.last_name.as_deref(),
                user_meta.is_bot,
            )
            .await?;
            state.known_users.insert(uid, user_meta);
        }
        sender_name_cache = Some(user_display_name(user));
    } else if let Some(sc) = msg.sender_chat.as_ref() {
        sender_name_cache = sc.title().map(str::to_owned);
    }

    let should_archive_text = if is_group {
        (modules.is_enabled(FeatureModule::Quotes) || modules.is_enabled(FeatureModule::Stats))
            && get_cached_archive_texts(state, chat_id).await?
    } else {
        modules.is_enabled(FeatureModule::Quotes)
    };
    let archived_text = if should_archive_text { text } else { None };
    let entities_json = if !should_archive_text || entities.is_empty() {
        None
    } else {
        serde_json::to_value(entities).ok()
    };
    let forward_origin = extract_forward_json(msg);
    let special_payload = if should_archive_text {
        extract_special_card(msg)
            .and_then(sanitize_special_card_for_archive)
            .and_then(|c| serde_json::to_value(c).ok())
            .or_else(|| extract_sticker_meta_json(msg))
    } else {
        None
    };
    let media_group_id = msg.media_group_id().map(|g| g.0.as_str());

    let new_msg = NewMessage {
        chat_id,
        message_id: msg.id.0,
        message_thread_id: msg.thread_id.map(|t| t.0.0),
        user_id: msg.from.as_ref().map(|u| u.id.0 as i64),
        sender_chat_id: msg.sender_chat.as_ref().map(|c| c.id.0),
        sender_name_cache: sender_name_cache.as_deref(),
        reply_to_message_id: msg.reply_to_message().map(|r| r.id.0),
        forward_origin,
        text: archived_text,
        entities: entities_json,
        media_type,
        file_id: file_id.as_deref(),
        file_unique_id: file_unique_id.as_deref(),
        media_group_id,
        special_payload,
        is_topic_message: msg.is_topic_message,
        created_at: msg.date,
    };

    let non_bot_user_id = msg
        .from
        .as_ref()
        .filter(|u| !u.is_bot)
        .map(|u| u.id.0 as i64);
    // Word and activity statistics count only regular (non-forwarded) user messages in groups.
    let user_id_for_stats =
        if is_group && modules.is_enabled(FeatureModule::Stats) && msg.forward_origin().is_none() {
            non_bot_user_id
        } else {
            None
        };

    if let Some(edited_at) = edited_at {
        let edit = EditedMessage {
            message: new_msg,
            edited_at,
        };
        db_stats::apply_edited_message_and_analytics(
            pool,
            &edit,
            user_id_for_stats,
            state.cfg.analytics.min_word_len,
            state.cfg.storage.synchronous_commit,
        )
        .await?;
        return Ok(modules);
    }

    // Capture Forum topic names whenever topics are created or renamed
    if let Some(ftc) = msg.forum_topic_created() {
        let tid = msg.thread_id.map(|t| t.0.0).unwrap_or(msg.id.0);
        let _ = archive::upsert_forum_topic(pool, chat_id, tid, &ftc.name).await;
    } else if let Some(fte) = msg.forum_topic_edited()
        && let Some(name) = fte.name.as_deref()
        && let Some(tid) = msg.thread_id.map(|t| t.0.0)
    {
        let _ = archive::upsert_forum_topic(pool, chat_id, tid, name).await;
    }

    // Prepare analytics for non-bot users in regular group messages
    let (tokens, inc) = if user_id_for_stats.is_some() {
        let (tokens, word_count, char_count, emoji_count, is_command) =
            extract_text_stats(text, state.cfg.analytics.min_word_len);
        let (swear_count, swear_tracked_words) = if !is_command && let Some(raw_text) = text {
            let skip = extract_profanity_skip_ranges(raw_text, entities);
            let analysis = analyze_profanity(raw_text, &skip);
            let sc = i64::from(analysis.count);
            if sc > 0 {
                state.metrics.record_profanity_words(sc as u64);
            }
            (sc, word_count.max(sc))
        } else {
            (0, 0)
        };
        let inc = CounterIncrement {
            word_count,
            char_count,
            emoji_count,
            is_command,
            media_type: media_type.to_owned(),
            is_reply: msg.reply_to_message().is_some(),
            is_forward: false,
            swear_count,
            swear_tracked_words,
        };
        (tokens, inc)
    } else {
        (
            std::collections::BTreeMap::new(),
            CounterIncrement::default(),
        )
    };

    // Edits have already returned through apply_edited_message_and_analytics.
    let synchronous_commit = state.cfg.storage.synchronous_commit
        && !(inc.is_command || text.is_some_and(|t| t.trim_start().starts_with('/')));
    let inserted = db_stats::ingest_message_and_analytics(
        pool,
        &new_msg,
        user_id_for_stats,
        &inc,
        &tokens,
        synchronous_commit,
    )
    .await?;

    if inserted {
        state
            .metrics
            .messages_archived_total
            .fetch_add(1, Ordering::Relaxed);

        #[cfg(feature = "fun")]
        if is_group
            && modules.is_enabled(FeatureModule::Fun)
            && let Some(uid) = non_bot_user_id
        {
            if let Some(anim) = msg.animation() {
                let _ = media_pool::index_media(
                    pool,
                    "gif",
                    &anim.file.unique_id.0,
                    &anim.file.id.0,
                    chat_id,
                    Some(uid),
                )
                .await;
            } else if let Some(st) = msg.sticker() {
                let _ = media_pool::index_media(
                    pool,
                    "sticker",
                    &st.file.unique_id.0,
                    &st.file.id.0,
                    chat_id,
                    Some(uid),
                )
                .await;
            }
        }

        #[cfg(feature = "quotes")]
        if is_group
            && modules.is_enabled(FeatureModule::Quotes)
            && non_bot_user_id.is_some()
            && let Some(st) = msg.sticker()
        {
            let _ = quotes::record_sticker_usage(
                pool,
                chat_id,
                &st.file.unique_id.0,
                &st.file.id.0,
                st.set_name.as_deref(),
                st.emoji.as_deref(),
                st.is_animated(),
                st.is_video(),
            )
            .await;
        }
    }

    Ok(modules)
}

#[cfg(feature = "fun")]
#[cfg(test)]
mod tests {
    use super::media_rating_status;

    #[test]
    fn media_rating_uses_the_gender_of_the_media() {
        for (pool_kind, status, expected) in [
            ("gif", "approved", "Гифка одобрена ✅"),
            ("gif", "banned", "Гифка скрыта из пула 🚫"),
            ("gif", "pending", "Гифка оценена"),
            ("sticker", "approved", "Стикер одобрен ✅"),
            ("sticker", "banned", "Стикер скрыт из пула 🚫"),
            ("sticker", "pending", "Стикер оценен"),
        ] {
            assert_eq!(media_rating_status(pool_kind, status), expected);
        }
    }
}
