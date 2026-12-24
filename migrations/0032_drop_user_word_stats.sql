-- 0032: drop the deprecated user_word_stats table and add a covering partial index
-- for /stat and /top members period queries (Index-Only Scan on those aggregations).
SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS user_word_stats;

CREATE INDEX IF NOT EXISTS idx_messages_chat_analytics_created
    ON messages (chat_id, created_at DESC)
    INCLUDE (user_id, media_type)
    WHERE analytics_counted = TRUE;
