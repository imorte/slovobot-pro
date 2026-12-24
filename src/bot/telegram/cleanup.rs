#[allow(unused_imports)]
use super::*;

pub async fn schedule_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
) -> AppResult<bool> {
    if ttl.is_zero() || message_id.0 <= 0 {
        return Ok(false);
    }
    upsert_message_cleanup(bot, state, chat_id, message_id, ttl, None, 1).await
}

pub async fn schedule_linked_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
    trigger_message_id: Option<MessageId>,
    group_root_id: Option<MessageId>,
) -> AppResult<bool> {
    if ttl.is_zero() || message_id.0 <= 0 {
        return Ok(false);
    }
    let trigger_id = trigger_message_id.filter(|id| id.0 > 0);
    let root_id = group_root_id.filter(|id| id.0 > 0).or(trigger_id);
    let scheduled = sqlx::query(
        "INSERT INTO bot_event_notice_deletions
             (chat_id, message_id, next_attempt_at, expires_at, trigger_message_id, group_root_id, trigger_delay_secs)
         VALUES ($1, $2, NOW() + make_interval(secs => $3), NOW() + INTERVAL '48 hours', $4, $5, $6)
         ON CONFLICT (chat_id, message_id) DO UPDATE SET
             next_attempt_at = EXCLUDED.next_attempt_at,
             expires_at = EXCLUDED.expires_at,
             trigger_message_id = COALESCE(EXCLUDED.trigger_message_id, bot_event_notice_deletions.trigger_message_id),
             group_root_id = COALESCE(EXCLUDED.group_root_id, bot_event_notice_deletions.group_root_id),
             trigger_delay_secs = EXCLUDED.trigger_delay_secs
         WHERE NOT bot_event_notice_deletions.deleting",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .bind(ttl.as_secs_f64())
    .bind(trigger_id.map(|m| m.0))
    .bind(root_id.map(|m| m.0))
    .bind(TRIGGER_CLEANUP_DELAY_SECS)
    .execute(state.db.pool())
    .await?
    .rows_affected()
        != 0;

    if scheduled {
        spawn_message_cleanup(bot, state, chat_id, message_id, ttl);
    }
    Ok(scheduled)
}

/// Schedules a content reply (and its trigger command +20s after deletion) for 7-minute cleanup
/// in group chats when auto-cleanup is enabled for the chat.
pub async fn schedule_content_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    trigger_message_id: Option<MessageId>,
    group_root_id: Option<MessageId>,
) -> AppResult<bool> {
    schedule_content_message_cleanup_with_ttl(
        bot,
        state,
        chat_id,
        message_id,
        trigger_message_id,
        group_root_id,
        std::time::Duration::from_secs(CONTENT_AUTO_CLEANUP_SECS),
    )
    .await
}

/// Schedules a content reply for cleanup with a custom TTL (respecting chat `auto_cleanup_secs == 0`).
pub async fn schedule_content_message_cleanup_with_ttl(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    trigger_message_id: Option<MessageId>,
    group_root_id: Option<MessageId>,
    ttl: std::time::Duration,
) -> AppResult<bool> {
    if chat_id.0 >= 0 || message_id.0 <= 0 {
        return Ok(false);
    }
    let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
    if seconds == 0 {
        return Ok(false);
    }
    schedule_linked_message_cleanup(
        bot,
        state,
        chat_id,
        message_id,
        ttl,
        trigger_message_id,
        group_root_id.or(trigger_message_id).or(Some(message_id)),
    )
    .await
}

pub async fn schedule_trigger_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    bot_msg_id: Option<MessageId>,
    trigger_msg_id: Option<MessageId>,
    ttl: std::time::Duration,
) -> AppResult<bool> {
    let Some(msg_id) = trigger_msg_id else {
        return Ok(false);
    };
    if chat_id.0 >= 0 || ttl.is_zero() || msg_id.0 <= 0 {
        return Ok(false);
    }
    if !state
        .chat_settings()
        .delete_trigger_commands(chat_id.0)
        .await?
    {
        return Ok(false);
    }
    let scheduled = upsert_message_cleanup(bot, state, chat_id, msg_id, ttl, None, 1).await?;
    if scheduled && let Some(bm) = bot_msg_id {
        state.outbound.paired_triggers.insert((chat_id, bm), msg_id);
    }
    Ok(scheduled)
}

pub fn interactive_panel_cleanup_ttl(auto_cleanup_secs: u64) -> std::time::Duration {
    if auto_cleanup_secs == 0 {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_secs(auto_cleanup_secs.max(INTERACTIVE_PANEL_MIN_CLEANUP_SECS))
    }
}

pub(crate) async fn schedule_interactive_panel_cleanup(
    bot: &AppBot,
    state: &AppState,
    message: &Message,
) -> AppResult<()> {
    if message.chat.is_group() || message.chat.is_supergroup() {
        let seconds = state
            .chat_settings()
            .auto_cleanup_secs(message.chat.id.0)
            .await?;
        schedule_message_cleanup(
            bot,
            state,
            message.chat.id,
            message.id,
            interactive_panel_cleanup_ttl(seconds),
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn refresh_interactive_panel_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
) -> AppResult<bool> {
    if chat_id.0 >= 0 {
        return Ok(true);
    }
    let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
    let ttl = interactive_panel_cleanup_ttl(seconds);
    if ttl.is_zero() {
        cancel_message_cleanup(state, chat_id, message_id).await
    } else {
        schedule_message_cleanup(bot, state, chat_id, message_id, ttl).await
    }
}

pub(crate) async fn cancel_message_cleanup(
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
) -> AppResult<bool> {
    if message_id.0 <= 0 {
        return Ok(false);
    }
    // Fast-path prefilter so ordinary replies/reactions on non-queued messages avoid recursive CTE.
    let maybe_queued: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM bot_event_notice_deletions
             WHERE chat_id = $1
               AND (message_id = $2 OR trigger_message_id = $2 OR group_root_id = $2)
         )",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .fetch_one(state.db.pool())
    .await?;

    if !maybe_queued {
        cancel_cleanup_timer(state, chat_id, message_id);
        if let Some((_, trigger_id)) = state
            .outbound
            .paired_triggers
            .remove(&(chat_id, message_id))
        {
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(trigger_id.0)
            .execute(state.db.pool())
            .await;
            cancel_cleanup_timer(state, chat_id, trigger_id);
        }
        return Ok(true);
    }

    // Mark in-flight (`deleting = TRUE`) rows as cancelled so they never arm trigger cleanup
    // after finishing, and delete all non-deleting rows in the same linked group atomically.
    let cancelled_ids: Vec<i32> = sqlx::query_scalar(
        "WITH RECURSIVE links AS (
             SELECT message_id, trigger_message_id, group_root_id
             FROM bot_event_notice_deletions
             WHERE chat_id = $1
               AND (message_id = $2 OR trigger_message_id = $2 OR group_root_id = $2)
           UNION
             SELECT d.message_id, d.trigger_message_id, d.group_root_id
             FROM bot_event_notice_deletions d
             JOIN links l
               ON d.group_root_id = l.group_root_id
               OR d.trigger_message_id = l.trigger_message_id
               OR d.trigger_message_id = l.message_id
               OR d.trigger_message_id = l.group_root_id
               OR d.message_id = l.trigger_message_id
               OR d.message_id = l.group_root_id
             WHERE d.chat_id = $1
         ),
         marked_inflight AS (
             UPDATE bot_event_notice_deletions d
             SET cancelled = TRUE
             FROM (SELECT DISTINCT message_id FROM links) v
             WHERE d.chat_id = $1
               AND d.message_id = v.message_id
               AND d.deleting
         )
         DELETE FROM bot_event_notice_deletions d
         USING (SELECT DISTINCT message_id FROM links) v
         WHERE d.chat_id = $1
           AND d.message_id = v.message_id
           AND NOT d.deleting
         RETURNING d.message_id",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .fetch_all(state.db.pool())
    .await?;

    let cancelled = if !cancelled_ids.is_empty() {
        true
    } else {
        !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM bot_event_notice_deletions
                 WHERE chat_id = $1 AND message_id = $2
             )",
        )
        .bind(chat_id.0)
        .bind(message_id.0)
        .fetch_one(state.db.pool())
        .await?
    };

    for mid in cancelled_ids {
        let mid = MessageId(mid);
        cancel_cleanup_timer(state, chat_id, mid);
        if let Some((_, trigger_id)) = state.outbound.paired_triggers.remove(&(chat_id, mid)) {
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(trigger_id.0)
            .execute(state.db.pool())
            .await;
            cancel_cleanup_timer(state, chat_id, trigger_id);
        }
    }
    if cancelled {
        state.metrics.record_cleanup_cancelled();
        cancel_cleanup_timer(state, chat_id, message_id);
        if let Some((_, trigger_id)) = state
            .outbound
            .paired_triggers
            .remove(&(chat_id, message_id))
        {
            let _ = sqlx::query(
                "DELETE FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2 AND NOT deleting",
            )
            .bind(chat_id.0)
            .bind(trigger_id.0)
            .execute(state.db.pool())
            .await;
            cancel_cleanup_timer(state, chat_id, trigger_id);
        }
    }
    Ok(cancelled)
}

pub(super) fn cancel_cleanup_timer(state: &AppState, chat_id: ChatId, message_id: MessageId) {
    if let Some((_, timer)) = state.outbound.cleanup_timers.remove(&(chat_id, message_id)) {
        timer.cancel();
    }
}

pub(crate) async fn refresh_notice_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    thread_id: i32,
    message_id: MessageId,
    kind: &str,
) -> AppResult<bool> {
    let thread_id = thread_id.max(1);
    let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
    let ttl = interactive_panel_cleanup_ttl(seconds);
    if !ttl.is_zero() {
        return upsert_message_cleanup(bot, state, chat_id, message_id, ttl, Some(kind), thread_id)
            .await;
    }

    // A chat can turn cleanup off while this panel still has an earlier deadline.
    let active = sqlx::query_scalar(
        "WITH active AS (
             SELECT 1 FROM bot_event_notices
             WHERE chat_id = $1 AND thread_id = $4 AND kind = $3 AND message_id = $2 FOR UPDATE
         ), cancelled AS (
             DELETE FROM bot_event_notice_deletions
             WHERE chat_id = $1 AND message_id = $2 AND NOT deleting AND EXISTS (SELECT 1 FROM active)
             RETURNING 1
         )
         SELECT EXISTS (SELECT 1 FROM active) AND (
             EXISTS (SELECT 1 FROM cancelled) OR NOT EXISTS (
                 SELECT 1 FROM bot_event_notice_deletions WHERE chat_id = $1 AND message_id = $2
             )
         )",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .bind(kind)
    .bind(thread_id)
    .fetch_one(state.db.pool())
    .await?;
    if active {
        cancel_cleanup_timer(state, chat_id, message_id);
    }
    Ok(active)
}

async fn upsert_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
    kind: Option<&str>,
    thread_id: i32,
) -> AppResult<bool> {
    let scheduled = sqlx::query(
        "WITH active AS (
             SELECT 1 FROM bot_event_notices
             WHERE chat_id = $1 AND thread_id = $5 AND kind = $4 AND message_id = $2 FOR UPDATE
         )
         INSERT INTO bot_event_notice_deletions (chat_id, message_id, next_attempt_at, expires_at)
         SELECT $1, $2, NOW() + make_interval(secs => $3), NOW() + INTERVAL '48 hours'
         WHERE $4::TEXT IS NULL OR EXISTS (SELECT 1 FROM active)
         ON CONFLICT (chat_id, message_id) DO UPDATE SET
             next_attempt_at = EXCLUDED.next_attempt_at, expires_at = EXCLUDED.expires_at
         WHERE NOT bot_event_notice_deletions.deleting",
    )
    .bind(chat_id.0)
    .bind(message_id.0)
    .bind(ttl.as_secs_f64())
    .bind(kind)
    .bind(thread_id.max(1))
    .execute(state.db.pool())
    .await?
    .rows_affected()
        != 0;

    if scheduled {
        spawn_message_cleanup(bot, state, chat_id, message_id, ttl);
    }
    Ok(scheduled)
}

pub(crate) fn spawn_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    chat_id: ChatId,
    message_id: MessageId,
    ttl: std::time::Duration,
) {
    let key = (chat_id, message_id);
    let timer = Arc::new(state.shutdown.child_token());
    if let Some(previous) = state
        .outbound
        .cleanup_timers
        .insert(key, Arc::clone(&timer))
    {
        previous.cancel();
    }
    let bot = bot.clone();
    let state = state.clone();
    state.tasks.clone().spawn(async move {
        tokio::select! {
            biased;
            () = timer.cancelled() => {}
            () = tokio::time::sleep(ttl) => {
                if let Err(err) = delete_due_event_notices_with_state(&bot, &state, Some(chat_id), Some(message_id)).await {
                    warn!(chat_id = chat_id.0, error_kind = err.kind_str(), "scheduled bot message cleanup failed");
                }
                state.outbound.paired_triggers.remove(&key);
            }
        }
        state.outbound.cleanup_timers.remove_if(&key, |_, current| Arc::ptr_eq(current, &timer));
    });
}

pub async fn schedule_chat_message_cleanup(
    bot: &AppBot,
    state: &AppState,
    message: &Message,
) -> AppResult<()> {
    if message.chat.is_group() || message.chat.is_supergroup() {
        let seconds = state
            .chat_settings()
            .auto_cleanup_secs(message.chat.id.0)
            .await?;
        schedule_message_cleanup(
            bot,
            state,
            message.chat.id,
            message.id,
            std::time::Duration::from_secs(seconds),
        )
        .await?;
    }
    Ok(())
}
