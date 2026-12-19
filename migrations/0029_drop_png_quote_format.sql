-- Migrate legacy `png`/`image`/unknown quote output format settings to `webp`/`img`
-- and narrow the CHECK constraint now that `/q p` and `/q s` are removed.
-- Idempotent: safe to re-run.

UPDATE quote_settings
SET output_format = 'img'
WHERE output_format = 'image';

UPDATE quote_settings
SET output_format = 'webp'
WHERE output_format NOT IN ('webp', 'img');

ALTER TABLE quote_settings
    DROP CONSTRAINT IF EXISTS quote_settings_output_format_check;

ALTER TABLE quote_settings
    ADD CONSTRAINT quote_settings_output_format_check
    CHECK (output_format IN ('webp', 'img'));
