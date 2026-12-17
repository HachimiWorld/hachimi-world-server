use crate::db::user::UserId;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgExecutor;

macro_rules! query_user_daily_activity {
    () => {
        sqlx::query_as!(
            UserDailyActivity, r#"
            SELECT
                activity_date,
                user_id as "user_id: _",
                did_play,
                platform,
                client_version,
                first_seen_at,
                last_seen_at
            FROM user_daily_activity
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            UserDailyActivity, r#"
            SELECT
                activity_date,
                user_id as "user_id: _",
                did_play,
                platform,
                client_version,
                first_seen_at,
                last_seen_at
            FROM user_daily_activity
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_daily_metrics {
    () => {
        sqlx::query_as!(
            DailyMetric, r#"
            SELECT
                metric_date,
                dau,
                play_dau,
                anonymous_play_dau,
                new_users,
                total_plays,
                new_songs,
                new_comments,
                new_moments,
                platform_breakdown,
                version_breakdown,
                computed_at
            FROM daily_metrics
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            DailyMetric, r#"
            SELECT
                metric_date,
                dau,
                play_dau,
                anonymous_play_dau,
                new_users,
                total_plays,
                new_songs,
                new_comments,
                new_moments,
                platform_breakdown,
                version_breakdown,
                computed_at
            FROM daily_metrics
            "# + $extra,
            $($arg),*
        )
    };
}

/// Daily presence record for a signed-in user on one `Asia/Shanghai` natural date.
/// @since 261216
#[derive(sqlx::FromRow, Debug, Clone, Serialize, Deserialize)]
pub struct UserDailyActivity {
    pub activity_date: NaiveDate,
    pub user_id: UserId,
    pub did_play: bool,
    pub platform: String,
    pub client_version: Option<String>,
    pub first_seen_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
}

/// **Derived data**: daily aggregated metrics for one `Asia/Shanghai` natural date.
///
/// Every counter and breakdown is derived from source tables (`user_daily_activity`, `song_plays`,
/// `users`, `songs`, `comments`, `moments`) and can be recomputed idempotently at any time.
/// @since 261216
#[derive(sqlx::FromRow, Debug, Clone, Serialize, Deserialize)]
pub struct DailyMetric {
    pub metric_date: NaiveDate,
    /// Derived: distinct signed-in active users from `user_daily_activity`.
    pub dau: i64,
    /// Derived: distinct signed-in users who played a song from `song_plays`.
    pub play_dau: i64,
    /// Derived: distinct `anonymous_uid` from `song_plays`.
    pub anonymous_play_dau: i64,
    /// Derived: count of `users` created on `metric_date`.
    pub new_users: i64,
    /// Derived: count of `song_plays` created on `metric_date`.
    pub total_plays: i64,
    /// Derived: count of `songs` created on `metric_date`.
    pub new_songs: i64,
    /// Derived: count of `comments` created on `metric_date`.
    pub new_comments: i64,
    /// Derived: count of `moments` created on `metric_date`.
    pub new_moments: i64,
    /// Derived: JSON object mapping closed platform name to active user count.
    pub platform_breakdown: Value,
    /// Derived: JSON object mapping `<platform>/<major.minor>` to active user count.
    pub version_breakdown: Value,
    /// When this derived snapshot was last computed.
    pub computed_at: DateTime<Utc>,
}

/// Raw daily counts aggregated from source tables for one `[start_utc, end_utc)` window.
/// @since 261216
#[derive(Debug, Clone, Copy)]
pub struct DaySourceCounts {
    pub dau: i64,
    pub play_dau: i64,
    pub anonymous_play_dau: i64,
    pub new_users: i64,
    pub total_plays: i64,
    pub new_songs: i64,
    pub new_comments: i64,
    pub new_moments: i64,
}

pub struct UserDailyActivityDao;

impl UserDailyActivityDao {
    /// Idempotently inserts or merges a user's daily activity row.
    ///
    /// Preserves `did_play = true`, keeps the first non-`"other"` platform and first known
    /// `client_version`, and widens `[first_seen_at, last_seen_at]`.
    pub async fn upsert<'e>(
        executor: impl PgExecutor<'e>,
        activity_date: NaiveDate,
        user_id: UserId,
        did_play: bool,
        platform: &str,
        client_version: Option<&str>,
        seen_at: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            r#"
            INSERT INTO user_daily_activity (
                activity_date,
                user_id,
                did_play,
                platform,
                client_version,
                first_seen_at,
                last_seen_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $6)
            ON CONFLICT (activity_date, user_id) DO UPDATE SET
                did_play = user_daily_activity.did_play OR EXCLUDED.did_play,
                platform = CASE
                    WHEN user_daily_activity.platform = 'other' AND EXCLUDED.platform <> 'other'
                        THEN EXCLUDED.platform
                    ELSE user_daily_activity.platform
                END,
                client_version = COALESCE(user_daily_activity.client_version, EXCLUDED.client_version),
                first_seen_at = LEAST(user_daily_activity.first_seen_at, EXCLUDED.first_seen_at),
                last_seen_at = GREATEST(user_daily_activity.last_seen_at, EXCLUDED.last_seen_at)
            "#,
            activity_date,
            user_id as UserId,
            did_play,
            platform,
            client_version,
            seen_at,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn get_by_date_and_user<'e>(
        executor: impl PgExecutor<'e>,
        activity_date: NaiveDate,
        user_id: UserId,
    ) -> sqlx::Result<Option<UserDailyActivity>> {
        query_user_daily_activity!(
            "WHERE activity_date = $1 AND user_id = $2",
            activity_date,
            user_id as UserId
        )
        .fetch_optional(executor)
        .await
    }

    pub async fn count_platform_breakdown<'e>(
        executor: impl PgExecutor<'e>,
        activity_date: NaiveDate,
    ) -> sqlx::Result<Vec<(String, i64)>> {
        let rows = sqlx::query!(
            r#"
            SELECT platform, COUNT(*) AS "count!"
            FROM user_daily_activity
            WHERE activity_date = $1
            GROUP BY platform
            ORDER BY platform
            "#,
            activity_date
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| (r.platform, r.count)).collect())
    }

    pub async fn count_version_breakdown<'e>(
        executor: impl PgExecutor<'e>,
        activity_date: NaiveDate,
    ) -> sqlx::Result<Vec<(String, String, i64)>> {
        let rows = sqlx::query!(
            r#"
            SELECT platform, client_version AS "client_version!", COUNT(*) AS "count!"
            FROM user_daily_activity
            WHERE activity_date = $1 AND client_version IS NOT NULL
            GROUP BY platform, client_version
            ORDER BY platform, client_version
            "#,
            activity_date
        )
        .fetch_all(executor)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.platform, r.client_version, r.count))
            .collect())
    }

    /// Idempotently backfills `user_daily_activity` rows from `song_plays` in `[start_utc, end_utc)`.
    /// Groups plays by `(natural date in tz, user_id)` and merges without overwriting existing
    /// non-`"other"` platforms or known client versions. Returns rows affected.
    pub async fn backfill_from_song_plays<'e>(
        executor: impl PgExecutor<'e>,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        tz: &str,
    ) -> sqlx::Result<u64> {
        let res = sqlx::query!(
            r#"
            INSERT INTO user_daily_activity (
                activity_date,
                user_id,
                did_play,
                platform,
                client_version,
                first_seen_at,
                last_seen_at
            )
            SELECT
                (create_time AT TIME ZONE $3)::date AS activity_date,
                user_id,
                TRUE AS did_play,
                'other' AS platform,
                NULL::text AS client_version,
                MIN(create_time) AS first_seen_at,
                MAX(create_time) AS last_seen_at
            FROM song_plays
            WHERE user_id IS NOT NULL
              AND create_time >= $1
              AND create_time < $2
            GROUP BY (create_time AT TIME ZONE $3)::date, user_id
            ON CONFLICT (activity_date, user_id) DO UPDATE SET
                did_play = TRUE,
                first_seen_at = LEAST(user_daily_activity.first_seen_at, EXCLUDED.first_seen_at),
                last_seen_at = GREATEST(user_daily_activity.last_seen_at, EXCLUDED.last_seen_at)
            "#,
            start_utc,
            end_utc,
            tz,
        )
        .execute(executor)
        .await?;
        Ok(res.rows_affected())
    }

    /// Counts distinct `(natural date in tz, user_id)` pairs in `song_plays` within `[start_utc, end_utc)`.
    /// Used for dry-run backfill reporting.
    pub async fn count_song_play_user_days<'e>(
        executor: impl PgExecutor<'e>,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        tz: &str,
    ) -> sqlx::Result<i64> {
        let row = sqlx::query!(
            r#"
            SELECT COUNT(*) AS "count!"
            FROM (
                SELECT 1
                FROM song_plays
                WHERE user_id IS NOT NULL
                  AND create_time >= $1
                  AND create_time < $2
                GROUP BY (create_time AT TIME ZONE $3)::date, user_id
            ) t
            "#,
            start_utc,
            end_utc,
            tz,
        )
        .fetch_one(executor)
        .await?;
        Ok(row.count)
    }
}

pub struct DailyMetricDao;

impl DailyMetricDao {
    pub async fn upsert<'e>(executor: impl PgExecutor<'e>, metric: &DailyMetric) -> sqlx::Result<()> {
        sqlx::query!(
            r#"
            INSERT INTO daily_metrics (
                metric_date,
                dau,
                play_dau,
                anonymous_play_dau,
                new_users,
                total_plays,
                new_songs,
                new_comments,
                new_moments,
                platform_breakdown,
                version_breakdown,
                computed_at
            )
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT (metric_date) DO UPDATE SET
                dau = EXCLUDED.dau,
                play_dau = EXCLUDED.play_dau,
                anonymous_play_dau = EXCLUDED.anonymous_play_dau,
                new_users = EXCLUDED.new_users,
                total_plays = EXCLUDED.total_plays,
                new_songs = EXCLUDED.new_songs,
                new_comments = EXCLUDED.new_comments,
                new_moments = EXCLUDED.new_moments,
                platform_breakdown = EXCLUDED.platform_breakdown,
                version_breakdown = EXCLUDED.version_breakdown,
                computed_at = EXCLUDED.computed_at
            "#,
            metric.metric_date,
            metric.dau,
            metric.play_dau,
            metric.anonymous_play_dau,
            metric.new_users,
            metric.total_plays,
            metric.new_songs,
            metric.new_comments,
            metric.new_moments,
            metric.platform_breakdown,
            metric.version_breakdown,
            metric.computed_at,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn get_by_date<'e>(
        executor: impl PgExecutor<'e>,
        metric_date: NaiveDate,
    ) -> sqlx::Result<Option<DailyMetric>> {
        query_daily_metrics!("WHERE metric_date = $1", metric_date)
            .fetch_optional(executor)
            .await
    }

    pub async fn list_range<'e>(
        executor: impl PgExecutor<'e>,
        from: NaiveDate,
        to: NaiveDate,
    ) -> sqlx::Result<Vec<DailyMetric>> {
        query_daily_metrics!(
            "WHERE metric_date >= $1 AND metric_date <= $2 ORDER BY metric_date",
            from,
            to
        )
        .fetch_all(executor)
        .await
    }

    /// Aggregates all daily counts for one `Asia/Shanghai` date and its UTC half-open interval
    /// `[start_utc, end_utc)`.
    pub async fn aggregate_source_counts<'e>(
        executor: impl PgExecutor<'e>,
        metric_date: NaiveDate,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
    ) -> sqlx::Result<DaySourceCounts> {
        let row = sqlx::query!(
            r#"
            SELECT
                (SELECT COUNT(*) FROM user_daily_activity WHERE activity_date = $1) AS "dau!",
                (SELECT COUNT(DISTINCT user_id) FROM song_plays WHERE user_id IS NOT NULL AND create_time >= $2 AND create_time < $3) AS "play_dau!",
                (SELECT COUNT(DISTINCT anonymous_uid) FROM song_plays WHERE anonymous_uid IS NOT NULL AND create_time >= $2 AND create_time < $3) AS "anonymous_play_dau!",
                (SELECT COUNT(*) FROM users WHERE create_time >= $2 AND create_time < $3) AS "new_users!",
                (SELECT COUNT(*) FROM song_plays WHERE create_time >= $2 AND create_time < $3) AS "total_plays!",
                (SELECT COUNT(*) FROM songs WHERE create_time >= $2 AND create_time < $3) AS "new_songs!",
                (SELECT COUNT(*) FROM comments WHERE create_time >= $2 AND create_time < $3) AS "new_comments!",
                (SELECT COUNT(*) FROM moments WHERE create_time >= $2 AND create_time < $3) AS "new_moments!"
            "#,
            metric_date,
            start_utc,
            end_utc,
        )
        .fetch_one(executor)
        .await?;

        Ok(DaySourceCounts {
            dau: row.dau,
            play_dau: row.play_dau,
            anonymous_play_dau: row.anonymous_play_dau,
            new_users: row.new_users,
            total_plays: row.total_plays,
            new_songs: row.new_songs,
            new_comments: row.new_comments,
            new_moments: row.new_moments,
        })
    }

    /// Finds the earliest and latest timestamps across source tables (`song_plays`, `users`,
    /// `songs`, `comments`, `moments`) to determine the default backfill window.
    pub async fn source_time_bounds<'e>(
        executor: impl PgExecutor<'e>,
    ) -> sqlx::Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
        let row = sqlx::query!(
            r#"
            SELECT
                LEAST(
                    (SELECT MIN(create_time) FROM song_plays),
                    (SELECT MIN(create_time) FROM users),
                    (SELECT MIN(create_time) FROM songs),
                    (SELECT MIN(create_time) FROM comments),
                    (SELECT MIN(create_time) FROM moments)
                ) AS min_time,
                GREATEST(
                    (SELECT MAX(create_time) FROM song_plays),
                    (SELECT MAX(create_time) FROM users),
                    (SELECT MAX(create_time) FROM songs),
                    (SELECT MAX(create_time) FROM comments),
                    (SELECT MAX(create_time) FROM moments)
                ) AS max_time
            "#
        )
        .fetch_one(executor)
        .await?;
        Ok((row.min_time, row.max_time))
    }
}
