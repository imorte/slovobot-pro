-- v1.9.7: daily game badge sticker retention ("lives until next draw").
-- Stores Telegram message_id + file_id of delivered winner badge stickers
-- (regular and same-day combo) per roll so the next draw can cleanly replace
-- yesterday's sticker (within Telegram's 48h delete window) and /day_stats +
-- the evening summary can re-show today's badges on demand.
-- Additive and idempotent: safe to re-run.

ALTER TABLE daily_game_rolls
    ADD COLUMN IF NOT EXISTS badge_message_id INTEGER,
    ADD COLUMN IF NOT EXISTS badge_file_id TEXT,
    ADD COLUMN IF NOT EXISTS combo_badge_message_id INTEGER,
    ADD COLUMN IF NOT EXISTS combo_badge_file_id TEXT;
