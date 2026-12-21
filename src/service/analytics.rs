//! Daily active user (DAU) tracking, persistence, and daily metrics rollup.
//!
//! All natural dates use `Asia/Shanghai` (UTC+8), matching `service::sitemap`.
//!
//! Design invariants:
//! - **System of record first**: PostgreSQL (`user_daily_activity`) is written *before* setting the
//!   L2 Redis dedup marker (`dau:seen:*` / `dau:play_seen:*`) and L1 in-memory cache
//!   ([DailySeenCache]). A transient DB error therefore never permanently suppresses retries for
//!   the rest of the day, while concurrent first-seen requests remain safe because the PG upsert is
//!   idempotent.
//! - **Single writer for Prometheus gauges**: Request paths only update Redis HyperLogLogs (with
//!   35-day TTLs); [start_metrics_reporter] is the sole writer of DAU Prometheus gauges (on startup
//!   and every 60s), avoiding hot-path `PFCOUNT` round-trips, cross-replica skew, and stale values
//!   across `00:00 Asia/Shanghai`.
//! - **Explicit dependencies**: Core functions take `&PgPool`, `&ConnectionManager`,
//!   `&DailySeenCache`, and `&RedLock` rather than the full `AppState`.

use crate::db::creator_analytics::SongPlayDailyRollupDao;
use crate::db::daily_activity::{DailyMetric, DailyMetricDao, UserDailyActivityDao};
use crate::db::user::UserId;
use crate::util::client_ua::{ClientInfo, ClientPlatform};
use crate::util::redlock::RedLock;
use crate::web::state::AppState;
use chrono::{DateTime, Days, NaiveDate, TimeZone, Utc};
use chrono_tz::Asia::Shanghai;
use metrics::gauge;
use redis::aio::ConnectionManager;
use serde_json::{Map, Value};
use sqlx::PgPool;
use std::collections::HashSet;
use std::sync::RwLock;
use tokio_cron_scheduler::{Job, JobScheduler};
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

/// Canonical timezone name shared between Rust date math and SQL `AT TIME ZONE`.
pub const SHANGHAI_TZ_NAME: &str = "Asia/Shanghai";
/// TTL for Redis HyperLogLog keys (35 days: covers MAU windows plus margin, prevents unbounded growth).
pub const HLL_TTL_SECS: i64 = 35 * 24 * 3600;
/// TTL for per-user daily DB-write dedup markers (48 hours).
pub const SEEN_TTL_SECS: u64 = 48 * 3600;
/// Cap on L1 in-memory dedup sets to keep per-instance RAM strictly bounded.
const MAX_L1_ENTRIES: usize = 100_000;
/// How often each replica refreshes its Prometheus DAU gauges from Redis HLLs.
const GAUGE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
/// Daily rollup schedule: 00:05:00 Beijing time (sec min hour day month weekday).
const ROLLUP_SCHEDULE: &str = "0 5 0 * * *";
const ROLLUP_LOCK_NAME: &str = "analytics:daily_rollup";

/// Converts a UTC timestamp to its `Asia/Shanghai` natural date.
/// @since 261216
pub fn shanghai_date(utc: DateTime<Utc>) -> NaiveDate {
    utc.with_timezone(&Shanghai).date_naive()
}

/// Returns the UTC half-open interval `[start_utc, end_utc)` for an `Asia/Shanghai` natural date.
/// @since 261216
pub fn shanghai_day_bounds(date: NaiveDate) -> (DateTime<Utc>, DateTime<Utc>) {
    let start_local = date.and_hms_opt(0, 0, 0).expect("valid midnight");
    let next_date = date.checked_add_days(Days::new(1)).expect("valid next date");
    let end_local = next_date.and_hms_opt(0, 0, 0).expect("valid midnight");

    let start_utc = Shanghai
        .from_local_datetime(&start_local)
        .earliest()
        .expect("Asia/Shanghai midnight exists")
        .with_timezone(&Utc);
    let end_utc = Shanghai
        .from_local_datetime(&end_local)
        .earliest()
        .expect("Asia/Shanghai midnight exists")
        .with_timezone(&Utc);
    (start_utc, end_utc)
}

pub fn active_hll_key(date: NaiveDate) -> String {
    format!("dau:active:hll:{date}")
}

/// Keeps the historical `dau:hll:{date}` prefix for signed-in play DAU continuity.
pub fn play_hll_key(date: NaiveDate) -> String {
    format!("dau:hll:{date}")
}

pub fn anonymous_play_hll_key(date: NaiveDate) -> String {
    format!("dau_anonymous:hll:{date}")
}

pub fn platform_hll_key(date: NaiveDate, platform: ClientPlatform) -> String {
    format!("dau:platform:hll:{date}:{}", platform.as_str())
}

fn seen_active_key(date: NaiveDate, uid: UserId) -> String {
    format!("dau:seen:{date}:{uid}")
}

fn seen_play_key(date: NaiveDate, uid: UserId) -> String {
    format!("dau:play_seen:{date}:{uid}")
}

struct SeenBucket {
    date: NaiveDate,
    active: HashSet<(i64, ClientPlatform)>,
    played: HashSet<i64>,
}

impl SeenBucket {
    fn ensure_date(&mut self, date: NaiveDate) {
        if self.date != date {
            self.date = date;
            self.active.clear();
            self.played.clear();
        }
    }
}

/// Bounded per-process L1 deduplication cache for daily user activity.
/// Automatically clears when the `Asia/Shanghai` date rolls over.
/// @since 261216
pub struct DailySeenCache {
    inner: RwLock<SeenBucket>,
}

impl Default for DailySeenCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DailySeenCache {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(SeenBucket {
                date: shanghai_date(Utc::now()),
                active: HashSet::new(),
                played: HashSet::new(),
            }),
        }
    }

    pub fn has_active(&self, date: NaiveDate, uid: UserId, platform: ClientPlatform) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.date == date && guard.active.contains(&(uid.0, platform))
    }

    pub fn mark_active(&self, date: NaiveDate, uid: UserId, platform: ClientPlatform) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.ensure_date(date);
        if guard.active.len() < MAX_L1_ENTRIES {
            guard.active.insert((uid.0, platform));
        }
    }

    pub fn has_played(&self, date: NaiveDate, uid: UserId) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.date == date && guard.played.contains(&uid.0)
    }

    pub fn mark_played(&self, date: NaiveDate, uid: UserId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.ensure_date(date);
        if guard.played.len() < MAX_L1_ENTRIES {
            guard.played.insert(uid.0);
        }
    }
}

/// Snapshot returned by [refresh_realtime_gauges] for logging and testing.
/// @since 261216
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeDauSnapshot {
    pub date: NaiveDate,
    pub active_users: i64,
    pub play_users: i64,
    pub anonymous_play_users: i64,
    pub by_platform: Vec<(ClientPlatform, i64)>,
}

/// Records signed-in user activity (`did_play = false` for general API traffic, `did_play = true`
/// for song plays) on the current `Asia/Shanghai` date.
///
/// Failures are logged and swallowed so analytics never break user requests.
/// @since 261216
pub async fn record_signed_in_activity(
    pool: &PgPool,
    redis_conn: &ConnectionManager,
    cache: &DailySeenCache,
    uid: UserId,
    client: &ClientInfo,
    did_play: bool,
    now: DateTime<Utc>,
) {
    let date = shanghai_date(now);
    let hit_l1 = if did_play {
        cache.has_played(date, uid)
    } else {
        cache.has_active(date, uid, client.platform)
    };
    if hit_l1 {
        return;
    }

    if let Err(e) =
        record_signed_in_activity_inner(pool, redis_conn, date, uid, client, did_play, now).await
    {
        warn!(
            uid = uid.0,
            did_play,
            platform = client.platform.as_str(),
            "Failed to record daily user activity: {e:#}"
        );
        return;
    }

    cache.mark_active(date, uid, client.platform);
    if did_play {
        cache.mark_played(date, uid);
    }
}

async fn record_signed_in_activity_inner(
    pool: &PgPool,
    redis_conn: &ConnectionManager,
    date: NaiveDate,
    uid: UserId,
    client: &ClientInfo,
    did_play: bool,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut redis = redis_conn.clone();
    let active_key = active_hll_key(date);
    let platform_key = platform_hll_key(date, client.platform);
    let seen_key = if did_play {
        seen_play_key(date, uid)
    } else {
        seen_active_key(date, uid)
    };

    // 1. Update Redis HLLs (with TTL) and read-only check whether PG was already written today.
    let mut pipe = redis::pipe();
    pipe.cmd("PFADD").arg(&active_key).arg(uid.0)
        .cmd("EXPIRE").arg(&active_key).arg(HLL_TTL_SECS)
        .cmd("PFADD").arg(&platform_key).arg(uid.0)
        .cmd("EXPIRE").arg(&platform_key).arg(HLL_TTL_SECS);
    if did_play {
        let play_key = play_hll_key(date);
        pipe.cmd("PFADD").arg(&play_key).arg(uid.0)
            .cmd("EXPIRE").arg(&play_key).arg(HLL_TTL_SECS);
    }
    pipe.cmd("EXISTS").arg(&seen_key);

    let results: Vec<i64> = pipe.query_async(&mut redis).await?;
    let already_persisted = results.last().copied().unwrap_or(0) != 0;

    // 2. Write System of Record (PostgreSQL) BEFORE setting the Redis dedup marker, so a transient
    // DB failure never permanently suppresses retries for the rest of the day.
    if !already_persisted {
        UserDailyActivityDao::upsert(
            pool,
            date,
            uid,
            did_play,
            client.platform.as_str(),
            client.version.as_deref(),
            now,
        )
        .await?;

        let mut mark_pipe = redis::pipe();
        mark_pipe
            .cmd("SET").arg(&seen_key).arg(1).arg("EX").arg(SEEN_TTL_SECS);
        if did_play {
            mark_pipe
                .cmd("SET").arg(seen_active_key(date, uid)).arg(1).arg("EX").arg(SEEN_TTL_SECS);
        }
        let _: () = mark_pipe.query_async(&mut redis).await?;
    }

    Ok(())
}

/// Records anonymous song playback into the `Asia/Shanghai` daily HLL with a 35-day TTL.
/// Uses `anonymous_uid` (consistent with `song_plays.anonymous_uid`, avoiding raw IP storage in Redis).
/// @since 261216
pub async fn record_anonymous_play(
    redis_conn: &ConnectionManager,
    anonymous_uid: i64,
    now: DateTime<Utc>,
) {
    let date = shanghai_date(now);
    let mut redis = redis_conn.clone();
    let key = anonymous_play_hll_key(date);
    let mut pipe = redis::pipe();
    pipe.cmd("PFADD").arg(&key).arg(anonymous_uid)
        .cmd("EXPIRE").arg(&key).arg(HLL_TTL_SECS);
    if let Err(e) = pipe.query_async::<()>(&mut redis).await {
        warn!("Failed to record daily anonymous play activity: {e:#}");
    }
}

/// Polls Redis HLLs for `shanghai_date(now)` in a single pipeline and sets all DAU gauges.
///
/// Sole writer of all Prometheus DAU gauges: runs on startup and every 60 seconds on every replica,
/// so gauges reset cleanly at `00:00 Asia/Shanghai` and stay consistent across restarts/rollouts.
/// @since 261216
pub async fn refresh_realtime_gauges(
    redis_conn: &ConnectionManager,
    now: DateTime<Utc>,
) -> anyhow::Result<RealtimeDauSnapshot> {
    let date = shanghai_date(now);
    let mut redis = redis_conn.clone();

    let mut pipe = redis::pipe();
    pipe.cmd("PFCOUNT").arg(active_hll_key(date))
        .cmd("PFCOUNT").arg(play_hll_key(date))
        .cmd("PFCOUNT").arg(anonymous_play_hll_key(date));
    for platform in ClientPlatform::ALL {
        pipe.cmd("PFCOUNT").arg(platform_hll_key(date, platform));
    }

    let counts: Vec<i64> = pipe.query_async(&mut redis).await?;
    let active_users = counts.first().copied().unwrap_or(0);
    let play_users = counts.get(1).copied().unwrap_or(0);
    let anonymous_play_users = counts.get(2).copied().unwrap_or(0);

    gauge!("daily_active_users").set(active_users as f64);
    gauge!("daily_active_user").set(play_users as f64);
    gauge!("daily_active_anonymous_user").set(anonymous_play_users as f64);

    let mut by_platform = Vec::with_capacity(ClientPlatform::ALL.len());
    for (idx, platform) in ClientPlatform::ALL.iter().copied().enumerate() {
        let count = counts.get(3 + idx).copied().unwrap_or(0);
        gauge!("daily_active_users_by_platform", "platform" => platform.as_str()).set(count as f64);
        by_platform.push((platform, count));
    }

    Ok(RealtimeDauSnapshot {
        date,
        active_users,
        play_users,
        anonymous_play_users,
        by_platform,
    })
}

/// Starts the background task that periodically syncs Prometheus DAU gauges from Redis.
/// @since 261216
pub fn start_metrics_reporter(state: AppState, cancel_token: CancellationToken) {
    tokio::spawn(async move {
        if let Err(e) = refresh_realtime_gauges(&state.redis_conn, Utc::now()).await {
            warn!("Initial DAU gauge refresh failed: {e:#}");
        }
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => break,
                _ = tokio::time::sleep(GAUGE_POLL_INTERVAL) => {}
            }
            if let Err(e) = refresh_realtime_gauges(&state.redis_conn, Utc::now()).await {
                warn!("Failed to refresh DAU gauges: {e:#}");
            }
        }
    });
}

/// Computes and persists the **derived** `daily_metrics` row for one `Asia/Shanghai` date directly
/// from `user_daily_activity` and the source tables.
/// @since 261216
pub async fn rollup_day(pool: &PgPool, date: NaiveDate) -> anyhow::Result<DailyMetric> {
    let (start_utc, end_utc) = shanghai_day_bounds(date);
    let counts = DailyMetricDao::aggregate_source_counts(pool, date, start_utc, end_utc).await?;
    let platforms = UserDailyActivityDao::count_platform_breakdown(pool, date).await?;
    let versions = UserDailyActivityDao::count_version_breakdown(pool, date).await?;

    let platform_breakdown = Value::Object(
        platforms
            .into_iter()
            .map(|(k, v)| (k, Value::from(v)))
            .collect::<Map<String, Value>>(),
    );
    let version_breakdown = Value::Object(
        versions
            .into_iter()
            .map(|(platform, version, count)| (format!("{platform}/{version}"), Value::from(count)))
            .collect::<Map<String, Value>>(),
    );

    let metric = DailyMetric {
        metric_date: date,
        dau: counts.dau,
        play_dau: counts.play_dau,
        anonymous_play_dau: counts.anonymous_play_dau,
        new_users: counts.new_users,
        total_plays: counts.total_plays,
        new_songs: counts.new_songs,
        new_comments: counts.new_comments,
        new_moments: counts.new_moments,
        platform_breakdown,
        version_breakdown,
        computed_at: Utc::now(),
    };
    DailyMetricDao::upsert(pool, &metric).await?;
    Ok(metric)
}

/// Self-heals `user_daily_activity` from `song_plays` for `date` (in case a real-time write was
/// skipped during a transient outage), then computes and persists `daily_metrics`.
/// @since 261216
pub async fn reconcile_and_rollup_day(pool: &PgPool, date: NaiveDate) -> anyhow::Result<DailyMetric> {
    let (start_utc, end_utc) = shanghai_day_bounds(date);
    UserDailyActivityDao::backfill_from_song_plays(pool, start_utc, end_utc, SHANGHAI_TZ_NAME)
        .await?;
    let metric = rollup_day(pool, date).await?;
    crate::service::creator_analytics::rollup_day(pool, date).await?;
    Ok(metric)
}

/// Reconciles and rolls up `date` under the shared distributed lock.
/// Skips cleanly if another replica holds the lock.
/// @since 261216
pub async fn run_rollup_for_date(
    pool: &PgPool,
    red_lock: &RedLock,
    date: NaiveDate,
) -> anyhow::Result<Option<DailyMetric>> {
    let Some(_guard) = red_lock.try_lock(ROLLUP_LOCK_NAME).await? else {
        info!("Daily metrics rollup is running on another replica, skipping");
        return Ok(None);
    };
    let metric = reconcile_and_rollup_day(pool, date).await?;
    info!(
        metric_date = %metric.metric_date,
        dau = metric.dau,
        play_dau = metric.play_dau,
        anonymous_play_dau = metric.anonymous_play_dau,
        total_plays = metric.total_plays,
        "Rolled up daily metrics"
    );
    Ok(Some(metric))
}

fn yesterday_shanghai(now: DateTime<Utc>) -> NaiveDate {
    shanghai_date(now)
        .checked_sub_days(Days::new(1))
        .expect("valid yesterday")
}

/// Starts the daily `00:05 Asia/Shanghai` rollup cron job plus a one-shot startup check so
/// yesterday's row is not missed across maintenance windows.
/// @since 261216
pub async fn start_daily_rollup_job(
    state: AppState,
    cancel_token: CancellationToken,
) -> anyhow::Result<()> {
    // Startup catch-up: if yesterday has no daily_metrics row yet, compute it asynchronously.
    let catchup_pool = state.sql_pool.clone();
    let catchup_lock = state.red_lock.clone();
    tokio::spawn(async move {
        let yesterday = yesterday_shanghai(Utc::now());
        let needs_daily_metrics = match DailyMetricDao::get_by_date(&catchup_pool, yesterday).await {
            Ok(None) => true,
            Ok(Some(_)) => false,
            Err(e) => {
                warn!("Failed to check yesterday's daily_metrics on startup: {e:#}");
                false
            }
        };
        let needs_creator_rollup = match SongPlayDailyRollupDao::has_date(&catchup_pool, yesterday).await {
            Ok(exists) => !exists,
            Err(e) => {
                warn!("Failed to check yesterday's song_play_daily_rollup_dates on startup: {e:#}");
                false
            }
        };
        if needs_daily_metrics || needs_creator_rollup {
            if let Err(e) = run_rollup_for_date(&catchup_pool, &catchup_lock, yesterday).await {
                error!("Startup daily metrics catch-up failed: {e:?}");
            }
        }
    });

    let mut scheduler = JobScheduler::new().await?;
    let cron_pool = state.sql_pool.clone();
    let cron_lock = state.red_lock.clone();
    scheduler
        .add(Job::new_async_tz(ROLLUP_SCHEDULE, Shanghai, move |_, _| {
            let pool = cron_pool.clone();
            let lock = cron_lock.clone();
            Box::pin(async move {
                let yesterday = yesterday_shanghai(Utc::now());
                if let Err(e) = run_rollup_for_date(&pool, &lock, yesterday).await {
                    error!("Scheduled daily metrics rollup failed: {e:?}");
                }
            })
        })?)
        .await?;
    scheduler.start().await?;

    tokio::spawn(async move {
        cancel_token.cancelled().await;
        if let Err(e) = scheduler.shutdown().await {
            error!("Failed to shut down analytics rollup scheduler: {e:?}");
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shanghai_date_cuts_at_utc_plus_8_midnight() {
        // 2026-12-15 15:59:59 UTC == 2026-12-15 23:59:59 +08:00
        let before = Utc.with_ymd_and_hms(2026, 12, 15, 15, 59, 59).unwrap();
        // 2026-12-15 16:00:00 UTC == 2026-12-16 00:00:00 +08:00
        let after = Utc.with_ymd_and_hms(2026, 12, 15, 16, 0, 0).unwrap();

        assert_eq!(shanghai_date(before), NaiveDate::from_ymd_opt(2026, 12, 15).unwrap());
        assert_eq!(shanghai_date(after), NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());

        let (start, end) = shanghai_day_bounds(NaiveDate::from_ymd_opt(2026, 12, 16).unwrap());
        assert_eq!(start, after);
        assert_eq!(end, Utc.with_ymd_and_hms(2026, 12, 16, 16, 0, 0).unwrap());
    }

    #[test]
    fn rollup_schedule_parses() {
        assert!(Job::new_async_tz(ROLLUP_SCHEDULE, Shanghai, |_, _| Box::pin(async {})).is_ok());
    }

    #[test]
    fn daily_seen_cache_clears_on_day_rollover() {
        let cache = DailySeenCache::new();
        let d1 = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let d2 = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let uid = UserId(100001);

        cache.mark_active(d1, uid, ClientPlatform::Android);
        cache.mark_played(d1, uid);
        assert!(cache.has_active(d1, uid, ClientPlatform::Android));
        assert!(!cache.has_active(d1, uid, ClientPlatform::Jvm));
        assert!(cache.has_played(d1, uid));

        // Next day: misses until marked, and marking clears previous day
        assert!(!cache.has_active(d2, uid, ClientPlatform::Android));
        assert!(!cache.has_played(d2, uid));
        cache.mark_active(d2, uid, ClientPlatform::Android);
        assert!(cache.has_active(d2, uid, ClientPlatform::Android));
        assert!(!cache.has_active(d1, uid, ClientPlatform::Android));
        assert!(!cache.has_played(d2, uid));
    }
}
