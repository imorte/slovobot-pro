-- Idempotent psql script to provision the read-only Grafana PostgreSQL role.
-- Run as database owner/superuser:
--   psql "$DATABASE_URL" -v grafana_ro_password='...' -f deploy/monitoring/setup-grafana-ro.sql

\set ON_ERROR_STOP on

SELECT set_config('slovobot.grafana_ro_password', :'grafana_ro_password', false);

DO $do$
DECLARE
    v_pass TEXT := current_setting('slovobot.grafana_ro_password', true);
BEGIN
    IF v_pass IS NULL OR length(trim(v_pass)) = 0 THEN
        RAISE EXCEPTION 'grafana_ro_password psql variable must be set';
    END IF;

    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'grafana_ro') THEN
        EXECUTE format(
            'CREATE ROLE grafana_ro LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE CONNECTION LIMIT 3 PASSWORD %L',
            v_pass
        );
    ELSE
        EXECUTE format(
            'ALTER ROLE grafana_ro WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE CONNECTION LIMIT 3 PASSWORD %L',
            v_pass
        );
    END IF;
END
$do$;

-- Hard read-only + safety limits for every Grafana session.
ALTER ROLE grafana_ro SET default_transaction_read_only = on;
ALTER ROLE grafana_ro SET statement_timeout = '5s';

-- No access to raw tables in public schema (messages.text stays completely closed).
REVOKE CREATE ON SCHEMA public FROM PUBLIC;
REVOKE ALL ON SCHEMA public FROM grafana_ro;
REVOKE ALL ON ALL TABLES IN SCHEMA public FROM grafana_ro;

-- Read-only access strictly to analytics schema.
GRANT USAGE ON SCHEMA analytics TO grafana_ro;
GRANT SELECT ON ALL TABLES IN SCHEMA analytics TO grafana_ro;
GRANT EXECUTE ON FUNCTION analytics.slow_queries() TO grafana_ro;

-- Future tables/views created by the migration owner in analytics get SELECT automatically.
\if :{?migration_owner}
ALTER DEFAULT PRIVILEGES FOR ROLE :"migration_owner" IN SCHEMA analytics GRANT SELECT ON TABLES TO grafana_ro;
\else
ALTER DEFAULT PRIVILEGES IN SCHEMA analytics GRANT SELECT ON TABLES TO grafana_ro;
\endif
