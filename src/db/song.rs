use crate::db::origin::OriginWorkId;
use crate::db::CrudDao;
use chrono::{DateTime, Utc};
use crate::db::user::UserId;
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgExecutor, PgTransaction};
use std::collections::HashMap;

define_id!(
    /// `songs.id`, not the `display_id` like `JM-AAAA-001`
    SongId
);

macro_rules! query_songs {
    () => {
        sqlx::query_as!(
            Song, r#"
            SELECT
                id as "id: _",
                display_id,
                title,
                subtitle,
                description,
                artist,
                file_url,
                cover_art_url,
                lyrics,
                duration_seconds,
                uploader_uid as "uploader_uid: _",
                creation_type,
                play_count,
                like_count,
                is_private,
                is_hidden,
                release_time,
                create_time,
                update_time,
                explicit,
                gain
            FROM songs
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            Song, r#"
            SELECT
                id as "id: _",
                display_id,
                title,
                subtitle,
                description,
                artist,
                file_url,
                cover_art_url,
                lyrics,
                duration_seconds,
                uploader_uid as "uploader_uid: _",
                creation_type,
                play_count,
                like_count,
                is_private,
                is_hidden,
                release_time,
                create_time,
                update_time,
                explicit,
                gain
            FROM songs
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_song_origin_info {
    () => {
        sqlx::query_as!(
            SongOriginInfo, r#"
            SELECT
                id,
                song_id as "song_id: _",
                origin_type,
                origin_song_id as "origin_song_id: _",
                origin_title,
                origin_artist,
                origin_url,
                origin_work_id as "origin_work_id: _"
            FROM song_origin_info
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongOriginInfo, r#"
            SELECT
                id,
                song_id as "song_id: _",
                origin_type,
                origin_song_id as "origin_song_id: _",
                origin_title,
                origin_artist,
                origin_url,
                origin_work_id as "origin_work_id: _"
            FROM song_origin_info
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_song_production_crew {
    () => {
        sqlx::query_as!(
            SongProductionCrew, r#"
            SELECT
                id,
                song_id as "song_id: _",
                role,
                uid as "uid: _",
                person_name
            FROM song_production_crew
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongProductionCrew, r#"
            SELECT
                id,
                song_id as "song_id: _",
                role,
                uid as "uid: _",
                person_name
            FROM song_production_crew
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_song_likes {
    () => {
        sqlx::query_as!(
            SongLike, r#"
            SELECT
                song_id as "song_id: _",
                user_id as "user_id: _",
                playback_position_secs,
                create_time
            FROM song_likes
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongLike, r#"
            SELECT
                song_id as "song_id: _",
                user_id as "user_id: _",
                playback_position_secs,
                create_time
            FROM song_likes
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_song_plays {
    () => {
        sqlx::query_as!(
            SongPlay, r#"
            SELECT
                id,
                song_id as "song_id: _",
                user_id as "user_id: _",
                anonymous_uid,
                create_time,
                source_type,
                source_extra
            FROM song_plays
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongPlay, r#"
            SELECT
                id,
                song_id as "song_id: _",
                user_id as "user_id: _",
                anonymous_uid,
                create_time,
                source_type,
                source_extra
            FROM song_plays
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_song_external_links {
    () => {
        sqlx::query_as!(
            SongExternalLink, r#"
            SELECT
                id,
                song_id as "song_id: _",
                platform,
                url
            FROM song_external_links
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongExternalLink, r#"
            SELECT
                id,
                song_id as "song_id: _",
                platform,
                url
            FROM song_external_links
            "# + $extra,
            $($arg),*
        )
    };
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Song {
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    /// Artist is deprecated because the artist might be a group of people
    /// @deprecated
    pub artist: String,
    pub file_url: String,
    pub cover_art_url: String,
    pub lyrics: String,
    pub duration_seconds: i32,
    pub uploader_uid: UserId,
    pub creation_type: i32,
    /// Play count is deprecated because it should be got from play history
    /// @deprecated since 20250925
    pub play_count: i64,
    /// Like count is deprecated because it should be got from like history
    /// @deprecated since 20250925
    pub like_count: i64,
    /// Marked private ("only visible to me") by its uploader; only [SongDao::set_private] mutates
    /// it after insertion.
    pub is_private: bool,
    /// Hidden by the platform: only the uploader can see it, and only [SongDao::set_hidden] changes
    /// it. Defaults to false for review snapshots saved before it existed.
    /// @since 261008
    #[serde(default)]
    pub is_hidden: bool,
    pub release_time: DateTime<Utc>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
    // Since 251105
    pub explicit: Option<bool>,
    // Since 251105
    pub gain: Option<f32>,
}

impl Song {
    /// Publicly visible iff neither marked private by its uploader nor hidden by platform moderation.
    pub const fn is_public(&self) -> bool {
        !self.is_private && !self.is_hidden
    }

    /// Standard user-facing visibility: public to everyone, non-public only to its uploader.
    pub fn is_visible_to(&self, viewer_uid: Option<UserId>) -> bool {
        self.is_public() || viewer_uid == Some(self.uploader_uid)
    }
}

/// Values of `song_origin_info.origin_type`.
/// The original work the song is based on (`origin_info` / `origin_infos`); only these can bind an origin work.
pub const ORIGIN_TYPE_ORIGINAL: i32 = 0;
/// The song this one derives from (`derivative_info`).
pub const ORIGIN_TYPE_DERIVATIVE: i32 = 1;

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongOriginInfo {
    pub id: i64,
    pub song_id: SongId,
    pub origin_type: i32,
    pub origin_song_id: Option<SongId>,
    pub origin_title: Option<String>,
    pub origin_artist: Option<String>,
    pub origin_url: Option<String>,
    /// @since 261128
    #[serde(default)]
    pub origin_work_id: Option<OriginWorkId>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongProductionCrew {
    pub id: i64,
    pub song_id: SongId,
    pub role: String,
    pub uid: Option<UserId>,
    pub person_name: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SongLike {
    pub song_id: SongId,
    pub user_id: UserId,
    pub playback_position_secs: Option<i32>,
    pub create_time: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SongPlay {
    pub id: i64,
    pub song_id: SongId,
    pub user_id: Option<UserId>,
    pub anonymous_uid: Option<i64>,
    pub create_time: DateTime<Utc>,
    /// Namespaced playback source (e.g. `app.playlist`, `app.home.hot_weekly`, `vrchat.chart`).
    /// `None` for legacy rows recorded before source tracking rolled out.
    /// @since 261216
    pub source_type: Option<String>,
    /// Low-cardinality structured context for the playback source.
    /// `None` when no extra context applies.
    /// @since 261216
    pub source_extra: Option<serde_json::Value>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongExternalLink {
    pub id: i64,
    pub song_id: SongId,
    pub platform: String,
    pub url: String,
}

pub struct SongDao;

pub trait ISongDao<'e, E>: CrudDao<'e, E>
where
    E: PgExecutor<'e>,
{
    fn get_by_display_id(executor: E, display_id: &str) -> impl Future<Output=sqlx::Result<Option<Song>>>;
    fn list_tags_by_song_id(executor: E, song_id: SongId) -> impl Future<Output=sqlx::Result<Vec<i64>>>;
    fn list_origin_info_by_song_id(executor: E, song_id: SongId) -> impl Future<Output=sqlx::Result<Vec<SongOriginInfo>>>;
    fn list_origin_info_by_song_ids(executor: E, song_ids: &[SongId]) -> impl Future<Output=sqlx::Result<Vec<SongOriginInfo>>>;
    fn list_production_crew_by_song_id(executor: E, song_id: SongId) -> impl Future<Output=sqlx::Result<Vec<SongProductionCrew>>>;
    fn list_production_crew_by_song_ids(executor: E, song_ids: &[SongId]) -> impl Future<Output=sqlx::Result<Vec<SongProductionCrew>>>;
    fn list_external_link_by_song_id(executor: E, song_id: SongId) -> impl Future<Output=sqlx::Result<Vec<SongExternalLink>>>;
    fn list_external_link_by_song_ids(executor: E, song_ids: &[SongId]) -> impl Future<Output=sqlx::Result<Vec<SongExternalLink>>>;
    fn list_by_ids(executor: E, ids: &[SongId]) -> impl Future<Output=sqlx::Result<Vec<Self::Entity>>>;
    fn list_by_create_time_after(executor: E, create_time: DateTime<Utc>, limit: i64) -> impl Future<Output=sqlx::Result<Vec<Self::Entity>>>;
    fn list_by_create_time_before(executor: E, create_time: DateTime<Utc>, limit: i64) -> impl Future<Output=sqlx::Result<Vec<Self::Entity>>>;
    fn list_random(executor: E, limit: i64) -> impl Future<Output=sqlx::Result<Vec<SongId>>>;
    fn page_public_by_user(executor: E, user_id: UserId, page: i64, size: i64) -> impl Future<Output=sqlx::Result<Vec<Self::Entity>>>;
    fn count_public_by_user(executor: E, user_id: UserId) -> impl Future<Output=sqlx::Result<i64>>;
    fn page_all_by_user(executor: E, user_id: UserId, page: i64, size: i64) -> impl Future<Output=sqlx::Result<Vec<Self::Entity>>>;
    fn count_all_by_user(executor: E, user_id: UserId) -> impl Future<Output=sqlx::Result<i64>>;
    fn count_likes(executor: E, song_id: SongId) -> impl Future<Output=sqlx::Result<i64>>;
    fn count_likes_batch(executor: E, song_ids: &[SongId]) -> impl Future<Output=sqlx::Result<HashMap<SongId, i64>>>;
    fn count_likes_by_user(executor: E, user_id: UserId) -> impl Future<Output=sqlx::Result<i64>>;
    fn count_plays(executor: E, song_id: SongId) -> impl Future<Output=sqlx::Result<i64>>;
    fn count_plays_batch(executor: E, song_ids: &[SongId]) -> impl Future<Output=sqlx::Result<HashMap<SongId, i64>>>;
    fn insert_likes(executor: E, values: &[SongLike]) -> impl Future<Output=sqlx::Result<()>>;
    fn is_liked(executor: E, song_id: SongId, user_id: UserId) -> impl Future<Output=sqlx::Result<bool>>;
    fn delete_like(executor: E, song_id: SongId, user_id: UserId) -> impl Future<Output=sqlx::Result<()>>;
    fn page_likes_by_user(executor: E, user_id: UserId, page_index: i64, page_size: i64) -> impl Future<Output=sqlx::Result<Vec<SongLike>>>;
    fn insert_plays(executor: E, values: &[SongPlay]) -> impl Future<Output=sqlx::Result<()>>;
    fn cursor_plays(executor: E, user_id: UserId, max_create_time: DateTime<Utc>, size: usize) -> impl Future<Output=sqlx::Result<Vec<SongPlay>>>;
    fn cursor_plays_distinct_latest(executor: E, user_id: UserId, max_create_time: DateTime<Utc>, size: usize) -> impl Future<Output=sqlx::Result<Vec<SongPlay>>>;
}

impl<'e, E> CrudDao<'e, E> for SongDao
where
    E: PgExecutor<'e>,
{
    type Entity = Song;
    type Id = SongId;

    async fn list(executor: E) -> sqlx::Result<Vec<Self::Entity>> {
        query_songs!()
            .fetch_all(executor)
            .await
    }

    async fn page(_executor: E, _page: i64, _size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        todo!()
    }

    async fn get_by_id(executor: E, id: SongId) -> sqlx::Result<Option<Self::Entity>> {
        query_songs!("WHERE id = $1", id as SongId)
            .fetch_optional(executor)
            .await
    }

    async fn update_by_id(executor: E, value: &Self::Entity) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE songs SET
                display_id = $1,
                title = $2,
                subtitle = $3,
                description = $4,
                artist = $5,
                file_url = $6,
                cover_art_url = $7,
                lyrics = $8,
                duration_seconds = $9,
                uploader_uid = $10,
                creation_type = $11,
                play_count = $12,
                like_count = $13,
                release_time = $14,
                create_time = $15,
                update_time = $16,
                explicit = $17,
                gain = $18
            WHERE id = $19",
            value.display_id,
            value.title,
            value.subtitle,
            value.description,
            value.artist,
            value.file_url,
            value.cover_art_url,
            value.lyrics,
            value.duration_seconds,
            value.uploader_uid as UserId,
            value.creation_type,
            value.play_count,
            value.like_count,
            value.release_time,
            value.create_time,
            value.update_time,
            value.explicit,
            value.gain,
            value.id as SongId
        )
            .execute(executor)
            .await?;
        Ok(())
    }

    async fn insert(executor: E, value: &Self::Entity) -> sqlx::Result<SongId> {
        sqlx::query!(
            r#"INSERT INTO songs (
                display_id,
                title,
                subtitle,
                description,
                artist,
                file_url,
                cover_art_url,
                lyrics,
                duration_seconds,
                uploader_uid,
                creation_type,
                play_count,
                like_count,
                is_private,
                is_hidden,
                release_time,
                create_time,
                update_time,
                explicit,
                gain
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, $19, $20) RETURNING id as "id: SongId""#,
            value.display_id,
            value.title,
            value.subtitle,
            value.description,
            value.artist,
            value.file_url,
            value.cover_art_url,
            value.lyrics,
            value.duration_seconds,
            value.uploader_uid as UserId,
            value.creation_type,
            value.play_count,
            value.like_count,
            value.is_private,
            value.is_hidden,
            value.release_time,
            value.create_time,
            value.update_time,
            value.explicit,
            value.gain
        ).fetch_one(executor).await.map(|x| x.id)
    }

    async fn delete_by_id(executor: E, id: SongId) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM songs WHERE id = $1", id as SongId)
            .execute(executor)
            .await?;
        Ok(())
    }
}

impl<'e, E> ISongDao<'e, E> for SongDao
where
    E: PgExecutor<'e>,
{
    async fn get_by_display_id(executor: E, display_id: &str) -> sqlx::Result<Option<Song>> {
        query_songs!("WHERE display_id = $1", display_id)
            .fetch_optional(executor)
            .await
    }

    async fn list_tags_by_song_id(executor: E, song_id: SongId) -> sqlx::Result<Vec<i64>> {
        let rows = sqlx::query!("SELECT tag_id FROM song_tag_refs WHERE song_id = $1", song_id as SongId)
            .fetch_all(executor).await?;
        let result = rows.into_iter().map(|x| x.tag_id).collect();
        Ok(result)
    }

    async fn list_origin_info_by_song_id(executor: E, song_id: SongId) -> sqlx::Result<Vec<SongOriginInfo>> {
        query_song_origin_info!("WHERE song_id = $1 ORDER BY id ASC", song_id as SongId)
            .fetch_all(executor).await
    }

    async fn list_origin_info_by_song_ids(executor: E, song_ids: &[SongId]) -> sqlx::Result<Vec<SongOriginInfo>> {
        if song_ids.is_empty() { return Ok(vec![]); }
        query_song_origin_info!("WHERE song_id = ANY($1) ORDER BY id ASC", song_ids as &[SongId])
            .fetch_all(executor).await
    }


    async fn list_production_crew_by_song_id(executor: E, song_id: SongId) -> sqlx::Result<Vec<SongProductionCrew>> {
        query_song_production_crew!("WHERE song_id = $1", song_id as SongId)
            .fetch_all(executor).await
    }

    async fn list_production_crew_by_song_ids(executor: E, song_ids: &[SongId]) -> sqlx::Result<Vec<SongProductionCrew>> {
        if song_ids.is_empty() { return Ok(vec![]); }
        query_song_production_crew!("WHERE song_id = ANY($1)", song_ids as &[SongId])
            .fetch_all(executor).await
    }

    async fn list_external_link_by_song_id(executor: E, song_id: SongId) -> sqlx::Result<Vec<SongExternalLink>> {
        query_song_external_links!("WHERE song_id = $1", song_id as SongId)
            .fetch_all(executor).await
    }

    async fn list_external_link_by_song_ids(executor: E, song_ids: &[SongId]) -> sqlx::Result<Vec<SongExternalLink>> {
        if song_ids.is_empty() { return Ok(vec![]); }
        query_song_external_links!("WHERE song_id = ANY($1)", song_ids as &[SongId])
            .fetch_all(executor).await
    }

    async fn list_by_ids(executor: E, ids: &[SongId]) -> sqlx::Result<Vec<Self::Entity>> {
        if ids.is_empty() { return Ok(vec![]); }
        query_songs!("WHERE id = ANY($1)", ids as &[SongId])
            .fetch_all(executor).await
    }

    async fn list_by_create_time_after(executor: E, create_time: DateTime<Utc>, limit: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_songs!("WHERE create_time > $1 ORDER BY create_time ASC LIMIT $2", create_time, limit)
            .fetch_all(executor).await
    }

    async fn list_by_create_time_before(executor: E, create_time: DateTime<Utc>, limit: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_songs!("WHERE create_time < $1 ORDER BY create_time DESC LIMIT $2", create_time, limit)
            .fetch_all(executor).await
    }

    async fn list_random(executor: E, limit: i64) -> sqlx::Result<Vec<SongId>> {
        let rows = sqlx::query!(r#"SELECT id as "id: SongId" FROM songs TABLESAMPLE SYSTEM_ROWS($1)"#, limit)
            .fetch_all(executor)
            .await?;
        Ok(rows.into_iter().map(|x| x.id).collect_vec())
    }

    async fn page_public_by_user(executor: E, user_id: UserId, page: i64, size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_songs!(
            "WHERE uploader_uid = $1 AND NOT is_private AND NOT is_hidden ORDER BY id DESC LIMIT $2 OFFSET $3",
            user_id as UserId, size, page * size
        ).fetch_all(executor).await
    }

    async fn count_public_by_user(executor: E, user_id: UserId) -> sqlx::Result<i64> {
        sqlx::query!(
            "SELECT COUNT(*) FROM songs WHERE uploader_uid = $1 AND NOT is_private AND NOT is_hidden",
            user_id as UserId
        ).fetch_one(executor).await.map(|r| r.count.unwrap_or(0))
    }

    async fn page_all_by_user(executor: E, user_id: UserId, page: i64, size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_songs!(
            "WHERE uploader_uid = $1 ORDER BY id DESC LIMIT $2 OFFSET $3",
            user_id as UserId, size, page * size
        ).fetch_all(executor).await
    }

    async fn count_all_by_user(executor: E, user_id: UserId) -> sqlx::Result<i64> {
        sqlx::query!(
            "SELECT COUNT(*) FROM songs WHERE uploader_uid = $1",
            user_id as UserId
        ).fetch_one(executor).await.map(|r| r.count.unwrap_or(0))
    }

    async fn count_likes(executor: E, song_id: SongId) -> sqlx::Result<i64> {
        sqlx::query!("SELECT COUNT(1) FROM song_likes WHERE song_id = $1", song_id as SongId)
            .fetch_one(executor)
            .await.map(|x| x.count).map(|x| x.unwrap_or(0))
    }

    async fn count_likes_batch(executor: E, song_ids: &[SongId]) -> sqlx::Result<HashMap<SongId, i64>> {
        if song_ids.is_empty() { return Ok(HashMap::new()); }
        let result = sqlx::query!(r#"SELECT song_id as "song_id: SongId", COUNT(*) FROM song_likes WHERE song_id = ANY($1) GROUP BY song_id"#, song_ids as &[SongId])
            .fetch_all(executor)
            .await?
            .into_iter()
            .map(|x| (x.song_id, x.count.unwrap_or(0)))
            .collect::<HashMap<_, _>>();
        Ok(result)
    }

    async fn count_likes_by_user(executor: E, user_id: UserId) -> sqlx::Result<i64> {
        sqlx::query!("SELECT COUNT(1) FROM song_likes WHERE user_id = $1", user_id as UserId)
            .fetch_one(executor)
            .await
            .map(|x| x.count)
            .map(|x| x.unwrap_or(0))
    }

    async fn count_plays(executor: E, song_id: SongId) -> sqlx::Result<i64> {
        sqlx::query!("SELECT COUNT(1) FROM song_plays WHERE song_id = $1", song_id as SongId)
            .fetch_one(executor)
            .await.map(|x| x.count).map(|x| x.unwrap_or(0))
    }

    async fn count_plays_batch(executor: E, song_ids: &[SongId]) -> sqlx::Result<HashMap<SongId, i64>> {
        if song_ids.is_empty() { return Ok(HashMap::new()); }
        let result = sqlx::query!(r#"SELECT song_id as "song_id: SongId", COUNT(*) FROM song_plays WHERE song_id = ANY($1) GROUP BY song_id"#, song_ids as &[SongId])
            .fetch_all(executor)
            .await?
            .into_iter()
            .map(|x| (x.song_id, x.count.unwrap_or(0)))
            .collect::<HashMap<_, _>>();
        Ok(result)
    }

    async fn insert_likes(executor: E, values: &[SongLike]) -> sqlx::Result<()> {
        let (ids, user_ids, playback_position_secs, create_times):
            (Vec<_>, Vec<_>, Vec<_>, Vec<_>) =
            values.into_iter().map(|x| (x.song_id, x.user_id, x.playback_position_secs, x.create_time))
                .multiunzip();
        sqlx::query!(
            "INSERT INTO song_likes (song_id, user_id, playback_position_secs, create_time)
            SELECT * FROM UNNEST($1::bigint[], $2::bigint[], $3::integer[], $4::timestamptz[])",
            &ids[..] as &[SongId], &user_ids[..] as &[UserId], &playback_position_secs[..] as &[Option<i32>], &create_times[..]
        ).execute(executor).await?;
        Ok(())
    }

    async fn is_liked(executor: E, song_id: SongId, user_id: UserId) -> sqlx::Result<bool> {
        let count = sqlx::query!("SELECT COUNT(1) FROM song_likes WHERE song_id = $1 AND user_id = $2", song_id as SongId, user_id as UserId)
            .fetch_one(executor).await?
            .count.map(|x| x == 1).unwrap_or(false);
        Ok(count)
    }
    async fn delete_like(executor: E, song_id: SongId, user_id: UserId) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM song_likes WHERE song_id = $1 AND user_id = $2", song_id as SongId, user_id as UserId)
            .execute(executor)
            .await?;
        Ok(())
    }

    async fn page_likes_by_user(executor: E, user_id: UserId, page_index: i64, page_size: i64) -> sqlx::Result<Vec<SongLike>> {
        query_song_likes!("WHERE user_id = $1 ORDER BY create_time DESC LIMIT $2 OFFSET $3", user_id as UserId, page_size, page_index * page_size)
            .fetch_all(executor).await
    }

    async fn insert_plays(executor: E, values: &[SongPlay]) -> sqlx::Result<()> {
        if values.is_empty() {
            return Ok(());
        }
        let ids = values.iter().map(|x| x.song_id).collect::<Vec<_>>();
        let user_ids = values.iter().map(|x| x.user_id).collect::<Vec<_>>();
        let anonymous_uids = values.iter().map(|x| x.anonymous_uid).collect::<Vec<_>>();
        let create_times = values.iter().map(|x| x.create_time).collect::<Vec<_>>();
        let source_types = values.iter().map(|x| x.source_type.clone()).collect::<Vec<_>>();
        let source_extras = values.iter().map(|x| x.source_extra.clone()).collect::<Vec<_>>();
        sqlx::query!(
            "INSERT INTO song_plays (song_id, user_id, anonymous_uid, create_time, source_type, source_extra)
            SELECT * FROM UNNEST($1::bigint[], $2::bigint[], $3::bigint[], $4::timestamptz[], $5::text[], $6::jsonb[])",
            &ids[..] as &[SongId],
            &user_ids[..] as &[Option<UserId>],
            &anonymous_uids as &[Option<i64>],
            &create_times[..],
            &source_types as &[Option<String>],
            &source_extras as &[Option<serde_json::Value>]
        ).execute(executor).await?;
        Ok(())
    }
    async fn cursor_plays(executor: E, user_id: UserId, create_before: DateTime<Utc>, size: usize) -> sqlx::Result<Vec<SongPlay>> {
        query_song_plays!("WHERE user_id = $1 AND create_time < $2 ORDER BY create_time DESC LIMIT $3", user_id as UserId, create_before, size as i64)
            .fetch_all(executor).await
    }

    /// Very heavy SQL
    async fn cursor_plays_distinct_latest(executor: E, user_id: UserId, create_before: DateTime<Utc>, size: usize) -> sqlx::Result<Vec<SongPlay>> {
        sqlx::query_as!(
            SongPlay,
            r#"SELECT id, song_id as "song_id: _", user_id as "user_id: _", anonymous_uid, create_time, source_type, source_extra FROM (
                SELECT id, song_id, user_id, anonymous_uid, create_time, source_type, source_extra,
                       ROW_NUMBER() OVER (PARTITION BY song_id ORDER BY create_time DESC) AS rn
                FROM song_plays
                WHERE user_id = $1 AND create_time < $2
            ) t
            WHERE rn = 1
            ORDER BY create_time DESC
            LIMIT $3"#,
            user_id as UserId, create_before, size as i64
        ).fetch_all(executor).await
    }
}

/// @since 261002
#[derive(Debug, Clone, FromRow)]
pub struct SongSitemapEntry {
    pub display_id: String,
    pub update_time: DateTime<Utc>,
    /// @since 261221
    pub cover_art_url: String,
}

impl<'e> SongDao {
    /// Lists recent play rows for a song, newest first.
    /// @since 261216
    pub async fn list_plays_by_song_id(
        executor: impl PgExecutor<'e>,
        song_id: SongId,
        limit: i64,
    ) -> sqlx::Result<Vec<SongPlay>> {
        query_song_plays!("WHERE song_id = $1 ORDER BY id DESC LIMIT $2", song_id as SongId, limit)
            .fetch_all(executor)
            .await
    }

    /// Loads a song row and locks it for the current transaction.
    /// @since 261215
    pub async fn get_by_id_for_update(executor: impl PgExecutor<'e>, id: SongId) -> sqlx::Result<Option<Song>> {
        query_songs!("WHERE id = $1 FOR UPDATE", id as SongId)
            .fetch_optional(executor)
            .await
    }

    /// Returns whether the song exists.
    /// @since 261222
    pub async fn set_private(
        executor: impl PgExecutor<'e>,
        id: SongId,
        private: bool,
        update_time: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            "UPDATE songs SET is_private = $2, update_time = $3 WHERE id = $1",
            id as SongId,
            private,
            update_time,
        )
        .execute(executor)
        .await
        .map(|x| x.rows_affected() > 0)
    }

    /// Returns whether the song exists.
    /// @since 261008
    pub async fn set_hidden(executor: impl PgExecutor<'e>, id: SongId, hidden: bool) -> sqlx::Result<bool> {
        sqlx::query!("UPDATE songs SET is_hidden = $2 WHERE id = $1", id as SongId, hidden)
            .execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    /// Public songs for the sitemap, oldest first so sitemap file boundaries stay stable.
    /// @since 261002
    pub async fn list_sitemap_entries(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<SongSitemapEntry>> {
        sqlx::query_as!(
            SongSitemapEntry,
            "SELECT display_id, update_time, cover_art_url FROM songs WHERE is_private = false AND is_hidden = false ORDER BY id"
        )
            .fetch_all(executor)
            .await
    }

    pub(crate) async fn update_song_production_crew(
        executor: &mut PgTransaction<'e>,
        song_id: SongId,
        values: &[SongProductionCrew],
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "DELETE FROM song_production_crew WHERE song_id = $1",
            song_id as SongId
        ).execute(&mut **executor).await?;
        for x in values {
            sqlx::query!(
                "INSERT INTO song_production_crew (
                    song_id,
                    role,
                    uid,
                    person_name
                ) VALUES ($1, $2, $3, $4)",
                song_id as SongId,
                x.role,
                x.uid as std::option::Option<UserId>,
                x.person_name
            ).execute(&mut **executor).await?;
        }
        Ok(())
    }

    pub(crate) async fn update_song_origin_info(
        executor: &mut PgTransaction<'e>,
        song_id: SongId,
        values: &[SongOriginInfo],
    ) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM song_origin_info WHERE song_id = $1", song_id as SongId)
            .execute(&mut **executor)
            .await?;
        for x in values {
            sqlx::query!(
                "INSERT INTO song_origin_info (
                    song_id,
                    origin_type,
                    origin_song_id,
                    origin_title,
                    origin_artist,
                    origin_url,
                    origin_work_id
                ) VALUES ($1, $2, $3, $4, $5, $6, $7)",
                song_id as SongId,
                x.origin_type,
                x.origin_song_id as std::option::Option<SongId>,
                x.origin_title,
                x.origin_artist,
                x.origin_url,
                x.origin_work_id as std::option::Option<OriginWorkId>
            )
                .execute(&mut **executor)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn update_song_tags(executor: &mut PgTransaction<'e>, song_id: SongId, tags: Vec<i64>) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM song_tag_refs WHERE song_id = $1", song_id as SongId)
            .execute(&mut **executor)
            .await?;
        for tag_id in tags {
            sqlx::query!(
                "INSERT INTO song_tag_refs (song_id, tag_id) VALUES ($1, $2)",
                song_id as SongId, tag_id
            ).execute(&mut **executor).await?;
        }
        Ok(())
    }

    pub async fn update_song_external_links(executor: &mut PgTransaction<'e>, song_id: SongId, values: &[SongExternalLink]) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM song_external_links WHERE song_id = $1", song_id as SongId).execute(&mut **executor).await?;
        sqlx::query!("INSERT INTO song_external_links (song_id, platform, url) SELECT * FROM UNNEST($1::bigint[], $2::text[], $3::text[])",
            &values.iter().map(|_| song_id).collect::<Vec<_>>() as &[SongId],
            &values.iter().map(|x| x.platform.clone()).collect::<Vec<_>>(),
            &values.iter().map(|x| x.url.clone()).collect::<Vec<_>>()
        ).execute(&mut **executor).await?;
        Ok(())
    }
}