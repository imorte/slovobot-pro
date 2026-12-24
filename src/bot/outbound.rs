use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use futures_util::FutureExt;
use teloxide::payloads::{SendAnimationSetters, SendMessageSetters, SendStickerSetters};
use teloxide::prelude::*;
use teloxide::types::{
    ChatId, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, LinkPreviewOptions, MessageId,
    ParseMode, ReplyParameters, ThreadId,
};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{Instrument, debug, error, info_span, warn};

use crate::bot::telegram::{
    CollapseThresholds, EventNotice, MAX_TELEGRAM_HTML_UTF16, NoticeBlock, append_delete_button,
    format_telegram_html_chunks_with_thresholds, interactive_panel_cleanup_ttl,
    is_thread_not_found, lookup_command_owner, record_bot_message_owner,
    record_bot_message_trigger, record_bot_reply_group, replace_slot_message,
    schedule_content_message_cleanup, schedule_linked_message_cleanup, send_content_html_chunks,
    send_ephemeral_html_chunks, send_event_notice, send_html, send_html_with_collapse_title,
    send_or_edit_aggregated_notice, split_telegram_html,
};
use crate::bot::{AppBot, AppState};
use crate::db::media_pool;
use crate::error::AppError;
use crate::observability::{HandlerKind, Metrics, OutboundDropReason};

const PER_CHAT_QUEUE_CAP: usize = 32;
const MAX_GLOBAL_QUEUED: usize = 2048;
const GLOBAL_SEND_CONCURRENCY: usize = 32;

pub const DEFAULT_INTERACTIVE_TTL: Duration = Duration::from_secs(30);
pub const DEFAULT_BACKGROUND_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OutboundPriority {
    Background = 0,
    Interactive = 1,
}

#[derive(Clone, Debug)]
pub enum OutboundJob {
    Html {
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: String,
        collapse: Option<(Option<String>, CollapseThresholds)>,
        ephemeral: bool,
    },
    AutoDeleteHtml {
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        trigger_msg_id: Option<MessageId>,
        html: String,
        delete_after: Duration,
    },
    EventNotice {
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        kind: EventNotice,
        html: String,
    },
    AggregatedNotice {
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        trigger_msg_id: Option<MessageId>,
        kind: EventNotice,
        block: NoticeBlock,
        footer: Option<String>,
        window_secs: u64,
        max_lines: usize,
        max_id_gap: i32,
        delete_trigger_after_secs: Option<u64>,
    },
    HtmlWithMarkup {
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: String,
        markup: InlineKeyboardMarkup,
        collapse: Option<(Option<String>, CollapseThresholds)>,
        ephemeral: bool,
        help_hub: bool,
        record_welcome: bool,
        panel_slot: Option<&'static str>,
    },
    MediaBatch {
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        is_gif: bool,
        items: Vec<(i64, String)>,
    },
}

impl OutboundJob {
    fn chat_id(&self) -> i64 {
        match self {
            Self::Html { chat_id, .. }
            | Self::AutoDeleteHtml { chat_id, .. }
            | Self::EventNotice { chat_id, .. }
            | Self::AggregatedNotice { chat_id, .. }
            | Self::HtmlWithMarkup { chat_id, .. }
            | Self::MediaBatch { chat_id, .. } => chat_id.0,
        }
    }
}

struct GlobalSlotGuard {
    counter: Arc<AtomicUsize>,
}

impl GlobalSlotGuard {
    fn try_reserve(counter: &Arc<AtomicUsize>, cap: usize) -> Option<Self> {
        let mut cur = counter.load(Ordering::Acquire);
        while cur < cap {
            match counter.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    return Some(Self {
                        counter: Arc::clone(counter),
                    });
                }
                Err(next) => cur = next,
            }
        }
        None
    }
}

impl Drop for GlobalSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

struct QueuedJob {
    priority: OutboundPriority,
    enqueued_at: Instant,
    expires_at: Instant,
    job: OutboundJob,
    delivery_probe: Option<Arc<crate::bot::CommandDeliveryProbe>>,
    _global_slot: GlobalSlotGuard,
}

struct ChatQueueState {
    deque: VecDeque<QueuedJob>,
    worker_running: bool,
}

struct ChatQueue {
    state: Mutex<ChatQueueState>,
}

impl ChatQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(ChatQueueState {
                deque: VecDeque::new(),
                worker_running: false,
            }),
        }
    }
}

/// Bounded per-chat outbound dispatcher that decouples Telegram HTTP + `Throttle` waits
/// from `teloxide::Dispatcher` so a slow or rate-limited chat never stalls message ingest
/// or sibling chats.
#[derive(Clone)]
pub struct OutboundSender {
    pub(super) cleanup_timers: Arc<DashMap<(ChatId, MessageId), Arc<CancellationToken>>>,
    pub(super) paired_triggers: Arc<DashMap<(ChatId, MessageId), MessageId>>,
    queues: Arc<DashMap<i64, Arc<ChatQueue>>>,
    queued_depth: Arc<AtomicUsize>,
    send_slots: Arc<Semaphore>,
    metrics: Arc<Metrics>,
    worker_tasks: TaskTracker,
    shutdown: CancellationToken,
}

impl OutboundSender {
    pub fn new(metrics: Arc<Metrics>, shutdown: CancellationToken) -> Self {
        Self {
            cleanup_timers: Arc::new(DashMap::new()),
            paired_triggers: Arc::new(DashMap::new()),
            queues: Arc::new(DashMap::new()),
            queued_depth: Arc::new(AtomicUsize::new(0)),
            send_slots: Arc::new(Semaphore::new(GLOBAL_SEND_CONCURRENCY)),
            metrics,
            worker_tasks: TaskTracker::new(),
            shutdown,
        }
    }

    pub fn queue_depth(&self) -> usize {
        self.queued_depth.load(Ordering::Relaxed)
    }

    pub fn active_workers(&self) -> usize {
        self.worker_tasks.len()
    }

    /// Wait for all currently queued outbound chat workers to finish delivering.
    pub async fn drain(&self) {
        self.worker_tasks.close();
        self.worker_tasks.wait().await;
        self.worker_tasks.reopen();
    }

    pub fn enqueue_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::Html {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                collapse: None,
                ephemeral: false,
            },
        )
    }

    pub fn enqueue_ephemeral_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::Html {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                collapse: None,
                ephemeral: true,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_collapsible_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        collapse_title: Option<&str>,
        thresholds: CollapseThresholds,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::Html {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                collapse: Some((collapse_title.map(str::to_owned), thresholds)),
                ephemeral: false,
            },
        )
    }

    pub fn enqueue_auto_delete_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        html: impl Into<String>,
        delete_after: Duration,
    ) -> bool {
        self.enqueue_auto_delete_html_with_trigger(
            bot,
            state,
            chat_id,
            thread_id,
            None,
            html,
            delete_after,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_auto_delete_html_with_trigger(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        trigger_msg_id: Option<MessageId>,
        html: impl Into<String>,
        delete_after: Duration,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            Duration::from_secs(15),
            OutboundJob::AutoDeleteHtml {
                chat_id,
                thread_id,
                trigger_msg_id,
                html: html.into(),
                delete_after,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_event_notice(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        kind: EventNotice,
        html: impl Into<String>,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Background,
            DEFAULT_BACKGROUND_TTL,
            OutboundJob::EventNotice {
                chat_id,
                thread_id,
                reply_to,
                kind,
                html: html.into(),
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_aggregated_notice(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        trigger_msg_id: Option<MessageId>,
        kind: EventNotice,
        block: impl Into<NoticeBlock>,
        footer: Option<String>,
        window_secs: u64,
        max_lines: usize,
        max_id_gap: i32,
        delete_trigger_after_secs: Option<u64>,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Background,
            DEFAULT_BACKGROUND_TTL,
            OutboundJob::AggregatedNotice {
                chat_id,
                thread_id,
                trigger_msg_id,
                kind,
                block: block.into(),
                footer,
                window_secs,
                max_lines,
                max_id_gap,
                delete_trigger_after_secs,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_markup_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        markup: InlineKeyboardMarkup,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                markup,
                collapse: None,
                ephemeral: false,
                help_hub: false,
                record_welcome: false,
                panel_slot: None,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_panel_markup_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        markup: InlineKeyboardMarkup,
        panel_slot: &'static str,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                markup,
                collapse: None,
                ephemeral: false,
                help_hub: false,
                record_welcome: false,
                panel_slot: Some(panel_slot),
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_collapsible_markup_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        markup: InlineKeyboardMarkup,
        collapse_title: Option<&str>,
        thresholds: CollapseThresholds,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                markup,
                collapse: Some((collapse_title.map(str::to_owned), thresholds)),
                ephemeral: false,
                help_hub: false,
                record_welcome: false,
                panel_slot: None,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_welcome_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        markup: InlineKeyboardMarkup,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                markup,
                collapse: None,
                ephemeral: false,
                help_hub: false,
                record_welcome: true,
                panel_slot: None,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_ephemeral_markup_html(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        markup: InlineKeyboardMarkup,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                markup,
                collapse: None,
                ephemeral: true,
                help_hub: false,
                record_welcome: false,
                panel_slot: None,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_help_hub(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        html: impl Into<String>,
        markup: InlineKeyboardMarkup,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Interactive,
            DEFAULT_INTERACTIVE_TTL,
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html: html.into(),
                markup,
                collapse: None,
                ephemeral: false,
                help_hub: true,
                record_welcome: false,
                panel_slot: None,
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_media_batch(
        &self,
        bot: &AppBot,
        state: &AppState,
        chat_id: ChatId,
        thread_id: Option<ThreadId>,
        reply_to: Option<MessageId>,
        is_gif: bool,
        items: Vec<(i64, String)>,
    ) -> bool {
        self.enqueue(
            bot.clone(),
            state.clone(),
            OutboundPriority::Background,
            DEFAULT_BACKGROUND_TTL,
            OutboundJob::MediaBatch {
                chat_id,
                thread_id,
                reply_to,
                is_gif,
                items,
            },
        )
    }

    /// Enqueue an outbound Telegram send without blocking the caller.
    /// Returns `true` if accepted into the chat's bounded queue, `false` if dropped.
    pub fn enqueue(
        &self,
        bot: AppBot,
        state: AppState,
        priority: OutboundPriority,
        ttl: Duration,
        job: OutboundJob,
    ) -> bool {
        if self.shutdown.is_cancelled() {
            self.metrics
                .record_outbound_drop(OutboundDropReason::Closed);
            return false;
        }
        let chat_id = job.chat_id();
        let now = Instant::now();

        // Atomically reserve a global slot BEFORE inserting into DashMap so saturation never
        // exceeds `MAX_GLOBAL_QUEUED` and never leaves orphan empty per-chat entries behind.
        let mut slot = GlobalSlotGuard::try_reserve(&self.queued_depth, MAX_GLOBAL_QUEUED);

        if slot.is_none() {
            // Global queue is saturated: only Interactive jobs may displace an expired or
            // Background item already sitting in this chat's existing queue.
            if priority != OutboundPriority::Interactive {
                self.metrics.record_outbound_drop(OutboundDropReason::Full);
                return false;
            }
            let Some(existing) = self.queues.get(&chat_id) else {
                self.metrics.record_outbound_drop(OutboundDropReason::Full);
                return false;
            };
            let mut guard = existing
                .value()
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut freed = false;
            if guard
                .deque
                .front()
                .is_some_and(|front| now > front.expires_at)
            {
                guard.deque.pop_front();
                self.metrics
                    .record_outbound_drop(OutboundDropReason::Expired);
                freed = true;
            }
            if !freed
                && let Some(bg_pos) = guard
                    .deque
                    .iter()
                    .position(|q| q.priority == OutboundPriority::Background)
            {
                guard.deque.remove(bg_pos);
                self.metrics.record_outbound_drop(OutboundDropReason::Full);
                freed = true;
            }
            drop(guard);
            drop(existing);
            if freed {
                slot = GlobalSlotGuard::try_reserve(&self.queued_depth, MAX_GLOBAL_QUEUED);
            }
            if slot.is_none() {
                self.metrics.record_outbound_drop(OutboundDropReason::Full);
                return false;
            }
        }

        let Some(global_slot) = slot else {
            self.metrics.record_outbound_drop(OutboundDropReason::Full);
            return false;
        };

        let item = QueuedJob {
            priority,
            enqueued_at: now,
            expires_at: now + ttl,
            job,
            delivery_probe: crate::bot::current_command_probe(),
            _global_slot: global_slot,
        };

        // Hold the DashMap shard entry lock across `queue.state.lock()` (matching `remove_if` lock
        // order) so `run_chat_worker` can never evict this queue between lookup and push.
        let (queue, should_spawn) = {
            let entry = self
                .queues
                .entry(chat_id)
                .or_insert_with(|| Arc::new(ChatQueue::new()));
            let queue = Arc::clone(entry.value());
            let mut guard = queue
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            // Evict expired items at the front opportunistically before checking per-chat cap.
            while let Some(front) = guard.deque.front() {
                if now > front.expires_at {
                    guard.deque.pop_front();
                    self.metrics
                        .record_outbound_drop(OutboundDropReason::Expired);
                } else {
                    break;
                }
            }

            if guard.deque.len() >= PER_CHAT_QUEUE_CAP {
                if priority == OutboundPriority::Interactive
                    && let Some(bg_pos) = guard
                        .deque
                        .iter()
                        .position(|q| q.priority == OutboundPriority::Background)
                {
                    guard.deque.remove(bg_pos);
                    self.metrics.record_outbound_drop(OutboundDropReason::Full);
                } else {
                    // Dropping `item` releases its GlobalSlotGuard automatically.
                    self.metrics.record_outbound_drop(OutboundDropReason::Full);
                    return false;
                }
            }

            if priority == OutboundPriority::Interactive {
                // Keep FIFO order among Interactive jobs while placing them ahead of Background jobs.
                let insert_at = guard
                    .deque
                    .iter()
                    .position(|q| q.priority < OutboundPriority::Interactive)
                    .unwrap_or(guard.deque.len());
                guard.deque.insert(insert_at, item);
            } else {
                guard.deque.push_back(item);
            }

            let should_spawn = if guard.worker_running {
                false
            } else {
                guard.worker_running = true;
                true
            };
            drop(guard);
            drop(entry);
            (queue, should_spawn)
        };

        if should_spawn {
            let sender = self.clone();
            let span = info_span!("outbound.chat_worker", telegram.chat_id = chat_id);
            self.worker_tasks.spawn(
                async move {
                    sender.run_chat_worker(chat_id, queue, bot, state).await;
                }
                .instrument(span),
            );
        }
        true
    }

    async fn run_chat_worker(
        self,
        chat_id: i64,
        queue: Arc<ChatQueue>,
        bot: AppBot,
        state: AppState,
    ) {
        loop {
            let next = {
                let mut guard = queue
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(item) = guard.deque.pop_front() {
                    Some(item)
                } else {
                    guard.worker_running = false;
                    None
                }
            };

            let Some(item) = next else {
                // Remove idle queue entry only if still empty and not running.
                self.queues.remove_if(&chat_id, |_, q| {
                    let g = q
                        .state
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    g.deque.is_empty() && !g.worker_running
                });
                return;
            };

            // Keep `_global_slot` alive across permit wait and job execution so `MAX_GLOBAL_QUEUED`
            // bounds total in-flight + waiting outbound jobs across all chats.
            let QueuedJob {
                enqueued_at,
                expires_at,
                job,
                delivery_probe,
                _global_slot,
                ..
            } = item;

            if self.shutdown.is_cancelled() {
                self.metrics
                    .record_outbound_drop(OutboundDropReason::Closed);
                continue;
            }
            if Instant::now() > expires_at {
                self.metrics
                    .record_outbound_drop(OutboundDropReason::Expired);
                continue;
            }

            let is_media_batch = matches!(job, OutboundJob::MediaBatch { .. });
            let permit = if is_media_batch {
                // MediaBatch acquires per-item send slots around each network call so inter-item
                // spacing sleeps never hold a global send slot.
                None
            } else {
                match self.send_slots.clone().acquire_owned().await {
                    Ok(p) => Some(p),
                    Err(_) => {
                        self.metrics
                            .record_outbound_drop(OutboundDropReason::Closed);
                        continue;
                    }
                }
            };

            // Re-check shutdown and TTL after waiting for a global send permit.
            if self.shutdown.is_cancelled() {
                drop(permit);
                self.metrics
                    .record_outbound_drop(OutboundDropReason::Closed);
                continue;
            }
            let now_after_wait = Instant::now();
            if now_after_wait > expires_at {
                drop(permit);
                self.metrics
                    .record_outbound_drop(OutboundDropReason::Expired);
                continue;
            }

            let wait_ms = now_after_wait
                .saturating_duration_since(enqueued_at)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            self.metrics.record_outbound_queue_wait_ms(wait_ms);

            if std::panic::AssertUnwindSafe(self.execute_job(&bot, &state, job))
                .catch_unwind()
                .await
                .is_err()
            {
                let err = AppError::Other(anyhow::anyhow!("outbound chat worker job panicked"));
                self.metrics
                    .record_handler_error(HandlerKind::OffloadedCommand, &err);
                error!(
                    chat_id,
                    "outbound chat worker job panicked; isolated so chat queue continues draining"
                );
            } else if let Some(probe) = delivery_probe {
                probe.mark_delivered(&self.metrics);
            }
            drop(permit);
            drop(_global_slot);
        }
    }

    async fn execute_job(&self, bot: &AppBot, state: &AppState, job: OutboundJob) {
        match job {
            OutboundJob::Html {
                chat_id,
                thread_id,
                reply_to,
                html,
                collapse,
                ephemeral,
            } => {
                if ephemeral {
                    let chunks = match collapse {
                        Some((title, thresholds)) => format_telegram_html_chunks_with_thresholds(
                            &html,
                            title.as_deref(),
                            MAX_TELEGRAM_HTML_UTF16,
                            thresholds,
                        ),
                        None => split_telegram_html(&html, MAX_TELEGRAM_HTML_UTF16),
                    };
                    if let Err(err) = send_ephemeral_html_chunks(
                        bot, state, chat_id, thread_id, reply_to, &chunks,
                    )
                    .await
                    {
                        state
                            .metrics
                            .record_handler_error(HandlerKind::OffloadedCommand, &err);
                        warn!(chat_id = chat_id.0, error = %err, "outbound ephemeral HTML send or cleanup failed");
                    }
                    return;
                }
                if chat_id.0 < 0 {
                    let chunks = match collapse {
                        Some((title, thresholds)) => format_telegram_html_chunks_with_thresholds(
                            &html,
                            title.as_deref(),
                            MAX_TELEGRAM_HTML_UTF16,
                            thresholds,
                        ),
                        None => split_telegram_html(&html, MAX_TELEGRAM_HTML_UTF16),
                    };
                    if let Err(err) =
                        send_content_html_chunks(bot, state, chat_id, thread_id, reply_to, &chunks)
                            .await
                    {
                        state
                            .metrics
                            .record_handler_error(HandlerKind::OffloadedCommand, &err);
                        warn!(chat_id = chat_id.0, error = %err, "outbound content HTML send or cleanup failed");
                    }
                    return;
                }
                let res = match collapse {
                    Some((title, thresholds)) => {
                        send_html_with_collapse_title(
                            bot,
                            &state.metrics,
                            chat_id,
                            thread_id,
                            reply_to,
                            &html,
                            title.as_deref(),
                            thresholds,
                        )
                        .await
                    }
                    None => {
                        send_html(bot, &state.metrics, chat_id, thread_id, reply_to, &html).await
                    }
                };
                if let Err(err) = res {
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(chat_id = chat_id.0, error = %err, "outbound HTML send failed");
                }
            }
            OutboundJob::AutoDeleteHtml {
                chat_id,
                thread_id,
                trigger_msg_id,
                html,
                delete_after,
            } => match send_html(bot, &state.metrics, chat_id, thread_id, None, &html).await {
                Ok(sent) if sent.chat.is_group() || sent.chat.is_supergroup() => {
                    let result = async {
                        let seconds = state.chat_settings().auto_cleanup_secs(chat_id.0).await?;
                        let ttl = if seconds > 0 {
                            delete_after.min(Duration::from_secs(seconds))
                        } else {
                            delete_after
                        };
                        schedule_linked_message_cleanup(
                            bot,
                            state,
                            chat_id,
                            sent.id,
                            ttl,
                            trigger_msg_id,
                            trigger_msg_id.or(Some(sent.id)),
                        )
                        .await?;
                        replace_slot_message(
                            bot,
                            state,
                            chat_id,
                            sent.thread_id,
                            thread_id,
                            "cooldown",
                            sent.id,
                            0,
                        )
                        .await?;
                        Ok::<(), crate::error::AppError>(())
                    }
                    .await;
                    if let Err(err) = result {
                        state
                            .metrics
                            .record_handler_error(HandlerKind::OffloadedCommand, &err);
                        warn!(chat_id = chat_id.0, error = %err, "outbound auto-delete cleanup scheduling failed");
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(chat_id = chat_id.0, error = %err, "outbound auto-delete HTML send failed");
                }
            },
            OutboundJob::EventNotice {
                chat_id,
                thread_id,
                reply_to,
                kind,
                html,
            } => {
                if let Err(err) =
                    send_event_notice(bot, state, chat_id, thread_id, reply_to, kind, &html).await
                {
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(chat_id = chat_id.0, error = %err, "outbound event notice failed");
                }
            }
            OutboundJob::AggregatedNotice {
                chat_id,
                thread_id,
                trigger_msg_id,
                kind,
                block,
                footer,
                window_secs,
                max_lines,
                max_id_gap,
                delete_trigger_after_secs,
            } => {
                if let Err(err) = send_or_edit_aggregated_notice(
                    bot,
                    state,
                    chat_id,
                    thread_id,
                    trigger_msg_id,
                    kind,
                    block,
                    footer.as_deref(),
                    window_secs,
                    max_lines,
                    max_id_gap,
                    delete_trigger_after_secs,
                )
                .await
                {
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(chat_id = chat_id.0, error = %err, "outbound aggregated notice failed");
                }
            }
            OutboundJob::HtmlWithMarkup {
                chat_id,
                thread_id,
                reply_to,
                html,
                markup,
                collapse,
                ephemeral,
                help_hub,
                record_welcome,
                panel_slot,
            } => {
                let mut chunks = match collapse {
                    Some((title, thresholds)) => format_telegram_html_chunks_with_thresholds(
                        &html,
                        title.as_deref(),
                        MAX_TELEGRAM_HTML_UTF16,
                        thresholds,
                    ),
                    None => split_telegram_html(&html, MAX_TELEGRAM_HTML_UTF16),
                };
                let html = chunks
                    .pop()
                    .expect("HTML splitting always yields at least one chunk");
                let orig_reply_to = reply_to;
                let owner_uid = lookup_command_owner(state, chat_id, orig_reply_to);
                let markup =
                    if chat_id.0 < 0 && orig_reply_to.is_some() && !ephemeral && !record_welcome {
                        append_delete_button(markup, owner_uid.unwrap_or(0), None)
                    } else {
                        markup
                    };
                let mut group_root = orig_reply_to;
                let mut reply_to = reply_to;
                let mut sent_ids = Vec::with_capacity(chunks.len() + 1);
                for chunk in chunks {
                    let sent_chunk = match send_html(
                        bot,
                        &state.metrics,
                        chat_id,
                        thread_id,
                        reply_to.take(),
                        &chunk,
                    )
                    .await
                    {
                        Ok(m) => m,
                        Err(err) => {
                            state
                                .metrics
                                .record_handler_error(HandlerKind::OffloadedCommand, &err);
                            warn!(chat_id = chat_id.0, error = %err, "outbound markup send failed");
                            return;
                        }
                    };
                    if sent_chunk.chat.is_group() || sent_chunk.chat.is_supergroup() {
                        sent_ids.push(sent_chunk.id.0);
                        if orig_reply_to.is_some() && !record_welcome {
                            record_bot_message_owner(state, chat_id, sent_chunk.id, owner_uid);
                            record_bot_message_trigger(
                                state,
                                chat_id,
                                sent_chunk.id,
                                orig_reply_to,
                            );
                        }
                        let root = *group_root.get_or_insert(sent_chunk.id);
                        if ephemeral || help_hub {
                            let seconds = state
                                .chat_settings()
                                .auto_cleanup_secs(chat_id.0)
                                .await
                                .unwrap_or(0);
                            let ttl = interactive_panel_cleanup_ttl(seconds);
                            if !ttl.is_zero() {
                                let _ = schedule_linked_message_cleanup(
                                    bot,
                                    state,
                                    chat_id,
                                    sent_chunk.id,
                                    ttl,
                                    orig_reply_to,
                                    Some(root),
                                )
                                .await;
                            }
                        } else {
                            let _ = schedule_content_message_cleanup(
                                bot,
                                state,
                                chat_id,
                                sent_chunk.id,
                                orig_reply_to,
                                Some(root),
                            )
                            .await;
                        }
                    }
                }
                let started = Instant::now();
                let no_preview = LinkPreviewOptions {
                    is_disabled: true,
                    url: None,
                    prefer_small_media: false,
                    prefer_large_media: false,
                    show_above_text: false,
                };
                let build = |tid: Option<ThreadId>| {
                    let mut req = bot
                        .send_message(chat_id, &html)
                        .parse_mode(ParseMode::Html)
                        .link_preview_options(no_preview.clone())
                        .reply_markup(markup.clone());
                    if let Some(t) = tid {
                        req = req.message_thread_id(t);
                    }
                    if let Some(r) = reply_to {
                        req = req.reply_parameters(
                            ReplyParameters::new(r).allow_sending_without_reply(),
                        );
                    }
                    req
                };
                let res = match build(thread_id).await {
                    Ok(m) => Ok(m),
                    Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
                        state.metrics.record_telegram_error(&err);
                        debug!(error = %err, "retrying markup send_message without thread_id");
                        build(None).await
                    }
                    Err(err) => Err(err),
                };
                state
                    .metrics
                    .record_telegram_send_duration_ms(started.elapsed().as_millis() as u64);
                if let Ok(ref sent) = res
                    && record_welcome
                    && (sent.chat.is_group() || sent.chat.is_supergroup())
                    && let Err(err) = state
                        .chat_settings()
                        .set_welcome_message_id(chat_id.0, Some(sent.id.0))
                        .await
                {
                    warn!(chat_id = chat_id.0, error = %err, "failed to record welcome_message_id");
                }
                if let Ok(ref sent) = res
                    && (sent.chat.is_group() || sent.chat.is_supergroup())
                {
                    sent_ids.push(sent.id.0);
                    if orig_reply_to.is_some() && !record_welcome {
                        record_bot_message_owner(state, chat_id, sent.id, owner_uid);
                        record_bot_message_trigger(state, chat_id, sent.id, orig_reply_to);
                    }
                    if sent_ids.len() > 1 {
                        record_bot_reply_group(state, chat_id, &sent_ids);
                    }
                    let root = *group_root.get_or_insert(sent.id);
                    if ephemeral || help_hub || panel_slot.is_some() {
                        let seconds = state
                            .chat_settings()
                            .auto_cleanup_secs(chat_id.0)
                            .await
                            .unwrap_or(0);
                        let ttl = interactive_panel_cleanup_ttl(seconds);
                        if !ttl.is_zero()
                            && let Err(err) = schedule_linked_message_cleanup(
                                bot,
                                state,
                                chat_id,
                                sent.id,
                                ttl,
                                orig_reply_to,
                                Some(root),
                            )
                            .await
                        {
                            state
                                .metrics
                                .record_handler_error(HandlerKind::OffloadedCommand, &err);
                            warn!(chat_id = chat_id.0, error = %err, "outbound markup cleanup scheduling failed");
                        }
                    } else if let Err(err) = schedule_content_message_cleanup(
                        bot,
                        state,
                        chat_id,
                        sent.id,
                        orig_reply_to,
                        Some(root),
                    )
                    .await
                    {
                        state
                            .metrics
                            .record_handler_error(HandlerKind::OffloadedCommand, &err);
                        warn!(chat_id = chat_id.0, error = %err, "outbound content markup cleanup scheduling failed");
                    }
                    if let Some(slot_key) = panel_slot
                        && let Err(err) = replace_slot_message(
                            bot,
                            state,
                            chat_id,
                            sent.thread_id,
                            thread_id,
                            slot_key,
                            sent.id,
                            0,
                        )
                        .await
                    {
                        warn!(chat_id = chat_id.0, slot = slot_key, error = %err, "outbound panel slot replacement failed");
                    }
                }
                if let Ok(ref sent) = res
                    && help_hub
                    && let Err(err) = crate::bot::modules::track_help_hub(bot, state, sent).await
                {
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &err);
                    warn!(chat_id = chat_id.0, error = %err, "outbound help hub tracking failed");
                }
                if let Err(err) = res {
                    let app_err = AppError::from(err);
                    state
                        .metrics
                        .record_handler_error(HandlerKind::OffloadedCommand, &app_err);
                    warn!(chat_id = chat_id.0, error = %app_err, "outbound markup send failed");
                }
            }
            OutboundJob::MediaBatch {
                chat_id,
                thread_id,
                reply_to,
                is_gif,
                items,
            } => {
                let total = items.len();
                let owner_uid = lookup_command_owner(state, chat_id, reply_to);
                let mut sent_ids = Vec::with_capacity(total);
                let mut cleanup = if is_gif {
                    state.gif_cleanup.begin(bot, state, chat_id, total).await
                } else {
                    None
                };
                for (idx, (media_id, file_id)) in items.into_iter().enumerate() {
                    if self.shutdown.is_cancelled() {
                        break;
                    }
                    if idx > 0 {
                        tokio::select! {
                            () = tokio::time::sleep(Duration::from_millis(220)) => {}
                            () = self.shutdown.cancelled() => break,
                        }
                    }
                    let Ok(_item_permit) = self.send_slots.clone().acquire_owned().await else {
                        break;
                    };
                    if self.shutdown.is_cancelled() {
                        break;
                    }
                    let is_last = idx + 1 == total;
                    let started = Instant::now();
                    let sent = if is_gif {
                        let kb = {
                            let base = if is_last {
                                InlineKeyboardMarkup::new(vec![vec![
                                    InlineKeyboardButton::callback("👍", "md:v:1"),
                                    InlineKeyboardButton::callback("👎", "md:v:-1"),
                                    InlineKeyboardButton::callback("🎲 Еще", "md:g:a"),
                                    InlineKeyboardButton::callback("🗳 Новые", "md:g:n"),
                                ]])
                            } else {
                                InlineKeyboardMarkup::new(vec![vec![
                                    InlineKeyboardButton::callback("👍", "md:v:1"),
                                    InlineKeyboardButton::callback("👎", "md:v:-1"),
                                ]])
                            };
                            if is_last && chat_id.0 < 0 {
                                append_delete_button(base, owner_uid.unwrap_or(0), None)
                            } else {
                                base
                            }
                        };
                        let build = |tid: Option<ThreadId>| {
                            let mut req = bot
                                .send_animation(chat_id, InputFile::file_id(file_id.clone().into()))
                                .reply_markup(kb.clone());
                            if let Some(t) = tid {
                                req = req.message_thread_id(t);
                            }
                            if idx == 0
                                && let Some(r) = reply_to
                            {
                                req = req.reply_parameters(
                                    ReplyParameters::new(r).allow_sending_without_reply(),
                                );
                            }
                            req
                        };
                        match build(thread_id).await {
                            Ok(m) => Ok(m),
                            Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
                                state.metrics.record_telegram_error(&err);
                                build(None).await
                            }
                            Err(err) => Err(err),
                        }
                    } else {
                        let kb = is_last.then(|| {
                            let base = InlineKeyboardMarkup::new(vec![vec![
                                InlineKeyboardButton::callback("🎲 Случайный", "md:s:r"),
                                InlineKeyboardButton::callback("🔥 Частые", "md:s:f"),
                            ]]);
                            if chat_id.0 < 0 {
                                append_delete_button(base, owner_uid.unwrap_or(0), None)
                            } else {
                                base
                            }
                        });
                        let build = |tid: Option<ThreadId>| {
                            let mut req = bot
                                .send_sticker(chat_id, InputFile::file_id(file_id.clone().into()));
                            if let Some(t) = tid {
                                req = req.message_thread_id(t);
                            }
                            if let Some(markup) = kb.clone() {
                                req = req.reply_markup(markup);
                            }
                            req
                        };
                        match build(thread_id).await {
                            Ok(m) => Ok(m),
                            Err(err) if thread_id.is_some() && is_thread_not_found(&err) => {
                                state.metrics.record_telegram_error(&err);
                                build(None).await
                            }
                            Err(err) => Err(err),
                        }
                    };
                    state
                        .metrics
                        .record_telegram_send_duration_ms(started.elapsed().as_millis() as u64);

                    match sent {
                        Ok(sent_msg) => {
                            if chat_id.0 < 0 {
                                sent_ids.push(sent_msg.id.0);
                                if owner_uid.is_some() {
                                    record_bot_message_owner(
                                        state,
                                        chat_id,
                                        sent_msg.id,
                                        owner_uid,
                                    );
                                    record_bot_message_trigger(
                                        state,
                                        chat_id,
                                        sent_msg.id,
                                        reply_to,
                                    );
                                }
                            }
                            if let Err(err) = media_pool::record_bot_sent_media(
                                state.db.pool(),
                                chat_id.0,
                                sent_msg.id.0,
                                media_id,
                            )
                            .await
                            {
                                warn!(error = %err, "failed to map bot media message");
                            }
                            if let Some(batch) = cleanup.as_mut() {
                                batch.record(&sent_msg);
                            }
                        }
                        Err(err) => {
                            let app_err = AppError::from(err);
                            state
                                .metrics
                                .record_handler_error(HandlerKind::OffloadedCommand, &app_err);
                            warn!(chat_id = chat_id.0, error = %app_err, "outbound media send failed");
                        }
                    }
                }
                if chat_id.0 < 0 && sent_ids.len() > 1 {
                    record_bot_reply_group(state, chat_id, &sent_ids);
                }
                if let Some(batch) = cleanup {
                    batch.schedule(bot.clone(), state);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_orders_interactive_before_background() {
        assert!(OutboundPriority::Interactive > OutboundPriority::Background);
    }

    #[test]
    fn global_slot_guard_enforces_cap_and_releases_on_drop() {
        let counter = Arc::new(AtomicUsize::new(0));
        let g1 = GlobalSlotGuard::try_reserve(&counter, 2).expect("slot 1");
        let g2 = GlobalSlotGuard::try_reserve(&counter, 2).expect("slot 2");
        assert!(GlobalSlotGuard::try_reserve(&counter, 2).is_none());
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        drop(g1);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        let g3 = GlobalSlotGuard::try_reserve(&counter, 2).expect("slot 3");
        assert_eq!(counter.load(Ordering::Relaxed), 2);
        drop(g2);
        drop(g3);
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }
}
