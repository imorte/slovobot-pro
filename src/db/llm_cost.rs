//! Persistent AI quota enforcement (`public.ai_quota_usage`), daily spend circuit breaker
//! (`AI_DAILY_BUDGET_USD`), and privacy-safe LLM cost telemetry (`analytics.llm_usage_daily`,
//! `analytics.llm_usage_chat_monthly`, `analytics.bot_kpi_daily`).
//!
//! All monetary amounts use integer microdollars (`1 USD = 1_000_000 musd`) to avoid float drift.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, RwLock};

use chrono::{Datelike, NaiveDate, Utc};
use sqlx::{FromRow, PgPool};
use tracing::warn;

use crate::error::AppResult;

pub const QUOTA_SCOPE_GLOBAL: i16 = 0;
pub const QUOTA_SCOPE_CHAT: i16 = 1;
pub const QUOTA_SCOPE_USER: i16 = 2;

const MICRODOLLARS_PER_USD: f64 = 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmBilling {
    Metered,
    Subscription,
    Free,
}

impl LlmBilling {
    fn from_db(raw: &str) -> Self {
        match raw {
            "metered" => Self::Metered,
            "subscription" => Self::Subscription,
            _ => Self::Free,
        }
    }
}

/// Price entry storing exact USD/Mtok rates scaled by `10_000` (0.0001 USD/Mtok precision).
///
/// Since `1_000_000 tokens * (rate USD / 1_000_000 tokens) = rate USD = rate * 1_000_000 musd`,
/// 1 token costs `rate` microdollars (`1e-6 USD`). Thus:
/// `cost_musd = (tokens as u128 * rate_10k as u128 + 5_000) / 10_000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PriceEntry {
    pub billing: LlmBilling,
    pub in_rate_10k: u64,
    pub cached_in_rate_10k: u64,
    pub out_rate_10k: u64,
}

impl PriceEntry {
    pub fn from_usd_per_mtok(
        billing: LlmBilling,
        in_usd_mtok: f64,
        cached_in_usd_mtok: Option<f64>,
        out_usd_mtok: f64,
    ) -> Self {
        let to_10k = |v: f64| -> u64 {
            if !v.is_finite() || v <= 0.0 {
                0
            } else {
                (v * 10_000.0).round() as u64
            }
        };
        let in_rate = to_10k(in_usd_mtok);
        let cached_rate = cached_in_usd_mtok.map_or(in_rate, to_10k);
        let out_rate = to_10k(out_usd_mtok);
        Self {
            billing,
            in_rate_10k: in_rate,
            cached_in_rate_10k: cached_rate,
            out_rate_10k: out_rate,
        }
    }

    /// Computes `(shadow_cost_musd, cash_cost_musd)` using pure integer arithmetic.
    pub fn compute_musd(
        &self,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
    ) -> (i64, i64) {
        let cached = cached_tokens.min(input_tokens);
        let uncached_in = input_tokens.saturating_sub(cached);
        let total_scaled: u128 = u128::from(uncached_in) * u128::from(self.in_rate_10k)
            + u128::from(cached) * u128::from(self.cached_in_rate_10k)
            + u128::from(output_tokens) * u128::from(self.out_rate_10k);
        let shadow_u128 = (total_scaled + 5_000) / 10_000;
        let shadow = i64::try_from(shadow_u128).unwrap_or(i64::MAX);
        let cash = match self.billing {
            LlmBilling::Metered => shadow,
            LlmBilling::Subscription | LlmBilling::Free => 0,
        };
        (shadow, cash)
    }
}

#[derive(FromRow)]
struct PriceDbRow {
    provider: String,
    model: String,
    billing: String,
    in_usd_mtok: f64,
    cached_in_usd_mtok: Option<f64>,
    out_usd_mtok: f64,
}

struct DailySpendState {
    day_ord: i64,
    cash_musd: u64,
    warned: bool,
}

/// In-memory price catalog + restart-safe, monotonic daily spend circuit breaker (`AI_DAILY_BUDGET_USD`).
pub struct LlmCostTracker {
    prices: RwLock<HashMap<(String, String), PriceEntry>>,
    warned_unpriced: Mutex<HashSet<(String, String)>>,
    budget_musd: u64,
    daily: Mutex<DailySpendState>,
}

impl LlmCostTracker {
    /// Builds an in-memory tracker (for tests or when DB seeding is skipped).
    pub fn in_memory(daily_budget_usd: f64) -> Self {
        let today = Utc::now().date_naive();
        Self {
            prices: RwLock::new(HashMap::new()),
            warned_unpriced: Mutex::new(HashSet::new()),
            budget_musd: usd_to_musd(daily_budget_usd),
            daily: Mutex::new(DailySpendState {
                day_ord: day_ordinal(today),
                cash_musd: 0,
                warned: false,
            }),
        }
    }

    /// Loads latest effective prices from `analytics.llm_price` and seeds today's `cash_cost_musd`
    /// from `analytics.llm_usage_daily` so restarts never reset the daily spend fuse.
    pub async fn load(pool: &PgPool, daily_budget_usd: f64) -> Self {
        let tracker = Self::in_memory(daily_budget_usd);
        let today = Utc::now().date_naive();
        match sqlx::query_as::<_, PriceDbRow>(
            r#"
            SELECT DISTINCT ON (provider, model)
                provider,
                model,
                billing,
                in_usd_mtok::DOUBLE PRECISION AS in_usd_mtok,
                cached_in_usd_mtok::DOUBLE PRECISION AS cached_in_usd_mtok,
                out_usd_mtok::DOUBLE PRECISION AS out_usd_mtok
            FROM analytics.llm_price
            WHERE valid_from <= $1
            ORDER BY provider, model, valid_from DESC
            "#,
        )
        .bind(today)
        .fetch_all(pool)
        .await
        {
            Ok(rows) => {
                let mut map = tracker.prices.write().unwrap_or_else(|e| e.into_inner());
                for r in rows {
                    map.insert(
                        (r.provider, r.model),
                        PriceEntry::from_usd_per_mtok(
                            LlmBilling::from_db(&r.billing),
                            r.in_usd_mtok,
                            r.cached_in_usd_mtok,
                            r.out_usd_mtok,
                        ),
                    );
                }
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "failed loading analytics.llm_price catalog; LLM cost telemetry will record 0 until next restart"
                );
            }
        }
        match sqlx::query_scalar::<_, i64>(
            "SELECT COALESCE(SUM(cash_cost_musd), 0)::BIGINT FROM analytics.llm_usage_daily WHERE day = $1",
        )
        .bind(today)
        .fetch_one(pool)
        .await
        {
            Ok(spent) => {
                let mut state = tracker.daily.lock().unwrap_or_else(|e| e.into_inner());
                state.day_ord = day_ordinal(today);
                state.cash_musd = spent.max(0) as u64;
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "failed seeding today's cash_cost_musd from analytics.llm_usage_daily"
                );
            }
        }
        tracker
    }

    pub fn insert_price(&self, provider: &str, model: &str, entry: PriceEntry) {
        let mut map = self.prices.write().unwrap_or_else(|e| e.into_inner());
        map.insert((provider.to_owned(), model.to_owned()), entry);
    }

    /// Returns the billing mode for `(provider, model)` if seeded in `analytics.llm_price`.
    pub fn billing_for(&self, provider: &str, model: &str) -> Option<LlmBilling> {
        let prov = sanitize_provider(provider);
        let mdl = truncate_model_name(model);
        let map = self.prices.read().unwrap_or_else(|e| e.into_inner());
        map.get(&(prov.to_owned(), mdl)).map(|e| e.billing)
    }

    pub fn compute_cost_musd(
        &self,
        provider: &str,
        model: &str,
        input_tokens: u64,
        cached_tokens: u64,
        output_tokens: u64,
    ) -> (i64, i64) {
        let prov = sanitize_provider(provider);
        let mdl = truncate_model_name(model);
        let map = self.prices.read().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(&(prov.to_owned(), mdl.clone())) else {
            drop(map);
            if prov != "local" && (input_tokens > 0 || output_tokens > 0) {
                let mut warned = self
                    .warned_unpriced
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if warned.insert((prov.to_owned(), mdl.clone())) {
                    warn!(
                        provider = prov,
                        model = %mdl,
                        "LLM model not found in analytics.llm_price; recording 0 cost"
                    );
                }
            }
            return (0, 0);
        };
        entry.compute_musd(input_tokens, cached_tokens, output_tokens)
    }

    /// Monotonically advances the tracked UTC day (`ord > state.day_ord` only).
    /// Out-of-order completions from a previous UTC day never roll the tracker backwards.
    fn advance_day_locked(state: &mut DailySpendState, day: NaiveDate) -> i64 {
        let ord = day_ordinal(day);
        if ord > state.day_ord {
            state.day_ord = ord;
            state.cash_musd = 0;
            state.warned = false;
        }
        ord
    }

    /// Returns `true` when `AI_DAILY_BUDGET_USD > 0`, today's metered cash spend reached the cap,
    /// AND the target `(provider, model)` is metered (or unpriced). Explicit `subscription` and
    /// `free` models are never blocked by the metered cash fuse.
    pub fn is_budget_exceeded_for(&self, day: NaiveDate, provider: &str, model: &str) -> bool {
        if self.budget_musd == 0 {
            return false;
        }
        if matches!(
            self.billing_for(provider, model),
            Some(LlmBilling::Subscription | LlmBilling::Free)
        ) {
            return false;
        }
        self.is_budget_exceeded(day)
    }

    /// Returns `true` when `AI_DAILY_BUDGET_USD > 0` and today's metered cash spend reached the cap.
    /// Logs a single warning per UTC day when the fuse trips.
    pub fn is_budget_exceeded(&self, day: NaiveDate) -> bool {
        if self.budget_musd == 0 {
            return false;
        }
        let mut state = self.daily.lock().unwrap_or_else(|e| e.into_inner());
        let ord = Self::advance_day_locked(&mut state, day);
        if ord < state.day_ord {
            return false;
        }
        if state.cash_musd >= self.budget_musd {
            if !state.warned {
                state.warned = true;
                warn!(
                    day = %day,
                    spent_musd = state.cash_musd,
                    budget_musd = self.budget_musd,
                    "AI_DAILY_BUDGET_USD circuit breaker tripped; skipping metered LLM calls until next UTC day"
                );
            }
            true
        } else {
            false
        }
    }

    pub fn add_cash_spend(&self, day: NaiveDate, cash_musd: i64) {
        if cash_musd <= 0 {
            return;
        }
        let mut state = self.daily.lock().unwrap_or_else(|e| e.into_inner());
        let ord = Self::advance_day_locked(&mut state, day);
        if ord == state.day_ord {
            state.cash_musd = state.cash_musd.saturating_add(cash_musd as u64);
        }
    }

    pub fn today_cash_musd(&self, day: NaiveDate) -> u64 {
        let mut state = self.daily.lock().unwrap_or_else(|e| e.into_inner());
        let ord = Self::advance_day_locked(&mut state, day);
        if ord == state.day_ord {
            state.cash_musd
        } else {
            0
        }
    }
}

pub struct LlmCallUsage<'a> {
    pub day: NaiveDate,
    pub chat_id: i64,
    pub feature: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub outcome: &'a str,
    pub plan: &'a str,
    pub input_tokens: i64,
    pub cached_tokens: i64,
    pub output_tokens: i64,
    pub latency_ms: i64,
}

/// Normalizes chat IDs for monthly cost aggregation: private chats (positive Telegram IDs, equal
/// to `user_id`) are collapsed to `0` so per-user spend history is never stored long-term.
pub const fn analytics_chat_id(chat_id: i64) -> i64 {
    if chat_id < 0 { chat_id } else { 0 }
}

pub fn month_start(day: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(day.year(), day.month(), 1).unwrap_or(day)
}

fn sanitize_provider(raw: &str) -> &'static str {
    match raw {
        "openai" => "openai",
        "zai" => "zai",
        "gemini" => "gemini",
        "local" => "local",
        _ => "custom",
    }
}

fn sanitize_feature(raw: &str) -> &'static str {
    match raw {
        "summary" => "summary",
        _ => "ia",
    }
}

fn sanitize_outcome(raw: &str) -> &'static str {
    match raw {
        "ok" => "ok",
        "timeout" => "timeout",
        "ratelimit" => "ratelimit",
        "filtered" => "filtered",
        _ => "error",
    }
}

fn sanitize_plan(raw: &str) -> &'static str {
    match raw {
        "supporter" => "supporter",
        "chat_pass" => "chat_pass",
        _ => "free",
    }
}

fn truncate_model_name(model: &str) -> String {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return "unknown".to_owned();
    }
    trimmed.chars().take(64).collect()
}

/// Records one real provider call into `analytics.llm_usage_daily` and `analytics.llm_usage_chat_monthly`
/// and updates the in-memory `AI_DAILY_BUDGET_USD` accumulator.
pub async fn record_llm_call(
    pool: &PgPool,
    tracker: &LlmCostTracker,
    usage: LlmCallUsage<'_>,
) -> AppResult<(i64, i64)> {
    let feature = sanitize_feature(usage.feature);
    let provider = sanitize_provider(usage.provider);
    let outcome = sanitize_outcome(usage.outcome);
    let plan = sanitize_plan(usage.plan);
    let model = truncate_model_name(usage.model);
    let tin = usage.input_tokens.max(0);
    let tcached = usage.cached_tokens.max(0).min(tin);
    let tout = usage.output_tokens.max(0);
    let latency = usage.latency_ms.max(0);

    let (shadow_musd, cash_musd) =
        tracker.compute_cost_musd(provider, &model, tin as u64, tcached as u64, tout as u64);
    tracker.add_cash_spend(usage.day, cash_musd);

    sqlx::query(
        r#"
        INSERT INTO analytics.llm_usage_daily (
            day, feature, provider, model, outcome, plan,
            requests, input_tokens, cached_tokens, output_tokens,
            latency_ms_sum, shadow_cost_musd, cash_cost_musd
        )
        VALUES ($1, $2, $3, $4, $5, $6, 1, $7, $8, $9, $10, $11, $12)
        ON CONFLICT (day, feature, provider, model, outcome, plan) DO UPDATE SET
            requests = analytics.llm_usage_daily.requests + 1,
            input_tokens = analytics.llm_usage_daily.input_tokens + EXCLUDED.input_tokens,
            cached_tokens = analytics.llm_usage_daily.cached_tokens + EXCLUDED.cached_tokens,
            output_tokens = analytics.llm_usage_daily.output_tokens + EXCLUDED.output_tokens,
            latency_ms_sum = analytics.llm_usage_daily.latency_ms_sum + EXCLUDED.latency_ms_sum,
            shadow_cost_musd = analytics.llm_usage_daily.shadow_cost_musd + EXCLUDED.shadow_cost_musd,
            cash_cost_musd = analytics.llm_usage_daily.cash_cost_musd + EXCLUDED.cash_cost_musd
        "#,
    )
    .bind(usage.day)
    .bind(feature)
    .bind(provider)
    .bind(&model)
    .bind(outcome)
    .bind(plan)
    .bind(tin)
    .bind(tcached)
    .bind(tout)
    .bind(latency)
    .bind(shadow_musd)
    .bind(cash_musd)
    .execute(pool)
    .await?;

    let month = month_start(usage.day);
    let cid = analytics_chat_id(usage.chat_id);
    sqlx::query(
        r#"
        INSERT INTO analytics.llm_usage_chat_monthly (
            month, chat_id, feature, requests, denied, shadow_cost_musd
        )
        VALUES ($1, $2, $3, 1, 0, $4)
        ON CONFLICT (month, chat_id, feature) DO UPDATE SET
            requests = analytics.llm_usage_chat_monthly.requests + 1,
            shadow_cost_musd = analytics.llm_usage_chat_monthly.shadow_cost_musd + EXCLUDED.shadow_cost_musd
        "#,
    )
    .bind(month)
    .bind(cid)
    .bind(feature)
    .bind(shadow_musd)
    .execute(pool)
    .await?;

    Ok((shadow_musd, cash_musd))
}

/// Atomically reserves 1 unit of daily quota for `(day, scope, scope_id, feature)`.
///
/// - Returns `Ok(true)` immediately when `limit == 0` (unlimited).
/// - Uses a conditional `ON CONFLICT DO UPDATE ... WHERE used < $5 RETURNING used` so concurrent
///   calls cannot exceed `limit` and restarts never reset the cap.
/// - On denial, increments `denied` in both `public.ai_quota_usage` and (for chat scope)
///   `analytics.llm_usage_chat_monthly`, returning `Ok(false)`.
pub async fn try_reserve_quota(
    pool: &PgPool,
    day: NaiveDate,
    scope: i16,
    scope_id: i64,
    feature: &str,
    limit: u32,
) -> AppResult<bool> {
    if limit == 0 {
        return Ok(true);
    }
    let feature = sanitize_feature(feature);
    let limit_i32 = i32::try_from(limit).unwrap_or(i32::MAX);
    let reserved: Option<i32> = sqlx::query_scalar(
        r#"
        INSERT INTO public.ai_quota_usage (day, scope, scope_id, feature, used, denied)
        VALUES ($1, $2, $3, $4, 1, 0)
        ON CONFLICT (day, scope, scope_id, feature) DO UPDATE
            SET used = public.ai_quota_usage.used + 1
            WHERE public.ai_quota_usage.used < $5
        RETURNING used
        "#,
    )
    .bind(day)
    .bind(scope)
    .bind(scope_id)
    .bind(feature)
    .bind(limit_i32)
    .fetch_optional(pool)
    .await?;

    if reserved.is_some() {
        return Ok(true);
    }

    let _ = record_quota_denial(pool, day, scope, scope_id, feature).await;
    Ok(false)
}

/// Records a quota or budget denial without consuming quota.
pub async fn record_quota_denial(
    pool: &PgPool,
    day: NaiveDate,
    scope: i16,
    scope_id: i64,
    feature: &str,
) -> AppResult<()> {
    let feature = sanitize_feature(feature);
    sqlx::query(
        r#"
        INSERT INTO public.ai_quota_usage (day, scope, scope_id, feature, used, denied)
        VALUES ($1, $2, $3, $4, 0, 1)
        ON CONFLICT (day, scope, scope_id, feature) DO UPDATE
            SET denied = public.ai_quota_usage.denied + 1
        "#,
    )
    .bind(day)
    .bind(scope)
    .bind(scope_id)
    .bind(feature)
    .execute(pool)
    .await?;

    if scope == QUOTA_SCOPE_CHAT {
        let month = month_start(day);
        let cid = analytics_chat_id(scope_id);
        let _ = sqlx::query(
            r#"
            INSERT INTO analytics.llm_usage_chat_monthly (
                month, chat_id, feature, requests, denied, shadow_cost_musd
            )
            VALUES ($1, $2, $3, 0, 1, 0)
            ON CONFLICT (month, chat_id, feature) DO UPDATE SET
                denied = analytics.llm_usage_chat_monthly.denied + 1
            "#,
        )
        .bind(month)
        .bind(cid)
        .bind(feature)
        .execute(pool)
        .await;
    }
    Ok(())
}

/// Refunds 1 reserved quota unit when an unbilled local error or upstream transport failure occurs.
pub async fn refund_quota(pool: &PgPool, day: NaiveDate, scope: i16, scope_id: i64, feature: &str) {
    let feature = sanitize_feature(feature);
    if let Err(err) = sqlx::query(
        r#"
        UPDATE public.ai_quota_usage
        SET used = GREATEST(0, used - 1)
        WHERE day = $1 AND scope = $2 AND scope_id = $3 AND feature = $4
        "#,
    )
    .bind(day)
    .bind(scope)
    .bind(scope_id)
    .bind(feature)
    .execute(pool)
    .await
    {
        warn!(day = %day, scope, scope_id, feature, error = %err, "failed refunding ai_quota_usage unit");
    }
}

/// Periodic maintenance GC: prunes `public.ai_quota_usage` (> 7 days) and
/// `analytics.llm_usage_chat_monthly` (> 13 months).
pub async fn prune_old_quota_and_cost_rows(pool: &PgPool) -> AppResult<(u64, u64)> {
    let q = sqlx::query(
        "DELETE FROM public.ai_quota_usage WHERE day < (NOW() AT TIME ZONE 'UTC')::DATE - 7",
    )
    .execute(pool)
    .await?
    .rows_affected();
    let m = sqlx::query(
        "DELETE FROM analytics.llm_usage_chat_monthly WHERE month < date_trunc('month', (NOW() AT TIME ZONE 'UTC')::DATE - INTERVAL '13 months')::DATE",
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok((q, m))
}

/// Computes and upserts the nightly KPI snapshot in `analytics.bot_kpi_daily` for `day` (UTC).
/// Reads only existing aggregate/metadata tables; never runs on the hot message path.
pub async fn refresh_bot_kpi_daily(pool: &PgPool, day: NaiveDate) -> AppResult<()> {
    sqlx::query(
        r#"
        INSERT INTO analytics.bot_kpi_daily (
            day, active_chats, ai_active_chats, new_chats, left_chats,
            quota_denied_chats, quota_denied_users, shadow_cost_musd, cash_cost_musd, stars_gross
        )
        VALUES (
            $1,
            (SELECT COUNT(DISTINCT chat_id)::INT
               FROM messages
              WHERE chat_id < 0
                AND created_at >= ($1::TIMESTAMP AT TIME ZONE 'UTC')
                AND created_at < (($1 + 1)::TIMESTAMP AT TIME ZONE 'UTC')),
            (SELECT COUNT(DISTINCT chat_id)::INT FROM (
                SELECT chat_id FROM analytics.ai_joke_runs
                 WHERE chat_id < 0
                   AND status NOT IN ('cooldown', 'quota_exceeded', 'not_configured')
                   AND created_at >= ($1::TIMESTAMP AT TIME ZONE 'UTC')
                   AND created_at < (($1 + 1)::TIMESTAMP AT TIME ZONE 'UTC')
                UNION
                SELECT chat_id FROM analytics.ai_summary_runs
                 WHERE chat_id < 0
                   AND provider <> 'local'
                   AND created_at >= ($1::TIMESTAMP AT TIME ZONE 'UTC')
                   AND created_at < (($1 + 1)::TIMESTAMP AT TIME ZONE 'UTC')
            ) s),
            (SELECT COUNT(*)::INT
               FROM chats
              WHERE chat_id < 0
                AND created_at >= ($1::TIMESTAMP AT TIME ZONE 'UTC')
                AND created_at < (($1 + 1)::TIMESTAMP AT TIME ZONE 'UTC')),
            (SELECT COUNT(*)::INT
               FROM chats
              WHERE chat_id < 0
                AND bot_status IN ('left', 'kicked')
                AND COALESCE(bot_status_updated_at, updated_at) >= ($1::TIMESTAMP AT TIME ZONE 'UTC')
                AND COALESCE(bot_status_updated_at, updated_at) < (($1 + 1)::TIMESTAMP AT TIME ZONE 'UTC')),
            (SELECT COUNT(DISTINCT scope_id)::INT
               FROM public.ai_quota_usage
              WHERE day = $1 AND scope = 1 AND scope_id < 0 AND denied > 0),
            (SELECT COUNT(DISTINCT scope_id)::INT
               FROM public.ai_quota_usage
              WHERE day = $1 AND scope = 2 AND denied > 0),
            (SELECT COALESCE(SUM(shadow_cost_musd), 0)::BIGINT
               FROM analytics.llm_usage_daily
              WHERE day = $1),
            (SELECT COALESCE(SUM(cash_cost_musd), 0)::BIGINT
               FROM analytics.llm_usage_daily
              WHERE day = $1),
            0
        )
        ON CONFLICT (day) DO UPDATE SET
            active_chats = EXCLUDED.active_chats,
            ai_active_chats = EXCLUDED.ai_active_chats,
            new_chats = EXCLUDED.new_chats,
            left_chats = EXCLUDED.left_chats,
            quota_denied_chats = EXCLUDED.quota_denied_chats,
            quota_denied_users = EXCLUDED.quota_denied_users,
            shadow_cost_musd = EXCLUDED.shadow_cost_musd,
            cash_cost_musd = EXCLUDED.cash_cost_musd
        "#,
    )
    .bind(day)
    .execute(pool)
    .await?;
    Ok(())
}

fn usd_to_musd(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        0
    } else {
        (usd * MICRODOLLARS_PER_USD).round() as u64
    }
}

fn day_ordinal(day: NaiveDate) -> i64 {
    i64::from(day.num_days_from_ce())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microdollar_pricing_handles_metered_subscription_cached_and_unknown() {
        let metered = PriceEntry::from_usd_per_mtok(LlmBilling::Metered, 0.15, Some(0.0375), 0.60);
        // 10,000 input (4,000 cached + 6,000 uncached) + 1,000 output = 900 + 150 + 600 = 1650 musd
        assert_eq!(metered.compute_musd(10_000, 4_000, 1_000), (1650, 1650));

        let sub = PriceEntry::from_usd_per_mtok(LlmBilling::Subscription, 0.60, None, 2.20);
        assert_eq!(sub.compute_musd(10_000, 0, 1_000), (8200, 0));

        let tracker = LlmCostTracker::in_memory(0.0);
        assert_eq!(
            tracker.compute_cost_musd("unknown", "m", 1000, 0, 500),
            (0, 0)
        );
    }

    #[test]
    fn budget_circuit_breaker_is_monotonic_and_billing_aware() {
        let tracker = LlmCostTracker::in_memory(0.01); // 10,000 musd
        tracker.insert_price(
            "gemini",
            "gemini-4-helium",
            PriceEntry::from_usd_per_mtok(LlmBilling::Metered, 0.15, None, 0.60),
        );
        tracker.insert_price(
            "zai",
            "glm-5.3",
            PriceEntry::from_usd_per_mtok(LlmBilling::Subscription, 0.60, None, 2.20),
        );

        let d1 = NaiveDate::from_ymd_opt(2026, 12, 19).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();

        tracker.add_cash_spend(d1, 10_000);
        assert!(tracker.is_budget_exceeded_for(d1, "gemini", "gemini-4-helium"));
        // Subscription provider is NOT blocked by metered cash fuse.
        assert!(!tracker.is_budget_exceeded_for(d1, "zai", "glm-5.3"));

        // Advance to d2 and record fresh d2 spend.
        tracker.add_cash_spend(d2, 7_000);
        assert_eq!(tracker.today_cash_musd(d2), 7_000);

        // Late-arriving in-flight completion from d1 MUST NOT reset d2 spend back to 0!
        tracker.add_cash_spend(d1, 5_000);
        assert_eq!(tracker.today_cash_musd(d2), 7_000);
        assert!(!tracker.is_budget_exceeded(d2));
        tracker.add_cash_spend(d2, 3_000);
        assert!(tracker.is_budget_exceeded(d2));
    }

    #[test]
    fn private_chats_collapse_to_zero_in_monthly_analytics() {
        assert_eq!(analytics_chat_id(123_456), 0);
        assert_eq!(analytics_chat_id(0), 0);
        assert_eq!(analytics_chat_id(-1001372249096), -1001372249096);
    }
}
