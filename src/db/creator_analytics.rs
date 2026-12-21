//! Pure database access for creator playback analytics and derived daily rollup tables.
//!
//! All entity queries use explicit column lists (`dao-design`). No business rules or channel
//! presentation mappings live here.

use crate::db::playlist::PlaylistId;
use crate::db::song::SongId;
use crate::db::user::UserId;
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgExecutor, PgTransaction};
use std::collections::HashMap;

/// Sentinel stored in `song_play_daily_source_stats.source_type` when `song_plays.source_type`
/// is `NULL` (pre-`#1466` history). Kept distinct from `"app.unknown"` in storage so raw facts
/// remain lossless and recomputable.
/// @since 261218
pub const LEGACY_SOURCE_TYPE: &str = "__legacy__";

macro_rules! query_song_play_daily_stats {
    () => {
        sqlx::query_as!(
            SongPlayDailyStat,
            r#"
            SELECT
                stat_date,
                song_id as "song_id: _",
                total_plays,
                signed_plays,
                anonymous_plays,
                manual_plays,
                auto_plays,
                computed_at
            FROM song_play_daily_stats
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongPlayDailyStat,
            r#"
            SELECT
                stat_date,
                song_id as "song_id: _",
                total_plays,
                signed_plays,
                anonymous_plays,
                manual_plays,
                auto_plays,
                computed_at
            FROM song_play_daily_stats
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_song_play_daily_source_stats {
    () => {
        sqlx::query_as!(
            SongPlayDailySourceStat,
            r#"
            SELECT
                stat_date,
                song_id as "song_id: _",
                source_type,
                play_count,
                computed_at
            FROM song_play_daily_source_stats
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongPlayDailySourceStat,
            r#"
            SELECT
                stat_date,
                song_id as "song_id: _",
                source_type,
                play_count,
                computed_at
            FROM song_play_daily_source_stats
            "# + $extra,
            $($arg),*
        )
    };
}

/// **Derived data**: per-song daily playback totals and trigger counts (`Asia/Shanghai` date).
/// Recomputable from `song_plays` at any time.
/// @since 261218
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SongPlayDailyStat {
    pub stat_date: NaiveDate,
    pub song_id: SongId,
    pub total_plays: i64,
    pub signed_plays: i64,
    pub anonymous_plays: i64,
    pub manual_plays: i64,
    pub auto_plays: i64,
    pub computed_at: DateTime<Utc>,
}

/// **Derived data**: per-song daily playback counts broken down by raw `source_type`.
/// Recomputable from `song_plays` at any time.
/// @since 261218
#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SongPlayDailySourceStat {
    pub stat_date: NaiveDate,
    pub song_id: SongId,
    pub source_type: String,
    pub play_count: i64,
    pub computed_at: DateTime<Utc>,
}

/// Lightweight song metadata belonging to an uploader (`songs.uploader_uid`).
/// @since 261218
#[derive(Debug, Clone, FromRow)]
pub struct CreatorSongRow {
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub cover_art_url: String,
    pub is_private: bool,
    pub is_hidden: bool,
    pub release_time: DateTime<Utc>,
    pub create_time: DateTime<Utc>,
}

/// Live daily playback aggregate computed directly from `song_plays` for un-materialized dates.
/// @since 261218
#[derive(Debug, Clone, FromRow)]
pub struct LiveSongPlayDailyRow {
    pub stat_date: NaiveDate,
    pub song_id: SongId,
    pub total_plays: i64,
    pub signed_plays: i64,
    pub anonymous_plays: i64,
    pub manual_plays: i64,
    pub auto_plays: i64,
}

/// Live daily source breakdown computed directly from `song_plays` for un-materialized dates.
/// @since 261218
#[derive(Debug, Clone, FromRow)]
pub struct LiveSongSourceDailyRow {
    pub stat_date: NaiveDate,
    pub song_id: SongId,
    pub source_type: String,
    pub play_count: i64,
}

/// Exact distinct listener counts in a bounded time window.
/// @since 261218
#[derive(Debug, Clone, Copy, Default)]
pub struct DistinctListenerCounts {
    pub signed_listeners: i64,
    pub anonymous_listeners: i64,
}

/// Public, non-hidden playlist metadata for top source playlists.
/// @since 261218
#[derive(Debug, Clone, FromRow)]
pub struct PublicPlaylistBrief {
    pub id: PlaylistId,
    pub name: String,
    pub cover_url: Option<String>,
}

/// Ledger DAO for `song_play_daily_rollup_dates`.
pub struct SongPlayDailyRollupDao;

impl SongPlayDailyRollupDao {
    pub async fn has_date<'e>(
        executor: impl PgExecutor<'e>,
        stat_date: NaiveDate,
    ) -> sqlx::Result<bool> {
        let row = sqlx::query!(
            r#"SELECT EXISTS(SELECT 1 FROM song_play_daily_rollup_dates WHERE stat_date = $1) AS "exists!""#,
            stat_date
        )
        .fetch_one(executor)
        .await?;
        Ok(row.exists)
    }

    pub async fn mark_rolled_up<'e>(
        executor: impl PgExecutor<'e>,
        stat_date: NaiveDate,
        rolled_up_at: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            r#"
            INSERT INTO song_play_daily_rollup_dates (stat_date, rolled_up_at)
            VALUES ($1, $2)
            ON CONFLICT (stat_date) DO UPDATE SET rolled_up_at = EXCLUDED.rolled_up_at
            "#,
            stat_date,
            rolled_up_at
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn mark_rolled_up_batch<'e>(
        executor: impl PgExecutor<'e>,
        dates: &[NaiveDate],
        rolled_up_at: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        if dates.is_empty() {
            return Ok(());
        }
        sqlx::query!(
            r#"
            INSERT INTO song_play_daily_rollup_dates (stat_date, rolled_up_at)
            SELECT d, $2 FROM UNNEST($1::date[]) AS d
            ON CONFLICT (stat_date) DO UPDATE SET rolled_up_at = EXCLUDED.rolled_up_at
            "#,
            dates,
            rolled_up_at
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn list_rolled_up_dates<'e>(
        executor: impl PgExecutor<'e>,
        from_date: Option<NaiveDate>,
        to_date: NaiveDate,
    ) -> sqlx::Result<Vec<NaiveDate>> {
        let rows = sqlx::query!(
            r#"
            SELECT stat_date
            FROM song_play_daily_rollup_dates
            WHERE ($1::date IS NULL OR stat_date >= $1)
              AND stat_date <= $2
            ORDER BY stat_date ASC
            "#,
            from_date,
            to_date
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| r.stat_date).collect())
    }
}

/// Derived-table DAO for `song_play_daily_stats`.
pub struct SongPlayDailyStatsDao;

impl SongPlayDailyStatsDao {
    /// Idempotently replaces all per-song daily stat rows for `stat_date` from `song_plays`
    /// in `[start_utc, end_utc)`.
    pub async fn replace_day(
        tx: &mut PgTransaction<'_>,
        stat_date: NaiveDate,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        computed_at: DateTime<Utc>,
    ) -> sqlx::Result<u64> {
        sqlx::query!(
            "DELETE FROM song_play_daily_stats WHERE stat_date = $1",
            stat_date
        )
        .execute(&mut **tx)
        .await?;

        let res = sqlx::query!(
            r#"
            INSERT INTO song_play_daily_stats (
                stat_date,
                song_id,
                total_plays,
                signed_plays,
                anonymous_plays,
                manual_plays,
                auto_plays,
                computed_at
            )
            SELECT
                $1::date AS stat_date,
                song_id,
                COUNT(*) AS total_plays,
                COUNT(*) FILTER (WHERE user_id IS NOT NULL) AS signed_plays,
                COUNT(*) FILTER (WHERE user_id IS NULL AND anonymous_uid IS NOT NULL) AS anonymous_plays,
                COUNT(*) FILTER (WHERE source_extra->>'trigger' = 'manual') AS manual_plays,
                COUNT(*) FILTER (WHERE source_extra->>'trigger' = 'auto') AS auto_plays,
                $4::timestamptz AS computed_at
            FROM song_plays
            WHERE create_time >= $2
              AND create_time < $3
            GROUP BY song_id
            "#,
            stat_date,
            start_utc,
            end_utc,
            computed_at
        )
        .execute(&mut **tx)
        .await?;

        Ok(res.rows_affected())
    }

    /// Idempotently replaces per-song daily stat rows across `[from_date, to_date]` from
    /// `song_plays` in `[start_utc, end_utc)` grouped by `tz` natural date.
    pub async fn replace_range(
        tx: &mut PgTransaction<'_>,
        from_date: NaiveDate,
        to_date: NaiveDate,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        tz: &str,
        computed_at: DateTime<Utc>,
    ) -> sqlx::Result<u64> {
        sqlx::query!(
            "DELETE FROM song_play_daily_stats WHERE stat_date >= $1 AND stat_date <= $2",
            from_date,
            to_date
        )
        .execute(&mut **tx)
        .await?;

        let res = sqlx::query!(
            r#"
            INSERT INTO song_play_daily_stats (
                stat_date,
                song_id,
                total_plays,
                signed_plays,
                anonymous_plays,
                manual_plays,
                auto_plays,
                computed_at
            )
            SELECT
                (create_time AT TIME ZONE $3)::date AS stat_date,
                song_id,
                COUNT(*) AS total_plays,
                COUNT(*) FILTER (WHERE user_id IS NOT NULL) AS signed_plays,
                COUNT(*) FILTER (WHERE user_id IS NULL AND anonymous_uid IS NOT NULL) AS anonymous_plays,
                COUNT(*) FILTER (WHERE source_extra->>'trigger' = 'manual') AS manual_plays,
                COUNT(*) FILTER (WHERE source_extra->>'trigger' = 'auto') AS auto_plays,
                $4::timestamptz AS computed_at
            FROM song_plays
            WHERE create_time >= $1
              AND create_time < $2
            GROUP BY (create_time AT TIME ZONE $3)::date, song_id
            "#,
            start_utc,
            end_utc,
            tz,
            computed_at
        )
        .execute(&mut **tx)
        .await?;

        Ok(res.rows_affected())
    }

    pub async fn list_by_songs<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        from_date: Option<NaiveDate>,
        to_date: NaiveDate,
    ) -> sqlx::Result<Vec<SongPlayDailyStat>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        query_song_play_daily_stats!(
            "WHERE song_id = ANY($1) AND ($2::date IS NULL OR stat_date >= $2) AND stat_date <= $3 ORDER BY stat_date ASC, song_id ASC",
            song_ids as &[SongId],
            from_date,
            to_date
        )
        .fetch_all(executor)
        .await
    }

    pub async fn sum_by_songs<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        to_date: NaiveDate,
    ) -> sqlx::Result<HashMap<SongId, i64>> {
        if song_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query!(
            r#"
            SELECT
                song_id AS "song_id: SongId",
                COALESCE(SUM(total_plays), 0)::bigint AS "total_plays!"
            FROM song_play_daily_stats
            WHERE song_id = ANY($1)
              AND stat_date <= $2
            GROUP BY song_id
            "#,
            song_ids as &[SongId],
            to_date
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| (r.song_id, r.total_plays)).collect())
    }
}

/// Derived-table DAO for `song_play_daily_source_stats`.
pub struct SongPlayDailySourceStatsDao;

impl SongPlayDailySourceStatsDao {
    pub async fn replace_day(
        tx: &mut PgTransaction<'_>,
        stat_date: NaiveDate,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        computed_at: DateTime<Utc>,
    ) -> sqlx::Result<u64> {
        sqlx::query!(
            "DELETE FROM song_play_daily_source_stats WHERE stat_date = $1",
            stat_date
        )
        .execute(&mut **tx)
        .await?;

        let res = sqlx::query!(
            r#"
            INSERT INTO song_play_daily_source_stats (
                stat_date,
                song_id,
                source_type,
                play_count,
                computed_at
            )
            SELECT
                $1::date AS stat_date,
                song_id,
                COALESCE(NULLIF(btrim(source_type), ''), $5) AS source_type,
                COUNT(*) AS play_count,
                $4::timestamptz AS computed_at
            FROM song_plays
            WHERE create_time >= $2
              AND create_time < $3
            GROUP BY song_id, COALESCE(NULLIF(btrim(source_type), ''), $5)
            "#,
            stat_date,
            start_utc,
            end_utc,
            computed_at,
            LEGACY_SOURCE_TYPE
        )
        .execute(&mut **tx)
        .await?;

        Ok(res.rows_affected())
    }

    pub async fn replace_range(
        tx: &mut PgTransaction<'_>,
        from_date: NaiveDate,
        to_date: NaiveDate,
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
        tz: &str,
        computed_at: DateTime<Utc>,
    ) -> sqlx::Result<u64> {
        sqlx::query!(
            "DELETE FROM song_play_daily_source_stats WHERE stat_date >= $1 AND stat_date <= $2",
            from_date,
            to_date
        )
        .execute(&mut **tx)
        .await?;

        let res = sqlx::query!(
            r#"
            INSERT INTO song_play_daily_source_stats (
                stat_date,
                song_id,
                source_type,
                play_count,
                computed_at
            )
            SELECT
                (create_time AT TIME ZONE $3)::date AS stat_date,
                song_id,
                COALESCE(NULLIF(btrim(source_type), ''), $5) AS source_type,
                COUNT(*) AS play_count,
                $4::timestamptz AS computed_at
            FROM song_plays
            WHERE create_time >= $1
              AND create_time < $2
            GROUP BY (create_time AT TIME ZONE $3)::date, song_id, COALESCE(NULLIF(btrim(source_type), ''), $5)
            "#,
            start_utc,
            end_utc,
            tz,
            computed_at,
            LEGACY_SOURCE_TYPE
        )
        .execute(&mut **tx)
        .await?;

        Ok(res.rows_affected())
    }

    pub async fn list_by_songs<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        from_date: Option<NaiveDate>,
        to_date: NaiveDate,
    ) -> sqlx::Result<Vec<SongPlayDailySourceStat>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        query_song_play_daily_source_stats!(
            "WHERE song_id = ANY($1) AND ($2::date IS NULL OR stat_date >= $2) AND stat_date <= $3 ORDER BY stat_date ASC, song_id ASC, source_type ASC",
            song_ids as &[SongId],
            from_date,
            to_date
        )
        .fetch_all(executor)
        .await
    }
}

/// Pure System-of-Record read queries for creator playback analytics.
pub struct CreatorAnalyticsDao;

impl CreatorAnalyticsDao {
    /// Lists all songs owned by `uploader_uid` (including hidden and private songs so historical
    /// play contributions stay visible to their owner). Never filters by `creators`.
    pub async fn list_songs_by_uploader<'e>(
        executor: impl PgExecutor<'e>,
        uploader_uid: UserId,
    ) -> sqlx::Result<Vec<CreatorSongRow>> {
        sqlx::query_as!(
            CreatorSongRow,
            r#"
            SELECT
                id as "id: SongId",
                display_id,
                title,
                cover_art_url,
                is_private,
                is_hidden,
                release_time,
                create_time
            FROM songs
            WHERE uploader_uid = $1
            ORDER BY release_time DESC, id DESC
            "#,
            uploader_uid as UserId
        )
        .fetch_all(executor)
        .await
    }

    /// Loads a single song owned by `uploader_uid`.
    pub async fn get_song_by_id_and_uploader<'e>(
        executor: impl PgExecutor<'e>,
        song_id: SongId,
        uploader_uid: UserId,
    ) -> sqlx::Result<Option<CreatorSongRow>> {
        sqlx::query_as!(
            CreatorSongRow,
            r#"
            SELECT
                id as "id: SongId",
                display_id,
                title,
                cover_art_url,
                is_private,
                is_hidden,
                release_time,
                create_time
            FROM songs
            WHERE id = $1 AND uploader_uid = $2
            "#,
            song_id as SongId,
            uploader_uid as UserId
        )
        .fetch_optional(executor)
        .await
    }

    /// Aggregates live per-song daily plays directly from `song_plays` for timestamps in
    /// `[start_utc, end_utc)` (or `< end_utc` when `start_utc` is `None`), excluding any natural
    /// dates already served from the derived rollup tables.
    pub async fn aggregate_live_plays_by_songs<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        start_utc: Option<DateTime<Utc>>,
        end_utc: DateTime<Utc>,
        exclude_dates: &[NaiveDate],
        tz: &str,
    ) -> sqlx::Result<Vec<LiveSongPlayDailyRow>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as!(
            LiveSongPlayDailyRow,
            r#"
            SELECT
                (create_time AT TIME ZONE $5)::date AS "stat_date!",
                song_id AS "song_id: SongId",
                COUNT(*) AS "total_plays!",
                COUNT(*) FILTER (WHERE user_id IS NOT NULL) AS "signed_plays!",
                COUNT(*) FILTER (WHERE user_id IS NULL AND anonymous_uid IS NOT NULL) AS "anonymous_plays!",
                COUNT(*) FILTER (WHERE source_extra->>'trigger' = 'manual') AS "manual_plays!",
                COUNT(*) FILTER (WHERE source_extra->>'trigger' = 'auto') AS "auto_plays!"
            FROM song_plays
            WHERE song_id = ANY($1)
              AND ($2::timestamptz IS NULL OR create_time >= $2)
              AND create_time < $3
              AND (cardinality($4::date[]) = 0 OR NOT ((create_time AT TIME ZONE $5)::date = ANY($4::date[])))
            GROUP BY (create_time AT TIME ZONE $5)::date, song_id
            ORDER BY 1 ASC, 2 ASC
            "#,
            song_ids as &[SongId],
            start_utc,
            end_utc,
            exclude_dates,
            tz
        )
        .fetch_all(executor)
        .await
    }

    /// Aggregates live per-song daily `source_type` counts directly from `song_plays` for
    /// un-materialized dates in `[start_utc, end_utc)`.
    pub async fn aggregate_live_sources_by_songs<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        start_utc: Option<DateTime<Utc>>,
        end_utc: DateTime<Utc>,
        exclude_dates: &[NaiveDate],
        tz: &str,
    ) -> sqlx::Result<Vec<LiveSongSourceDailyRow>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as!(
            LiveSongSourceDailyRow,
            r#"
            SELECT
                (create_time AT TIME ZONE $5)::date AS "stat_date!",
                song_id AS "song_id: SongId",
                COALESCE(NULLIF(btrim(source_type), ''), $6) AS "source_type!",
                COUNT(*) AS "play_count!"
            FROM song_plays
            WHERE song_id = ANY($1)
              AND ($2::timestamptz IS NULL OR create_time >= $2)
              AND create_time < $3
              AND (cardinality($4::date[]) = 0 OR NOT ((create_time AT TIME ZONE $5)::date = ANY($4::date[])))
            GROUP BY (create_time AT TIME ZONE $5)::date, song_id, COALESCE(NULLIF(btrim(source_type), ''), $6)
            ORDER BY 1 ASC, 2 ASC, 3 ASC
            "#,
            song_ids as &[SongId],
            start_utc,
            end_utc,
            exclude_dates,
            tz,
            LEGACY_SOURCE_TYPE
        )
        .fetch_all(executor)
        .await
    }

    /// Counts distinct signed-in users and distinct anonymous listeners across `song_ids`
    /// in `[start_utc, end_utc)` (uses `idx_song_plays_song_time`).
    pub async fn count_distinct_listeners<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        start_utc: DateTime<Utc>,
        end_utc: DateTime<Utc>,
    ) -> sqlx::Result<DistinctListenerCounts> {
        if song_ids.is_empty() {
            return Ok(DistinctListenerCounts::default());
        }
        let row = sqlx::query!(
            r#"
            SELECT
                COUNT(DISTINCT user_id) FILTER (WHERE user_id IS NOT NULL) AS "signed_listeners!",
                COUNT(DISTINCT anonymous_uid) FILTER (WHERE user_id IS NULL AND anonymous_uid IS NOT NULL) AS "anonymous_listeners!"
            FROM song_plays
            WHERE song_id = ANY($1)
              AND create_time >= $2
              AND create_time < $3
            "#,
            song_ids as &[SongId],
            start_utc,
            end_utc
        )
        .fetch_one(executor)
        .await?;
        Ok(DistinctListenerCounts {
            signed_listeners: row.signed_listeners,
            anonymous_listeners: row.anonymous_listeners,
        })
    }

    /// Aggregates `web_preview.song_page` plays by `referrer_kind` (uses partial index
    /// `idx_song_plays_song_source_time`).
    pub async fn aggregate_web_referrers<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        start_utc: Option<DateTime<Utc>>,
        end_utc: DateTime<Utc>,
    ) -> sqlx::Result<Vec<(String, i64)>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query!(
            r#"
            SELECT
                COALESCE(NULLIF(btrim(source_extra->>'referrer_kind'), ''), 'direct') AS "kind!",
                COUNT(*) AS "plays!"
            FROM song_plays
            WHERE song_id = ANY($1)
              AND source_type = 'web_preview.song_page'
              AND ($2::timestamptz IS NULL OR create_time >= $2)
              AND create_time < $3
            GROUP BY 1
            ORDER BY 2 DESC, 1 ASC
            "#,
            song_ids as &[SongId],
            start_utc,
            end_utc
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| (r.kind, r.plays)).collect())
    }

    /// Aggregates `app.playlist` plays by `source_extra.playlist_id` (uses partial index
    /// `idx_song_plays_song_source_time`).
    ///
    /// Regex is bounded to 1..=18 digits (`<= 999_999_999_999_999_999 < i64::MAX`) so a malformed
    /// or oversized client payload can never trigger a PostgreSQL `bigint` cast overflow.
    pub async fn aggregate_source_playlists<'e>(
        executor: impl PgExecutor<'e>,
        song_ids: &[SongId],
        start_utc: Option<DateTime<Utc>>,
        end_utc: DateTime<Utc>,
    ) -> sqlx::Result<Vec<(PlaylistId, i64)>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query!(
            r#"
            SELECT
                (source_extra->>'playlist_id')::bigint AS "playlist_id!: PlaylistId",
                COUNT(*) AS "plays!"
            FROM song_plays
            WHERE song_id = ANY($1)
              AND source_type = 'app.playlist'
              AND source_extra ? 'playlist_id'
              AND (source_extra->>'playlist_id') ~ '^[1-9][0-9]{0,17}$'
              AND ($2::timestamptz IS NULL OR create_time >= $2)
              AND create_time < $3
            GROUP BY 1
            ORDER BY 2 DESC, 1 ASC
            "#,
            song_ids as &[SongId],
            start_utc,
            end_utc
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| (r.playlist_id, r.plays)).collect())
    }

    /// Fetches public, non-hidden playlists by ID so private/hidden playlists are never exposed.
    pub async fn list_public_playlists_by_ids<'e>(
        executor: impl PgExecutor<'e>,
        playlist_ids: &[PlaylistId],
    ) -> sqlx::Result<Vec<PublicPlaylistBrief>> {
        if playlist_ids.is_empty() {
            return Ok(Vec::new());
        }
        sqlx::query_as!(
            PublicPlaylistBrief,
            r#"
            SELECT
                id as "id: PlaylistId",
                name,
                cover_url
            FROM playlists
            WHERE id = ANY($1)
              AND is_public
              AND NOT is_hidden
            "#,
            playlist_ids as &[PlaylistId]
        )
        .fetch_all(executor)
        .await
    }

    /// Aggregates daily likes (excluding uploader's self-likes) for `song_ids` in `[start_utc, end_utc)`.
    pub async fn aggregate_likes_daily<'e>(
        executor: impl PgExecutor<'e>,
        uploader_uid: UserId,
        song_ids: &[SongId],
        start_utc: Option<DateTime<Utc>>,
        end_utc: DateTime<Utc>,
        tz: &str,
    ) -> sqlx::Result<Vec<(NaiveDate, SongId, i64)>> {
        if song_ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query!(
            r#"
            SELECT
                (create_time AT TIME ZONE $5)::date AS "stat_date!",
                song_id AS "song_id: SongId",
                COUNT(*) AS "likes!"
            FROM song_likes
            WHERE song_id = ANY($1)
              AND user_id <> $2
              AND ($3::timestamptz IS NULL OR create_time >= $3)
              AND create_time < $4
            GROUP BY (create_time AT TIME ZONE $5)::date, song_id
            ORDER BY 1 ASC, 2 ASC
            "#,
            song_ids as &[SongId],
            uploader_uid as UserId,
            start_utc,
            end_utc,
            tz
        )
        .fetch_all(executor)
        .await?;
        Ok(rows
            .into_iter()
            .map(|r| (r.stat_date, r.song_id, r.likes))
            .collect())
    }

    /// Counts lifetime likes per song (excluding uploader's self-likes) before `end_utc`.
    pub async fn count_lifetime_likes_by_songs<'e>(
        executor: impl PgExecutor<'e>,
        uploader_uid: UserId,
        song_ids: &[SongId],
        end_utc: DateTime<Utc>,
    ) -> sqlx::Result<HashMap<SongId, i64>> {
        if song_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query!(
            r#"
            SELECT
                song_id AS "song_id: SongId",
                COUNT(*) AS "likes!"
            FROM song_likes
            WHERE song_id = ANY($1)
              AND user_id <> $2
              AND create_time < $3
            GROUP BY song_id
            "#,
            song_ids as &[SongId],
            uploader_uid as UserId,
            end_utc
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| (r.song_id, r.likes)).collect())
    }

    /// Counts visible non-self song comments for `(period, lifetime)` before `end_utc`.
    pub async fn count_comments<'e>(
        executor: impl PgExecutor<'e>,
        uploader_uid: UserId,
        song_ids: &[SongId],
        start_utc: Option<DateTime<Utc>>,
        end_utc: DateTime<Utc>,
    ) -> sqlx::Result<(i64, i64)> {
        if song_ids.is_empty() {
            return Ok((0, 0));
        }
        let raw_ids: Vec<i64> = song_ids.iter().map(|id| id.0).collect();
        let row = sqlx::query!(
            r#"
            SELECT
                COUNT(*) FILTER (WHERE $3::timestamptz IS NULL OR create_time >= $3) AS "period_comments!",
                COUNT(*) AS "lifetime_comments!"
            FROM comments
            WHERE target_type = 'song'
              AND target_id = ANY($1)
              AND user_id <> $2
              AND NOT is_hidden
              AND delete_time IS NULL
              AND create_time < $4
            "#,
            &raw_ids,
            uploader_uid as UserId,
            start_utc,
            end_utc
        )
        .fetch_one(executor)
        .await?;
        Ok((row.period_comments, row.lifetime_comments))
    }

    /// Earliest and latest `song_plays.create_time` for historical backfill planning.
    pub async fn song_plays_time_bounds<'e>(
        executor: impl PgExecutor<'e>,
    ) -> sqlx::Result<(Option<DateTime<Utc>>, Option<DateTime<Utc>>)> {
        let row = sqlx::query!(
            "SELECT MIN(create_time) AS min_time, MAX(create_time) AS max_time FROM song_plays"
        )
        .fetch_one(executor)
        .await?;
        Ok((row.min_time, row.max_time))
    }

    /// Estimates distinct `(natural date, song_id)` pairs for dry-run backfill reporting.
    pub async fn count_song_play_song_days<'e>(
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
                WHERE create_time >= $1
                  AND create_time < $2
                GROUP BY (create_time AT TIME ZONE $3)::date, song_id
            ) t
            "#,
            start_utc,
            end_utc,
            tz
        )
        .fetch_one(executor)
        .await?;
        Ok(row.count)
    }
}
