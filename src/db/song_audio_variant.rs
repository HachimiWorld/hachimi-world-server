use crate::db::song::SongId;
use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

macro_rules! query_song_audio_variants {
    ($prefix:literal, $extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongAudioVariant,
            $prefix + r#"
                song_id as "song_id: _",
                quality,
                source_url,
                file_url,
                size_bytes,
                available_time,
                attempt_count,
                dead_time,
                last_error,
                create_time,
                update_time
            "# + $extra,
            $($arg),*
        )
    };
}

/// Another encoding of a song's audio, and the job that makes it.
/// @since 261230
#[derive(Debug, Clone, PartialEq)]
pub struct SongAudioVariant {
    pub song_id: SongId,
    pub quality: String,
    /// The `file_url` of the song it is made from.
    pub source_url: String,
    /// `None` until the file exists.
    pub file_url: Option<String>,
    pub size_bytes: Option<i64>,
    pub available_time: DateTime<Utc>,
    pub attempt_count: i32,
    pub dead_time: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
}

pub struct SongAudioVariantDao;

impl SongAudioVariantDao {
    /// Inserts a pending row. An existing one is reset to pending if its source differs, else kept.
    /// Returns whether anything was written.
    pub async fn upsert_pending<'e>(
        executor: impl PgExecutor<'e>,
        song_id: SongId,
        quality: &str,
        source_url: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            "INSERT INTO song_audio_variants(song_id, quality, source_url, available_time, attempt_count, create_time, update_time)
            VALUES ($1, $2, $3, $4, 0, $4, $4)
            ON CONFLICT (song_id, quality) DO UPDATE SET
                source_url = excluded.source_url,
                file_url = NULL,
                size_bytes = NULL,
                available_time = excluded.available_time,
                attempt_count = 0,
                dead_time = NULL,
                last_error = NULL,
                update_time = excluded.update_time
            WHERE song_audio_variants.source_url <> excluded.source_url",
            song_id as SongId, quality, source_url, now
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    pub async fn delete<'e>(executor: impl PgExecutor<'e>, song_id: SongId, quality: &str) -> sqlx::Result<bool> {
        sqlx::query!(
            "DELETE FROM song_audio_variants WHERE song_id = $1 AND quality = $2",
            song_id as SongId, quality
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    /// Takes the pending row of one of `qualities` that has been available the longest at `now`, counts an attempt and makes it
    /// unavailable until `until`, so that nobody else takes it meanwhile.
    pub async fn claim_pending<'e>(
        executor: impl PgExecutor<'e>,
        qualities: &[&str],
        now: DateTime<Utc>,
        until: DateTime<Utc>,
    ) -> sqlx::Result<Option<SongAudioVariant>> {
        query_song_audio_variants!(
            "UPDATE song_audio_variants SET
                available_time = $2,
                attempt_count = attempt_count + 1,
                update_time = $1
            WHERE (song_id, quality) = (
                SELECT song_id, quality FROM song_audio_variants
                WHERE file_url IS NULL AND dead_time IS NULL AND available_time <= $1 AND quality = ANY($3)
                ORDER BY available_time, song_id
                LIMIT 1
                FOR UPDATE SKIP LOCKED
            )
            RETURNING", "",
            now, until, qualities as &[&str]
        ).fetch_optional(executor).await
    }

    /// Writes the outcome of the attempt `value` was claimed for. Does nothing if the row has been claimed
    /// again or has got another source since. Returns whether it was written.
    pub async fn update_outcome<'e>(executor: impl PgExecutor<'e>, value: &SongAudioVariant) -> sqlx::Result<bool> {
        sqlx::query!(
            "UPDATE song_audio_variants SET
                file_url = $4,
                size_bytes = $5,
                available_time = $6,
                dead_time = $7,
                last_error = $8,
                update_time = $9
            WHERE song_id = $1 AND quality = $2 AND source_url = $3 AND attempt_count = $10
                AND file_url IS NULL AND dead_time IS NULL",
            value.song_id as SongId,
            value.quality,
            value.source_url,
            value.file_url,
            value.size_bytes,
            value.available_time,
            value.dead_time,
            value.last_error,
            value.update_time,
            value.attempt_count
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    pub async fn list_by_song_ids<'e>(executor: impl PgExecutor<'e>, song_ids: &[SongId]) -> sqlx::Result<Vec<SongAudioVariant>> {
        if song_ids.is_empty() { return Ok(vec![]) }
        query_song_audio_variants!(
            "SELECT", "FROM song_audio_variants WHERE song_id = ANY($1) ORDER BY song_id, quality",
            song_ids as &[SongId]
        ).fetch_all(executor).await
    }

    pub async fn list<'e>(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<SongAudioVariant>> {
        query_song_audio_variants!("SELECT", "FROM song_audio_variants ORDER BY song_id, quality")
            .fetch_all(executor).await
    }
}
