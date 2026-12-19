-- v1.9.9: persist rendered evening daily summaries in `public` (strictly outside
-- `analytics` so `grafana_ro` never sees chat narrative text) for on-demand `/summary`.
-- Additive and idempotent: safe to re-run.

CREATE TABLE IF NOT EXISTS public.chat_daily_summaries (
    chat_id BIGINT NOT NULL REFERENCES chats(chat_id) ON DELETE CASCADE,
    summary_date DATE NOT NULL,
    html TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (chat_id, summary_date)
);

CREATE INDEX IF NOT EXISTS idx_chat_daily_summaries_created_at
    ON public.chat_daily_summaries (created_at);

REVOKE ALL ON public.chat_daily_summaries FROM PUBLIC;
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'grafana_ro') THEN
        EXECUTE 'REVOKE ALL ON public.chat_daily_summaries FROM grafana_ro';
    END IF;
END $$;
