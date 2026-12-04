use crate::db::song::SongId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgExecutor, PgTransaction};

define_id!(
    /// `origin_works.id`
    OriginWorkId
);

define_id!(
    /// `origin_artists.id`
    OriginArtistId
);

pub const STATUS_UNVERIFIED: i16 = 0;
pub const STATUS_VERIFIED: i16 = 1;
pub const STATUS_MERGED: i16 = 2;

/// Values of `origin_works.created_via` / `origin_artists.created_via`.
pub const CREATED_VIA_IMPORT: &str = "import";
pub const CREATED_VIA_MANUAL: &str = "manual";
pub const CREATED_VIA_LEGACY_FALLBACK: &str = "legacy_fallback";
pub const CREATED_VIA_BACKFILL: &str = "backfill";

macro_rules! query_origin_artists {
    () => {
        sqlx::query_as!(
            OriginArtist, r#"
            SELECT
                id as "id: _",
                canonical_name,
                normalized_name,
                default_locale,
                avatar_url,
                avatar_license,
                avatar_attribution,
                status,
                merged_into_id as "merged_into_id: _",
                song_count,
                created_via,
                create_time,
                update_time
            FROM origin_artists
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginArtist, r#"
            SELECT
                id as "id: _",
                canonical_name,
                normalized_name,
                default_locale,
                avatar_url,
                avatar_license,
                avatar_attribution,
                status,
                merged_into_id as "merged_into_id: _",
                song_count,
                created_via,
                create_time,
                update_time
            FROM origin_artists
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_origin_artist_names {
    () => {
        sqlx::query_as!(
            OriginArtistName, r#"
            SELECT
                id,
                artist_id as "artist_id: _",
                locale,
                name,
                normalized_name,
                is_primary,
                source
            FROM origin_artist_names
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginArtistName, r#"
            SELECT
                id,
                artist_id as "artist_id: _",
                locale,
                name,
                normalized_name,
                is_primary,
                source
            FROM origin_artist_names
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_origin_artist_external_ids {
    () => {
        sqlx::query_as!(
            OriginArtistExternalId, r#"
            SELECT
                artist_id as "artist_id: _",
                provider,
                external_id
            FROM origin_artist_external_ids
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginArtistExternalId, r#"
            SELECT
                artist_id as "artist_id: _",
                provider,
                external_id
            FROM origin_artist_external_ids
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_origin_works {
    () => {
        sqlx::query_as!(
            OriginWork, r#"
            SELECT
                id as "id: _",
                canonical_title,
                normalized_title,
                default_locale,
                release_year,
                reference_url,
                status,
                merged_into_id as "merged_into_id: _",
                song_count,
                created_via,
                create_time,
                update_time
            FROM origin_works
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginWork, r#"
            SELECT
                id as "id: _",
                canonical_title,
                normalized_title,
                default_locale,
                release_year,
                reference_url,
                status,
                merged_into_id as "merged_into_id: _",
                song_count,
                created_via,
                create_time,
                update_time
            FROM origin_works
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_origin_work_names {
    () => {
        sqlx::query_as!(
            OriginWorkName, r#"
            SELECT
                id,
                work_id as "work_id: _",
                locale,
                name,
                normalized_name,
                is_primary,
                source
            FROM origin_work_names
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginWorkName, r#"
            SELECT
                id,
                work_id as "work_id: _",
                locale,
                name,
                normalized_name,
                is_primary,
                source
            FROM origin_work_names
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_origin_work_artists {
    () => {
        sqlx::query_as!(
            OriginWorkArtist, r#"
            SELECT
                work_id as "work_id: _",
                artist_id as "artist_id: _",
                sort_order
            FROM origin_work_artists
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginWorkArtist, r#"
            SELECT
                work_id as "work_id: _",
                artist_id as "artist_id: _",
                sort_order
            FROM origin_work_artists
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_origin_work_external_ids {
    () => {
        sqlx::query_as!(
            OriginWorkExternalId, r#"
            SELECT
                work_id as "work_id: _",
                provider,
                external_id
            FROM origin_work_external_ids
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            OriginWorkExternalId, r#"
            SELECT
                work_id as "work_id: _",
                provider,
                external_id
            FROM origin_work_external_ids
            "# + $extra,
            $($arg),*
        )
    };
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginArtist {
    pub id: OriginArtistId,
    pub canonical_name: String,
    pub normalized_name: String,
    pub default_locale: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_license: Option<String>,
    pub avatar_attribution: Option<String>,
    pub status: i16,
    pub merged_into_id: Option<OriginArtistId>,
    /// Derived count of non-hidden, non-private published derivative songs.
    pub song_count: i64,
    /// How the entry was first created (`CREATED_VIA_*`); `None` for rows older than the column.
    /// Written once on insert.
    /// @since 261204
    pub created_via: Option<String>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginArtistName {
    pub id: i64,
    pub artist_id: OriginArtistId,
    pub locale: Option<String>,
    pub name: String,
    pub normalized_name: String,
    pub is_primary: bool,
    pub source: String,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginArtistExternalId {
    pub artist_id: OriginArtistId,
    pub provider: String,
    pub external_id: String,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginWork {
    pub id: OriginWorkId,
    pub canonical_title: String,
    pub normalized_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub status: i16,
    pub merged_into_id: Option<OriginWorkId>,
    /// Derived count of non-hidden, non-private published derivative songs.
    pub song_count: i64,
    /// How the entry was first created (`CREATED_VIA_*`); `None` for rows older than the column.
    /// Written once on insert.
    /// @since 261204
    pub created_via: Option<String>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginWorkName {
    pub id: i64,
    pub work_id: OriginWorkId,
    pub locale: Option<String>,
    pub name: String,
    pub normalized_name: String,
    pub is_primary: bool,
    pub source: String,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginWorkArtist {
    pub work_id: OriginWorkId,
    pub artist_id: OriginArtistId,
    pub sort_order: i32,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct OriginWorkExternalId {
    pub work_id: OriginWorkId,
    pub provider: String,
    pub external_id: String,
}

pub struct OriginArtistDao;

impl<'e> OriginArtistDao {
    pub async fn get_by_id(executor: impl PgExecutor<'e>, id: OriginArtistId) -> sqlx::Result<Option<OriginArtist>> {
        query_origin_artists!("WHERE id = $1", id as OriginArtistId)
            .fetch_optional(executor)
            .await
    }

    pub async fn list_by_ids(executor: impl PgExecutor<'e>, ids: &[OriginArtistId]) -> sqlx::Result<Vec<OriginArtist>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_artists!("WHERE id = ANY($1)", ids as &[OriginArtistId])
            .fetch_all(executor)
            .await
    }

    pub async fn list_active(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<OriginArtist>> {
        query_origin_artists!("WHERE status != $1 ORDER BY id ASC", STATUS_MERGED)
            .fetch_all(executor)
            .await
    }

    /// Ordered by `song_count` descending, then `id` descending; `before` is the `(song_count, id)` of the
    /// last row of the previous page.
    pub async fn list_cursor_by_song_count(
        executor: impl PgExecutor<'e>,
        status: Option<i16>,
        before: Option<(i64, OriginArtistId)>,
        limit: i64,
    ) -> sqlx::Result<Vec<OriginArtist>> {
        query_origin_artists!(
            "WHERE (($1::smallint IS NULL AND status != $2) OR status = $1)
                AND ($3::bigint IS NULL OR (song_count, id) < ($3, $4))
            ORDER BY song_count DESC, id DESC
            LIMIT $5",
            status,
            STATUS_MERGED,
            before.map(|(count, _)| count),
            before.map(|(_, id)| id.0),
            limit,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn find_active_by_normalized_name(
        executor: impl PgExecutor<'e>,
        normalized_name: &str,
    ) -> sqlx::Result<Vec<OriginArtist>> {
        query_origin_artists!(
            "WHERE status != $1
                AND (
                    normalized_name = $2
                    OR EXISTS (
                        SELECT 1 FROM origin_artist_names n
                        WHERE n.artist_id = origin_artists.id
                          AND n.normalized_name = $2
                    )
                )
            ORDER BY status DESC, id ASC",
            STATUS_MERGED,
            normalized_name,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn insert(executor: impl PgExecutor<'e>, artist: &OriginArtist) -> sqlx::Result<OriginArtistId> {
        sqlx::query!(
            r#"INSERT INTO origin_artists (
                canonical_name,
                normalized_name,
                default_locale,
                avatar_url,
                avatar_license,
                avatar_attribution,
                status,
                merged_into_id,
                song_count,
                created_via,
                create_time,
                update_time
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            RETURNING id as "id: OriginArtistId""#,
            artist.canonical_name,
            artist.normalized_name,
            artist.default_locale,
            artist.avatar_url,
            artist.avatar_license,
            artist.avatar_attribution,
            artist.status,
            artist.merged_into_id as Option<OriginArtistId>,
            artist.song_count,
            artist.created_via,
            artist.create_time,
            artist.update_time,
        )
        .fetch_one(executor)
        .await
        .map(|r| r.id)
    }

    pub async fn update_by_id(executor: impl PgExecutor<'e>, artist: &OriginArtist) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_artists SET
                canonical_name = $1,
                normalized_name = $2,
                default_locale = $3,
                avatar_url = $4,
                avatar_license = $5,
                avatar_attribution = $6,
                status = $7,
                merged_into_id = $8,
                song_count = $9,
                update_time = $10
            WHERE id = $11",
            artist.canonical_name,
            artist.normalized_name,
            artist.default_locale,
            artist.avatar_url,
            artist.avatar_license,
            artist.avatar_attribution,
            artist.status,
            artist.merged_into_id as Option<OriginArtistId>,
            artist.song_count,
            artist.update_time,
            artist.id as OriginArtistId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn update_metadata_by_id(
        executor: impl PgExecutor<'e>,
        id: OriginArtistId,
        canonical_name: &str,
        normalized_name: &str,
        default_locale: Option<&str>,
        clear_avatar: bool,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_artists SET
                canonical_name = $1,
                normalized_name = $2,
                default_locale = $3,
                avatar_url = CASE WHEN $4 THEN NULL ELSE avatar_url END,
                avatar_license = CASE WHEN $4 THEN NULL ELSE avatar_license END,
                avatar_attribution = CASE WHEN $4 THEN NULL ELSE avatar_attribution END,
                update_time = $5
            WHERE id = $6",
            canonical_name,
            normalized_name,
            default_locale,
            clear_avatar,
            now,
            id as OriginArtistId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn update_status_batch(
        executor: impl PgExecutor<'e>,
        ids: &[OriginArtistId],
        from_status: i16,
        to_status: i16,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query!(
            "UPDATE origin_artists SET status = $1, update_time = $2 WHERE id = ANY($3) AND status = $4",
            to_status,
            now,
            ids as &[OriginArtistId],
            from_status,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn update_avatar(
        executor: impl PgExecutor<'e>,
        id: OriginArtistId,
        avatar_url: Option<&str>,
        avatar_license: Option<&str>,
        avatar_attribution: Option<&str>,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_artists SET avatar_url = $1, avatar_license = $2, avatar_attribution = $3, update_time = $4 WHERE id = $5",
            avatar_url,
            avatar_license,
            avatar_attribution,
            now,
            id as OriginArtistId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn lock_by_ids(
        tx: &mut PgTransaction<'e>,
        ids: &[OriginArtistId],
    ) -> sqlx::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query!(
            "SELECT id FROM origin_artists WHERE id = ANY($1) ORDER BY id ASC FOR UPDATE",
            ids as &[OriginArtistId],
        )
        .fetch_all(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn update_song_count(
        executor: impl PgExecutor<'e>,
        id: OriginArtistId,
        song_count: i64,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_artists SET song_count = $1, update_time = $2 WHERE id = $3",
            song_count,
            now,
            id as OriginArtistId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn mark_merged(
        executor: impl PgExecutor<'e>,
        source_id: OriginArtistId,
        target_id: OriginArtistId,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_artists SET status = $1, merged_into_id = $2, song_count = 0, update_time = $3 WHERE id = $4",
            STATUS_MERGED,
            target_id as OriginArtistId,
            now,
            source_id as OriginArtistId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn list_names_by_artist_ids(
        executor: impl PgExecutor<'e>,
        artist_ids: &[OriginArtistId],
    ) -> sqlx::Result<Vec<OriginArtistName>> {
        if artist_ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_artist_names!(
            "WHERE artist_id = ANY($1) ORDER BY is_primary DESC, id ASC",
            artist_ids as &[OriginArtistId]
        )
        .fetch_all(executor)
        .await
    }

    pub async fn insert_names_ignore(
        tx: &mut PgTransaction<'e>,
        names: &[OriginArtistName],
    ) -> sqlx::Result<()> {
        for n in names {
            sqlx::query!(
                "INSERT INTO origin_artist_names (artist_id, locale, name, normalized_name, is_primary, source)
                VALUES ($1, $2, $3, $4, $5, $6)
                ON CONFLICT DO NOTHING",
                n.artist_id as OriginArtistId,
                n.locale,
                n.name,
                n.normalized_name,
                n.is_primary,
                n.source,
            )
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    pub async fn replace_names(
        tx: &mut PgTransaction<'e>,
        artist_id: OriginArtistId,
        names: &[OriginArtistName],
    ) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM origin_artist_names WHERE artist_id = $1", artist_id as OriginArtistId)
            .execute(&mut **tx)
            .await?;
        Self::insert_names_ignore(tx, names).await
    }

    pub async fn migrate_names_as_aliases(
        tx: &mut PgTransaction<'e>,
        source_id: OriginArtistId,
        target_id: OriginArtistId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "INSERT INTO origin_artist_names (artist_id, locale, name, normalized_name, is_primary, source)
            SELECT $2, locale, name, normalized_name, FALSE, source
            FROM origin_artist_names
            WHERE artist_id = $1
            ON CONFLICT DO NOTHING",
            source_id as OriginArtistId,
            target_id as OriginArtistId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn find_external_ids_by_pairs(
        executor: impl PgExecutor<'e>,
        providers: &[String],
        external_ids: &[String],
    ) -> sqlx::Result<Vec<OriginArtistExternalId>> {
        if providers.is_empty() {
            return Ok(vec![]);
        }
        query_origin_artist_external_ids!(
            "WHERE (provider, external_id) IN (SELECT * FROM UNNEST($1::text[], $2::text[]))",
            providers,
            external_ids,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn list_by_merged_into_ids(
        executor: impl PgExecutor<'e>,
        ids: &[OriginArtistId],
    ) -> sqlx::Result<Vec<OriginArtist>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_artists!("WHERE merged_into_id = ANY($1)", ids as &[OriginArtistId])
            .fetch_all(executor)
            .await
    }

    /// Deletes the artists with their names and external IDs. Rows still linked to a work are kept.
    pub async fn delete_unlinked_by_ids(
        tx: &mut PgTransaction<'e>,
        ids: &[OriginArtistId],
    ) -> sqlx::Result<Vec<OriginArtistId>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        let deleted = sqlx::query!(
            r#"DELETE FROM origin_artists a
            WHERE a.id = ANY($1)
                AND NOT EXISTS (SELECT 1 FROM origin_work_artists wa WHERE wa.artist_id = a.id)
            RETURNING a.id as "id: OriginArtistId""#,
            ids as &[OriginArtistId],
        )
        .fetch_all(&mut **tx)
        .await?
        .into_iter()
        .map(|r| r.id)
        .collect::<Vec<_>>();
        if deleted.is_empty() {
            return Ok(deleted);
        }
        sqlx::query!(
            "DELETE FROM origin_artist_names WHERE artist_id = ANY($1)",
            &deleted as &[OriginArtistId],
        )
        .execute(&mut **tx)
        .await?;
        sqlx::query!(
            "DELETE FROM origin_artist_external_ids WHERE artist_id = ANY($1)",
            &deleted as &[OriginArtistId],
        )
        .execute(&mut **tx)
        .await?;
        Ok(deleted)
    }

    pub async fn list_external_ids_by_artist_ids(
        executor: impl PgExecutor<'e>,
        artist_ids: &[OriginArtistId],
    ) -> sqlx::Result<Vec<OriginArtistExternalId>> {
        if artist_ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_artist_external_ids!(
            "WHERE artist_id = ANY($1)",
            artist_ids as &[OriginArtistId]
        )
        .fetch_all(executor)
        .await
    }

    pub async fn insert_external_ids_ignore(
        tx: &mut PgTransaction<'e>,
        items: &[OriginArtistExternalId],
    ) -> sqlx::Result<()> {
        for item in items {
            sqlx::query!(
                "INSERT INTO origin_artist_external_ids (artist_id, provider, external_id)
                VALUES ($1, $2, $3)
                ON CONFLICT DO NOTHING",
                item.artist_id as OriginArtistId,
                item.provider,
                item.external_id,
            )
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    pub async fn migrate_external_ids(
        tx: &mut PgTransaction<'e>,
        source_id: OriginArtistId,
        target_id: OriginArtistId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_artist_external_ids SET artist_id = $2 WHERE artist_id = $1",
            source_id as OriginArtistId,
            target_id as OriginArtistId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}

pub struct OriginWorkDao;

impl<'e> OriginWorkDao {
    pub async fn get_by_id(executor: impl PgExecutor<'e>, id: OriginWorkId) -> sqlx::Result<Option<OriginWork>> {
        query_origin_works!("WHERE id = $1", id as OriginWorkId)
            .fetch_optional(executor)
            .await
    }

    pub async fn list_by_ids(executor: impl PgExecutor<'e>, ids: &[OriginWorkId]) -> sqlx::Result<Vec<OriginWork>> {
        if ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_works!("WHERE id = ANY($1)", ids as &[OriginWorkId])
            .fetch_all(executor)
            .await
    }

    pub async fn list_active(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<OriginWork>> {
        query_origin_works!("WHERE status != $1 ORDER BY id ASC", STATUS_MERGED)
            .fetch_all(executor)
            .await
    }

    /// Ordered by `song_count` descending, then `id` descending; `before` is the `(song_count, id)` of the
    /// last row of the previous page.
    pub async fn list_cursor_by_song_count(
        executor: impl PgExecutor<'e>,
        status: Option<i16>,
        before: Option<(i64, OriginWorkId)>,
        limit: i64,
    ) -> sqlx::Result<Vec<OriginWork>> {
        query_origin_works!(
            "WHERE (($1::smallint IS NULL AND status != $2) OR status = $1)
                AND ($3::bigint IS NULL OR (song_count, id) < ($3, $4))
            ORDER BY song_count DESC, id DESC
            LIMIT $5",
            status,
            STATUS_MERGED,
            before.map(|(count, _)| count),
            before.map(|(_, id)| id.0),
            limit,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn find_active_by_artist_and_normalized_title(
        executor: impl PgExecutor<'e>,
        artist_id: OriginArtistId,
        normalized_title: &str,
    ) -> sqlx::Result<Vec<OriginWork>> {
        query_origin_works!(
            "WHERE status != $1
                AND EXISTS (
                    SELECT 1 FROM origin_work_artists a
                    WHERE a.work_id = origin_works.id AND a.artist_id = $2
                )
                AND (
                    normalized_title = $3
                    OR EXISTS (
                        SELECT 1 FROM origin_work_names n
                        WHERE n.work_id = origin_works.id
                          AND n.normalized_name = $3
                    )
                )
            ORDER BY status DESC, id ASC",
            STATUS_MERGED,
            artist_id as OriginArtistId,
            normalized_title,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn find_active_artistless_by_normalized_title(
        executor: impl PgExecutor<'e>,
        normalized_title: &str,
    ) -> sqlx::Result<Vec<OriginWork>> {
        query_origin_works!(
            "WHERE status != $1
                AND NOT EXISTS (
                    SELECT 1 FROM origin_work_artists a
                    WHERE a.work_id = origin_works.id
                )
                AND (
                    normalized_title = $2
                    OR EXISTS (
                        SELECT 1 FROM origin_work_names n
                        WHERE n.work_id = origin_works.id
                          AND n.normalized_name = $2
                    )
                )
            ORDER BY status DESC, id ASC",
            STATUS_MERGED,
            normalized_title,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn list_by_artist_cursor(
        executor: impl PgExecutor<'e>,
        artist_id: OriginArtistId,
        before_id: Option<OriginWorkId>,
        limit: i64,
    ) -> sqlx::Result<Vec<OriginWork>> {
        query_origin_works!(
            "WHERE status != $1
                AND id IN (SELECT work_id FROM origin_work_artists WHERE artist_id = $2)
                AND ($3::bigint IS NULL OR id < $3)
            ORDER BY id DESC
            LIMIT $4",
            STATUS_MERGED,
            artist_id as OriginArtistId,
            before_id.map(|x| x.0),
            limit,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn insert(executor: impl PgExecutor<'e>, work: &OriginWork) -> sqlx::Result<OriginWorkId> {
        sqlx::query!(
            r#"INSERT INTO origin_works (
                canonical_title,
                normalized_title,
                default_locale,
                release_year,
                reference_url,
                status,
                merged_into_id,
                song_count,
                created_via,
                create_time,
                update_time
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
            RETURNING id as "id: OriginWorkId""#,
            work.canonical_title,
            work.normalized_title,
            work.default_locale,
            work.release_year,
            work.reference_url,
            work.status,
            work.merged_into_id as Option<OriginWorkId>,
            work.song_count,
            work.created_via,
            work.create_time,
            work.update_time,
        )
        .fetch_one(executor)
        .await
        .map(|r| r.id)
    }

    pub async fn update_by_id(executor: impl PgExecutor<'e>, work: &OriginWork) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_works SET
                canonical_title = $1,
                normalized_title = $2,
                default_locale = $3,
                release_year = $4,
                reference_url = $5,
                status = $6,
                merged_into_id = $7,
                song_count = $8,
                update_time = $9
            WHERE id = $10",
            work.canonical_title,
            work.normalized_title,
            work.default_locale,
            work.release_year,
            work.reference_url,
            work.status,
            work.merged_into_id as Option<OriginWorkId>,
            work.song_count,
            work.update_time,
            work.id as OriginWorkId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn update_metadata_by_id(
        executor: impl PgExecutor<'e>,
        id: OriginWorkId,
        canonical_title: &str,
        normalized_title: &str,
        default_locale: Option<&str>,
        release_year: Option<i16>,
        reference_url: Option<&str>,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_works SET
                canonical_title = $1,
                normalized_title = $2,
                default_locale = $3,
                release_year = $4,
                reference_url = $5,
                update_time = $6
            WHERE id = $7",
            canonical_title,
            normalized_title,
            default_locale,
            release_year,
            reference_url,
            now,
            id as OriginWorkId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn update_status_batch(
        executor: impl PgExecutor<'e>,
        ids: &[OriginWorkId],
        from_status: i16,
        to_status: i16,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query!(
            "UPDATE origin_works SET status = $1, update_time = $2 WHERE id = ANY($3) AND status = $4",
            to_status,
            now,
            ids as &[OriginWorkId],
            from_status,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn update_song_count(
        executor: impl PgExecutor<'e>,
        id: OriginWorkId,
        song_count: i64,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_works SET song_count = $1, update_time = $2 WHERE id = $3",
            song_count,
            now,
            id as OriginWorkId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn mark_merged(
        executor: impl PgExecutor<'e>,
        source_id: OriginWorkId,
        target_id: OriginWorkId,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_works SET status = $1, merged_into_id = $2, song_count = 0, update_time = $3 WHERE id = $4",
            STATUS_MERGED,
            target_id as OriginWorkId,
            now,
            source_id as OriginWorkId,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn list_names_by_work_ids(
        executor: impl PgExecutor<'e>,
        work_ids: &[OriginWorkId],
    ) -> sqlx::Result<Vec<OriginWorkName>> {
        if work_ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_work_names!(
            "WHERE work_id = ANY($1) ORDER BY is_primary DESC, id ASC",
            work_ids as &[OriginWorkId]
        )
        .fetch_all(executor)
        .await
    }

    pub async fn insert_names_ignore(
        tx: &mut PgTransaction<'e>,
        names: &[OriginWorkName],
    ) -> sqlx::Result<()> {
        for n in names {
            sqlx::query!(
                "INSERT INTO origin_work_names (work_id, locale, name, normalized_name, is_primary, source)
                VALUES ($1, $2, $3, $4, $5, $6)
                ON CONFLICT DO NOTHING",
                n.work_id as OriginWorkId,
                n.locale,
                n.name,
                n.normalized_name,
                n.is_primary,
                n.source,
            )
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    pub async fn replace_names(
        tx: &mut PgTransaction<'e>,
        work_id: OriginWorkId,
        names: &[OriginWorkName],
    ) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM origin_work_names WHERE work_id = $1", work_id as OriginWorkId)
            .execute(&mut **tx)
            .await?;
        Self::insert_names_ignore(tx, names).await
    }

    pub async fn migrate_names_as_aliases(
        tx: &mut PgTransaction<'e>,
        source_id: OriginWorkId,
        target_id: OriginWorkId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "INSERT INTO origin_work_names (work_id, locale, name, normalized_name, is_primary, source)
            SELECT $2, locale, name, normalized_name, FALSE, source
            FROM origin_work_names
            WHERE work_id = $1
            ON CONFLICT DO NOTHING",
            source_id as OriginWorkId,
            target_id as OriginWorkId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn list_artists_by_work_ids(
        executor: impl PgExecutor<'e>,
        work_ids: &[OriginWorkId],
    ) -> sqlx::Result<Vec<OriginWorkArtist>> {
        if work_ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_work_artists!(
            "WHERE work_id = ANY($1) ORDER BY sort_order ASC, artist_id ASC",
            work_ids as &[OriginWorkId]
        )
        .fetch_all(executor)
        .await
    }

    pub async fn list_artist_links_by_artist_ids(
        executor: impl PgExecutor<'e>,
        artist_ids: &[OriginArtistId],
    ) -> sqlx::Result<Vec<OriginWorkArtist>> {
        if artist_ids.is_empty() {
            return Ok(vec![]);
        }
        query_origin_work_artists!("WHERE artist_id = ANY($1)", artist_ids as &[OriginArtistId])
            .fetch_all(executor)
            .await
    }

    pub async fn list_work_ids_by_artist_id(
        executor: impl PgExecutor<'e>,
        artist_id: OriginArtistId,
    ) -> sqlx::Result<Vec<OriginWorkId>> {
        let rows = sqlx::query!(
            r#"SELECT work_id as "work_id: OriginWorkId" FROM origin_work_artists WHERE artist_id = $1"#,
            artist_id as OriginArtistId,
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| r.work_id).collect())
    }

    pub async fn insert_artists_ignore(
        tx: &mut PgTransaction<'e>,
        links: &[OriginWorkArtist],
    ) -> sqlx::Result<()> {
        for link in links {
            sqlx::query!(
                "INSERT INTO origin_work_artists (work_id, artist_id, sort_order)
                VALUES ($1, $2, $3)
                ON CONFLICT DO NOTHING",
                link.work_id as OriginWorkId,
                link.artist_id as OriginArtistId,
                link.sort_order,
            )
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    pub async fn replace_artists(
        tx: &mut PgTransaction<'e>,
        work_id: OriginWorkId,
        links: &[OriginWorkArtist],
    ) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM origin_work_artists WHERE work_id = $1", work_id as OriginWorkId)
            .execute(&mut **tx)
            .await?;
        Self::insert_artists_ignore(tx, links).await
    }

    pub async fn repoint_artist(
        tx: &mut PgTransaction<'e>,
        source_artist_id: OriginArtistId,
        target_artist_id: OriginArtistId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "DELETE FROM origin_work_artists a_src
            WHERE a_src.artist_id = $1
              AND EXISTS (
                  SELECT 1 FROM origin_work_artists a_dst
                  WHERE a_dst.work_id = a_src.work_id
                    AND a_dst.artist_id = $2
              )",
            source_artist_id as OriginArtistId,
            target_artist_id as OriginArtistId,
        )
        .execute(&mut **tx)
        .await?;
        sqlx::query!(
            "UPDATE origin_work_artists SET artist_id = $2 WHERE artist_id = $1",
            source_artist_id as OriginArtistId,
            target_artist_id as OriginArtistId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn migrate_artists(
        tx: &mut PgTransaction<'e>,
        source_work_id: OriginWorkId,
        target_work_id: OriginWorkId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "DELETE FROM origin_work_artists w_src
            WHERE w_src.work_id = $1
              AND EXISTS (
                  SELECT 1 FROM origin_work_artists w_dst
                  WHERE w_dst.work_id = $2
                    AND w_dst.artist_id = w_src.artist_id
              )",
            source_work_id as OriginWorkId,
            target_work_id as OriginWorkId,
        )
        .execute(&mut **tx)
        .await?;
        sqlx::query!(
            "UPDATE origin_work_artists SET work_id = $2 WHERE work_id = $1",
            source_work_id as OriginWorkId,
            target_work_id as OriginWorkId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn find_external_ids_by_pairs(
        executor: impl PgExecutor<'e>,
        providers: &[String],
        external_ids: &[String],
    ) -> sqlx::Result<Vec<OriginWorkExternalId>> {
        if providers.is_empty() {
            return Ok(vec![]);
        }
        query_origin_work_external_ids!(
            "WHERE (provider, external_id) IN (SELECT * FROM UNNEST($1::text[], $2::text[]))",
            providers,
            external_ids,
        )
        .fetch_all(executor)
        .await
    }

    pub async fn insert_external_ids_ignore(
        tx: &mut PgTransaction<'e>,
        items: &[OriginWorkExternalId],
    ) -> sqlx::Result<()> {
        for item in items {
            sqlx::query!(
                "INSERT INTO origin_work_external_ids (work_id, provider, external_id)
                VALUES ($1, $2, $3)
                ON CONFLICT DO NOTHING",
                item.work_id as OriginWorkId,
                item.provider,
                item.external_id,
            )
            .execute(&mut **tx)
            .await?;
        }
        Ok(())
    }

    pub async fn migrate_external_ids(
        tx: &mut PgTransaction<'e>,
        source_id: OriginWorkId,
        target_id: OriginWorkId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE origin_work_external_ids SET work_id = $2 WHERE work_id = $1",
            source_id as OriginWorkId,
            target_id as OriginWorkId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    pub async fn lock_by_ids(
        tx: &mut PgTransaction<'e>,
        ids: &[OriginWorkId],
    ) -> sqlx::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query!(
            "SELECT id FROM origin_works WHERE id = ANY($1) ORDER BY id ASC FOR UPDATE",
            ids as &[OriginWorkId],
        )
        .fetch_all(&mut **tx)
        .await?;
        Ok(())
    }
}

pub struct SongOriginQueryDao;

impl<'e> SongOriginQueryDao {
    pub async fn advisory_xact_lock(tx: &mut PgTransaction<'e>, key: i64) -> sqlx::Result<()> {
        sqlx::query!("SELECT pg_advisory_xact_lock($1)", key)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }

    pub async fn advisory_xact_lock_shared(tx: &mut PgTransaction<'e>, key: i64) -> sqlx::Result<()> {
        sqlx::query!("SELECT pg_advisory_xact_lock_shared($1)", key)
            .execute(&mut **tx)
            .await?;
        Ok(())
    }
    pub async fn count_public_songs_by_work_id(
        executor: impl PgExecutor<'e>,
        work_id: OriginWorkId,
    ) -> sqlx::Result<i64> {
        sqlx::query!(
            "SELECT COUNT(DISTINCT s.id) AS count
            FROM song_origin_info o
            JOIN songs s ON s.id = o.song_id
            WHERE o.origin_work_id = $1
              AND NOT s.is_hidden
              AND NOT s.is_private",
            work_id as OriginWorkId,
        )
        .fetch_one(executor)
        .await
        .map(|r| r.count.unwrap_or(0))
    }

    pub async fn count_public_songs_by_artist_id(
        executor: impl PgExecutor<'e>,
        artist_id: OriginArtistId,
    ) -> sqlx::Result<i64> {
        sqlx::query!(
            "SELECT COUNT(DISTINCT s.id) AS count
            FROM song_origin_info o
            JOIN origin_work_artists a ON a.work_id = o.origin_work_id
            JOIN songs s ON s.id = o.song_id
            WHERE a.artist_id = $1
              AND NOT s.is_hidden
              AND NOT s.is_private",
            artist_id as OriginArtistId,
        )
        .fetch_one(executor)
        .await
        .map(|r| r.count.unwrap_or(0))
    }

    pub async fn list_song_ids_by_work_id(
        executor: impl PgExecutor<'e>,
        work_id: OriginWorkId,
    ) -> sqlx::Result<Vec<SongId>> {
        let rows = sqlx::query!(
            r#"SELECT DISTINCT song_id as "song_id: SongId" FROM song_origin_info WHERE origin_work_id = $1"#,
            work_id as OriginWorkId,
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| r.song_id).collect())
    }

    pub async fn list_song_ids_by_artist_id(
        executor: impl PgExecutor<'e>,
        artist_id: OriginArtistId,
    ) -> sqlx::Result<Vec<SongId>> {
        let rows = sqlx::query!(
            r#"SELECT DISTINCT o.song_id as "song_id: SongId"
            FROM song_origin_info o
            JOIN origin_work_artists a ON a.work_id = o.origin_work_id
            WHERE a.artist_id = $1"#,
            artist_id as OriginArtistId,
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| r.song_id).collect())
    }

    pub async fn list_public_song_ids_by_work_cursor(
        executor: impl PgExecutor<'e>,
        work_id: OriginWorkId,
        before_song_id: Option<SongId>,
        limit: i64,
    ) -> sqlx::Result<Vec<SongId>> {
        let rows = sqlx::query!(
            r#"SELECT DISTINCT s.id as "id: SongId"
            FROM song_origin_info o
            JOIN songs s ON s.id = o.song_id
            WHERE o.origin_work_id = $1
              AND NOT s.is_hidden
              AND NOT s.is_private
              AND ($2::bigint IS NULL OR s.id < $2)
            ORDER BY s.id DESC
            LIMIT $3"#,
            work_id as OriginWorkId,
            before_song_id.map(|x| x.0),
            limit,
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| r.id).collect())
    }

    pub async fn list_public_song_ids_by_artist_cursor(
        executor: impl PgExecutor<'e>,
        artist_id: OriginArtistId,
        before_song_id: Option<SongId>,
        limit: i64,
    ) -> sqlx::Result<Vec<SongId>> {
        let rows = sqlx::query!(
            r#"SELECT DISTINCT s.id as "id: SongId"
            FROM song_origin_info o
            JOIN origin_work_artists a ON a.work_id = o.origin_work_id
            JOIN songs s ON s.id = o.song_id
            WHERE a.artist_id = $1
              AND NOT s.is_hidden
              AND NOT s.is_private
              AND ($2::bigint IS NULL OR s.id < $2)
            ORDER BY s.id DESC
            LIMIT $3"#,
            artist_id as OriginArtistId,
            before_song_id.map(|x| x.0),
            limit,
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().map(|r| r.id).collect())
    }

    /// Sets `origin_work_id` on the given `song_origin_info` rows that have none yet.
    pub async fn update_unbound_work_id_by_ids(
        executor: impl PgExecutor<'e>,
        row_ids: &[i64],
        work_id: OriginWorkId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE song_origin_info SET origin_work_id = $1 WHERE id = ANY($2) AND origin_work_id IS NULL",
            work_id as OriginWorkId,
            row_ids,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn repoint_song_origin_work(
        tx: &mut PgTransaction<'e>,
        source_id: OriginWorkId,
        target_id: OriginWorkId,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "DELETE FROM song_origin_info s_src
            WHERE s_src.origin_work_id = $1
              AND EXISTS (
                  SELECT 1 FROM song_origin_info s_dst
                  WHERE s_dst.song_id = s_src.song_id
                    AND s_dst.origin_type = s_src.origin_type
                    AND s_dst.origin_work_id = $2
              )",
            source_id as OriginWorkId,
            target_id as OriginWorkId,
        )
        .execute(&mut **tx)
        .await?;
        sqlx::query!(
            "UPDATE song_origin_info SET origin_work_id = $2 WHERE origin_work_id = $1",
            source_id as OriginWorkId,
            target_id as OriginWorkId,
        )
        .execute(&mut **tx)
        .await?;
        Ok(())
    }
}
