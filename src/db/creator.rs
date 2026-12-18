use crate::db::user::UserId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgExecutor, PgTransaction};

macro_rules! query_creators {
    () => {
        sqlx::query_as!(
            Creator, r#"
            SELECT
                id,
                user_id as "user_id: _",
                jmid_prefix,
                active as "jmid_prefix_active",
                public_song_count,
                total_play_count,
                first_release_time,
                latest_release_time,
                stats_updated_at,
                create_time,
                update_time
            FROM creators
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            Creator, r#"
            SELECT
                id,
                user_id as "user_id: _",
                jmid_prefix,
                active as "jmid_prefix_active",
                public_song_count,
                total_play_count,
                first_release_time,
                latest_release_time,
                stats_updated_at,
                create_time,
                update_time
            FROM creators
            "# + $extra,
            $($arg),*
        )
    };
}

/// Materialized creator record.
///
/// `jmid_prefix` and `jmid_prefix_active` (SQL column `active`) are System-of-Record JMID
/// ownership fields mutated only by JMID reservation/activation/release methods.
/// `public_song_count`, `total_play_count`, `first_release_time`, `latest_release_time`, and
/// `stats_updated_at` are derived statistics recomputable from `songs` and `song_plays`.
#[derive(Debug, Clone, FromRow, PartialEq, Eq, Serialize, Deserialize)]
pub struct Creator {
    pub id: i64,
    pub user_id: UserId,
    /// Custom JMID prefix reserved or owned by this creator (`None` if not yet claimed).
    pub jmid_prefix: Option<String>,
    /// Mapped from SQL column `active`: whether `jmid_prefix` is activated (always `false` when `jmid_prefix` is `None`).
    pub jmid_prefix_active: bool,
    // Derived statistics (recomputable from `songs` and `song_plays`):
    pub public_song_count: i32,
    pub total_play_count: i64,
    pub first_release_time: Option<DateTime<Utc>>,
    pub latest_release_time: Option<DateTime<Utc>>,
    pub stats_updated_at: Option<DateTime<Utc>>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
}

impl Creator {
    /// Returns `true` iff this user currently has at least one public, non-hidden song.
    pub fn is_public_creator(&self) -> bool {
        self.public_song_count > 0
    }

    /// Returns the creator's custom JMID prefix only when it has been activated.
    pub fn active_jmid_prefix(&self) -> Option<&str> {
        self.jmid_prefix_active.then_some(self.jmid_prefix.as_deref()).flatten()
    }
}

/// Row change counts reported by [CreatorDao::reconcile_all_stats].
/// @since 261218
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CreatorReconcileReport {
    /// Rows inserted or updated because song/play stats changed (or had `stats_updated_at IS NULL`).
    pub upserted_rows: u64,
    /// Rows reset to zero stats because the user no longer has any public, non-hidden songs.
    pub zeroed_rows: u64,
}

/// Pure DAO for `creators`. Intentionally does NOT implement `CrudDao` so callers cannot perform
/// full-row `update_by_id` overwrites across JMID ownership and derived statistics columns.
pub struct CreatorDao;

impl CreatorDao {
    pub async fn get_by_user_id<'e>(
        executor: impl PgExecutor<'e>,
        user_id: UserId,
    ) -> sqlx::Result<Option<Creator>> {
        query_creators!("WHERE user_id = $1", user_id as UserId)
            .fetch_optional(executor)
            .await
    }

    pub async fn get_by_jmid_prefix<'e>(
        executor: impl PgExecutor<'e>,
        jmid_prefix: &str,
    ) -> sqlx::Result<Option<Creator>> {
        query_creators!("WHERE jmid_prefix = $1", jmid_prefix)
            .fetch_optional(executor)
            .await
    }

    /// Batch lookup by `user_id` for profile/identity hydration and search ranking.
    /// @since 261218
    pub async fn list_by_user_ids<'e>(
        executor: impl PgExecutor<'e>,
        user_ids: &[UserId],
    ) -> sqlx::Result<Vec<Creator>> {
        if user_ids.is_empty() {
            return Ok(Vec::new());
        }
        query_creators!("WHERE user_id = ANY($1)", user_ids as &[UserId])
            .fetch_all(executor)
            .await
    }

    /// Lists all materialized creators with `public_song_count > 0`.
    /// @since 261218
    pub async fn list_active_public_creators<'e>(
        executor: impl PgExecutor<'e>,
    ) -> sqlx::Result<Vec<Creator>> {
        query_creators!("WHERE public_song_count > 0 ORDER BY user_id ASC")
            .fetch_all(executor)
            .await
    }

    /// Atomically reserves a pending `jmid_prefix` (`active = false`) for `user_id`:
    /// - Inserts a new row if the user has no `creators` row yet;
    /// - Updates in place if the user already has a row with `jmid_prefix IS NULL`, preserving all
    ///   derived statistics columns.
    ///
    /// Returns `true` if claimed, or `false` if the user already holds a non-NULL `jmid_prefix`.
    /// @since 261218
    pub async fn claim_pending_jmid_prefix<'e>(
        executor: impl PgExecutor<'e>,
        user_id: UserId,
        jmid_prefix: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            r#"
            INSERT INTO creators (user_id, jmid_prefix, active, create_time, update_time)
            VALUES ($1, $2, false, $3, $3)
            ON CONFLICT (user_id) DO UPDATE
                SET jmid_prefix = EXCLUDED.jmid_prefix,
                    active = false,
                    update_time = EXCLUDED.update_time
                WHERE creators.jmid_prefix IS NULL
            RETURNING id
            "#,
            user_id as UserId,
            jmid_prefix,
            now,
        )
        .fetch_optional(executor)
        .await
        .map(|opt| opt.is_some())
    }

    /// Activates a creator's pending `jmid_prefix` without touching derived statistics columns.
    pub async fn activate_jmid_prefix<'e>(
        executor: impl PgExecutor<'e>,
        id: i64,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE creators SET active = true, update_time = $1 WHERE id = $2 AND jmid_prefix IS NOT NULL",
            now,
            id,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    /// Releases an unactivated `jmid_prefix` when its first submission is rejected.
    ///
    /// Keeps the `creators` row intact (with `jmid_prefix = NULL`) if the user already has
    /// `public_song_count > 0` (legacy creator), and removes the row if `public_song_count = 0`
    /// (first-time applicant with no published works).
    /// @since 261218
    pub async fn release_pending_jmid_prefix(
        tx: &mut PgTransaction<'_>,
        id: i64,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE creators SET jmid_prefix = NULL, active = false, update_time = $1 WHERE id = $2 AND NOT active",
            now,
            id,
        )
        .execute(&mut **tx)
        .await?;

        sqlx::query!(
            "DELETE FROM creators WHERE id = $1 AND jmid_prefix IS NULL AND public_song_count = 0",
            id,
        )
        .execute(&mut **tx)
        .await?;

        Ok(())
    }

    /// Idempotently recomputes song-derived statistics (`public_song_count`, `first_release_time`,
    /// `latest_release_time`, `stats_updated_at`) for a single user inside the caller's transaction.
    ///
    /// Uses `COUNT(*)` over `songs` (`idx_songs_uploader_uid`) rather than incremental deltas so
    /// counts cannot drift. Leaves `jmid_prefix`, `active`, and (when `count > 0`) `total_play_count`
    /// untouched; `total_play_count` is refreshed asynchronously by [Self::reconcile_all_stats].
    /// @since 261218
    pub async fn recompute_song_stats_for_user(
        tx: &mut PgTransaction<'_>,
        user_id: UserId,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        let agg = sqlx::query!(
            r#"
            SELECT
                COUNT(*)::INT AS "count!",
                MIN(release_time) AS first_release_time,
                MAX(release_time) AS latest_release_time
            FROM songs
            WHERE uploader_uid = $1
              AND NOT is_private
              AND NOT is_hidden
            "#,
            user_id as UserId,
        )
        .fetch_one(&mut **tx)
        .await?;

        if agg.count > 0 {
            let create_time = agg.first_release_time.unwrap_or(now);
            sqlx::query!(
                r#"
                INSERT INTO creators (
                    user_id,
                    jmid_prefix,
                    active,
                    create_time,
                    update_time,
                    public_song_count,
                    first_release_time,
                    latest_release_time,
                    stats_updated_at
                )
                VALUES ($1, NULL, false, $2, $3, $4, $5, $6, $3)
                ON CONFLICT (user_id) DO UPDATE SET
                    public_song_count   = EXCLUDED.public_song_count,
                    first_release_time  = EXCLUDED.first_release_time,
                    latest_release_time = EXCLUDED.latest_release_time,
                    stats_updated_at    = EXCLUDED.stats_updated_at
                "#,
                user_id as UserId,
                create_time,
                now,
                agg.count,
                agg.first_release_time,
                agg.latest_release_time,
            )
            .execute(&mut **tx)
            .await?;
        } else {
            sqlx::query!(
                r#"
                UPDATE creators
                SET public_song_count   = 0,
                    total_play_count    = 0,
                    first_release_time  = NULL,
                    latest_release_time = NULL,
                    stats_updated_at    = $2
                WHERE user_id = $1
                "#,
                user_id as UserId,
                now,
            )
            .execute(&mut **tx)
            .await?;
        }

        Ok(())
    }

    /// Tries to acquire a transaction-scoped PostgreSQL advisory lock (released automatically on
    /// commit/rollback). Returns `true` if acquired, `false` if another session holds it.
    /// @since 261218
    pub async fn try_advisory_xact_lock(tx: &mut PgTransaction<'_>, key: i64) -> sqlx::Result<bool> {
        sqlx::query_scalar!(r#"SELECT pg_try_advisory_xact_lock($1) AS "locked!""#, key)
            .fetch_one(&mut **tx)
            .await
    }

    /// Full idempotent reconciliation of derived song and play statistics across all creators.
    ///
    /// Refreshes `total_play_count` from `song_plays` and self-heals any drift in
    /// `public_song_count` / release timestamps while skipping dead-tuple writes on unchanged rows.
    /// Never modifies `jmid_prefix` or `active`.
    /// @since 261218
    pub async fn reconcile_all_stats(
        tx: &mut PgTransaction<'_>,
        now: DateTime<Utc>,
    ) -> sqlx::Result<CreatorReconcileReport> {
        let upserted = sqlx::query!(
            r#"
            WITH song_stats AS (
                SELECT
                    s.uploader_uid      AS user_id,
                    COUNT(*)::INT       AS public_song_count,
                    MIN(s.release_time) AS first_release_time,
                    MAX(s.release_time) AS latest_release_time
                FROM songs s
                WHERE NOT s.is_private
                  AND NOT s.is_hidden
                GROUP BY s.uploader_uid
            ),
            play_stats AS (
                SELECT
                    s.uploader_uid  AS user_id,
                    COUNT(*)        AS total_play_count
                FROM songs s
                JOIN song_plays sp ON sp.song_id = s.id
                WHERE NOT s.is_private
                  AND NOT s.is_hidden
                GROUP BY s.uploader_uid
            ),
            combined AS (
                SELECT
                    ss.user_id,
                    ss.public_song_count,
                    COALESCE(ps.total_play_count, 0)::BIGINT AS total_play_count,
                    ss.first_release_time,
                    ss.latest_release_time
                FROM song_stats ss
                LEFT JOIN play_stats ps ON ps.user_id = ss.user_id
            )
            INSERT INTO creators (
                user_id,
                jmid_prefix,
                active,
                create_time,
                update_time,
                public_song_count,
                total_play_count,
                first_release_time,
                latest_release_time,
                stats_updated_at
            )
            SELECT
                c.user_id,
                NULL,
                false,
                c.first_release_time,
                $1,
                c.public_song_count,
                c.total_play_count,
                c.first_release_time,
                c.latest_release_time,
                $1
            FROM combined c
            ON CONFLICT (user_id) DO UPDATE SET
                public_song_count   = EXCLUDED.public_song_count,
                total_play_count    = EXCLUDED.total_play_count,
                first_release_time  = EXCLUDED.first_release_time,
                latest_release_time = EXCLUDED.latest_release_time,
                stats_updated_at    = EXCLUDED.stats_updated_at
            WHERE creators.public_song_count   IS DISTINCT FROM EXCLUDED.public_song_count
               OR creators.total_play_count    IS DISTINCT FROM EXCLUDED.total_play_count
               OR creators.first_release_time  IS DISTINCT FROM EXCLUDED.first_release_time
               OR creators.latest_release_time IS DISTINCT FROM EXCLUDED.latest_release_time
               OR creators.stats_updated_at    IS NULL
            "#,
            now,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();

        let zeroed = sqlx::query!(
            r#"
            UPDATE creators c
            SET public_song_count   = 0,
                total_play_count    = 0,
                first_release_time  = NULL,
                latest_release_time = NULL,
                stats_updated_at    = $1
            WHERE (
                    c.public_song_count > 0
                 OR c.total_play_count > 0
                 OR c.first_release_time IS NOT NULL
                 OR c.latest_release_time IS NOT NULL
                )
              AND NOT EXISTS (
                  SELECT 1
                  FROM songs s
                  WHERE s.uploader_uid = c.user_id
                    AND NOT s.is_private
                    AND NOT s.is_hidden
              )
            "#,
            now,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();

        Ok(CreatorReconcileReport {
            upserted_rows: upserted,
            zeroed_rows: zeroed,
        })
    }
}
