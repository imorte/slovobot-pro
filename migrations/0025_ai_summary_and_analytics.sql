-- Analytics schema: AI summary/joke telemetry, daily feature rollups,
-- and safe read-only views (NO access to messages.text anywhere).

CREATE SCHEMA IF NOT EXISTS analytics;

-- 1. AI daily-summary runs
CREATE TABLE IF NOT EXISTS analytics.ai_summary_runs (
    id                  BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chat_id             BIGINT      NOT NULL,
    summary_date        DATE        NOT NULL,
    provider            TEXT        NOT NULL CHECK (provider IN ('openai', 'zai', 'local')),
    model               TEXT        NOT NULL,
    effort              TEXT        NOT NULL DEFAULT '',
    status              TEXT        NOT NULL
                        CHECK (status IN ('ok', 'fallback_zai', 'fallback_local',
                                          'quota_exceeded', 'failed')),
    messages_considered INTEGER     NOT NULL DEFAULT 0,
    tokens_in           INTEGER     NOT NULL DEFAULT 0,
    tokens_out          INTEGER     NOT NULL DEFAULT 0,
    latency_ms          INTEGER     NOT NULL DEFAULT 0,
    openai_attempted    BOOLEAN     NOT NULL DEFAULT FALSE,
    error_class         TEXT,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_ai_summary_runs_date_chat
    ON analytics.ai_summary_runs (summary_date DESC, chat_id);
CREATE INDEX IF NOT EXISTS idx_ai_summary_runs_created
    ON analytics.ai_summary_runs (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_ai_summary_runs_openai_quota
    ON analytics.ai_summary_runs (created_at DESC)
    WHERE openai_attempted = TRUE;

-- 2. Product telemetry for /ia (NO prompt texts stored here!)
CREATE TABLE IF NOT EXISTS analytics.ai_joke_runs (
    id          BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    chat_id     BIGINT  NOT NULL,
    provider    TEXT    NOT NULL,
    model       TEXT    NOT NULL,
    status      TEXT    NOT NULL
                CHECK (status IN ('ok', 'cooldown', 'quota_exceeded', 'not_configured',
                                  'error', 'truncated', 'too_long', 'filtered')),
    has_topic   BOOLEAN NOT NULL DEFAULT FALSE,
    latency_ms  INTEGER NOT NULL DEFAULT 0,
    tokens_in   INTEGER NOT NULL DEFAULT 0,
    tokens_out  INTEGER NOT NULL DEFAULT 0,
    error_class TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_ai_joke_runs_created
    ON analytics.ai_joke_runs (created_at DESC);
CREATE INDEX IF NOT EXISTS idx_ai_joke_runs_chat_created
    ON analytics.ai_joke_runs (chat_id, created_at DESC);

-- 3. Daily rollup of every bot feature usage
CREATE TABLE IF NOT EXISTS analytics.feature_events_daily (
    day        DATE   NOT NULL,
    chat_id    BIGINT NOT NULL,
    feature    TEXT   NOT NULL,
    source     TEXT   NOT NULL
               CHECK (source IN ('command', 'callback', 'inline', 'webapp',
                                 'scheduler', 'passive')),
    ok_count   BIGINT NOT NULL DEFAULT 0,
    err_count  BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (day, chat_id, feature, source)
);

CREATE INDEX IF NOT EXISTS idx_feature_events_daily_feature
    ON analytics.feature_events_daily (feature, day DESC);

-- 4. Safe read-only views (metadata + aggregates only, NEVER messages.text)
CREATE OR REPLACE VIEW analytics.chats_overview AS
SELECT
    c.chat_id,
    c.title,
    c.chat_type,
    c.bot_status,
    c.is_forum,
    c.daily_summary_enabled,
    c.archive_texts,
    c.module_stats,
    c.module_reputation,
    c.module_quotes,
    c.module_daily,
    c.module_challenges,
    c.module_fun,
    c.module_miniapp,
    c.created_at,
    c.updated_at,
    (SELECT COUNT(*)
       FROM chat_members cm
      WHERE cm.chat_id = c.chat_id)                            AS member_count,
    (SELECT COUNT(*)
       FROM messages m
      WHERE m.chat_id = c.chat_id
        AND m.created_at >= NOW() - INTERVAL '24 hours')       AS msgs_24h,
    (SELECT COUNT(*)
       FROM messages m
      WHERE m.chat_id = c.chat_id
        AND m.created_at >= NOW() - INTERVAL '7 days')         AS msgs_7d,
    (SELECT COUNT(*)
       FROM messages m
      WHERE m.chat_id = c.chat_id
        AND m.created_at >= NOW() - INTERVAL '30 days')        AS msgs_30d,
    (SELECT MAX(m.created_at)
       FROM messages m
      WHERE m.chat_id = c.chat_id)                             AS last_msg_at
FROM chats c
WHERE c.chat_id < 0;

CREATE OR REPLACE VIEW analytics.daily_activity AS
SELECT
    (m.created_at AT TIME ZONE 'Europe/Moscow')::DATE          AS day,
    m.chat_id,
    c.title                                                    AS chat_title,
    COUNT(*)                                                   AS messages,
    COUNT(DISTINCT m.user_id)                                  AS active_users,
    COUNT(*) FILTER (WHERE m.media_type <> 'text')             AS media_messages
FROM messages m
LEFT JOIN chats c ON c.chat_id = m.chat_id
WHERE m.analytics_counted = TRUE
  AND m.created_at >= NOW() - INTERVAL '90 days'
GROUP BY 1, 2, 3;

CREATE OR REPLACE VIEW analytics.top_chat_members_7d AS
SELECT
    m.chat_id,
    c.title                                                            AS chat_title,
    m.user_id,
    COALESCE(
        NULLIF(TRIM(u.first_name || ' ' || COALESCE(u.last_name, '')), ''),
        NULLIF(u.username, ''),
        'id:' || m.user_id::TEXT
    )                                                                  AS display_name,
    COUNT(*)                                                           AS msg_count,
    MAX(m.created_at)                                                  AS last_msg_at
FROM messages m
JOIN chats c ON c.chat_id = m.chat_id
LEFT JOIN users u ON u.user_id = m.user_id
WHERE m.chat_id < 0
  AND m.user_id IS NOT NULL
  AND m.created_at >= NOW() - INTERVAL '7 days'
GROUP BY m.chat_id, c.title, m.user_id, u.first_name, u.last_name, u.username;

CREATE OR REPLACE VIEW analytics.dau_wau_mau AS
WITH days AS (
    SELECT generate_series(
               (CURRENT_DATE - INTERVAL '89 days')::DATE,
               CURRENT_DATE,
               INTERVAL '1 day'
           )::DATE AS day
)
SELECT
    d.day,
    COALESCE(m.dau, 0)              AS dau,
    COALESCE(m.active_chats_1d, 0)  AS active_chats_1d
FROM days d
LEFT JOIN (
    SELECT
        (m.created_at AT TIME ZONE 'Europe/Moscow')::DATE AS day,
        COUNT(DISTINCT m.user_id)                         AS dau,
        COUNT(DISTINCT m.chat_id)                         AS active_chats_1d
    FROM messages m
    WHERE m.created_at >= (CURRENT_DATE - INTERVAL '91 days')
      AND m.user_id IS NOT NULL
    GROUP BY 1
) m ON m.day = d.day;

CREATE OR REPLACE VIEW analytics.new_chats_daily AS
SELECT
    (c.created_at AT TIME ZONE 'Europe/Moscow')::DATE AS day,
    COUNT(*)                                          AS new_chats
FROM chats c
WHERE c.chat_id < 0
GROUP BY 1;

CREATE OR REPLACE VIEW analytics.feature_usage_daily AS
SELECT
    f.day,
    f.feature,
    f.source,
    SUM(f.ok_count)           AS ok_count,
    SUM(f.err_count)          AS err_count,
    COUNT(DISTINCT f.chat_id) AS active_chats
FROM analytics.feature_events_daily f
GROUP BY 1, 2, 3;

CREATE OR REPLACE VIEW analytics.feature_adoption AS
SELECT
    v.module_name,
    v.enabled_chats,
    t.total_active_chats
FROM (
    SELECT 'stats' AS module_name,
           COUNT(*) FILTER (WHERE module_stats) AS enabled_chats
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'reputation', COUNT(*) FILTER (WHERE module_reputation)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'quotes', COUNT(*) FILTER (WHERE module_quotes)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'daily', COUNT(*) FILTER (WHERE module_daily)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'challenges', COUNT(*) FILTER (WHERE module_challenges)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'fun', COUNT(*) FILTER (WHERE module_fun)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'miniapp', COUNT(*) FILTER (WHERE module_miniapp)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
    UNION ALL
    SELECT 'daily_summary', COUNT(*) FILTER (WHERE daily_summary_enabled)
    FROM chats WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
) v
CROSS JOIN (
    SELECT COUNT(*) AS total_active_chats
    FROM chats
    WHERE chat_id < 0 AND COALESCE(bot_status, '') NOT IN ('left', 'kicked')
) t;

CREATE OR REPLACE VIEW analytics.ia_daily AS
SELECT
    (j.created_at AT TIME ZONE 'Europe/Moscow')::DATE             AS day,
    COUNT(*)                                                      AS requests,
    COUNT(*) FILTER (WHERE j.status = 'ok')                       AS ok_count,
    COUNT(*) FILTER (WHERE j.status = 'quota_exceeded')           AS quota_exceeded_count,
    COUNT(*) FILTER (WHERE j.status NOT IN ('ok', 'cooldown', 'quota_exceeded'))
                                                                  AS err_count,
    COUNT(*) FILTER (WHERE j.has_topic)                           AS with_topic_count,
    COALESCE(ROUND(AVG(j.latency_ms)), 0)                         AS avg_latency_ms,
    COALESCE(SUM(j.tokens_in), 0)                                 AS tokens_in,
    COALESCE(SUM(j.tokens_out), 0)                                AS tokens_out,
    COUNT(DISTINCT j.chat_id)                                     AS active_chats
FROM analytics.ai_joke_runs j
GROUP BY 1;

CREATE OR REPLACE VIEW analytics.ai_summary_runs_v AS
SELECT
    r.summary_date,
    r.chat_id,
    c.title            AS chat_title,
    r.provider,
    r.model,
    r.effort,
    r.status,
    r.messages_considered,
    r.tokens_in,
    r.tokens_out,
    r.latency_ms,
    r.error_class,
    r.created_at
FROM analytics.ai_summary_runs r
LEFT JOIN chats c ON c.chat_id = r.chat_id;

-- 5. Safe slow_queries(): pg_stat_statements wrapper that degrades gracefully
--    when the extension is not installed (bare stock PostgreSQL 19).
CREATE OR REPLACE FUNCTION analytics.slow_queries()
RETURNS TABLE (
    calls                BIGINT,
    total_exec_time_ms   DOUBLE PRECISION,
    mean_exec_time_ms    DOUBLE PRECISION,
    rows                 BIGINT,
    query                TEXT
)
LANGUAGE plpgsql
STABLE
SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    v_schema TEXT;
BEGIN
    SELECT n.nspname
      INTO v_schema
      FROM pg_extension e
      JOIN pg_namespace n ON n.oid = e.extnamespace
     WHERE e.extname = 'pg_stat_statements'
     LIMIT 1;

    IF v_schema IS NULL THEN
        RETURN;
    END IF;

    BEGIN
        RETURN QUERY EXECUTE format(
            'SELECT s.calls, s.total_exec_time, s.mean_exec_time, s.rows, s.query
               FROM %I.pg_stat_statements s
              WHERE s.query NOT ILIKE ''%%pg_stat_statements%%''
              ORDER BY s.total_exec_time DESC
              LIMIT 50',
            v_schema
        );
    EXCEPTION WHEN OTHERS THEN
        RETURN;
    END;
END;
$$;

REVOKE EXECUTE ON FUNCTION analytics.slow_queries() FROM PUBLIC;

CREATE OR REPLACE VIEW analytics.slow_queries_v AS
SELECT * FROM analytics.slow_queries();
