use chrono::{DateTime, Duration, Utc};
use sqlx::{FromRow, PgPool};

use crate::config::ToxicConfig;
use crate::error::AppResult;

#[derive(Debug, Clone, FromRow)]
pub struct ToxicStateRow {
    pub chat_id: i64,
    pub current_user_id: Option<i64>,
    pub assigned_by_user_id: Option<i64>,
    pub assigned_at: Option<DateTime<Utc>>,
    pub cooldown_until: DateTime<Utc>,
    pub last_event_kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToxicNominationOutcome {
    ActorIsAlreadyToxic,
    TargetIsAlreadyToxic {
        target_id: i64,
    },
    Cooldown {
        remaining_secs: i64,
    },
    SelfNominated {
        prev_toxic_id: Option<i64>,
    },
    Backfired {
        prev_toxic_id: Option<i64>,
        roll_bps: u16,
    },
    Assigned {
        target_id: i64,
    },
    Stolen {
        prev_toxic_id: i64,
        target_id: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PassiveToxicOutcome {
    None,
    KnockedOff {
        prev_toxic_id: i64,
        roll_bps: u16,
    },
    Contagion {
        prev_toxic_id: i64,
        new_toxic_id: i64,
        roll_bps: u16,
    },
}

#[derive(Debug, Clone, FromRow)]
pub struct ToxicHallOfFameEntry {
    pub user_id: i64,
    pub times_crowned: i32,
    pub steals: i32,
    pub backfires: i32,
    pub total_secs_held: i64,
    pub username: Option<String>,
    pub first_name: String,
    pub last_name: Option<String>,
}

impl ToxicHallOfFameEntry {
    pub fn display_name(&self) -> String {
        let base = match &self.last_name {
            Some(l) if !l.trim().is_empty() => format!("{} {}", self.first_name, l),
            _ => self.first_name.clone(),
        };
        let clean = if !base.trim().is_empty() {
            base
        } else if let Some(u) = self.username.as_deref().filter(|u| !u.trim().is_empty()) {
            u.to_owned()
        } else {
            format!("id:{}", self.user_id)
        };
        clean.replace('@', "＠")
    }
}

pub async fn get_toxic_hall_of_fame(
    pool: &PgPool,
    chat_id: i64,
    limit: i64,
) -> AppResult<Vec<ToxicHallOfFameEntry>> {
    let rows = sqlx::query_as::<_, ToxicHallOfFameEntry>(
        r#"
        SELECT s.user_id, s.times_crowned, s.steals, s.backfires, s.total_secs_held,
               u.username, COALESCE(u.first_name, '') AS first_name, u.last_name
        FROM toxic_user_stats s
        LEFT JOIN users u ON u.user_id = s.user_id
        WHERE s.chat_id = $1 AND s.times_crowned > 0
        ORDER BY s.times_crowned DESC, s.total_secs_held DESC, s.user_id ASC
        LIMIT $2
        "#,
    )
    .bind(chat_id)
    .bind(limit.clamp(1, 20))
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

pub async fn get_toxic_state(pool: &PgPool, chat_id: i64) -> AppResult<Option<ToxicStateRow>> {
    let row = sqlx::query_as::<_, ToxicStateRow>(
        r#"
        SELECT chat_id, current_user_id, assigned_by_user_id, assigned_at, cooldown_until, last_event_kind
        FROM toxic_state
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_toxic_nomination(
    pool: &PgPool,
    chat_id: i64,
    actor_id: i64,
    target_id: i64,
    roll_backfire_bps: u16,
    cfg: &ToxicConfig,
    now: DateTime<Utc>,
) -> AppResult<ToxicNominationOutcome> {
    let mut tx = pool.begin().await?;

    sqlx::query("INSERT INTO toxic_state (chat_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    let state = sqlx::query_as::<_, ToxicStateRow>(
        r#"
        SELECT chat_id, current_user_id, assigned_by_user_id, assigned_at, cooldown_until, last_event_kind
        FROM toxic_state
        WHERE chat_id = $1
        FOR UPDATE
        "#,
    )
    .bind(chat_id)
    .fetch_one(&mut *tx)
    .await?;

    // Guard: current toxic cannot nominate another toxic
    if state.current_user_id == Some(actor_id) {
        tx.rollback().await?;
        return Ok(ToxicNominationOutcome::ActorIsAlreadyToxic);
    }

    // Guard: target is already toxic
    if state.current_user_id == Some(target_id) {
        tx.rollback().await?;
        return Ok(ToxicNominationOutcome::TargetIsAlreadyToxic { target_id });
    }

    // Per-user nomination cooldown
    let user_cd = sqlx::query_scalar::<_, DateTime<Utc>>(
        "SELECT user_cooldown_until FROM toxic_user_stats WHERE chat_id = $1 AND user_id = $2 FOR UPDATE",
    )
    .bind(chat_id)
    .bind(actor_id)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(until) = user_cd
        && until > now
    {
        let remaining_secs = (until - now).num_seconds().max(1);
        tx.rollback().await?;
        return Ok(ToxicNominationOutcome::Cooldown { remaining_secs });
    }

    // Credit duration held to previous toxic holder if any
    if let (Some(prev_uid), Some(prev_at)) = (state.current_user_id, state.assigned_at) {
        let held = (now - prev_at).num_seconds().max(0);
        sqlx::query(
            r#"
            INSERT INTO toxic_user_stats (chat_id, user_id, total_secs_held)
            VALUES ($1, $2, $3)
            ON CONFLICT (chat_id, user_id) DO UPDATE SET
                total_secs_held = toxic_user_stats.total_secs_held + EXCLUDED.total_secs_held
            "#,
        )
        .bind(chat_id)
        .bind(prev_uid)
        .bind(held)
        .execute(&mut *tx)
        .await?;
    }

    let next_cd = now + Duration::seconds(cfg.nomination_cooldown_secs.max(0));

    let (outcome, new_toxic_id, event_kind, logged_roll) = if actor_id == target_id {
        (
            ToxicNominationOutcome::SelfNominated {
                prev_toxic_id: state.current_user_id,
            },
            actor_id,
            "self_nom",
            None,
        )
    } else if roll_backfire_bps < cfg.backfire_bps {
        (
            ToxicNominationOutcome::Backfired {
                prev_toxic_id: state.current_user_id,
                roll_bps: roll_backfire_bps,
            },
            actor_id,
            "backfire",
            Some(i32::from(roll_backfire_bps)),
        )
    } else if let Some(prev_uid) = state.current_user_id {
        (
            ToxicNominationOutcome::Stolen {
                prev_toxic_id: prev_uid,
                target_id,
            },
            target_id,
            "steal",
            Some(i32::from(roll_backfire_bps)),
        )
    } else {
        (
            ToxicNominationOutcome::Assigned { target_id },
            target_id,
            "assign",
            Some(i32::from(roll_backfire_bps)),
        )
    };

    sqlx::query(
        r#"
        UPDATE toxic_state
        SET current_user_id = $2,
            assigned_by_user_id = $3,
            assigned_at = $4,
            last_event_kind = $5,
            updated_at = $4
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .bind(new_toxic_id)
    .bind(actor_id)
    .bind(now)
    .bind(event_kind)
    .execute(&mut *tx)
    .await?;

    // Update new toxic holder's stats
    let is_backfire = i32::from(event_kind == "backfire");
    sqlx::query(
        r#"
        INSERT INTO toxic_user_stats (chat_id, user_id, times_crowned, backfires)
        VALUES ($1, $2, 1, $3)
        ON CONFLICT (chat_id, user_id) DO UPDATE SET
            times_crowned = toxic_user_stats.times_crowned + 1,
            backfires = toxic_user_stats.backfires + EXCLUDED.backfires
        "#,
    )
    .bind(chat_id)
    .bind(new_toxic_id)
    .bind(is_backfire)
    .execute(&mut *tx)
    .await?;

    // Update actor's cooldown & steals count
    let is_steal = i32::from(event_kind == "steal");
    sqlx::query(
        r#"
        INSERT INTO toxic_user_stats (chat_id, user_id, steals, user_cooldown_until)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (chat_id, user_id) DO UPDATE SET
            steals = toxic_user_stats.steals + EXCLUDED.steals,
            user_cooldown_until = EXCLUDED.user_cooldown_until
        "#,
    )
    .bind(chat_id)
    .bind(actor_id)
    .bind(is_steal)
    .bind(next_cd)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO toxic_events (chat_id, actor_id, target_id, event_kind, roll_bps, created_at)
        VALUES ($1, $2, $3, $4, $5, $6)
        "#,
    )
    .bind(chat_id)
    .bind(actor_id)
    .bind(Some(new_toxic_id))
    .bind(event_kind)
    .bind(logged_roll)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(outcome)
}

/// Passive toxic mechanics when a user replies to the current toxic in chat:
/// - `knockoff_bps` (~1%): knocks the toxic crown off completely ("Токсика больше нет.")
/// - `contagion_bps` (~10%, only when actor != current toxic): actor gets infected and takes the crown!
#[allow(clippy::too_many_arguments)]
pub async fn try_passive_toxic_interaction(
    pool: &PgPool,
    chat_id: i64,
    actor_id: i64,
    replied_to_user_id: i64,
    roll_knockoff_bps: u16,
    roll_contagion_bps: u16,
    cfg: &ToxicConfig,
    now: DateTime<Utc>,
) -> AppResult<PassiveToxicOutcome> {
    // Fast read-only check before locking
    let current = sqlx::query_scalar::<_, Option<i64>>(
        "SELECT current_user_id FROM toxic_state WHERE chat_id = $1",
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await?
    .flatten();

    let Some(curr_toxic_id) = current else {
        return Ok(PassiveToxicOutcome::None);
    };
    if curr_toxic_id != replied_to_user_id {
        return Ok(PassiveToxicOutcome::None);
    }

    let triggers_knockoff = roll_knockoff_bps < cfg.knockoff_bps;
    let triggers_contagion = actor_id != curr_toxic_id && roll_contagion_bps < cfg.contagion_bps;
    if !triggers_knockoff && !triggers_contagion {
        return Ok(PassiveToxicOutcome::None);
    }

    let mut tx = pool.begin().await?;
    let state = sqlx::query_as::<_, ToxicStateRow>(
        r#"
        SELECT chat_id, current_user_id, assigned_by_user_id, assigned_at, cooldown_until, last_event_kind
        FROM toxic_state
        WHERE chat_id = $1
        FOR UPDATE
        "#,
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(state) = state else {
        tx.rollback().await?;
        return Ok(PassiveToxicOutcome::None);
    };
    if state.current_user_id != Some(curr_toxic_id) {
        tx.rollback().await?;
        return Ok(PassiveToxicOutcome::None);
    }

    if let Some(prev_at) = state.assigned_at {
        let held = (now - prev_at).num_seconds().max(0);
        sqlx::query(
            r#"
            INSERT INTO toxic_user_stats (chat_id, user_id, total_secs_held)
            VALUES ($1, $2, $3)
            ON CONFLICT (chat_id, user_id) DO UPDATE SET
                total_secs_held = toxic_user_stats.total_secs_held + EXCLUDED.total_secs_held
            "#,
        )
        .bind(chat_id)
        .bind(curr_toxic_id)
        .bind(held)
        .execute(&mut *tx)
        .await?;
    }

    if triggers_knockoff {
        sqlx::query(
            r#"
            UPDATE toxic_state
            SET current_user_id = NULL,
                assigned_by_user_id = $2,
                assigned_at = NULL,
                last_event_kind = 'knockoff',
                updated_at = $3
            WHERE chat_id = $1
            "#,
        )
        .bind(chat_id)
        .bind(actor_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO toxic_user_stats (chat_id, user_id, knockoffs)
            VALUES ($1, $2, 1)
            ON CONFLICT (chat_id, user_id) DO UPDATE SET
                knockoffs = toxic_user_stats.knockoffs + 1
            "#,
        )
        .bind(chat_id)
        .bind(actor_id)
        .execute(&mut *tx)
        .await?;

        sqlx::query(
            r#"
            INSERT INTO toxic_events (chat_id, actor_id, target_id, event_kind, roll_bps, created_at)
            VALUES ($1, $2, $3, 'knockoff', $4, $5)
            "#,
        )
        .bind(chat_id)
        .bind(actor_id)
        .bind(Some(curr_toxic_id))
        .bind(Some(i32::from(roll_knockoff_bps)))
        .bind(now)
        .execute(&mut *tx)
        .await?;

        tx.commit().await?;
        return Ok(PassiveToxicOutcome::KnockedOff {
            prev_toxic_id: curr_toxic_id,
            roll_bps: roll_knockoff_bps,
        });
    }

    // Contagion: actor catches toxicity from current toxic
    sqlx::query(
        r#"
        UPDATE toxic_state
        SET current_user_id = $2,
            assigned_by_user_id = $3,
            assigned_at = $4,
            last_event_kind = 'contagion',
            updated_at = $4
        WHERE chat_id = $1
        "#,
    )
    .bind(chat_id)
    .bind(actor_id)
    .bind(curr_toxic_id)
    .bind(now)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO toxic_user_stats (chat_id, user_id, times_crowned, contagions)
        VALUES ($1, $2, 1, 1)
        ON CONFLICT (chat_id, user_id) DO UPDATE SET
            times_crowned = toxic_user_stats.times_crowned + 1,
            contagions = toxic_user_stats.contagions + 1
        "#,
    )
    .bind(chat_id)
    .bind(actor_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        r#"
        INSERT INTO toxic_events (chat_id, actor_id, target_id, event_kind, roll_bps, created_at)
        VALUES ($1, $2, $3, 'contagion', $4, $5)
        "#,
    )
    .bind(chat_id)
    .bind(actor_id)
    .bind(Some(actor_id))
    .bind(Some(i32::from(roll_contagion_bps)))
    .bind(now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(PassiveToxicOutcome::Contagion {
        prev_toxic_id: curr_toxic_id,
        new_toxic_id: actor_id,
        roll_bps: roll_contagion_bps,
    })
}

/// Atomically read and clear the stored tag backup for the previous toxic holder.
pub async fn take_toxic_tag_restore(
    pool: &PgPool,
    chat_id: i64,
) -> AppResult<Option<(i64, Option<String>)>> {
    let mut tx = pool.begin().await?;
    let row: Option<(Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT tag_user_id, previous_tag FROM toxic_state WHERE chat_id = $1 FOR UPDATE",
    )
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((Some(uid), prev_tag)) = row else {
        tx.commit().await?;
        return Ok(None);
    };
    sqlx::query(
        "UPDATE toxic_state SET tag_user_id = NULL, previous_tag = NULL WHERE chat_id = $1",
    )
    .bind(chat_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((uid, prev_tag)))
}

/// Persist the previous tag for the active toxic holder after `setChatMemberTag("токсик")` succeeds.
pub async fn save_toxic_tag_backup(
    pool: &PgPool,
    chat_id: i64,
    user_id: i64,
    previous_tag: Option<&str>,
) -> AppResult<()> {
    sqlx::query(
        "UPDATE toxic_state
         SET tag_user_id = $2, previous_tag = $3
         WHERE chat_id = $1 AND current_user_id = $2",
    )
    .bind(chat_id)
    .bind(user_id)
    .bind(previous_tag)
    .execute(pool)
    .await?;
    Ok(())
}
