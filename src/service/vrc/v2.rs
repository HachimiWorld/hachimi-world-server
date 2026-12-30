//! Second generation of the VRChat gateway (`/vrc/v2/*`): songs are addressed by their id.
//!
//! The first generation addresses numbered slots whose songs change, because a VRChat world can only
//! open URLs that were written into it when it was built. Slots are shared by every room, so a late
//! joiner could open a slot that holds another song by then. Song ids are small and consecutive, so a
//! world simply contains the URLs of ids `1..=N`, and an id always means the same song:
//!
//! - `/vrc/v2/catalog`: every playable song plus the order of the hot and recent lists, one download
//!   per visitor. Walls, shuffling, history and search are the world's own business.
//! - `/vrc/v2/audio?id=`: `302` to the song's file.
//! - `{storage}/vrc/v2/cover/{id}.jpg`: a copy of the song's JPEG cover. `VRCImageDownloader` does not
//!   follow redirects, so covers have to exist under fixed names.
//! - `{storage}/vrc/v2/cover-atlas/{index}.jpg`: 256 covers on one picture, see [cover_atlas].
//!
//! Songs marked as explicit are in the catalog and playable like any other. It also lists their ids, for
//! worlds that treat them differently.
//!
//! These URLs are part of published worlds and must keep working unchanged.
//!
//! The `songs` table is the system of record. The catalog, the record of covers and the covers are
//! derived from it: once the Redis keys `vrc:v2:*` are deleted, the next refresh writes all of them again.
//!
//! @since 261227

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::stream::{self, StreamExt};
use redis::{AsyncCommands, ExistenceCheck, SetExpiry, SetOptions};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::db::CrudDao;
use crate::db::song::{Song, SongDao, SongId};
use crate::service::song::{self, PublicSongDetail};
use crate::service::vrc::{
    VrcChannel, VrcError, channel, compute_cover_rev, cover, cover_atlas, is_playable_file,
    song_to_stored_slot, with_vrc_files,
};
use crate::web::state::AppState;

const CATALOG_KEY: &str = "vrc:v2:catalog";
const CATALOG_REFRESH_KEY: &str = "vrc:v2:catalog:refresh";
const CATALOG_BUILD_LOCK: &str = "vrc:v2:catalog:build";
/// Hash `song id -> cover_rev` of the covers under `vrc/v2/cover/`. An empty rev means that there may
/// be an object nobody has confirmed: it is written before every copy, so no object goes untracked.
const COVER_REVS_KEY: &str = "vrc:v2:cover_revs";

const CATALOG_TTL_SECS: i64 = 24 * 3600;
/// Songs in the hot and in the recent list. A wall shows 20; the rest leaves room for other worlds.
const LIST_LEN: usize = 50;

const COVER_CACHE_CONTROL: &str = "public, max-age=300";
const COVER_CONCURRENCY: usize = 8;
const COVER_BATCH: usize = 64;
/// One refresh works on covers for at most this long. What is missing is done by the next one.
const COVER_BUDGET: Duration = Duration::from_secs(90);
const COVER_DELETE_TIMEOUT: Duration = Duration::from_secs(5);
/// Well beyond a refresh with a full cover budget, so that only one runs at a time. A successful
/// refresh gives its claim back; after a failed one this is the pause before the next attempt.
const REFRESH_CLAIM_SECS: u64 = 300;

/// Names of the values in [CatalogSong], in order. New values may only be added at the end.
/// `replay_gain` may be null, `release_time` is in unix seconds, `tags` is a list of names.
const CATALOG_FIELDS: [&str; 10] = [
    "display_id",
    "title",
    "artist",
    "origin_title",
    "duration_secs",
    "replay_gain",
    "cover_rev",
    "play_count",
    "release_time",
    "tags",
];

/// One song as a bare list. Field names would double the size of a catalog of thousands.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct CatalogSong(
    String,
    String,
    String,
    String,
    i32,
    Option<f32>,
    String,
    i64,
    i64,
    Vec<String>,
);

#[derive(Debug, Serialize)]
struct Catalog {
    /// Unix seconds.
    updated_at: i64,
    fields: [&'static str; 10],
    /// Keyed by song id, so that a world reads one song without walking through all of them.
    songs: BTreeMap<i64, CatalogSong>,
    hot: Vec<SongId>,
    recent: Vec<SongId>,
    /// Those of `songs` that are marked as explicit. `hot` and `recent` leave them out.
    explicit: Vec<SongId>,
    /// The rev of every cover atlas, by atlas number. Empty while there is none.
    cover_atlas_revs: Vec<String>,
}

pub fn cover_key(id: SongId) -> String {
    format!("vrc/v2/cover/{}.jpg", id.0)
}

/// The catalog as JSON. A stored one is always served at once; if it is older than
/// `v2_catalog_refresh_secs`, one caller also starts building the next one in the background.
pub async fn get_catalog(state: &AppState) -> Result<String, VrcError> {
    if let Some((built_at, body)) = read_catalog(state).await? {
        if is_due(state, built_at) {
            spawn_refresh(state).await;
        }
        return Ok(body);
    }
    // Nothing stored yet: one caller builds it, without making anybody wait for hundreds of covers.
    let _guard = state
        .red_lock
        .lock_with_timeout(CATALOG_BUILD_LOCK, Duration::from_secs(10))
        .await
        .map_err(VrcError::Internal)?;
    if let Some((_, body)) = read_catalog(state).await? {
        return Ok(body);
    }
    if _guard.is_none() {
        return Err(VrcError::LockBusy);
    }
    let body = build_and_store(state, &list_playable_songs(state).await?).await?;
    spawn_refresh(state).await;
    Ok(body)
}

/// Keeps the catalog and the covers current when nobody asks: without visitors, the cover of a song
/// that has been hidden would otherwise stay public.
pub fn start_refresh_job(state: AppState, cancel_token: CancellationToken) {
    let every = Duration::from_secs(state.vrc.cfg.v2_catalog_refresh_secs.max(60) as u64);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => return,
                _ = tokio::time::sleep(every) => {}
            }
            match read_catalog(&state).await {
                Ok(Some((built_at, _))) if !is_due(&state, built_at) => {}
                Ok(_) => spawn_refresh(&state).await,
                Err(err) => warn!(error = ?err, "Failed to read the VRC v2 catalog"),
            }
        }
    });
}

fn is_due(state: &AppState, built_at: i64) -> bool {
    Utc::now().timestamp() - built_at >= state.vrc.cfg.v2_catalog_refresh_secs
}

/// The file of a song that may be played in VRChat right now. Asks the database on purpose: a song
/// that has just been hidden must not be played from a cache.
pub async fn resolve_audio(state: &AppState, id: SongId) -> Result<String, VrcError> {
    if id.0 <= 0 {
        return Err(VrcError::SongNotFound);
    }
    let song = song::get_public_by_id(&state.sql_pool, id)
        .await
        .map_err(anyhow::Error::from)?;
    with_vrc_files(&state.sql_pool, song.into_iter().collect())
        .await
        .map_err(anyhow::Error::from)?
        .pop()
        .filter(|s| is_playable(s, state.vrc.cfg.mp3_only))
        .map(|s| s.file_url)
        .ok_or(VrcError::SongNotFound)
}

/// `song` comes from [with_vrc_files].
fn is_playable(song: &Song, mp3_only: bool) -> bool {
    song.is_public() && is_playable_file(&song.file_url, mp3_only)
}

async fn read_catalog(state: &AppState) -> Result<Option<(i64, String)>, VrcError> {
    let mut redis = state.redis_conn.clone();
    let (built_at, body): (Option<i64>, Option<String>) = redis
        .hmget(CATALOG_KEY, &["built_at", "body"])
        .await
        .map_err(anyhow::Error::from)?;
    Ok(built_at.zip(body))
}

/// Starts a refresh unless one is running or has just failed on any instance. Only logs problems:
/// they must not keep a caller from the catalog that is already there.
pub(crate) async fn spawn_refresh(state: &AppState) {
    let mut redis = state.redis_conn.clone();
    let opts = SetOptions::default()
        .conditional_set(ExistenceCheck::NX)
        .with_expiration(SetExpiry::EX(REFRESH_CLAIM_SECS));
    let claimed: Option<String> = match redis.set_options(CATALOG_REFRESH_KEY, 1, opts).await {
        Ok(claimed) => claimed,
        Err(err) => {
            warn!(error = ?err, "Failed to claim the VRC v2 catalog refresh");
            return;
        }
    };
    if claimed.is_some() {
        let state = state.clone();
        tokio::spawn(async move {
            match refresh(&state).await {
                Ok(()) => {
                    let _: Result<(), _> = redis.del(CATALOG_REFRESH_KEY).await;
                }
                Err(err) => {
                    warn!(error = ?err, "VRC v2 catalog refresh failed; the stored one stays");
                }
            }
        });
    }
}

async fn refresh(state: &AppState) -> Result<(), VrcError> {
    let rows = SongDao::list(&state.sql_pool)
        .await
        .map_err(anyhow::Error::from)?;
    let rows = with_vrc_files(&state.sql_pool, rows)
        .await
        .map_err(anyhow::Error::from)?;
    sync_covers(state, &rows).await?;
    let last_id = rows.iter().map(|s| s.id.0).max().unwrap_or(0);
    let mp3_only = state.vrc.cfg.mp3_only;
    let playable: Vec<Song> = rows.into_iter().filter(|s| is_playable(s, mp3_only)).collect();
    let covers = published_covers(&playable, &read_cover_revs(state).await?);
    if let Err(err) = cover_atlas::sync_atlases(state, last_id, &covers).await {
        warn!("Failed to update the VRC v2 cover atlases: {err:?}");
    }
    build_and_store(state, &playable).await?;
    Ok(())
}

/// Straight from the database, not from cached details: this also decides which covers are deleted.
async fn list_playable_songs(state: &AppState) -> Result<Vec<Song>, VrcError> {
    let rows = song::list_all_public(&state.sql_pool)
        .await
        .map_err(anyhow::Error::from)?;
    let mut rows = with_vrc_files(&state.sql_pool, rows)
        .await
        .map_err(anyhow::Error::from)?;
    rows.retain(|s| is_playable(s, state.vrc.cfg.mp3_only));
    Ok(rows)
}

async fn read_cover_revs(state: &AppState) -> Result<HashMap<i64, String>, VrcError> {
    let mut redis = state.redis_conn.clone();
    Ok(redis
        .hgetall(COVER_REVS_KEY)
        .await
        .map_err(anyhow::Error::from)?)
}

/// The revs of the covers that are up to date, by song id.
fn published_covers(playable: &[Song], published: &HashMap<i64, String>) -> BTreeMap<i64, String> {
    playable
        .iter()
        .map(|s| (s.id.0, compute_cover_rev(&s.cover_art_url)))
        .filter(|(id, rev)| !rev.is_empty() && published.get(id) == Some(rev))
        .collect()
}

async fn build_and_store(state: &AppState, playable: &[Song]) -> Result<String, VrcError> {
    let ids: Vec<SongId> = playable.iter().map(|s| s.id).collect();
    let songs = song::get_public_detail_with_cache(state.redis_conn.clone(), &state.sql_pool, &ids)
        .await
        .map_err(VrcError::Internal)?;
    if songs.is_empty() {
        return Err(VrcError::EmptyCatalog);
    }
    let hot = channel::select_songs(state, VrcChannel::Hot, LIST_LEN).await?;
    let recent = channel::select_songs(state, VrcChannel::Recent, LIST_LEN).await?;
    let revs = read_cover_revs(state).await?;
    let cover_atlas_revs = cover_atlas::list_revs(state).await.map_err(VrcError::Internal)?;
    let now = Utc::now();

    // From the database: the cached details may be older
    let mut explicit: Vec<SongId> = playable
        .iter()
        .filter(|s| s.explicit == Some(true) && songs.contains_key(&s.id))
        .map(|s| s.id)
        .collect();
    explicit.sort_by_key(|id| id.0);
    let listed = |list: Vec<PublicSongDetail>| -> Vec<SongId> {
        list.into_iter()
            .map(|s| s.id)
            .filter(|id| songs.contains_key(id) && !explicit.contains(id))
            .collect()
    };
    let catalog = Catalog {
        updated_at: now.timestamp(),
        fields: CATALOG_FIELDS,
        hot: listed(hot),
        recent: listed(recent),
        songs: songs
            .iter()
            .map(|(id, s)| (id.0, to_catalog_song(s, revs.get(&id.0))))
            .collect(),
        cover_atlas_revs,
        explicit,
    };
    let body = serde_json::to_string(&catalog).map_err(anyhow::Error::from)?;

    let mut redis = state.redis_conn.clone();
    let stored: Result<(), _> = redis::pipe()
        .atomic()
        .hset(CATALOG_KEY, "built_at", now.timestamp())
        .hset(CATALOG_KEY, "body", &body)
        .expire(CATALOG_KEY, CATALOG_TTL_SECS)
        .query_async(&mut redis)
        .await;
    if let Err(err) = stored {
        warn!(error = ?err, "Failed to store the VRC v2 catalog");
    }
    Ok(body)
}

/// `cover_rev` is empty until the cover exists, so that worlds show their placeholder instead of
/// asking for a missing or an outdated picture.
fn to_catalog_song(song: &PublicSongDetail, published_rev: Option<&String>) -> CatalogSong {
    let s = song_to_stored_slot(song, 0, None, 0);
    let cover_rev = if published_rev == Some(&s.cover_rev) {
        s.cover_rev
    } else {
        String::new()
    };
    CatalogSong(
        s.display_id,
        s.title,
        s.artist,
        s.origin_title,
        s.duration_secs,
        s.replay_gain,
        cover_rev,
        s.play_count,
        song.release_time.timestamp(),
        s.tags,
    )
}

/// What has to happen under `vrc/v2/cover/`: covers to copy as `(id, url, rev)` and ids to delete.
fn plan_covers(
    rows: &[Song],
    mp3_only: bool,
    published: &HashMap<i64, String>,
) -> (Vec<(SongId, String, String)>, Vec<SongId>) {
    let mut wanted = HashSet::new();
    let mut copy = Vec::new();
    for song in rows.iter().filter(|s| is_playable(s, mp3_only)) {
        let rev = compute_cover_rev(&song.cover_art_url);
        if rev.is_empty() {
            continue;
        }
        wanted.insert(song.id.0);
        if published.get(&song.id.0) != Some(&rev) {
            copy.push((song.id, song.cover_art_url.clone(), rev));
        }
    }
    // Newest first: those are the ones on the wall of recent songs.
    copy.sort_by_key(|(id, _, _)| std::cmp::Reverse(id.0));
    let drop = published
        .keys()
        .filter(|id| !wanted.contains(id))
        .map(|id| SongId(*id))
        .collect();
    (copy, drop)
}

/// Copies new and changed covers and removes those of songs that are no longer public: their names
/// can be guessed, unlike the names of the originals. Song ids are only unique within one database, so
/// servers with different databases must not share a bucket.
async fn sync_covers(state: &AppState, rows: &[Song]) -> Result<(), VrcError> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut redis = state.redis_conn.clone();
    let host = state.file_host.as_ref();
    let mut published = read_cover_revs(state).await?;
    if published.is_empty() {
        // Never run before, or Redis has been wiped: any song may have a cover out there.
        published = rows.iter().map(|s| (s.id.0, String::new())).collect();
        let _: () = redis
            .hset_multiple(COVER_REVS_KEY, &published.iter().collect::<Vec<_>>())
            .await
            .map_err(anyhow::Error::from)?;
    }
    let (copy, drop) = plan_covers(rows, state.vrc.cfg.mp3_only, &published);
    let start = Instant::now();

    for batch in drop.chunks(COVER_BATCH) {
        if start.elapsed() > COVER_BUDGET {
            return Ok(());
        }
        let gone: Vec<i64> = stream::iter(batch.to_vec())
            .map(|id| async move {
                let key = cover_key(id);
                match tokio::time::timeout(COVER_DELETE_TIMEOUT, host.delete(&key)).await {
                    Ok(Ok(())) => Some(id.0),
                    Ok(Err(err)) => {
                        warn!(error = ?err, song_id = %id, "Failed to delete a VRC v2 cover");
                        None
                    }
                    Err(_) => {
                        warn!(song_id = %id, "Timed out deleting a VRC v2 cover");
                        None
                    }
                }
            })
            .buffer_unordered(COVER_CONCURRENCY)
            .filter_map(|id| async move { id })
            .collect()
            .await;
        if !gone.is_empty() {
            let _: () = redis
                .hdel(COVER_REVS_KEY, gone)
                .await
                .map_err(anyhow::Error::from)?;
        }
    }

    let total = copy.len();
    let mut done = 0;
    for batch in copy.chunks(COVER_BATCH) {
        if start.elapsed() > COVER_BUDGET {
            break;
        }
        let _: () = redis
            .hset_multiple(
                COVER_REVS_KEY,
                &batch
                    .iter()
                    .map(|(id, _, _)| (id.0, ""))
                    .collect::<Vec<_>>(),
            )
            .await
            .map_err(anyhow::Error::from)?;
        let copied: Vec<(i64, String)> = stream::iter(batch.to_vec())
            .map(|(id, url, rev)| async move {
                let status =
                    cover::copy_cover(host, "all", "v2", &url, &cover_key(id), COVER_CACHE_CONTROL)
                        .await;
                (status == cover::CoverCopyStatus::Copied).then_some((id.0, rev))
            })
            .buffer_unordered(COVER_CONCURRENCY)
            .filter_map(|x| async move { x })
            .collect()
            .await;
        if !copied.is_empty() {
            done += copied.len();
            let _: () = redis
                .hset_multiple(COVER_REVS_KEY, &copied)
                .await
                .map_err(anyhow::Error::from)?;
        }
    }
    if total > 0 {
        info!(total, done, "Copied VRC v2 covers");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::user::UserId;
    use crate::web::routes::song::TagItem;

    fn song(id: i64, cover: &str) -> PublicSongDetail {
        PublicSongDetail {
            id: SongId(id),
            display_id: format!("JM-TEST-{id:03}"),
            title: format!("Song {id}"),
            subtitle: String::new(),
            description: String::new(),
            tags: vec![TagItem { id: 1, name: "Classical".to_string(), description: None }],
            duration_seconds: 120,
            lyrics: String::new(),
            audio_url: format!("https://storage.hachimi.world/songs/{id}.mp3"),
            cover_url: cover.to_string(),
            production_crew: vec![],
            creation_type: 1,
            origin_infos: vec![],
            uploader_uid: UserId(1),
            uploader_name: "Artist".to_string(),
            play_count: 7,
            like_count: 0,
            external_links: vec![],
            create_time: Utc::now(),
            release_time: Utc::now(),
            gain: Some(-7.85),
            explicit: None,
            is_private: false,
            is_hidden: false,
            audio_variants: vec![],
        }
    }

    #[test]
    fn a_catalog_song_is_a_bare_list_in_the_order_of_its_fields() {
        let s = song(3, "cover-a");
        let rev = compute_cover_rev("cover-a");
        let json = serde_json::to_value(to_catalog_song(&s, Some(&rev))).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                "JM-TEST-003", "Song 3", "Artist", "", 120, -7.85f32, rev, 7,
                s.release_time.timestamp(), ["Classical"]
            ])
        );
        assert_eq!(json.as_array().unwrap().len(), CATALOG_FIELDS.len());
    }

    #[test]
    fn cover_rev_stays_empty_until_that_cover_is_published() {
        let s = song(3, "cover-b");
        let old = compute_cover_rev("cover-a");
        assert_eq!(to_catalog_song(&s, None).6, "");
        assert_eq!(to_catalog_song(&s, Some(&old)).6, "");
    }

    fn row(id: i64, cover: &str, is_hidden: bool) -> Song {
        Song {
            id: SongId(id),
            display_id: format!("JM-TEST-{id:03}"),
            title: String::new(),
            subtitle: String::new(),
            description: String::new(),
            artist: String::new(),
            file_url: format!("https://storage.hachimi.world/songs/{id}.mp3"),
            cover_art_url: cover.to_string(),
            lyrics: String::new(),
            duration_seconds: 120,
            uploader_uid: UserId(1),
            creation_type: 1,
            play_count: 0,
            like_count: 0,
            is_private: false,
            is_hidden,
            release_time: Utc::now(),
            create_time: Utc::now(),
            update_time: Utc::now(),
            explicit: None,
            gain: None,
        }
    }

    #[test]
    fn plans_new_and_changed_covers_and_drops_the_rest() {
        let rows = [
            row(1, "same", false),
            row(2, "changed", false),
            row(3, "new", false),
            row(4, "", false),
            row(5, "unconfirmed", false),
            row(9, "hidden", true),
        ];
        let published = HashMap::from([
            (1, compute_cover_rev("same")),
            (2, compute_cover_rev("before")),
            (4, compute_cover_rev("removed")),
            (5, String::new()),
            (9, compute_cover_rev("hidden")),
        ]);
        let (copy, mut drop) = plan_covers(&rows, true, &published);
        let ids: Vec<i64> = copy.iter().map(|(id, _, _)| id.0).collect();
        assert_eq!(ids, [5, 3, 2]);
        drop.sort_by_key(|id| id.0);
        assert_eq!(drop, [SongId(4), SongId(9)]);
    }
}
