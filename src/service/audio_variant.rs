//! Other encodings of the songs' audio, for players that can't open the uploaded file or shouldn't
//! download all of it. VRChat plays MP3 but not FLAC, for example.
//!
//! `songs.file_url` is the system of record and never changes here. Which songs need which quality is
//! decided by [AudioQuality::is_needed_for]. What is to be made is put into `song_transcode_queue` in the
//! transaction that sets a song's audio ([sync_song_tx]). [start_worker] makes the files in the background,
//! one at a time per server, and replaces the task by a row in `song_audio_variants`, which means that the
//! file exists. A file may be made twice, only one counts.
//!
//! Transactions lock the song first, then its tasks, then its variants.
//!
//! To add a quality, add it to [AudioQuality] and, once no server without it is left, run
//! `mig_261230_backfill_song_audio_variants` for the songs that are already there.
//!
//! @since 261230

use crate::audio::transcode;
use crate::db::song::{Song, SongDao, SongId};
use crate::db::song_audio_variant::{SongAudioVariant, SongAudioVariantDao};
use crate::db::song_transcode_queue::{SongTranscodeQueueDao, SongTranscodeTask};
use crate::db::CrudDao;
use crate::file_hosting::FileHost;
use crate::service::song;
use crate::web::state::AppState;
use anyhow::{ensure, Context};
use chrono::{DateTime, Duration, Utc};
use metrics::counter;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use std::collections::HashMap;
use strum::{EnumIter, IntoEnumIterator};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

/// Checks for work this often, besides being woken by [wake_worker].
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);
/// After a crash, the song a server was working on is taken up again after this long.
const CLAIM_MINUTES: i64 = 15;
/// Limit for the download, the transcoding and the upload of one song together; less than a claim lasts.
const MAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// Gives up after this many attempts.
const MAX_ATTEMPTS: i32 = 5;

static WORKER_WAKE: Notify = Notify::const_new();

/// A quality besides the uploaded file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, EnumIter)]
pub enum AudioQuality {
    /// 320 kbit/s MP3 of a file that isn't an MP3. An MP3 has none: encoding it again only makes it worse.
    High,
}

impl AudioQuality {
    /// Stored and sent to clients.
    pub const fn as_str(self) -> &'static str {
        match self {
            AudioQuality::High => "high",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::iter().find(|x| x.as_str() == s)
    }

    pub const fn bitrate_kbps(self) -> i32 {
        match self {
            AudioQuality::High => 320,
        }
    }

    pub fn is_needed_for(self, file_url: &str) -> bool {
        match self {
            AudioQuality::High => !file_url.is_empty() && !is_mp3(file_url),
        }
    }
}

fn is_mp3(url: &str) -> bool {
    url.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("mp3"))
}

/// The same audio as `audio_url` of the song in another quality.
/// @since 261230
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AudioVariant {
    /// `high`: 320 kbit/s MP3. Other values may be added.
    pub quality: String,
    pub url: String,
    pub bitrate_kbps: i32,
    pub size_bytes: i64,
}

/// The variant for clients, if it is made from the song's current audio.
fn to_current(row: SongAudioVariant, song_file_url: &str) -> Option<AudioVariant> {
    if row.source_url != song_file_url {
        return None;
    }
    let quality = AudioQuality::parse(&row.quality)?;
    Some(AudioVariant {
        quality: row.quality,
        url: row.file_url,
        bitrate_kbps: quality.bitrate_kbps(),
        size_bytes: row.size_bytes,
    })
}

/// The variants of the current audio of `songs`. Songs without any are missing.
pub async fn list_current(pool: &PgPool, songs: &[Song]) -> sqlx::Result<HashMap<SongId, Vec<AudioVariant>>> {
    let sources: HashMap<SongId, &str> = songs.iter().map(|x| (x.id, x.file_url.as_str())).collect();
    let ids: Vec<SongId> = sources.keys().copied().collect();
    let mut result: HashMap<SongId, Vec<AudioVariant>> = HashMap::new();
    for row in SongAudioVariantDao::list_by_song_ids(pool, &ids).await? {
        let song_id = row.song_id;
        if let Some(variant) = sources.get(&song_id).and_then(|source| to_current(row, source)) {
            result.entry(song_id).or_default().push(variant);
        }
    }
    Ok(result)
}

/// Queues what is missing for a song's audio and drops what was made from an older one. Must be called in
/// every transaction that sets `songs.file_url`, with the song locked; call [wake_worker] after committing.
/// Returns how many tasks were added.
pub async fn sync_song_tx(
    tx: &mut Transaction<'_, Postgres>,
    song_id: SongId,
    file_url: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<usize> {
    let variants = SongAudioVariantDao::list_by_song_ids(&mut **tx, &[song_id]).await?;
    let mut added = 0;
    for quality in AudioQuality::iter() {
        let name = quality.as_str();
        let is_current = variants.iter().any(|x| x.quality == name && x.source_url == file_url);
        if quality.is_needed_for(file_url) && !is_current {
            added += SongTranscodeQueueDao::upsert(&mut **tx, song_id, name, file_url, now).await? as usize;
        } else {
            SongTranscodeQueueDao::delete(&mut **tx, song_id, name).await?;
        }
        if !is_current {
            SongAudioVariantDao::delete(&mut **tx, song_id, name).await?;
        }
    }
    Ok(added)
}

/// Lets the worker start on newly committed songs now instead of at the next poll.
pub fn wake_worker() {
    WORKER_WAKE.notify_one();
}

pub fn start_worker(state: AppState, cancel_token: CancellationToken) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => break,
                _ = WORKER_WAKE.notified() => {}
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
            while !cancel_token.is_cancelled() {
                match process_next(&state.sql_pool, state.file_host.as_ref()).await {
                    // The VRChat catalog takes the song up by itself within minutes. Lists that were
                    // cached before, like the weekly hot songs, follow within an hour.
                    Ok(Some(done)) if done.is_ready => {
                        song::clear_detail_cache(state.redis_conn.clone(), done.song_id, &done.display_id).await;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        error!("Failed to process an audio variant: {e:?}");
                        break;
                    }
                }
            }
        }
    });
}

/// How long to wait after the `attempt`th failed attempt.
fn retry_delay(attempt: i32) -> Duration {
    match attempt {
        1 => Duration::minutes(1),
        2 => Duration::minutes(10),
        _ => Duration::hours(2),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Processed {
    pub song_id: SongId,
    /// Empty if the song no longer exists.
    pub display_id: String,
    pub is_ready: bool,
    /// Why it isn't ready.
    pub error: Option<String>,
}

/// Works on the task that has waited the longest. Returns `None` if there is nothing to do. Any number of
/// servers may call it at the same time.
pub async fn process_next(pool: &PgPool, file_host: &dyn FileHost) -> anyhow::Result<Option<Processed>> {
    let now = Utc::now();
    // Only qualities this version knows: a newer server may have queued others
    let qualities: Vec<&str> = AudioQuality::iter().map(AudioQuality::as_str).collect();
    let claimed_until = now + Duration::minutes(CLAIM_MINUTES);
    let Some(task) = SongTranscodeQueueDao::claim(pool, &qualities, now, claimed_until).await? else {
        return Ok(None);
    };
    let Some(song) = SongDao::get_by_id(pool, task.song_id).await? else {
        // Trying again won't help
        SongTranscodeQueueDao::delete_claimed(pool, &task).await?;
        return Ok(Some(Processed {
            song_id: task.song_id,
            display_id: String::new(),
            is_ready: false,
            error: Some("The song no longer exists".to_string()),
        }));
    };
    // Counted when claimed, so a file that brings the server down doesn't do so forever
    let made = if task.attempt_count > MAX_ATTEMPTS {
        Err(anyhow::anyhow!(task.last_error.clone().unwrap_or_else(|| "Never finished".to_string())))
    } else {
        tokio::time::timeout(MAKE_TIMEOUT, make_file(&song, file_host, &task)).await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Timed out")))
    };
    counter!("song_transcodes_total", "result" => if made.is_ok() { "ok" } else { "error" }).increment(1);

    let mut processed = Processed {
        song_id: task.song_id,
        display_id: song.display_id,
        is_ready: false,
        error: None,
    };
    match made {
        Ok(variant) => {
            processed.is_ready = finish(pool, &task, &variant).await?;
            if !processed.is_ready {
                // The song got other audio meanwhile, or this took too long: nobody will ever know this file
                if let Some(key) = file_host.key_from_public_url(&variant.file_url)
                    && let Err(e) = file_host.delete(&key).await
                {
                    warn!(key, "Failed to delete an unused audio variant: {e:?}");
                }
            }
        }
        Err(e) => processed.error = Some(record_failure(pool, task, e).await?),
    }
    Ok(Some(processed))
}

/// Replaces the task by the finished variant. Returns false, and changes nothing, if the task is no longer
/// the one that was claimed.
async fn finish(pool: &PgPool, task: &SongTranscodeTask, variant: &SongAudioVariant) -> sqlx::Result<bool> {
    let mut tx = pool.begin().await?;
    // In the same order as an approval, which has the song locked when it changes the queue
    if SongDao::get_by_id_for_update(&mut *tx, task.song_id).await?.is_none()
        || !SongTranscodeQueueDao::delete_claimed(&mut *tx, task).await?
    {
        return Ok(false);
    }
    SongAudioVariantDao::upsert(&mut *tx, variant).await?;
    tx.commit().await?;
    Ok(true)
}

/// Returns the message.
async fn record_failure(pool: &PgPool, mut task: SongTranscodeTask, error: anyhow::Error) -> sqlx::Result<String> {
    let now = Utc::now();
    let error = format!("{error:#}");
    if task.attempt_count >= MAX_ATTEMPTS {
        error!(song_id = task.song_id.0, quality = task.quality, "Gave up on an audio variant: {error}");
        task.dead_time = Some(now);
    } else {
        warn!(song_id = task.song_id.0, quality = task.quality, attempt = task.attempt_count, "Failed to make an audio variant: {error}");
        task.available_time = now + retry_delay(task.attempt_count);
    }
    task.last_error = Some(error.clone());
    SongTranscodeQueueDao::update_claimed(pool, &task).await?;
    Ok(error)
}

async fn make_file(
    song: &Song,
    file_host: &dyn FileHost,
    task: &SongTranscodeTask,
) -> anyhow::Result<SongAudioVariant> {
    let quality = AudioQuality::parse(&task.quality).with_context(|| format!("Unknown quality {}", task.quality))?;
    ensure!(song.file_url == task.source_url, "The song has other audio by now");
    let key = file_host.key_from_public_url(&task.source_url)
        .with_context(|| format!("Not one of our files: {}", task.source_url))?;
    let source = file_host.download(&key).await?;

    let mp3 = tokio::task::spawn_blocking(move || match quality {
        AudioQuality::High => transcode::to_mp3_320(source),
    }).await??;
    let secs = mp3.len() as f64 * 8.0 / (quality.bitrate_kbps() as f64 * 1000.0);
    ensure!(
        (secs - song.duration_seconds as f64).abs() <= 3.0,
        "The result has {secs:.1} s, the song {} s", song.duration_seconds
    );

    // As hard to guess as the original: songs may be private or hidden
    let size_bytes = mp3.len() as i64;
    let uploaded = file_host.upload(mp3, &format!("songs/{}.mp3", Uuid::new_v4())).await?;
    info!(song_id = task.song_id.0, quality = task.quality, size_bytes, "Made an audio variant");
    Ok(SongAudioVariant {
        song_id: task.song_id,
        quality: task.quality.clone(),
        source_url: task.source_url.clone(),
        file_url: uploaded.public_url,
        size_bytes,
        create_time: Utc::now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_only_files_that_are_no_mp3_need_high() {
        for (url, needed) in [
            ("https://storage.hachimi.world/songs/a.flac", true),
            ("https://storage.hachimi.world/songs/a.aac", true),
            ("https://storage.hachimi.world/songs/a.mp3", false),
            ("https://storage.hachimi.world/songs/a.MP3", false),
            ("", false),
        ] {
            assert_eq!(AudioQuality::High.is_needed_for(url), needed, "{url}");
        }
    }

    fn row(quality: &str, source: &str) -> SongAudioVariant {
        SongAudioVariant {
            song_id: SongId(1),
            quality: quality.into(),
            source_url: source.into(),
            file_url: "b.mp3".into(),
            size_bytes: 42,
            create_time: Utc::now(),
        }
    }

    #[test]
    fn test_only_variants_of_the_current_audio_are_used() {
        let variant = to_current(row("high", "a.flac"), "a.flac").unwrap();
        assert_eq!(variant, AudioVariant { quality: "high".into(), url: "b.mp3".into(), bitrate_kbps: 320, size_bytes: 42 });
        assert_eq!(to_current(row("high", "old.flac"), "a.flac"), None);
        // Written by a newer server
        assert_eq!(to_current(row("lossless", "a.flac"), "a.flac"), None);
    }
}
