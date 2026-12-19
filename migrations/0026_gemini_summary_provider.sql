-- v1.9.5: allow OpenAI-compatible primary providers ("gemini", "custom") in
-- analytics.ai_summary_runs. Drops only single-column CHECK constraints on
-- `provider`, adds the new CHECK as NOT VALID under a bounded lock timeout,
-- and validates it with SHARE UPDATE EXCLUSIVE.
-- Additive and idempotent: safe to re-run.

DO $$
DECLARE
    con RECORD;
BEGIN
    SET LOCAL lock_timeout = '5s';

    FOR con IN
        SELECT c.conname
        FROM pg_constraint c
        JOIN pg_attribute a
          ON a.attrelid = c.conrelid
         AND a.attnum = ANY(c.conkey)
        WHERE c.conrelid = 'analytics.ai_summary_runs'::regclass
          AND c.contype = 'c'
          AND array_length(c.conkey, 1) = 1
          AND a.attname = 'provider'
    LOOP
        EXECUTE format('ALTER TABLE analytics.ai_summary_runs DROP CONSTRAINT %I', con.conname);
    END LOOP;

    ALTER TABLE analytics.ai_summary_runs
        ADD CONSTRAINT ai_summary_runs_provider_check
        CHECK (provider IN ('openai', 'zai', 'gemini', 'custom', 'local'))
        NOT VALID;

    ALTER TABLE analytics.ai_summary_runs
        VALIDATE CONSTRAINT ai_summary_runs_provider_check;
END
$$;
