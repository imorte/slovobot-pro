-- Shared LLM cost & monetization telemetry contract (aligned with dndbot)
-- plus persistent atomic AI quota enforcement (replacing RAM-only /ia daily cap).
-- Operational quota table lives in `public` (short 7-day retention);
-- privacy-safe aggregates and price catalog live in `analytics` (auto-readable by `grafana_ro`).

SET LOCAL lock_timeout = '5s';

-- 1. Versioned LLM price catalog (append new effective rows; never overwrite historical pricing).
--    Prices are USD per 1,000,000 tokens. `billing`:
--    - 'metered': real API spend (`cash_cost_musd = shadow_cost_musd`)
--    - 'subscription' | 'free': `cash_cost_musd = 0`, `shadow_cost_musd` tracks equivalent API value.
CREATE TABLE IF NOT EXISTS analytics.llm_price (
    provider            TEXT           NOT NULL
                        CHECK (provider IN ('openai', 'zai', 'gemini', 'custom', 'local')),
    model               TEXT           NOT NULL CHECK (length(model) BETWEEN 1 AND 64),
    valid_from          DATE           NOT NULL,
    billing             TEXT           NOT NULL
                        CHECK (billing IN ('metered', 'subscription', 'free')),
    in_usd_mtok         NUMERIC(10, 4) NOT NULL CHECK (in_usd_mtok >= 0),
    cached_in_usd_mtok  NUMERIC(10, 4) CHECK (cached_in_usd_mtok IS NULL OR cached_in_usd_mtok >= 0),
    out_usd_mtok        NUMERIC(10, 4) NOT NULL CHECK (out_usd_mtok >= 0),
    PRIMARY KEY (provider, model, valid_from)
);

-- Seed baseline reference prices (safe to override by inserting a newer valid_from row).
INSERT INTO analytics.llm_price (provider, model, valid_from, billing, in_usd_mtok, cached_in_usd_mtok, out_usd_mtok)
VALUES
    ('gemini', 'gemini-4-helium', '2026-01-01', 'metered',      0.1500, 0.0375,  0.6000),
    ('gemini', 'gemini-4-neon',   '2026-01-01', 'metered',      1.2500, 0.3125, 10.0000),
    ('zai',    'glm-5.3',         '2026-01-01', 'subscription', 0.6000, 0.1500,  2.2000),
    ('zai',    'glm-5.3-flash',   '2026-01-01', 'free',         0.1000, 0.0250,  0.4000),
    ('openai', 'gpt-6-luna',      '2026-01-01', 'subscription', 1.2500, 0.3125, 10.0000),
    ('openai', 'gpt-4o-mini',     '2026-01-01', 'metered',      0.1500, 0.0750,  0.6000)
ON CONFLICT (provider, model, valid_from) DO NOTHING;

-- 2. Daily aggregated LLM usage & cost (ZERO PII, ZERO chat_id/user_id; integer microdollars).
CREATE TABLE IF NOT EXISTS analytics.llm_usage_daily (
    day               DATE   NOT NULL,
    feature           TEXT   NOT NULL CHECK (feature IN ('ia', 'summary')),
    provider          TEXT   NOT NULL
                      CHECK (provider IN ('openai', 'zai', 'gemini', 'custom', 'local')),
    model             TEXT   NOT NULL CHECK (length(model) <= 64),
    outcome           TEXT   NOT NULL
                      CHECK (outcome IN ('ok', 'error', 'timeout', 'ratelimit', 'filtered')),
    plan              TEXT   NOT NULL DEFAULT 'free'
                      CHECK (plan IN ('free', 'supporter', 'chat_pass')),
    requests          INT    NOT NULL DEFAULT 0,
    input_tokens      BIGINT NOT NULL DEFAULT 0,
    cached_tokens     BIGINT NOT NULL DEFAULT 0,
    output_tokens     BIGINT NOT NULL DEFAULT 0,
    latency_ms_sum    BIGINT NOT NULL DEFAULT 0,
    shadow_cost_musd  BIGINT NOT NULL DEFAULT 0,
    cash_cost_musd    BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (day, feature, provider, model, outcome, plan)
);

CREATE INDEX IF NOT EXISTS idx_llm_usage_daily_day
    ON analytics.llm_usage_daily (day DESC);

-- 3. Monthly per-chat LLM demand & shadow cost (private chats collapsed to chat_id = 0; 13m retention).
CREATE TABLE IF NOT EXISTS analytics.llm_usage_chat_monthly (
    month             DATE   NOT NULL,
    chat_id           BIGINT NOT NULL,
    feature           TEXT   NOT NULL CHECK (feature IN ('ia', 'summary')),
    requests          INT    NOT NULL DEFAULT 0,
    denied            INT    NOT NULL DEFAULT 0,
    shadow_cost_musd  BIGINT NOT NULL DEFAULT 0,
    PRIMARY KEY (month, chat_id, feature)
);

CREATE INDEX IF NOT EXISTS idx_llm_usage_chat_monthly_month
    ON analytics.llm_usage_chat_monthly (month DESC, shadow_cost_musd DESC);

-- 4. Persistent atomic AI quotas (scope: 0=global, 1=chat, 2=user; 7-day rolling cleanup).
CREATE TABLE IF NOT EXISTS public.ai_quota_usage (
    day       DATE     NOT NULL,
    scope     SMALLINT NOT NULL CHECK (scope IN (0, 1, 2)),
    scope_id  BIGINT   NOT NULL,
    feature   TEXT     NOT NULL CHECK (feature IN ('ia', 'summary')),
    used      INT      NOT NULL DEFAULT 0,
    denied    INT      NOT NULL DEFAULT 0,
    PRIMARY KEY (day, scope, scope_id, feature)
);

CREATE INDEX IF NOT EXISTS idx_ai_quota_usage_day
    ON public.ai_quota_usage (day);

-- 5. Nightly product + cost KPI snapshot (never touched on the hot message path).
CREATE TABLE IF NOT EXISTS analytics.bot_kpi_daily (
    day                 DATE   PRIMARY KEY,
    active_chats        INT    NOT NULL DEFAULT 0,
    ai_active_chats     INT    NOT NULL DEFAULT 0,
    new_chats           INT    NOT NULL DEFAULT 0,
    left_chats          INT    NOT NULL DEFAULT 0,
    quota_denied_chats  INT    NOT NULL DEFAULT 0,
    quota_denied_users  INT    NOT NULL DEFAULT 0,
    shadow_cost_musd    BIGINT NOT NULL DEFAULT 0,
    cash_cost_musd      BIGINT NOT NULL DEFAULT 0,
    stars_gross         BIGINT NOT NULL DEFAULT 0
);

-- 6. Read-only Grafana helper views converting microdollars to USD & resolving group chat titles cheaply.
CREATE OR REPLACE VIEW analytics.llm_cost_daily_v AS
SELECT
    day,
    feature,
    provider,
    model,
    outcome,
    plan,
    requests,
    input_tokens,
    cached_tokens,
    output_tokens,
    latency_ms_sum,
    ROUND(shadow_cost_musd::NUMERIC / 1000000.0, 6) AS shadow_cost_usd,
    ROUND(cash_cost_musd::NUMERIC / 1000000.0, 6)   AS cash_cost_usd
FROM analytics.llm_usage_daily;

CREATE OR REPLACE VIEW analytics.chat_titles_v AS
SELECT chat_id, title
FROM chats
WHERE chat_id < 0;

-- 7. Explicitly grant SELECT on new analytics objects to grafana_ro (independent of ALTER DEFAULT PRIVILEGES).
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'grafana_ro') THEN
        GRANT USAGE ON SCHEMA analytics TO grafana_ro;
        GRANT SELECT ON
            analytics.llm_price,
            analytics.llm_usage_daily,
            analytics.llm_usage_chat_monthly,
            analytics.bot_kpi_daily,
            analytics.llm_cost_daily_v,
            analytics.chat_titles_v
        TO grafana_ro;
    END IF;
END
$$;
