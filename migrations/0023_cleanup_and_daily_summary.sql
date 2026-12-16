ALTER TABLE bot_event_notice_deletions
    ADD COLUMN IF NOT EXISTS trigger_message_id INTEGER NULL,
    ADD COLUMN IF NOT EXISTS group_root_id INTEGER NULL,
    ADD COLUMN IF NOT EXISTS trigger_delay_secs INTEGER NOT NULL DEFAULT 20,
    ADD COLUMN IF NOT EXISTS cancelled BOOLEAN NOT NULL DEFAULT FALSE;

CREATE INDEX IF NOT EXISTS bot_event_notice_deletions_group_idx
    ON bot_event_notice_deletions (chat_id, group_root_id)
    WHERE group_root_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS bot_event_notice_deletions_trigger_idx
    ON bot_event_notice_deletions (chat_id, trigger_message_id)
    WHERE trigger_message_id IS NOT NULL;

ALTER TABLE chats
    ADD COLUMN IF NOT EXISTS daily_summary_enabled BOOLEAN NOT NULL DEFAULT TRUE,
    ADD COLUMN IF NOT EXISTS daily_summary_last_sent_date DATE NULL;
