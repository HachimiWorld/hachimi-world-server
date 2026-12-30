use crate::db::song::SongId;
use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

macro_rules! query_song_audio_variants {
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongAudioVariant, r#"
            SELECT
                song_id as "song_id: _",
                quality,
                source_url,
                file_url,
                size_bytes,
                create_time
            FROM song_audio_variants
            "# + $extra,
            $($arg),*
        )
    };
}

/// A finished file with another encoding of a song's audio.
/// @since 261230
#[derive(Debug, Clone, PartialEq)]
pub struct SongAudioVariant {
    pub song_id: SongId,
    pub quality: String,
    /// The `file_url` of the song it was made from.
    pub source_url: String,
    pub file_url: String,
    pub size_bytes: i64,
    pub create_time: DateTime<Utc>,
}

pub struct SongAudioVariantDao;

impl SongAudioVariantDao {
    /// Inserts the variant or replaces the one of the same song and quality.
    pub async fn upsert<'e>(executor: impl PgExecutor<'e>, value: &SongAudioVariant) -> sqlx::Result<()> {
        sqlx::query!(
            "INSERT INTO song_audio_variants(song_id, quality, source_url, file_url, size_bytes, create_time)
            VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (song_id, quality) DO UPDATE SET
                source_url = excluded.source_url,
                file_url = excluded.file_url,
                size_bytes = excluded.size_bytes,
                create_time = excluded.create_time",
            value.song_id as SongId,
            value.quality,
            value.source_url,
            value.file_url,
            value.size_bytes,
            value.create_time
        ).execute(executor).await?;
        Ok(())
    }

    pub async fn delete<'e>(executor: impl PgExecutor<'e>, song_id: SongId, quality: &str) -> sqlx::Result<bool> {
        sqlx::query!(
            "DELETE FROM song_audio_variants WHERE song_id = $1 AND quality = $2",
            song_id as SongId, quality
        ).execute(executor).await.map(|x| x.rows_affected() > 0)
    }

    pub async fn list_by_song_ids<'e>(executor: impl PgExecutor<'e>, song_ids: &[SongId]) -> sqlx::Result<Vec<SongAudioVariant>> {
        if song_ids.is_empty() { return Ok(vec![]) }
        query_song_audio_variants!("WHERE song_id = ANY($1) ORDER BY song_id, quality", song_ids as &[SongId])
            .fetch_all(executor).await
    }

    pub async fn list<'e>(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<SongAudioVariant>> {
        query_song_audio_variants!("ORDER BY song_id, quality").fetch_all(executor).await
    }
}
