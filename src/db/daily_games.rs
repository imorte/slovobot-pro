use chrono::{DateTime, Datelike, NaiveDate, Utc};
use sqlx::{FromRow, PgPool};
use tracing::warn;

use crate::db::archive::UserRow;
use crate::error::{AppError, AppResult};
use crate::features::daily_games::{
    DEFAULT_ACTIVE_DAYS, DEFAULT_TIMEZONE, DailyComboRecord, DailyGameKind, DailyPoolMode,
    DailyRecordsSummary, DailyStatRow, DailyStatsPeriod, DailyStreakRecord, MIN_PLAYERS,
};

// Domain-separated salt for per-chat daily game advisory locks (distinct from chat migration locks).
pub const DAILY_GAME_LOCK_SALT: i64 = 0x517c_c1b7_2722_0a95_u64 as i64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DailyGameSettings {
    pub pool_mode: DailyPoolMode,
    pub active_days: i32,
    pub timezone: String,
    pub sticker_enabled: bool,
    pub pidor_enabled: bool,
    pub human_enabled: bool,
}

impl Default for DailyGameSettings {
    fn default() -> Self {
        Self {
            pool_mode: DailyPoolMode::Reg,
            active_days: DEFAULT_ACTIVE_DAYS,
            timezone: DEFAULT_TIMEZONE.to_owned(),
            sticker_enabled: true,
            pidor_enabled: true,
            human_enabled: true,
        }
    }
}

impl DailyGameSettings {
    pub fn is_game_enabled(&self, kind: DailyGameKind) -> bool {
        match kind {
            DailyGameKind::Pidor => self.pidor_enabled,
            DailyGameKind::Human => self.human_enabled,
        }
    }
}

#[derive(FromRow)]
struct SettingsRow {
    pool_mode: String,
    active_days: i32,
    timezone: String,
    sticker_enabled: bool,
    pidor_enabled: bool,
    human_enabled: bool,
}

impl From<SettingsRow> for DailyGameSettings {
    fn from(r: SettingsRow) -> Self {
        Self {
            pool_mode: DailyPoolMode::from_db(&r.pool_mode),
            active_days: r.active_days.clamp(1, 365),
            timezone: r.timezone,
            sticker_enabled: r.sticker_enabled,
            pidor_enabled: r.pidor_enabled,
            human_enabled: r.human_enabled,
        }
    }
}

pub async fn get_settings(pool: &PgPool, chat_id: i64) -> AppResult<DailyGameSettings> {
    let row = sqlx::query_as::<_, SettingsRow>(
        r#"
        SELECT pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
        FROM daily_game_settings
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(Into::into).unwrap_or_default())
}

pub async fn set_pool_mode(
    pool: &PgPool,
    chat_id: i64,
    mode: DailyPoolMode,
    active_days: Option<i32>,
) -> AppResult<DailyGameSettings> {
    let days = active_days.map(|d| d.clamp(1, 365));
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query_as::<_, SettingsRow>(
        r#"
        INSERT INTO daily_game_settings (chat_id, pool_mode, active_days, updated_at)
        VALUES ($1, $2, COALESCE($3, 30), NOW())
        ON CONFLICT (chat_id) DO UPDATE SET
            pool_mode = EXCLUDED.pool_mode,
            active_days = COALESCE($3, daily_game_settings.active_days),
            updated_at = NOW()
        RETURNING pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
        "#,
    )
    .bind(chat_id)
    .bind(mode.as_db())
    .bind(days)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.into())
}

/// Validate `timezone` against PostgreSQL's IANA `pg_timezone_names` and save it if valid.
/// Returns `Ok(None)` when the timezone name is unknown.
pub async fn set_timezone(
    pool: &PgPool,
    chat_id: i64,
    timezone: &str,
) -> AppResult<Option<DailyGameSettings>> {
    let canonical = sqlx::query_scalar::<_, String>(
        "SELECT name FROM pg_timezone_names WHERE lower(name) = lower($1) LIMIT 1",
    )
    .bind(timezone.trim())
    .fetch_optional(pool)
    .await?;

    let Some(canonical_tz) = canonical else {
        return Ok(None);
    };

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query_as::<_, SettingsRow>(
        r#"
        INSERT INTO daily_game_settings (chat_id, timezone, updated_at)
        VALUES ($1, $2, NOW())
        ON CONFLICT (chat_id) DO UPDATE SET
            timezone = EXCLUDED.timezone,
            updated_at = NOW()
        RETURNING pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
        "#,
    )
    .bind(chat_id)
    .bind(&canonical_tz)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(row.into()))
}

pub async fn set_sticker_enabled(
    pool: &PgPool,
    chat_id: i64,
    enabled: bool,
) -> AppResult<DailyGameSettings> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query_as::<_, SettingsRow>(
        r#"
        INSERT INTO daily_game_settings (chat_id, sticker_enabled, updated_at)
        VALUES ($1, $2, NOW())
        ON CONFLICT (chat_id) DO UPDATE SET
            sticker_enabled = EXCLUDED.sticker_enabled,
            updated_at = NOW()
        RETURNING pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
        "#,
    )
    .bind(chat_id)
    .bind(enabled)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(row.into())
}

pub async fn set_game_enabled(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    enabled: bool,
) -> AppResult<DailyGameSettings> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;
    let row = match kind {
        DailyGameKind::Pidor => {
            sqlx::query_as::<_, SettingsRow>(
                r#"
                INSERT INTO daily_game_settings (chat_id, pidor_enabled, updated_at)
                VALUES ($1, $2, NOW())
                ON CONFLICT (chat_id) DO UPDATE SET
                    pidor_enabled = EXCLUDED.pidor_enabled,
                    updated_at = NOW()
                RETURNING pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
                "#,
            )
            .bind(chat_id)
            .bind(enabled)
            .fetch_one(&mut *tx)
            .await?
        }
        DailyGameKind::Human => {
            sqlx::query_as::<_, SettingsRow>(
                r#"
                INSERT INTO daily_game_settings (chat_id, human_enabled, updated_at)
                VALUES ($1, $2, NOW())
                ON CONFLICT (chat_id) DO UPDATE SET
                    human_enabled = EXCLUDED.human_enabled,
                    updated_at = NOW()
                RETURNING pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
                "#,
            )
            .bind(chat_id)
            .bind(enabled)
            .fetch_one(&mut *tx)
            .await?
        }
    };
    tx.commit().await?;
    Ok(row.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterOutcome {
    Registered,
    Rejoined,
    AlreadyRegistered,
}

/// Atomically register or rejoin a participant using PostgreSQL 19 `RETURNING OLD.*`,
/// completely eliminating `23505` race conditions on concurrent first-time `/reg` calls.
pub async fn register_participant(
    pool: &PgPool,
    chat_id: i64,
    user_id: i64,
) -> AppResult<RegisterOutcome> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;
    let (old_registered, old_opted_out): (Option<bool>, Option<bool>) = sqlx::query_as(
        r#"
        INSERT INTO daily_game_participants (chat_id, user_id, registered, opted_out, updated_at)
        VALUES ($1, $2, TRUE, FALSE, NOW())
        ON CONFLICT (chat_id, user_id) DO UPDATE SET
            registered = TRUE,
            opted_out = FALSE,
            updated_at = NOW()
        RETURNING OLD.registered, OLD.opted_out
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let outcome = match (old_registered, old_opted_out) {
        (None, None) => RegisterOutcome::Registered,
        (Some(true), Some(false)) => RegisterOutcome::AlreadyRegistered,
        _ => RegisterOutcome::Rejoined,
    };
    Ok(outcome)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnregisterOutcome {
    Unregistered,
    AlreadyUnregistered,
}

/// Atomically opt out a participant (respected in BOTH `Reg` and `Active` pool modes).
pub async fn unregister_participant(
    pool: &PgPool,
    chat_id: i64,
    user_id: i64,
) -> AppResult<UnregisterOutcome> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;
    let (old_registered, old_opted_out): (Option<bool>, Option<bool>) = sqlx::query_as(
        r#"
        INSERT INTO daily_game_participants (chat_id, user_id, registered, opted_out, updated_at)
        VALUES ($1, $2, FALSE, TRUE, NOW())
        ON CONFLICT (chat_id, user_id) DO UPDATE SET
            registered = FALSE,
            opted_out = TRUE,
            updated_at = NOW()
        RETURNING OLD.registered, OLD.opted_out
        "#,
    )
    .bind(chat_id)
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;

    let outcome = match (old_registered, old_opted_out) {
        (Some(false), Some(true)) => UnregisterOutcome::AlreadyUnregistered,
        _ => UnregisterOutcome::Unregistered,
    };
    Ok(outcome)
}

pub async fn count_registered(pool: &PgPool, chat_id: i64) -> AppResult<i64> {
    let count = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)
        FROM daily_game_participants p
        JOIN users u ON u.user_id = p.user_id
        WHERE p.chat_id = $1 AND p.registered = TRUE AND p.opted_out = FALSE AND NOT u.is_bot
        "#,
    )
    .bind(chat_id)
    .fetch_one(pool)
    .await?;
    Ok(count)
}

#[derive(Debug, Clone)]
pub struct DailyRollRecord {
    pub roll_date: NaiveDate,
    pub winner: UserRow,
    pub total_wins: i64,
    pub streak_len: i32,
    pub is_combo: bool,
    pub revealed: bool,
}

#[derive(Debug, Clone)]
pub enum PrepareRollOutcome {
    Disabled,
    AlreadyRolled(DailyRollRecord),
    /// Another worker or instance currently holds an active reveal lease for today's roll.
    InProgress,
    /// A roll was previously committed and its reveal lease expired/was released; this caller
    /// atomically claimed a fenced recovery lease and must deliver the announcement.
    PendingReveal {
        record: DailyRollRecord,
        sticker_enabled: bool,
        lease_token: String,
    },
    NotEnoughPlayers {
        have: usize,
        need: usize,
        pool_mode: DailyPoolMode,
        active_days: i32,
        auto_registered_caller: bool,
        caller_opted_out: bool,
    },
    Candidates {
        settings: DailyGameSettings,
        roll_date: NaiveDate,
        candidates: Vec<UserRow>,
        auto_registered_caller: bool,
        opposite_winner_id: Option<i64>,
    },
}

#[derive(FromRow)]
struct ExistingRollRow {
    roll_date: NaiveDate,
    winner_user_id: i64,
    streak_len: i32,
    is_combo: bool,
    revealed: bool,
    username: Option<String>,
    first_name: String,
    last_name: Option<String>,
    is_bot: bool,
    total_wins: i64,
}

impl From<ExistingRollRow> for DailyRollRecord {
    fn from(r: ExistingRollRow) -> Self {
        Self {
            roll_date: r.roll_date,
            winner: UserRow {
                user_id: r.winner_user_id,
                username: r.username,
                first_name: r.first_name,
                last_name: r.last_name,
                is_bot: r.is_bot,
            },
            total_wins: r.total_wins,
            streak_len: r.streak_len,
            is_combo: r.is_combo,
            revealed: r.revealed,
        }
    }
}

const REVEAL_LEASE_SECONDS: i32 = 30;

fn is_invalid_timezone_sqlx_error(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some("22023")
    )
}

async fn local_date_in_tz(pool: &PgPool, now: DateTime<Utc>, tz: &str) -> AppResult<NaiveDate> {
    match sqlx::query_scalar::<_, NaiveDate>("SELECT ($1::timestamptz AT TIME ZONE $2)::date")
        .bind(now)
        .bind(tz)
        .fetch_one(pool)
        .await
    {
        Ok(d) => Ok(d),
        Err(err) if is_invalid_timezone_sqlx_error(&err) => {
            warn!(timezone = tz, error = %err, "stored timezone invalid (SQLSTATE 22023); falling back to default");
            let d = sqlx::query_scalar::<_, NaiveDate>(
                "SELECT ($1::timestamptz AT TIME ZONE $2)::date",
            )
            .bind(now)
            .bind(DEFAULT_TIMEZONE)
            .fetch_one(pool)
            .await?;
            Ok(d)
        }
        Err(err) => Err(err.into()),
    }
}

async fn local_date_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    now: DateTime<Utc>,
    tz: &str,
) -> AppResult<NaiveDate> {
    sqlx::query("SAVEPOINT tz_check").execute(&mut **tx).await?;
    match sqlx::query_scalar::<_, NaiveDate>("SELECT ($1::timestamptz AT TIME ZONE $2)::date")
        .bind(now)
        .bind(tz)
        .fetch_one(&mut **tx)
        .await
    {
        Ok(d) => {
            sqlx::query("RELEASE SAVEPOINT tz_check")
                .execute(&mut **tx)
                .await?;
            Ok(d)
        }
        Err(err) if is_invalid_timezone_sqlx_error(&err) => {
            sqlx::query("ROLLBACK TO SAVEPOINT tz_check")
                .execute(&mut **tx)
                .await?;
            sqlx::query("RELEASE SAVEPOINT tz_check")
                .execute(&mut **tx)
                .await?;
            warn!(
                timezone = tz,
                "stored timezone invalid (SQLSTATE 22023); falling back to default"
            );
            let d = sqlx::query_scalar::<_, NaiveDate>(
                "SELECT ($1::timestamptz AT TIME ZONE $2)::date",
            )
            .bind(now)
            .bind(DEFAULT_TIMEZONE)
            .fetch_one(&mut **tx)
            .await?;
            Ok(d)
        }
        Err(err) => Err(err.into()),
    }
}

async fn fetch_existing_roll(
    exec: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
) -> AppResult<Option<DailyRollRecord>> {
    let row = sqlx::query_as::<_, ExistingRollRow>(
        r#"
        SELECT
            r.roll_date,
            r.winner_user_id,
            r.streak_len,
            (
                r.is_combo
                AND EXISTS (
                    SELECT 1
                    FROM daily_game_rolls ro
                    WHERE ro.chat_id = r.chat_id
                      AND ro.roll_date = r.roll_date
                      AND ro.game_kind <> r.game_kind
                      AND ro.winner_user_id = r.winner_user_id
                      AND ro.revealed = TRUE
                )
            ) AS is_combo,
            r.revealed,
            u.username,
            u.first_name,
            u.last_name,
            u.is_bot,
            (
                SELECT COUNT(*)::bigint
                FROM daily_game_rolls r2
                WHERE r2.chat_id = r.chat_id
                  AND r2.game_kind = r.game_kind
                  AND r2.winner_user_id = r.winner_user_id
                  AND (r2.revealed = TRUE OR r2.roll_date = r.roll_date)
            ) AS total_wins
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1 AND r.game_kind = $2 AND r.roll_date = $3
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .fetch_optional(exec)
    .await?;
    Ok(row.map(Into::into))
}

async fn fetch_latest_roll(
    exec: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    chat_id: i64,
    kind: DailyGameKind,
) -> AppResult<Option<DailyRollRecord>> {
    let row = sqlx::query_as::<_, ExistingRollRow>(
        r#"
        SELECT
            r.roll_date,
            r.winner_user_id,
            r.streak_len,
            (
                r.is_combo
                AND EXISTS (
                    SELECT 1
                    FROM daily_game_rolls ro
                    WHERE ro.chat_id = r.chat_id
                      AND ro.roll_date = r.roll_date
                      AND ro.game_kind <> r.game_kind
                      AND ro.winner_user_id = r.winner_user_id
                      AND ro.revealed = TRUE
                )
            ) AS is_combo,
            r.revealed,
            u.username,
            u.first_name,
            u.last_name,
            u.is_bot,
            (
                SELECT COUNT(*)::bigint
                FROM daily_game_rolls r2
                WHERE r2.chat_id = r.chat_id
                  AND r2.game_kind = r.game_kind
                  AND r2.winner_user_id = r.winner_user_id
                  AND (r2.revealed = TRUE OR r2.roll_date = r.roll_date)
            ) AS total_wins
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1 AND r.game_kind = $2
        ORDER BY r.roll_date DESC
        LIMIT 1
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .fetch_optional(exec)
    .await?;
    Ok(row.map(Into::into))
}

async fn try_claim_pending_reveal(
    exec: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
) -> AppResult<Option<String>> {
    let token = sqlx::query_scalar::<_, String>(
        r#"
        UPDATE daily_game_rolls
        SET reveal_lease_until = NOW() + make_interval(secs => $4),
            reveal_lease_token = gen_random_uuid()
        WHERE chat_id = $1
          AND game_kind = $2
          AND roll_date = $3
          AND revealed = FALSE
          AND (reveal_lease_until IS NULL OR reveal_lease_until <= NOW())
        RETURNING reveal_lease_token::text
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .bind(REVEAL_LEASE_SECONDS)
    .fetch_optional(exec)
    .await?;
    Ok(token)
}

/// Phase A (no advisory lock held across Telegram network I/O):
/// 1. Checks game enabled and whether today's (or a future TZ-shifted) roll already exists.
/// 2. In `Reg` mode, atomically auto-registers a first-time caller (`ON CONFLICT DO NOTHING`)
///    BEFORE counting candidates so two newcomers invoking `/pidor` sequentially form a pool,
///    while strictly respecting any explicit `/unreg` (`opted_out = TRUE`).
/// 3. Fetches chat-scoped eligible candidates using indexed queries (never scanning global `users`).
pub async fn prepare_daily_roll(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    caller_user_id: Option<i64>,
    now: DateTime<Utc>,
) -> AppResult<PrepareRollOutcome> {
    let settings = get_settings(pool, chat_id).await?;
    if !settings.is_game_enabled(kind) {
        return Ok(PrepareRollOutcome::Disabled);
    }

    let roll_date = local_date_in_tz(pool, now, &settings.timezone).await?;
    if let Some(latest) = fetch_latest_roll(pool, chat_id, kind).await?
        && latest.roll_date >= roll_date
    {
        if latest.revealed {
            return Ok(PrepareRollOutcome::AlreadyRolled(latest));
        }
        if let Some(lease_token) =
            try_claim_pending_reveal(pool, chat_id, kind, latest.roll_date).await?
        {
            return Ok(PrepareRollOutcome::PendingReveal {
                record: latest,
                sticker_enabled: settings.sticker_enabled,
                lease_token,
            });
        }
        if let Some(refreshed) = fetch_existing_roll(pool, chat_id, kind, latest.roll_date).await?
            && refreshed.revealed
        {
            return Ok(PrepareRollOutcome::AlreadyRolled(refreshed));
        }
        return Ok(PrepareRollOutcome::InProgress);
    }

    let mut auto_registered_caller = false;
    let mut caller_opted_out = false;
    if settings.pool_mode == DailyPoolMode::Reg
        && let Some(uid) = caller_user_id
    {
        // Insert only if the user has never interacted with daily games in this chat;
        // an explicit `/unreg` (`opted_out = TRUE`) is NEVER silently overridden.
        let inserted = sqlx::query(
            r#"
            INSERT INTO daily_game_participants (chat_id, user_id, registered, opted_out, updated_at)
            SELECT $1, $2, TRUE, FALSE, NOW()
            WHERE EXISTS (SELECT 1 FROM users WHERE user_id = $2 AND NOT is_bot)
            ON CONFLICT (chat_id, user_id) DO NOTHING
            "#,
        )
        .bind(chat_id)
        .bind(uid)
        .execute(pool)
        .await?;
        auto_registered_caller = inserted.rows_affected() > 0;

        if !auto_registered_caller {
            caller_opted_out = sqlx::query_scalar::<_, bool>(
                "SELECT COALESCE((SELECT opted_out FROM daily_game_participants WHERE chat_id = $1 AND user_id = $2), FALSE)",
            )
            .bind(chat_id)
            .bind(uid)
            .fetch_one(pool)
            .await?;
        }
    }

    let candidates = fetch_eligible_candidates(pool, chat_id, &settings, now).await?;
    if candidates.len() < MIN_PLAYERS {
        return Ok(PrepareRollOutcome::NotEnoughPlayers {
            have: candidates.len(),
            need: MIN_PLAYERS,
            pool_mode: settings.pool_mode,
            active_days: settings.active_days,
            auto_registered_caller,
            caller_opted_out,
        });
    }

    let opposite_winner_id = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT winner_user_id
        FROM daily_game_rolls
        WHERE chat_id = $1 AND game_kind = $2 AND roll_date = $3
        LIMIT 1
        "#,
    )
    .bind(chat_id)
    .bind(kind.other().as_db())
    .bind(roll_date)
    .fetch_optional(pool)
    .await?;

    Ok(PrepareRollOutcome::Candidates {
        settings,
        roll_date,
        candidates,
        auto_registered_caller,
        opposite_winner_id,
    })
}

async fn fetch_eligible_candidates(
    exec: impl sqlx::Executor<'_, Database = sqlx::Postgres>,
    chat_id: i64,
    settings: &DailyGameSettings,
    now: DateTime<Utc>,
) -> AppResult<Vec<UserRow>> {
    let rows = match settings.pool_mode {
        DailyPoolMode::Reg => {
            sqlx::query_as::<_, UserRow>(
                r#"
                SELECT u.user_id, u.username, u.first_name, u.last_name, u.is_bot
                FROM daily_game_participants p
                JOIN users u ON u.user_id = p.user_id
                WHERE p.chat_id = $1
                  AND p.registered = TRUE
                  AND p.opted_out = FALSE
                  AND NOT u.is_bot
                ORDER BY u.user_id
                "#,
            )
            .bind(chat_id)
            .fetch_all(exec)
            .await?
        }
        DailyPoolMode::Active => {
            sqlx::query_as::<_, UserRow>(
                r#"
                WITH eligible_ids AS (
                    SELECT DISTINCT m.user_id
                    FROM messages m
                    WHERE m.chat_id = $1
                      AND m.user_id IS NOT NULL
                      AND m.created_at >= $2 - make_interval(days => $3)
                    UNION
                    SELECT p.user_id
                    FROM daily_game_participants p
                    WHERE p.chat_id = $1
                      AND p.registered = TRUE
                      AND p.opted_out = FALSE
                )
                SELECT u.user_id, u.username, u.first_name, u.last_name, u.is_bot
                FROM eligible_ids e
                JOIN users u ON u.user_id = e.user_id
                WHERE NOT u.is_bot
                  AND NOT EXISTS (
                      SELECT 1
                      FROM daily_game_participants p_out
                      WHERE p_out.chat_id = $1
                        AND p_out.user_id = e.user_id
                        AND p_out.opted_out = TRUE
                  )
                ORDER BY u.user_id
                "#,
            )
            .bind(chat_id)
            .bind(now)
            .bind(settings.active_days)
            .fetch_all(exec)
            .await?
        }
    };
    Ok(rows)
}

#[derive(Debug, Clone)]
pub enum CommitRollOutcome {
    Disabled,
    AlreadyRolled(DailyRollRecord),
    /// Another worker or instance already committed today's roll and holds an active reveal lease.
    InProgress,
    PendingReveal {
        record: DailyRollRecord,
        sticker_enabled: bool,
        lease_token: String,
    },
    /// Eligibility or pool settings changed between Phase A and Phase C; caller should retry once.
    RetryNeeded,
    Rolled {
        record: DailyRollRecord,
        sticker_enabled: bool,
        lease_token: String,
    },
}

/// Phase C (short atomic transaction under per-chat advisory lock):
/// Re-verifies game enabled, monotonic roll_date, winner eligibility & min pool size, computes
/// consecutive streak and same-day dual-title combo (against revealed opposite-game rolls only),
/// and persists the roll as `revealed = FALSE` with an exclusive reveal lease.
pub async fn commit_daily_roll(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    chosen_winner_id: i64,
    caller_user_id: Option<i64>,
    now: DateTime<Utc>,
) -> AppResult<CommitRollOutcome> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;

    let settings = sqlx::query_as::<_, SettingsRow>(
        r#"
        SELECT pool_mode, active_days, timezone, sticker_enabled, pidor_enabled, human_enabled
        FROM daily_game_settings
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?
    .map(DailyGameSettings::from)
    .unwrap_or_default();

    if !settings.is_game_enabled(kind) {
        tx.rollback().await?;
        return Ok(CommitRollOutcome::Disabled);
    }

    let roll_date = local_date_in_tx(&mut tx, now, &settings.timezone).await?;
    // Guard against both concurrent double-rolls and admin TZ flips back into the past.
    if let Some(latest) = fetch_latest_roll(&mut *tx, chat_id, kind).await?
        && latest.roll_date >= roll_date
    {
        if latest.revealed {
            tx.commit().await?;
            return Ok(CommitRollOutcome::AlreadyRolled(latest));
        }
        let claimed = try_claim_pending_reveal(&mut *tx, chat_id, kind, latest.roll_date).await?;
        tx.commit().await?;
        return match claimed {
            Some(lease_token) => Ok(CommitRollOutcome::PendingReveal {
                record: latest,
                sticker_enabled: settings.sticker_enabled,
                lease_token,
            }),
            None => Ok(CommitRollOutcome::InProgress),
        };
    }

    // Re-verify under lock that `chosen_winner_id` is still eligible and pool has >= MIN_PLAYERS.
    let current_candidates = fetch_eligible_candidates(&mut *tx, chat_id, &settings, now).await?;
    if current_candidates.len() < MIN_PLAYERS
        || !current_candidates
            .iter()
            .any(|c| c.user_id == chosen_winner_id)
    {
        tx.rollback().await?;
        return Ok(CommitRollOutcome::RetryNeeded);
    }

    let prev_roll = sqlx::query_as::<_, (i64, i32)>(
        r#"
        SELECT winner_user_id, streak_len
        FROM daily_game_rolls
        WHERE chat_id = $1 AND game_kind = $2 AND roll_date < $3 AND revealed = TRUE
        ORDER BY roll_date DESC
        LIMIT 1
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .fetch_optional(&mut *tx)
    .await?;

    let streak_len = match prev_roll {
        Some((prev_uid, prev_streak)) if prev_uid == chosen_winner_id => prev_streak + 1,
        _ => 1,
    };

    // Only treat same-day combo as visible now if the opposite game is ALREADY revealed;
    // do NOT mutate the opposite row's `is_combo` until THIS roll is revealed too (anti-spoiler).
    let other_revealed_same_winner = sqlx::query_scalar::<_, bool>(
        r#"
        SELECT EXISTS(
            SELECT 1
            FROM daily_game_rolls
            WHERE chat_id = $1
              AND game_kind = $2
              AND roll_date = $3
              AND winner_user_id = $4
              AND revealed = TRUE
        )
        "#,
    )
    .bind(chat_id)
    .bind(kind.other().as_db())
    .bind(roll_date)
    .bind(chosen_winner_id)
    .fetch_one(&mut *tx)
    .await?;

    let lease_token = sqlx::query_scalar::<_, String>(
        r#"
        INSERT INTO daily_game_rolls (
            chat_id, game_kind, roll_date, winner_user_id, triggered_by_user_id,
            streak_len, is_combo, revealed, reveal_lease_until, reveal_lease_token, created_at
        )
        VALUES ($1, $2, $3, $4, $5, $6, $7, FALSE, NOW() + make_interval(secs => $8), gen_random_uuid(), $9)
        RETURNING reveal_lease_token::text
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .bind(chosen_winner_id)
    .bind(caller_user_id)
    .bind(streak_len)
    .bind(other_revealed_same_winner)
    .bind(REVEAL_LEASE_SECONDS)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;

    let record = fetch_existing_roll(&mut *tx, chat_id, kind, roll_date)
        .await?
        .ok_or_else(|| {
            AppError::Other(anyhow::anyhow!(
                "daily_game_rolls row missing immediately after insert"
            ))
        })?;

    tx.commit().await?;
    Ok(CommitRollOutcome::Rolled {
        record,
        sticker_enabled: settings.sticker_enabled,
        lease_token,
    })
}

/// Extend the active reveal lease right before sending the final winner ping. Returns `false`
/// if our lease expired and another worker took over (caller must abort without sending reveal).
pub async fn renew_daily_roll_lease(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
    lease_token: &str,
) -> AppResult<bool> {
    let res = sqlx::query(
        r#"
        UPDATE daily_game_rolls
        SET reveal_lease_until = NOW() + make_interval(secs => $5)
        WHERE chat_id = $1
          AND game_kind = $2
          AND roll_date = $3
          AND revealed = FALSE
          AND reveal_lease_token = $4::uuid
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .bind(lease_token)
    .bind(REVEAL_LEASE_SECONDS)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Mark a committed daily roll as revealed after confirmed Telegram delivery (fenced by
/// `lease_token`), clearing its lease and finalizing `is_combo = TRUE` on both games of that date
/// if both are now revealed with the same winner.
///
/// Returns `Ok(true)` if this reveal newly completed a same-day dual-title combo (e.g. when both
/// games ran concurrently and neither had `is_combo = true` at commit time).
pub async fn mark_daily_roll_revealed(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
    lease_token: &str,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(chat_id ^ DAILY_GAME_LOCK_SALT)
        .execute(&mut *tx)
        .await?;

    let row = sqlx::query_as::<_, (i64, bool)>(
        r#"
        UPDATE daily_game_rolls
        SET revealed = TRUE, reveal_lease_until = NULL, reveal_lease_token = NULL
        WHERE chat_id = $1
          AND game_kind = $2
          AND roll_date = $3
          AND revealed = FALSE
          AND reveal_lease_token = $4::uuid
        RETURNING winner_user_id, is_combo
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .bind(lease_token)
    .fetch_optional(&mut *tx)
    .await?;

    let mut newly_completed_combo = false;
    if let Some((winner_id, had_combo)) = row {
        let other_revealed_same = sqlx::query_scalar::<_, bool>(
            r#"
            SELECT EXISTS(
                SELECT 1
                FROM daily_game_rolls
                WHERE chat_id = $1
                  AND game_kind = $2
                  AND roll_date = $3
                  AND winner_user_id = $4
                  AND revealed = TRUE
            )
            "#,
        )
        .bind(chat_id)
        .bind(kind.other().as_db())
        .bind(roll_date)
        .bind(winner_id)
        .fetch_one(&mut *tx)
        .await?;

        if other_revealed_same {
            sqlx::query(
                r#"
                UPDATE daily_game_rolls
                SET is_combo = TRUE
                WHERE chat_id = $1
                  AND roll_date = $2
                  AND winner_user_id = $3
                  AND revealed = TRUE
                "#,
            )
            .bind(chat_id)
            .bind(roll_date)
            .bind(winner_id)
            .execute(&mut *tx)
            .await?;
            newly_completed_combo = !had_combo;
        }
    }

    tx.commit().await?;
    Ok(newly_completed_combo)
}

/// Release an unrevealed roll's active lease immediately after a failed reveal delivery,
/// strictly fenced by `lease_token` so an expired worker can never clear another owner's lease.
pub async fn release_daily_roll_lease(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
    lease_token: &str,
) -> AppResult<()> {
    sqlx::query(
        r#"
        UPDATE daily_game_rolls
        SET reveal_lease_until = NULL, reveal_lease_token = NULL
        WHERE chat_id = $1
          AND game_kind = $2
          AND roll_date = $3
          AND revealed = FALSE
          AND reveal_lease_token = $4::uuid
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(roll_date)
    .bind(lease_token)
    .execute(pool)
    .await?;
    Ok(())
}

/// Records the delivered badge sticker's Telegram message id and file id on the roll row.
pub async fn record_roll_badge(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
    is_combo: bool,
    message_id: i32,
    file_id: Option<&str>,
) -> AppResult<()> {
    if is_combo {
        sqlx::query(
            r#"
            UPDATE daily_game_rolls
            SET combo_badge_message_id = $4,
                combo_badge_file_id = $5
            WHERE chat_id = $1 AND game_kind = $2 AND roll_date = $3
            "#,
        )
        .bind(chat_id)
        .bind(kind.as_db())
        .bind(roll_date)
        .bind(message_id)
        .bind(file_id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            r#"
            UPDATE daily_game_rolls
            SET badge_message_id = $4,
                badge_file_id = $5
            WHERE chat_id = $1 AND game_kind = $2 AND roll_date = $3
            "#,
        )
        .bind(chat_id)
        .bind(kind.as_db())
        .bind(roll_date)
        .bind(message_id)
        .bind(file_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Atomically selects and clears stored badge message ids for earlier rolls of this game
/// within the last 2 days (Telegram's 48h delete window).
pub async fn take_previous_badge_message_ids(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    before_date: NaiveDate,
) -> AppResult<Vec<i32>> {
    let rows = sqlx::query_as::<_, (Option<i32>, Option<i32>)>(
        r#"
        WITH prev AS (
            SELECT chat_id, game_kind, roll_date, badge_message_id, combo_badge_message_id
            FROM daily_game_rolls
            WHERE chat_id = $1
              AND game_kind = $2
              AND roll_date < $3
              AND roll_date >= ($3 - 2)
              AND (badge_message_id IS NOT NULL OR combo_badge_message_id IS NOT NULL)
            FOR UPDATE
        )
        UPDATE daily_game_rolls r
        SET badge_message_id = NULL,
            combo_badge_message_id = NULL
        FROM prev
        WHERE r.chat_id = prev.chat_id
          AND r.game_kind = prev.game_kind
          AND r.roll_date = prev.roll_date
        RETURNING prev.badge_message_id, prev.combo_badge_message_id
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(before_date)
    .fetch_all(pool)
    .await?;

    let mut ids = Vec::with_capacity(rows.len() * 2);
    for (regular, combo) in rows {
        if let Some(id) = regular {
            ids.push(id);
        }
        if let Some(id) = combo {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Revealed roll + stored badge file ids, ready for on-demand re-send or re-render fallback.
#[derive(Debug, Clone)]
pub struct RevealedRollBadge {
    pub kind: DailyGameKind,
    pub record: DailyRollRecord,
    pub badge_file_id: Option<String>,
    pub combo_badge_file_id: Option<String>,
}

/// All revealed rolls for one chat-local date, ordered by `game_kind` (`human`, `pidor`).
pub async fn list_date_revealed_badges(
    pool: &PgPool,
    chat_id: i64,
    roll_date: NaiveDate,
) -> AppResult<Vec<RevealedRollBadge>> {
    #[derive(FromRow)]
    struct Row {
        game_kind: String,
        roll_date: NaiveDate,
        winner_user_id: i64,
        streak_len: i32,
        is_combo: bool,
        revealed: bool,
        username: Option<String>,
        first_name: String,
        last_name: Option<String>,
        is_bot: bool,
        total_wins: i64,
        badge_file_id: Option<String>,
        combo_badge_file_id: Option<String>,
    }

    let rows = sqlx::query_as::<_, Row>(
        r#"
        SELECT
            r.game_kind,
            r.roll_date,
            r.winner_user_id,
            r.streak_len,
            (
                r.is_combo
                AND EXISTS (
                    SELECT 1
                    FROM daily_game_rolls ro
                    WHERE ro.chat_id = r.chat_id
                      AND ro.roll_date = r.roll_date
                      AND ro.game_kind <> r.game_kind
                      AND ro.winner_user_id = r.winner_user_id
                      AND ro.revealed = TRUE
                )
            ) AS is_combo,
            r.revealed,
            u.username,
            u.first_name,
            u.last_name,
            u.is_bot,
            (
                SELECT COUNT(*)::bigint
                FROM daily_game_rolls r2
                WHERE r2.chat_id = r.chat_id
                  AND r2.game_kind = r.game_kind
                  AND r2.winner_user_id = r.winner_user_id
                  AND r2.roll_date <= r.roll_date
                  AND (r2.revealed = TRUE OR r2.roll_date = r.roll_date)
            ) AS total_wins,
            r.badge_file_id,
            r.combo_badge_file_id
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1
          AND r.roll_date = $2
          AND r.revealed = TRUE
        ORDER BY r.game_kind
        "#,
    )
    .bind(chat_id)
    .bind(roll_date)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let Some(kind) = DailyGameKind::from_db(&r.game_kind) else {
            continue;
        };
        out.push(RevealedRollBadge {
            kind,
            record: DailyRollRecord {
                roll_date: r.roll_date,
                winner: UserRow {
                    user_id: r.winner_user_id,
                    username: r.username,
                    first_name: r.first_name,
                    last_name: r.last_name,
                    is_bot: r.is_bot,
                },
                total_wins: r.total_wins,
                streak_len: r.streak_len,
                is_combo: r.is_combo,
                revealed: r.revealed,
            },
            badge_file_id: r.badge_file_id,
            combo_badge_file_id: r.combo_badge_file_id,
        });
    }
    Ok(out)
}

/// Persists a freshly re-rendered badge file id without modifying `badge_message_id`.
pub async fn update_roll_badge_file_id(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    roll_date: NaiveDate,
    is_combo: bool,
    file_id: &str,
) -> AppResult<()> {
    if is_combo {
        sqlx::query(
            r#"
            UPDATE daily_game_rolls
            SET combo_badge_file_id = $4
            WHERE chat_id = $1 AND game_kind = $2 AND roll_date = $3
            "#,
        )
        .bind(chat_id)
        .bind(kind.as_db())
        .bind(roll_date)
        .bind(file_id)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            r#"
            UPDATE daily_game_rolls
            SET badge_file_id = $4
            WHERE chat_id = $1 AND game_kind = $2 AND roll_date = $3
            "#,
        )
        .bind(chat_id)
        .bind(kind.as_db())
        .bind(roll_date)
        .bind(file_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[derive(FromRow)]
struct StatSqlRow {
    user_id: i64,
    username: Option<String>,
    first_name: String,
    last_name: Option<String>,
    is_bot: bool,
    wins: i64,
}

pub struct DailyStatsResult {
    pub period_title: String,
    pub entries: Vec<DailyStatRow>,
    pub total_rolls: i64,
    pub pool_label: String,
}

pub async fn get_stats(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
    period: DailyStatsPeriod,
    now: DateTime<Utc>,
) -> AppResult<DailyStatsResult> {
    let settings = get_settings(pool, chat_id).await?;
    let today = local_date_in_tz(pool, now, &settings.timezone).await?;
    let (since_date, period_title): (Option<NaiveDate>, String) = match period {
        DailyStatsPeriod::Month => {
            let start = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
            let month_name = russian_month_nominative(today.month());
            (Some(start), format!("{month_name} {}", today.year()))
        }
        DailyStatsPeriod::Year => {
            let start = NaiveDate::from_ymd_opt(today.year(), 1, 1).unwrap_or(today);
            (Some(start), format!("{} год", today.year()))
        }
        DailyStatsPeriod::All | DailyStatsPeriod::Records => (None, "за все время".to_owned()),
    };

    let rows = sqlx::query_as::<_, StatSqlRow>(
        r#"
        SELECT
            u.user_id,
            u.username,
            u.first_name,
            u.last_name,
            u.is_bot,
            COUNT(*)::bigint AS wins
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1
          AND r.game_kind = $2
          AND r.revealed = TRUE
          AND ($3::date IS NULL OR r.roll_date >= $3)
        GROUP BY u.user_id, u.username, u.first_name, u.last_name, u.is_bot
        ORDER BY wins DESC, MAX(r.roll_date) DESC, u.user_id ASC
        LIMIT 20
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(since_date)
    .fetch_all(pool)
    .await?;

    let total_rolls = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)::bigint
        FROM daily_game_rolls
        WHERE chat_id = $1
          AND game_kind = $2
          AND revealed = TRUE
          AND ($3::date IS NULL OR roll_date >= $3)
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .bind(since_date)
    .fetch_one(pool)
    .await?;

    let pool_label = format_pool_footer_label(pool, chat_id, &settings).await?;
    let entries = rows
        .into_iter()
        .map(|r| DailyStatRow {
            user: UserRow {
                user_id: r.user_id,
                username: r.username,
                first_name: r.first_name,
                last_name: r.last_name,
                is_bot: r.is_bot,
            },
            wins: r.wins,
        })
        .collect();

    Ok(DailyStatsResult {
        period_title,
        entries,
        total_rolls,
        pool_label,
    })
}

async fn format_pool_footer_label(
    pool: &PgPool,
    chat_id: i64,
    settings: &DailyGameSettings,
) -> AppResult<String> {
    let registered_count = count_registered(pool, chat_id).await?;
    Ok(match settings.pool_mode {
        DailyPoolMode::Reg => format!("Участников в /reg: <b>{registered_count}</b>"),
        DailyPoolMode::Active => format!("Пул: <b>активные за {} дн.</b>", settings.active_days),
    })
}

#[derive(FromRow)]
struct StreakSqlRow {
    user_id: i64,
    username: Option<String>,
    first_name: String,
    last_name: Option<String>,
    is_bot: bool,
    max_streak: i32,
}

#[derive(FromRow)]
struct ComboSqlRow {
    user_id: i64,
    username: Option<String>,
    first_name: String,
    last_name: Option<String>,
    is_bot: bool,
    combos: i64,
}

#[derive(FromRow)]
struct LastWinnerRow {
    user_id: i64,
    username: Option<String>,
    first_name: String,
    last_name: Option<String>,
    is_bot: bool,
    roll_date: NaiveDate,
}

pub async fn get_records(
    pool: &PgPool,
    chat_id: i64,
    kind: DailyGameKind,
) -> AppResult<DailyRecordsSummary> {
    let settings = get_settings(pool, chat_id).await?;
    let total_rolls = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*)::bigint FROM daily_game_rolls WHERE chat_id = $1 AND game_kind = $2 AND revealed = TRUE",
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .fetch_one(pool)
    .await?;

    let pool_label = format_pool_footer_label(pool, chat_id, &settings).await?;

    let top_streaks = sqlx::query_as::<_, StreakSqlRow>(
        r#"
        SELECT
            u.user_id, u.username, u.first_name, u.last_name, u.is_bot,
            MAX(r.streak_len) AS max_streak
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1 AND r.game_kind = $2 AND r.revealed = TRUE
        GROUP BY u.user_id, u.username, u.first_name, u.last_name, u.is_bot
        ORDER BY max_streak DESC, MAX(r.roll_date) DESC, u.user_id ASC
        LIMIT 5
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| DailyStreakRecord {
        user: UserRow {
            user_id: r.user_id,
            username: r.username,
            first_name: r.first_name,
            last_name: r.last_name,
            is_bot: r.is_bot,
        },
        max_streak: r.max_streak,
    })
    .collect();

    // Count distinct combo days where BOTH games on that date have been revealed.
    let top_combos = sqlx::query_as::<_, ComboSqlRow>(
        r#"
        SELECT
            u.user_id, u.username, u.first_name, u.last_name, u.is_bot,
            COUNT(DISTINCT r.roll_date)::bigint AS combos
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1
          AND r.is_combo = TRUE
          AND r.revealed = TRUE
          AND EXISTS (
              SELECT 1
              FROM daily_game_rolls r2
              WHERE r2.chat_id = r.chat_id
                AND r2.roll_date = r.roll_date
                AND r2.game_kind <> r.game_kind
                AND r2.winner_user_id = r.winner_user_id
                AND r2.revealed = TRUE
          )
        GROUP BY u.user_id, u.username, u.first_name, u.last_name, u.is_bot
        ORDER BY combos DESC, MAX(r.roll_date) DESC, u.user_id ASC
        LIMIT 5
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|r| DailyComboRecord {
        user: UserRow {
            user_id: r.user_id,
            username: r.username,
            first_name: r.first_name,
            last_name: r.last_name,
            is_bot: r.is_bot,
        },
        combos: r.combos,
    })
    .collect();

    let last_winner = sqlx::query_as::<_, LastWinnerRow>(
        r#"
        SELECT u.user_id, u.username, u.first_name, u.last_name, u.is_bot, r.roll_date
        FROM daily_game_rolls r
        JOIN users u ON u.user_id = r.winner_user_id
        WHERE r.chat_id = $1 AND r.game_kind = $2 AND r.revealed = TRUE
        ORDER BY r.roll_date DESC
        LIMIT 1
        "#,
    )
    .bind(chat_id)
    .bind(kind.as_db())
    .fetch_optional(pool)
    .await?
    .map(|r| {
        (
            UserRow {
                user_id: r.user_id,
                username: r.username,
                first_name: r.first_name,
                last_name: r.last_name,
                is_bot: r.is_bot,
            },
            r.roll_date,
        )
    });

    Ok(DailyRecordsSummary {
        total_rolls,
        pool_label,
        top_streaks,
        top_combos,
        last_winner,
    })
}

fn russian_month_nominative(month: u32) -> &'static str {
    match month {
        1 => "январь",
        2 => "февраль",
        3 => "март",
        4 => "апрель",
        5 => "май",
        6 => "июнь",
        7 => "июль",
        8 => "август",
        9 => "сентябрь",
        10 => "октябрь",
        11 => "ноябрь",
        _ => "декабрь",
    }
}
