use crate::db::song::SongId;
use crate::db::user::UserId;
use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgExecutor};
use std::collections::HashMap;

/// Read-only projection of a public, non-hidden song belonging to a non-banned uploader.
/// Pure System-of-Record query output; carries no ranking or scoring decisions.
///
/// @since 261216
#[derive(Debug, Clone, FromRow)]
pub struct PublicCreatorSongRow {
    pub song_id: SongId,
    pub uploader_uid: UserId,
    pub release_time: DateTime<Utc>,
    pub create_time: DateTime<Utc>,
    pub follower_count: i64,
    pub has_avatar: bool,
}

pub struct CreatorRecommendDao;

impl CreatorRecommendDao {
    /// Lists every public, non-hidden song whose uploader is not banned.
    ///
    /// Creator eligibility is derived strictly from published songs (`songs.uploader_uid`) rather
    /// than the `creators` table, because `creators` only tracks custom JMID prefix reservations.
    ///
    /// @since 261216
    pub async fn list_public_creator_songs<'e, E>(
        executor: E,
    ) -> sqlx::Result<Vec<PublicCreatorSongRow>>
    where
        E: PgExecutor<'e>,
    {
        sqlx::query_as!(
            PublicCreatorSongRow,
            r#"
            SELECT
                s.id AS "song_id: SongId",
                s.uploader_uid AS "uploader_uid: UserId",
                s.release_time,
                s.create_time,
                COALESCE(u.follower_count, 0) AS "follower_count!",
                (u.avatar_url IS NOT NULL AND btrim(u.avatar_url) <> '') AS "has_avatar!"
            FROM songs s
            JOIN users u ON u.id = s.uploader_uid
            WHERE NOT s.is_private
              AND NOT s.is_hidden
              AND NOT u.is_banned
            ORDER BY s.uploader_uid ASC, s.release_time DESC, s.id DESC
            "#
        )
        .fetch_all(executor)
        .await
    }

    /// Aggregates play counts from `song_plays` for all public, non-hidden songs.
    ///
    /// `songs.play_count` is deprecated and stays 0; `song_plays` is the System of Record.
    ///
    /// @since 261216
    pub async fn count_plays_for_public_songs<'e, E>(
        executor: E,
    ) -> sqlx::Result<HashMap<SongId, i64>>
    where
        E: PgExecutor<'e>,
    {
        let rows = sqlx::query!(
            r#"
            SELECT
                sp.song_id AS "song_id: SongId",
                COUNT(*) AS "count!"
            FROM song_plays sp
            JOIN songs s ON s.id = sp.song_id
            WHERE NOT s.is_private
              AND NOT s.is_hidden
            GROUP BY sp.song_id
            "#
        )
        .fetch_all(executor)
        .await?;

        Ok(rows.into_iter().map(|r| (r.song_id, r.count)).collect())
    }

    /// Aggregates like counts from `song_likes` for all public, non-hidden songs.
    ///
    /// `songs.like_count` is deprecated and stays 0; `song_likes` is the System of Record.
    ///
    /// @since 261216
    pub async fn count_likes_for_public_songs<'e, E>(
        executor: E,
    ) -> sqlx::Result<HashMap<SongId, i64>>
    where
        E: PgExecutor<'e>,
    {
        let rows = sqlx::query!(
            r#"
            SELECT
                sl.song_id AS "song_id: SongId",
                COUNT(*) AS "count!"
            FROM song_likes sl
            JOIN songs s ON s.id = sl.song_id
            WHERE NOT s.is_private
              AND NOT s.is_hidden
            GROUP BY sl.song_id
            "#
        )
        .fetch_all(executor)
        .await?;

        Ok(rows.into_iter().map(|r| (r.song_id, r.count)).collect())
    }
}
