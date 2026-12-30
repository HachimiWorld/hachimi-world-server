use crate::db::song::SongId;
use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

/// A file that is still to be made for `song_audio_variants`.
/// @since 261230
#[derive(Debug, Clone, PartialEq)]
pub struct SongTranscodeTask {
    pub song_id: SongId,
    pub quality: String,
    /// The `file_url` of the song it is to be made from.
    pub source_url: String,
    pub available_time: DateTime<Utc>,
    /// Counted when the task is claimed.
    pub attempt_count: i32,
    pub dead_time: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub create_time: DateTime<Utc>,
}

pub struct SongTranscodeQueueDao;

impl SongTranscodeQueueDao {
    /// Adds a task. An existing one for the same song and quality starts anew if its source differs, else
    /// it is kept. Returns whether anything was written.
    pub async fn upsert<'e>(
        executor: impl PgExecutor<'e>,
        song_id: SongId,
        quality: &str,
        source_url: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            "INSERT INTO song_transcode_queue(song_id, quality, source_url, available_time, attempt_count, create_time)
            VALUES ($1, $2, $3, $4, 0, $4)
            ON CONFLICT (song_id, quality) DO UPDATE SET
                source_url = excluded.source_url,
                available_time = excluded.available_time,
                attempt_count = 0,
                dead_time = NULL,
                last_error = NULL,
                create_time = excluded.create_time
            WHERE song_transcode_queue.source_url <> excluded.source_url",
            song_id as SongId, quality, source_url, now
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    pub async fn delete<'e>(executor: impl PgExecutor<'e>, song_id: SongId, quality: &str) -> sqlx::Result<bool> {
        sqlx::query!(
            "DELETE FROM song_transcode_queue WHERE song_id = $1 AND quality = $2",
            song_id as SongId, quality
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    /// Takes the task of one of `qualities` that has been available the longest at `now`, counts an attempt
    /// and makes it unavailable until `until`, so that nobody else takes it meanwhile.
    pub async fn claim<'e>(
        executor: impl PgExecutor<'e>,
        qualities: &[&str],
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> sqlx::Result<Option<SongTranscodeTask>> {
        sqlx::query_as!(
            SongTranscodeTask,
            r#"UPDATE song_transcode_queue SET available_time = $2, attempt_count = attempt_count + 1
            WHERE (song_id, quality) = (
                SELECT song_id, quality FROM song_transcode_queue
                WHERE dead_time IS NULL AND available_time <= $1 AND quality = ANY($3)
                ORDER BY available_time, song_id
                LIMIT 1
                FOR UPDATE SKIP LOCKED
            )
            RETURNING
                song_id as "song_id: _",
                quality,
                source_url,
                available_time,
                attempt_count,
                dead_time,
                last_error,
                create_time"#,
            now, until, qualities as &[&str]
        ).fetch_optional(executor).await
    }

    /// Deletes a task as it was claimed. Returns false if it is gone, has been claimed again or has got
    /// another source since.
    pub async fn delete_claimed<'e>(executor: impl PgExecutor<'e>, task: &SongTranscodeTask) -> sqlx::Result<bool> {
        sqlx::query!(
            "DELETE FROM song_transcode_queue
            WHERE song_id = $1 AND quality = $2 AND source_url = $3 AND attempt_count = $4 AND dead_time IS NULL",
            task.song_id as SongId, task.quality, task.source_url, task.attempt_count
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    /// Writes `available_time`, `dead_time` and `last_error` of a task as it was claimed. Returns false like
    /// [Self::delete_claimed].
    pub async fn update_claimed<'e>(executor: impl PgExecutor<'e>, task: &SongTranscodeTask) -> sqlx::Result<bool> {
        sqlx::query!(
            "UPDATE song_transcode_queue SET available_time = $5, dead_time = $6, last_error = $7
            WHERE song_id = $1 AND quality = $2 AND source_url = $3 AND attempt_count = $4 AND dead_time IS NULL",
            task.song_id as SongId,
            task.quality,
            task.source_url,
            task.attempt_count,
            task.available_time,
            task.dead_time,
            task.last_error
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    pub async fn list<'e>(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<SongTranscodeTask>> {
        sqlx::query_as!(
            SongTranscodeTask,
            r#"SELECT
                song_id as "song_id: _",
                quality,
                source_url,
                available_time,
                attempt_count,
                dead_time,
                last_error,
                create_time
            FROM song_transcode_queue
            ORDER BY song_id, quality"#
        ).fetch_all(executor).await
    }
}
