use std::sync::Arc;
use std::time::Duration;

use teloxide::payloads::EditMessageTextSetters;
use teloxide::prelude::*;
use teloxide::types::{
    ChatMemberKind, ChatMemberUpdated, LinkPreviewOptions, MessageId, ParseMode,
};
use tracing::{Instrument, info, warn};

use crate::bot::telegram::{chat_type_str, is_forum_chat, is_group_chat};
use crate::bot::{AppBot, AppState, modules};
use crate::db::archive;
use crate::db::nofuck;
use crate::error::AppResult;
use crate::observability::{HandlerKind, UpdateKind, record_span_error};

fn classify_bot_membership(kind: &ChatMemberKind) -> (&'static str, bool) {
    match kind {
        ChatMemberKind::Owner(_) | ChatMemberKind::Administrator(_) => ("administrator", true),
        ChatMemberKind::Member(_) => ("member", false),
        ChatMemberKind::Restricted(restricted) if restricted.is_member => ("restricted", false),
        ChatMemberKind::Restricted(_) | ChatMemberKind::Left => ("left", false),
        ChatMemberKind::Banned(_) => ("kicked", false),
    }
}

fn is_inactive_bot_status(status: &str) -> bool {
    matches!(status, "left" | "kicked")
}

fn invalidate_chat_caches(state: &AppState, chat_id: i64) {
    state.chat_settings().invalidate_chat(chat_id);
}

fn chat_pack_lock(state: &AppState, chat_id: i64) -> Arc<tokio::sync::Mutex<()>> {
    state.quotes().chat_pack_lock(chat_id)
}

#[derive(Clone)]
pub struct PendingBotMembership {
    seq: u64,
    update: ChatMemberUpdated,
    reload_nofuck: bool,
}

async fn persist_bot_membership(state: &AppState, pending: &PendingBotMembership) -> AppResult<()> {
    let chat = &pending.update.chat;
    let chat_id = chat.id.0;
    let (old_status, _) = classify_bot_membership(&pending.update.old_chat_member.kind);
    let (new_status, bot_is_admin) = classify_bot_membership(&pending.update.new_chat_member.kind);
    if is_inactive_bot_status(new_status) {
        invalidate_chat_caches(state, chat_id);
        state.active_nofuck.retain(|(id, _)| *id != chat_id);
    }
    let pool = state.db.pool();
    let updated = archive::update_bot_chat_membership(
        pool,
        chat_id,
        chat_type_str(chat),
        chat.title(),
        chat.username(),
        is_forum_chat(chat),
        new_status,
        bot_is_admin,
    )
    .await?;

    state.known_chats.invalidate(&chat_id);
    if updated && pending.reload_nofuck {
        for pair in nofuck::load_active_participants_for_chat(pool, chat_id).await? {
            state.active_nofuck.insert(pair);
        }
    }
    // `update_bot_chat_membership` returns `true` for every active/non-migrated chat (including
    // retries of the same inactive status) and `false` only for retired pre-migration `old_chat_id`s.
    if updated && is_inactive_bot_status(new_status) {
        let privacy = archive::get_chat_privacy(pool, chat_id).await?;
        if privacy.delete_archive_on_leave {
            let cleared = archive::redact_chat_texts(pool, chat_id).await?;
            info!(
                target: super::LOG_TARGET,
                chat_id,
                cleared,
                "redacted chat message archive on bot leave"
            );
        }
    }
    state
        .pending_bot_memberships
        .remove_if(&chat_id, |_, entry| entry.seq == pending.seq);
    if updated {
        info!(
            target: super::LOG_TARGET,
            chat_id,
            old_status, new_status, bot_is_admin, "bot chat membership updated"
        );
    }
    Ok(())
}

pub async fn handle_my_chat_member(
    bot: AppBot,
    update: ChatMemberUpdated,
    state: AppState,
) -> ResponseResult<()> {
    state.metrics.record_poll_ok();
    let seq = state.metrics.record_update(UpdateKind::MyChatMember);
    state.gif_cleanup.cancel_chat(update.chat.id);
    let span = super::update_span("my_chat_member", Some(&update.chat));
    process_my_chat_member(bot, update, state, seq)
        .instrument(span)
        .await
}

async fn process_my_chat_member(
    bot: AppBot,
    update: ChatMemberUpdated,
    state: AppState,
    seq: u64,
) -> ResponseResult<()> {
    let chat_id = update.chat.id.0;
    let member_user_id = update.new_chat_member.user.id.0 as i64;
    if member_user_id != state.bot_user_id {
        warn!(
            target: super::LOG_TARGET,
            chat_id,
            member_user_id,
            bot_user_id = state.bot_user_id,
            "ignoring membership update for a different user"
        );
        return Ok(());
    }
    let (old_status, old_is_admin) = classify_bot_membership(&update.old_chat_member.kind);
    let (new_status, new_bot_is_admin) = classify_bot_membership(&update.new_chat_member.kind);
    let inactive = is_inactive_bot_status(new_status);
    // Introduce the bot only when it genuinely joins a group (was absent, now present),
    // never on promotion/demotion of an already active bot.
    let welcome_target =
        (!inactive && is_inactive_bot_status(old_status) && is_group_chat(&update.chat))
            .then_some(update.chat.id);
    let promoted_in_group = welcome_target.is_none()
        && !inactive
        && !old_is_admin
        && new_bot_is_admin
        && is_group_chat(&update.chat);
    let reload_nofuck = !inactive
        && (is_inactive_bot_status(old_status)
            || state
                .pending_bot_memberships
                .get(&chat_id)
                .is_some_and(|pending| pending.reload_nofuck));
    let pending = PendingBotMembership {
        seq,
        update,
        reload_nofuck,
    };
    state.pending_bot_memberships.insert(chat_id, pending);
    let mut last_error = None;
    for delay in [Some(1), Some(2), Some(4), Some(8), None] {
        match retry_bot_membership_with_lock(&state, chat_id, Some(seq)).await {
            Ok(()) => {
                if let Some(welcome_chat) = welcome_target {
                    state
                        .metrics
                        .bot_group_joins_total
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let chat_modules = state
                        .chat_settings()
                        .chat_modules(welcome_chat.0)
                        .await
                        .unwrap_or_else(|_| modules::ChatModules::new_chat_defaults());
                    if let Err(err) =
                        modules::sync_chat_commands(&bot, &state, welcome_chat, chat_modules).await
                    {
                        warn!(chat_id = welcome_chat.0, error = %err, "failed syncing chat commands on join");
                    }
                    if state.cfg.messages.uses_default_group_welcome() {
                        let archive_texts = state
                            .chat_settings()
                            .archive_texts_enabled(welcome_chat.0)
                            .await
                            .unwrap_or(true);
                        let (text, markup) = modules::render_group_welcome(
                            welcome_chat.0,
                            new_bot_is_admin,
                            archive_texts,
                            &state.bot_username,
                            chat_modules,
                        );
                        state.outbound.enqueue_welcome_html(
                            &bot,
                            &state,
                            welcome_chat,
                            None,
                            None,
                            text,
                            markup,
                        );
                    } else {
                        state.outbound.enqueue_html(
                            &bot,
                            &state,
                            welcome_chat,
                            None,
                            None,
                            state.cfg.messages.group_welcome.as_str(),
                        );
                    }
                } else if promoted_in_group
                    && state.cfg.messages.uses_default_group_welcome()
                    && let Ok(Some(msg_id)) =
                        state.chat_settings().welcome_message_id(chat_id).await
                {
                    let chat_modules = state
                        .chat_settings()
                        .chat_modules(chat_id)
                        .await
                        .unwrap_or_else(|_| modules::ChatModules::new_chat_defaults());
                    let archive_texts = state
                        .chat_settings()
                        .archive_texts_enabled(chat_id)
                        .await
                        .unwrap_or(true);
                    let (text, markup) = modules::render_group_welcome(
                        chat_id,
                        true,
                        archive_texts,
                        &state.bot_username,
                        chat_modules,
                    );
                    let _ = bot
                        .edit_message_text(ChatId(chat_id), MessageId(msg_id), text)
                        .parse_mode(ParseMode::Html)
                        .link_preview_options(LinkPreviewOptions {
                            is_disabled: true,
                            url: None,
                            prefer_small_media: false,
                            prefer_large_media: false,
                            show_above_text: false,
                        })
                        .reply_markup(markup)
                        .await;
                }
                return Ok(());
            }
            Err(err) => {
                warn!(
                    target: super::LOG_TARGET,
                    error = %err,
                    chat_id,
                    "error updating bot chat membership"
                );
                last_error = Some(err);
            }
        }
        let Some(delay) = delay.filter(|_| inactive) else {
            break;
        };
        tokio::select! {
            _ = state.shutdown.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
        }
    }
    if let Some(err) = last_error {
        record_span_error(&err);
        state
            .metrics
            .record_handler_error(HandlerKind::MyChatMember, &err);
    }
    Ok(())
}

async fn membership_deadline(
    state: &AppState,
    attempt: impl std::future::Future<Output = AppResult<()>>,
) -> AppResult<()> {
    tokio::select! {
        _ = state.shutdown.cancelled() => Err(anyhow::anyhow!("membership update interrupted by shutdown").into()),
        result = tokio::time::timeout(Duration::from_secs(10), attempt) => result.map_err(anyhow::Error::from)?,
    }
}

pub(super) async fn retry_bot_membership_with_lock(
    state: &AppState,
    chat_id: i64,
    seq: Option<u64>,
) -> AppResult<()> {
    membership_deadline(state, async {
        let lock = chat_pack_lock(state, chat_id);
        let _guard = lock.lock().await;
        retry_bot_membership(state, chat_id, seq).await
    })
    .await
}

// The caller holds the chat lock while reading and persisting the pending entry.
async fn retry_bot_membership(state: &AppState, chat_id: i64, seq: Option<u64>) -> AppResult<()> {
    let pending = state
        .pending_bot_memberships
        .get(&chat_id)
        .filter(|pending| seq.is_none_or(|seq| pending.seq == seq))
        .map(|pending| pending.value().clone());
    if let Some(pending) = pending {
        persist_bot_membership(state, &pending).await?;
    }
    Ok(())
}

#[cfg(feature = "fun")]
fn remap_llm_daily_usage(state: &AppState, old_chat_id: i64, new_chat_id: i64) {
    let stale_dates: Vec<chrono::NaiveDate> = state
        .llm_daily_usage
        .iter()
        .filter(|(k, _)| k.0 == old_chat_id)
        .map(|(k, _)| k.1)
        .collect();
    for date in stale_dates {
        let old_key = (old_chat_id, date);
        let Some(count) = state.llm_daily_usage.remove(&old_key) else {
            continue;
        };
        state
            .llm_daily_usage
            .entry((new_chat_id, date))
            .and_compute_with(|entry| {
                let current = entry.map_or(0, |e| e.into_value());
                moka::ops::compute::Op::Put(current + count)
            });
    }
}

pub(crate) async fn handle_chat_migration(
    state: &AppState,
    old_chat_id: i64,
    new_chat_id: i64,
) -> AppResult<()> {
    if old_chat_id == new_chat_id {
        return Ok(());
    }
    state.gif_cleanup.cancel_chat(ChatId(old_chat_id));
    // Lock per-chat pack mutexes in deterministic order while migrating DB state
    let (id_a, id_b) = if old_chat_id < new_chat_id {
        (old_chat_id, new_chat_id)
    } else {
        (new_chat_id, old_chat_id)
    };
    let lock_a = chat_pack_lock(state, id_a);
    let lock_b = chat_pack_lock(state, id_b);
    let _ga = lock_a.lock().await;
    let _gb = lock_b.lock().await;

    membership_deadline(state, async {
        retry_bot_membership(state, old_chat_id, None).await?;
        retry_bot_membership(state, new_chat_id, None).await
    })
    .await?;
    let migrated = archive::migrate_chat_id(
        state.db.pool(),
        old_chat_id,
        new_chat_id,
        state.cfg.storage.gif_approval_score,
    )
    .await?;
    state.pending_bot_memberships.remove(&old_chat_id);
    if migrated {
        info!(
            target: super::LOG_TARGET,
            old_chat_id,
            new_chat_id, "migrated chat state after supergroup upgrade"
        );
    }

    // Evict/remap in-memory caches for both IDs so stale group metadata is never served
    for cid in [old_chat_id, new_chat_id] {
        invalidate_chat_caches(state, cid);
    }

    let remapped_users: Vec<i64> = state
        .active_nofuck
        .iter()
        .filter(|entry| entry.key().0 == old_chat_id)
        .map(|entry| entry.key().1)
        .collect();
    for uid in remapped_users {
        state.active_nofuck.remove(&(old_chat_id, uid));
        state.active_nofuck.insert((new_chat_id, uid));
    }
    #[cfg(feature = "fun")]
    remap_llm_daily_usage(state, old_chat_id, new_chat_id);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{classify_bot_membership, is_inactive_bot_status};
    use serde_json::json;
    use teloxide::types::ChatMemberKind;

    #[test]
    fn classifies_bot_membership() {
        let restricted = json!({
            "status": "restricted", "until_date": 0, "is_member": true,
            "can_send_messages": true, "can_send_audios": false,
            "can_send_documents": false, "can_send_photos": false,
            "can_send_videos": false, "can_send_video_notes": false,
            "can_send_voice_notes": false, "can_send_other_messages": false,
            "can_add_web_page_previews": false, "can_change_info": false,
            "can_invite_users": false, "can_pin_messages": false,
            "can_manage_topics": false, "can_send_polls": false
        });
        let mut restricted_non_member = restricted.clone();
        restricted_non_member["is_member"] = json!(false);
        let cases = [
            (
                json!({"status": "creator", "is_anonymous": false}),
                ("administrator", true),
                false,
            ),
            (
                json!({
                    "status": "administrator", "is_anonymous": false, "can_be_edited": true,
                    "can_manage_chat": true, "can_change_info": true, "can_delete_messages": true,
                    "can_manage_video_chats": false, "can_invite_users": true,
                    "can_restrict_members": true, "can_promote_members": false
                }),
                ("administrator", true),
                false,
            ),
            (json!({"status": "member"}), ("member", false), false),
            (restricted, ("restricted", false), false),
            (restricted_non_member, ("left", false), true),
            (json!({"status": "left"}), ("left", false), true),
            (
                json!({"status": "kicked", "until_date": 0}),
                ("kicked", false),
                true,
            ),
        ];
        for (payload, expected, inactive) in cases {
            let kind: ChatMemberKind = serde_json::from_value(payload).unwrap();
            let membership = classify_bot_membership(&kind);
            assert_eq!(membership, expected);
            assert_eq!(is_inactive_bot_status(membership.0), inactive);
        }
    }
}
