use std::collections::HashMap;
use std::sync::Arc;

use crate::bot::AppState;
use crate::bot::modules::{ChatModules, FeatureModule};
use crate::config::ChatCooldownSettings;
use crate::db::archive;
use crate::db::cooldowns as db_cooldowns;
use crate::db::media_pool;
use crate::db::rep::{self, ChatRepTriggers};
use crate::db::stats as db_stats;
use crate::error::AppResult;

const SELECT_CHAT_MODULES_SQL: &str = "SELECT module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp \
     FROM chats WHERE chat_id = $1 FOR SHARE";

/// Domain service for per-chat settings, feature toggles, privacy flags, and cache invalidation.
#[derive(Clone, Copy)]
pub struct ChatSettingsService<'a> {
    state: &'a AppState,
}

impl<'a> ChatSettingsService<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    pub async fn chat_modules(&self, chat_id: i64) -> AppResult<ChatModules> {
        if let Some(modules) = self.state.chat_modules.get(&chat_id) {
            return Ok(modules);
        }
        let mut tx = self.state.db.pool().begin().await?;
        let modules = sqlx::query_as::<_, ChatModules>(SELECT_CHAT_MODULES_SQL)
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(modules) = modules {
            self.state.chat_modules.insert(chat_id, modules);
        }
        tx.commit().await?;
        Ok(modules.unwrap_or_else(ChatModules::new_chat_defaults))
    }

    pub async fn set_chat_module(
        &self,
        chat_id: i64,
        module: FeatureModule,
        enabled: bool,
    ) -> AppResult<ChatModules> {
        let query = match module {
            FeatureModule::Core => return self.chat_modules(chat_id).await,
            FeatureModule::Stats => {
                "UPDATE chats SET module_stats = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
            FeatureModule::Reputation => {
                "UPDATE chats SET module_reputation = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
            FeatureModule::Quotes => {
                "UPDATE chats SET module_quotes = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
            FeatureModule::Daily => {
                "UPDATE chats SET module_daily = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
            FeatureModule::Challenges => {
                "UPDATE chats SET module_challenges = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
            FeatureModule::Fun => {
                "UPDATE chats SET module_fun = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
            FeatureModule::MiniApp => {
                "UPDATE chats SET module_miniapp = $2, updated_at = NOW() WHERE chat_id = $1 \
                 RETURNING module_stats, module_reputation, module_quotes, module_daily, module_challenges, module_fun, module_miniapp"
            }
        };
        let modules = sqlx::query_as::<_, ChatModules>(query)
            .bind(chat_id)
            .bind(enabled)
            .fetch_one(self.state.db.pool())
            .await?;
        self.state.chat_modules.invalidate(&chat_id);
        Ok(modules)
    }

    pub async fn delete_trigger_commands(&self, chat_id: i64) -> AppResult<bool> {
        if let Some(enabled) = self.state.delete_trigger_commands.get(&chat_id) {
            return Ok(enabled);
        }
        let mut tx = self.state.db.pool().begin().await?;
        let enabled = sqlx::query_scalar(
            "SELECT delete_trigger_commands FROM chats WHERE chat_id = $1 FOR SHARE",
        )
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(enabled) = enabled {
            self.state.delete_trigger_commands.insert(chat_id, enabled);
        }
        tx.commit().await?;
        Ok(enabled.unwrap_or(true))
    }

    pub async fn set_delete_trigger_commands(&self, chat_id: i64, enabled: bool) -> AppResult<()> {
        sqlx::query(
            "UPDATE chats SET delete_trigger_commands = $2, updated_at = NOW() WHERE chat_id = $1",
        )
        .bind(chat_id)
        .bind(enabled)
        .execute(self.state.db.pool())
        .await?;
        self.state.delete_trigger_commands.invalidate(&chat_id);
        Ok(())
    }

    pub async fn set_welcome_message_id(&self, chat_id: i64, msg_id: Option<i32>) -> AppResult<()> {
        sqlx::query(
            "UPDATE chats SET welcome_message_id = $2, updated_at = NOW() WHERE chat_id = $1",
        )
        .bind(chat_id)
        .bind(msg_id)
        .execute(self.state.db.pool())
        .await?;
        Ok(())
    }

    pub async fn welcome_message_id(&self, chat_id: i64) -> AppResult<Option<i32>> {
        Ok(
            sqlx::query_scalar("SELECT welcome_message_id FROM chats WHERE chat_id = $1")
                .bind(chat_id)
                .fetch_optional(self.state.db.pool())
                .await?
                .flatten(),
        )
    }

    pub async fn rep_triggers(&self, chat_id: i64) -> AppResult<Arc<ChatRepTriggers>> {
        if let Some(cached) = self.state.rep_triggers.get(&chat_id) {
            return Ok(cached);
        }
        let loaded = Arc::new(rep::get_chat_triggers(self.state.db.pool(), chat_id).await?);
        self.state.rep_triggers.insert(chat_id, Arc::clone(&loaded));
        Ok(loaded)
    }

    pub async fn rating_enabled(&self, chat_id: i64) -> AppResult<bool> {
        if let Some(cached) = self.state.rating_enabled.get(&chat_id) {
            return Ok(cached);
        }
        let enabled = rep::is_rating_enabled(self.state.db.pool(), chat_id).await?;
        self.state.rating_enabled.insert(chat_id, enabled);
        Ok(enabled)
    }

    pub async fn gif_enabled(&self, chat_id: i64) -> AppResult<bool> {
        if let Some(cached) = self.state.gif_enabled.get(&chat_id) {
            return Ok(cached);
        }
        let enabled = media_pool::is_gif_enabled(self.state.db.pool(), chat_id).await?;
        self.state.gif_enabled.insert(chat_id, enabled);
        Ok(enabled)
    }

    pub async fn chat_cooldowns(&self, chat_id: i64) -> AppResult<Arc<ChatCooldownSettings>> {
        if let Some(cached) = self.state.chat_cooldowns.get(&chat_id) {
            return Ok(cached);
        }
        let loaded =
            Arc::new(db_cooldowns::get_chat_cooldowns(self.state.db.pool(), chat_id).await?);
        self.state
            .chat_cooldowns
            .insert(chat_id, Arc::clone(&loaded));
        Ok(loaded)
    }

    pub async fn auto_cleanup_secs(&self, chat_id: i64) -> AppResult<u64> {
        if let Some(cached) = self.state.auto_cleanup_secs.get(&chat_id) {
            return Ok(cached);
        }
        let default = self.state.cfg.telegram.auto_cleanup_secs;
        let mut tx = self.state.db.pool().begin().await?;
        let stored = sqlx::query_scalar::<_, Option<i32>>(
            "SELECT auto_cleanup_secs FROM chats WHERE chat_id = $1 FOR SHARE",
        )
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?;
        let seconds = stored.flatten().map_or(default, |seconds| seconds as u64);
        // Keep the row locked through cache fill so a concurrent write can always invalidate it.
        if stored.is_some() {
            self.state.auto_cleanup_secs.insert(chat_id, seconds);
        }
        tx.commit().await?;
        Ok(seconds)
    }

    pub async fn set_auto_cleanup_secs(&self, chat_id: i64, seconds: Option<i32>) -> AppResult<()> {
        sqlx::query(
            "UPDATE chats SET auto_cleanup_secs = $2, updated_at = NOW() WHERE chat_id = $1",
        )
        .bind(chat_id)
        .bind(seconds)
        .execute(self.state.db.pool())
        .await?;
        self.state.auto_cleanup_secs.invalidate(&chat_id);
        Ok(())
    }

    pub async fn archive_texts_enabled(&self, chat_id: i64) -> AppResult<bool> {
        if let Some(cached) = self.state.archive_texts.get(&chat_id) {
            return Ok(cached);
        }
        let privacy = archive::get_chat_privacy(self.state.db.pool(), chat_id).await?;
        self.state
            .archive_texts
            .insert(chat_id, privacy.archive_texts);
        Ok(privacy.archive_texts)
    }

    /// Evicts every per-chat cached setting and activity entry (used on chat migration / bot leave).
    pub fn invalidate_chat(&self, chat_id: i64) {
        self.state.known_chats.invalidate(&chat_id);
        self.state.rep_triggers.invalidate(&chat_id);
        self.state.chat_cooldowns.invalidate(&chat_id);
        self.state.command_cooldowns.clear_chat(chat_id);
        self.state.rating_enabled.invalidate(&chat_id);
        self.state.gif_enabled.invalidate(&chat_id);
        self.state.toxic_holders.invalidate(&chat_id);
        self.state.chat_ranks.invalidate(&chat_id);
        self.state.archive_texts.invalidate(&chat_id);
        self.state.auto_cleanup_secs.invalidate(&chat_id);
        self.state.chat_modules.invalidate(&chat_id);
        self.state.delete_trigger_commands.invalidate(&chat_id);
        self.state.synced_chat_commands.invalidate(&chat_id);
        let _ = self
            .state
            .admin_status_cache
            .invalidate_entries_if(move |&(cid, _), _| cid == chat_id);
        self.state
            .active_help_hubs
            .retain(|&(cid, _), _| cid != chat_id);
    }
}

/// Domain service for group/user analytics and short-TTL global chat activity rankings.
#[derive(Clone, Copy)]
pub struct AnalyticsService<'a> {
    state: &'a AppState,
}

impl<'a> AnalyticsService<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    pub async fn chat_activity_rank(&self, chat_id: i64) -> AppResult<i64> {
        if let Some(rank) = self.state.chat_ranks.get(&chat_id) {
            return Ok(rank);
        }
        let table: Arc<HashMap<i64, i64>> = if let Some(cached) =
            self.state.chat_ranks_table.get(&0)
        {
            cached
        } else {
            let all = Arc::new(db_stats::get_all_chat_activity_ranks(self.state.db.pool()).await?);
            self.state.chat_ranks_table.insert(0, Arc::clone(&all));
            all
        };
        let rank = table.get(&chat_id).copied().unwrap_or(1);
        self.state.chat_ranks.insert(chat_id, rank);
        Ok(rank)
    }
}

/// Domain service for quote rendering, assets, and per-chat sticker pack serialization locks.
#[derive(Clone, Copy)]
pub struct QuoteService<'a> {
    state: &'a AppState,
}

impl<'a> QuoteService<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    pub fn chat_pack_lock(&self, chat_id: i64) -> Arc<tokio::sync::Mutex<()>> {
        self.state
            .pack_locks
            .entry(chat_id)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }
}

/// Domain service for reputation triggers and notification visibility.
#[derive(Clone, Copy)]
pub struct ReputationService<'a> {
    state: &'a AppState,
}

impl<'a> ReputationService<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    pub async fn triggers(&self, chat_id: i64) -> AppResult<Arc<ChatRepTriggers>> {
        self.state.chat_settings().rep_triggers(chat_id).await
    }

    pub async fn notifications_enabled(&self, chat_id: i64) -> AppResult<bool> {
        self.state.chat_settings().rating_enabled(chat_id).await
    }
}
