//! Periodic reconciliation of derived creator statistics on `creators`.
//!
//! Song publication/hide/restore transactions update `public_song_count`, `first_release_time`,
//! and `latest_release_time` synchronously via [CreatorDao::recompute_song_stats_for_user].
//! High-frequency `song_plays` writes never touch `creators` on the hot playback path; instead,
//! [start_stats_reconcile_job] runs periodically under a PostgreSQL transaction-scoped advisory
//! lock (`pg_try_advisory_xact_lock`) to refresh `total_play_count` and self-heal any drift
//! across the whole table.
//!
//! @since 261218

use crate::db::creator::{CreatorDao, CreatorReconcileReport};
use crate::web::state::AppState;
use chrono::Utc;
use metrics::{counter, histogram};
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info};

/// Interval between full creator stats reconciliations (1 hour).
const RECONCILE_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// ASCII `"HWCREATR"` advisory lock key (same failure domain as PostgreSQL, auto-released on commit/rollback).
const RECONCILE_LOCK_KEY: i64 = 0x4857_4352_4541_5452u64 as i64;

pub const METRIC_RECONCILE_DURATION: &str = "creators_stats_reconcile_duration_seconds";
const METRIC_RECONCILE_RUNS: &str = "creators_stats_reconcile_runs_total";

/// Runs a single idempotent reconciliation pass guarded by `pg_try_advisory_xact_lock`.
///
/// Returns `Ok(None)` when another replica already holds the transaction advisory lock.
/// Explicit dependency (`&PgPool`) keeps this directly testable without [AppState] or Redis.
/// @since 261218
pub async fn reconcile_creators_stats(pool: &PgPool) -> anyhow::Result<Option<CreatorReconcileReport>> {
    let mut tx = pool.begin().await?;
    if !CreatorDao::try_advisory_xact_lock(&mut tx, RECONCILE_LOCK_KEY).await? {
        tx.rollback().await?;
        counter!(METRIC_RECONCILE_RUNS, "outcome" => "skipped_locked").increment(1);
        debug!("Creator stats reconcile is running on another replica, skipping");
        return Ok(None);
    }

    let started = Instant::now();
    let result = async {
        let report = CreatorDao::reconcile_all_stats(&mut tx, Utc::now()).await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(report)
    }
    .await;

    let elapsed = started.elapsed();
    histogram!(METRIC_RECONCILE_DURATION).record(elapsed.as_secs_f64());

    match result {
        Ok(report) => {
            counter!(METRIC_RECONCILE_RUNS, "outcome" => "ok").increment(1);
            if report.upserted_rows > 0 || report.zeroed_rows > 0 {
                info!(
                    upserted_rows = report.upserted_rows,
                    zeroed_rows = report.zeroed_rows,
                    elapsed_ms = elapsed.as_millis() as u64,
                    "Reconciled materialized creator stats"
                );
            } else {
                debug!(
                    elapsed_ms = elapsed.as_millis() as u64,
                    "Creator stats reconcile completed with no changes"
                );
            }
            Ok(Some(report))
        }
        Err(e) => {
            counter!(METRIC_RECONCILE_RUNS, "outcome" => "error").increment(1);
            Err(e.into())
        }
    }
}

/// Spawns the periodic creator stats reconciliation background task with graceful shutdown.
/// @since 261218
pub fn start_stats_reconcile_job(state: AppState, cancel_token: CancellationToken) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + RECONCILE_INTERVAL,
            RECONCILE_INTERVAL,
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    info!("Creator stats reconcile job shutting down");
                    break;
                }
                _ = interval.tick() => {
                    if let Err(e) = reconcile_creators_stats(&state.sql_pool).await {
                        error!("Scheduled creator stats reconcile failed: {e:?}");
                    }
                }
            }
        }
    });
}
