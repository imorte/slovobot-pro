-- Profanity leaderboard ("Рейтинг матершинников"): aggregate counters + daily buckets.
-- Stores counts only (zero matched words or message quotes) to preserve /forget_me and archive_texts=FALSE privacy.

ALTER TABLE user_chat_counters
    ADD COLUMN IF NOT EXISTS swear_count BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS swear_msg_count BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS swear_tracked_words BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS max_swear_in_msg INT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS last_swear_at TIMESTAMPTZ;

ALTER TABLE user_chat_counters_staging
    ADD COLUMN IF NOT EXISTS swear_count BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS swear_msg_count BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS swear_tracked_words BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS max_swear_in_msg INT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS last_swear_at TIMESTAMPTZ;

CREATE TABLE IF NOT EXISTS user_chat_daily_stats (
    chat_id         BIGINT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
    user_id         BIGINT NOT NULL,
    day             DATE NOT NULL,
    msg_count       INT NOT NULL DEFAULT 0,
    word_count      INT NOT NULL DEFAULT 0,
    swear_count     INT NOT NULL DEFAULT 0,
    swear_msg_count INT NOT NULL DEFAULT 0,
    PRIMARY KEY (chat_id, user_id, day)
);

CREATE INDEX IF NOT EXISTS idx_ucds_chat_day
    ON user_chat_daily_stats (chat_id, day DESC);

ALTER TABLE chats
    ADD COLUMN IF NOT EXISTS mat_weekly_quiz_enabled BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS mat_weekly_quiz_last_week TEXT;
