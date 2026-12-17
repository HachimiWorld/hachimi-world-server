//! Backfills historical `user_daily_activity` rows (from `song_plays`) and derived `daily_metrics`
//! rows across an `Asia/Shanghai` date range.
//!
//! Completely idempotent: running multiple times or after partial progress merges into existing
//! rows without overwriting live `platform` / `client_version` fields or narrowing seen timestamps.

use crate::db::daily_activity::{DailyMetric, DailyMetricDao, UserDailyActivityDao};
use crate::service::analytics::{self, shanghai_date, shanghai_day_bounds, SHANGHAI_TZ_NAME};
use chrono::{Days, NaiveDate};
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct BackfillPlan {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub total_days: usize,
    pub estimated_user_play_days: i64,
}

#[derive(Debug, Clone)]
pub struct BackfillSummary {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub user_activity_rows_affected: u64,
    pub days_rolled_up: usize,
    pub sample_metrics: Vec<DailyMetric>,
}

/// Resolves the `[from, to]` date range (defaulting to min..=max `Asia/Shanghai` dates found in
/// source tables) and estimates how many `(date, user_id)` rows will be merged from `song_plays`.
pub async fn plan_backfill(
    pool: &PgPool,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> anyhow::Result<Option<BackfillPlan>> {
    let (min_time, max_time) = DailyMetricDao::source_time_bounds(pool).await?;
    let from_date = match from.or_else(|| min_time.map(shanghai_date)) {
        Some(d) => d,
        None => return Ok(None),
    };
    let to_date = match to.or_else(|| max_time.map(shanghai_date)) {
        Some(d) => d,
        None => return Ok(None),
    };
    anyhow::ensure!(
        from_date <= to_date,
        "from date ({from_date}) must be on or before to date ({to_date})"
    );

    let (start_utc, _) = shanghai_day_bounds(from_date);
    let (_, end_utc) = shanghai_day_bounds(to_date);
    let estimated_user_play_days =
        UserDailyActivityDao::count_song_play_user_days(pool, start_utc, end_utc, SHANGHAI_TZ_NAME)
            .await?;
    let total_days = ((to_date - from_date).num_days() + 1) as usize;

    Ok(Some(BackfillPlan {
        from: from_date,
        to: to_date,
        total_days,
        estimated_user_play_days,
    }))
}

/// Applies the backfill over `[plan.from, plan.to]` (inclusive):
/// 1. Bulk-merges `song_plays` into `user_daily_activity` over the full window;
/// 2. Rolls up every day in `[plan.from, plan.to]` into `daily_metrics`.
pub async fn apply_backfill(pool: &PgPool, plan: &BackfillPlan) -> anyhow::Result<BackfillSummary> {
    let (start_utc, _) = shanghai_day_bounds(plan.from);
    let (_, end_utc) = shanghai_day_bounds(plan.to);
    let user_activity_rows_affected =
        UserDailyActivityDao::backfill_from_song_plays(pool, start_utc, end_utc, SHANGHAI_TZ_NAME)
            .await?;

    let mut days_rolled_up = 0usize;
    let mut sample_metrics = Vec::new();
    let mut cursor = plan.from;
    while cursor <= plan.to {
        let metric = analytics::rollup_day(pool, cursor).await?;
        days_rolled_up += 1;
        if days_rolled_up <= 5 || cursor == plan.to {
            sample_metrics.push(metric);
        }
        cursor = cursor.checked_add_days(Days::new(1)).expect("valid next date");
    }

    Ok(BackfillSummary {
        from: plan.from,
        to: plan.to,
        user_activity_rows_affected,
        days_rolled_up,
        sample_metrics,
    })
}
