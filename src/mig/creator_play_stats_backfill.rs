//! Backfills derived `song_play_daily_stats`, `song_play_daily_source_stats`, and
//! `song_play_daily_rollup_dates` rows from historical `song_plays` across `Asia/Shanghai` dates.

use crate::db::creator_analytics::{
    CreatorAnalyticsDao, SongPlayDailyRollupDao, SongPlayDailySourceStatsDao,
    SongPlayDailyStatsDao,
};
use crate::service::analytics::{SHANGHAI_TZ_NAME, shanghai_date, shanghai_day_bounds};
use chrono::{Days, NaiveDate, Utc};
use sqlx::PgPool;

#[derive(Debug, Clone)]
pub struct CreatorPlayBackfillPlan {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub total_days: usize,
    pub estimated_song_days: i64,
}

#[derive(Debug, Clone)]
pub struct CreatorPlayBackfillSummary {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub days_marked: usize,
    pub song_rows_written: u64,
    pub source_rows_written: u64,
}

/// Resolves the `[from, to]` `Asia/Shanghai` natural date range (clamped to `<= yesterday` so
/// today stays live) and estimates how many `(date, song_id)` rows will be written.
pub async fn plan_backfill(
    pool: &PgPool,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
) -> anyhow::Result<Option<CreatorPlayBackfillPlan>> {
    let today = shanghai_date(Utc::now());
    let yesterday = today
        .checked_sub_days(Days::new(1))
        .expect("valid yesterday");

    let (min_time, _max_time) = CreatorAnalyticsDao::song_plays_time_bounds(pool).await?;
    let Some(min_time) = min_time else {
        return Ok(None);
    };

    let resolved_from = from.unwrap_or_else(|| shanghai_date(min_time));
    // Default `to` to `yesterday` (not `max_time`) so quiet trailing days with 0 plays are also
    // marked in `song_play_daily_rollup_dates`, keeping the contiguous rollup fast-path active.
    let resolved_to = to.unwrap_or(yesterday).min(yesterday);

    if resolved_from > resolved_to {
        return Ok(None);
    }

    let start_utc = shanghai_day_bounds(resolved_from).0;
    let end_utc = shanghai_day_bounds(resolved_to).1;
    let total_days = ((resolved_to - resolved_from).num_days() + 1) as usize;
    let estimated_song_days =
        CreatorAnalyticsDao::count_song_play_song_days(pool, start_utc, end_utc, SHANGHAI_TZ_NAME)
            .await?;

    Ok(Some(CreatorPlayBackfillPlan {
        from: resolved_from,
        to: resolved_to,
        total_days,
        estimated_song_days,
    }))
}

/// Executes the idempotent range backfill inside a single transaction.
pub async fn apply_backfill(
    pool: &PgPool,
    plan: &CreatorPlayBackfillPlan,
) -> anyhow::Result<CreatorPlayBackfillSummary> {
    let start_utc = shanghai_day_bounds(plan.from).0;
    let end_utc = shanghai_day_bounds(plan.to).1;
    let computed_at = Utc::now();

    let mut dates = Vec::with_capacity(plan.total_days);
    let mut cursor = plan.from;
    while cursor <= plan.to {
        dates.push(cursor);
        let Some(next) = cursor.checked_add_days(Days::new(1)) else {
            break;
        };
        cursor = next;
    }

    let mut tx = pool.begin().await?;
    let song_rows_written = SongPlayDailyStatsDao::replace_range(
        &mut tx,
        plan.from,
        plan.to,
        start_utc,
        end_utc,
        SHANGHAI_TZ_NAME,
        computed_at,
    )
    .await?;
    let source_rows_written = SongPlayDailySourceStatsDao::replace_range(
        &mut tx,
        plan.from,
        plan.to,
        start_utc,
        end_utc,
        SHANGHAI_TZ_NAME,
        computed_at,
    )
    .await?;
    SongPlayDailyRollupDao::mark_rolled_up_batch(&mut *tx, &dates, computed_at).await?;
    tx.commit().await?;

    Ok(CreatorPlayBackfillSummary {
        from: plan.from,
        to: plan.to,
        days_marked: dates.len(),
        song_rows_written,
        source_rows_written,
    })
}
