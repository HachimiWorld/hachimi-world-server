//! Queues the audio variants of songs that were published before there were any, or before a quality was
//! added. See [crate::service::audio_variant].

use crate::db::song::{Song, SongDao, SongId};
use crate::db::song_audio_variant::SongAudioVariantDao;
use crate::db::song_transcode_queue::SongTranscodeQueueDao;
use crate::db::CrudDao;
use crate::service::audio_variant::{self, AudioQuality};
use chrono::Utc;
use sqlx::PgPool;
use std::collections::HashSet;
use strum::IntoEnumIterator;

/// Songs that need a variant of their current audio which neither exists nor is queued.
pub async fn list_missing(pool: &PgPool) -> sqlx::Result<Vec<Song>> {
    let variants = SongAudioVariantDao::list(pool).await?.into_iter().map(|x| (x.song_id, x.quality, x.source_url));
    let tasks = SongTranscodeQueueDao::list(pool).await?.into_iter().map(|x| (x.song_id, x.quality, x.source_url));
    let known: HashSet<(SongId, String, String)> = variants.chain(tasks).collect();
    let mut songs = SongDao::list(pool).await?;
    songs.retain(|song| AudioQuality::iter().any(|quality| {
        quality.is_needed_for(&song.file_url)
            && !known.contains(&(song.id, quality.as_str().to_string(), song.file_url.clone()))
    }));
    Ok(songs)
}

/// Queues the songs. Reads each one again under a lock, as its audio may be replaced at this moment.
/// Returns how many files are to be made.
pub async fn enqueue(pool: &PgPool, song_ids: &[SongId]) -> sqlx::Result<usize> {
    let mut queued = 0;
    for &id in song_ids {
        let mut tx = pool.begin().await?;
        if let Some(song) = SongDao::get_by_id_for_update(&mut *tx, id).await? {
            queued += audio_variant::sync_song_tx(&mut tx, id, &song.file_url, Utc::now()).await?;
        }
        tx.commit().await?;
    }
    Ok(queued)
}
