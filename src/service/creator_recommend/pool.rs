//! Derived Read Model (DDIA) for creator discovery.
//!
//! Builds and caches a strategy-agnostic hourly snapshot of public creator facts from the
//! PostgreSQL System of Record (`songs`, `users`, `song_plays`, `song_likes`).
//!
//! Because this snapshot stores neutral facts (play/like counts, timestamps, follower counts)
//! rather than algorithm-specific scores or buckets, ranking strategies can be swapped or A/B
//! tested without changing or invalidating the cache schema.
//!
//! @since 261216

use crate::db::creator_recommend::{CreatorRecommendDao, PublicCreatorSongRow};
use crate::db::song::SongId;
use crate::db::user::UserId;
use crate::web::state::AppState;
use chrono::{DateTime, Utc};
use redis::aio::ConnectionManager;
use redis::AsyncTypedCommands;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::warn;

const SNAPSHOT_CACHE_KEY: &str = "creators:recommend:snapshot:v1";
const SNAPSHOT_LOCK_KEY: &str = "lock:creators:recommend:snapshot:v1";
const SNAPSHOT_TTL_SECS: u64 = 3600;
const SNAPSHOT_LOCK_TIMEOUT_SECS: u64 = 10;

/// Schema version embedded in the cached JSON; bump when changing fields incompatibly.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Upper bound on per-creator candidate songs kept in the derived snapshot so Redis memory stays
/// O(creators) even for prolific uploaders, while still giving strategies rich song facts.
const MAX_SNAPSHOT_SONGS_PER_CREATOR: usize = 12;

/// Neutral derived statistics for one public song belonging to a creator.
///
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreatorSongFacts {
    pub song_id: SongId,
    pub plays: i64,
    pub likes: i64,
    pub release_time: DateTime<Utc>,
    pub create_time: DateTime<Utc>,
}

/// Neutral derived facts for one eligible creator (>= 1 public, non-hidden song; not banned).
///
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreatorFacts {
    pub uid: UserId,
    pub public_song_count: i64,
    pub first_song_at: DateTime<Utc>,
    pub latest_song_at: DateTime<Utc>,
    pub follower_count: i64,
    pub has_avatar: bool,
    /// Neutral candidate songs (union of most-played, most-liked, and newest, capped at 12).
    pub songs: Vec<CreatorSongFacts>,
}

/// Strategy-agnostic derived read model cached in Redis (recomputable from PostgreSQL at any time).
///
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatorCatalogSnapshot {
    pub schema_version: u32,
    pub built_at: DateTime<Utc>,
    pub creators: Vec<CreatorFacts>,
}

/// Projects raw System-of-Record rows into a bounded, strategy-agnostic [CreatorCatalogSnapshot].
pub fn build_snapshot(
    rows: &[PublicCreatorSongRow],
    play_counts: &HashMap<SongId, i64>,
    like_counts: &HashMap<SongId, i64>,
    now: DateTime<Utc>,
) -> CreatorCatalogSnapshot {
    struct Accumulator {
        follower_count: i64,
        has_avatar: bool,
        songs: Vec<CreatorSongFacts>,
    }

    let mut grouped: HashMap<UserId, Accumulator> = HashMap::new();
    for row in rows {
        let entry = grouped.entry(row.uploader_uid).or_insert_with(|| Accumulator {
            follower_count: row.follower_count,
            has_avatar: row.has_avatar,
            songs: Vec::new(),
        });
        entry.songs.push(CreatorSongFacts {
            song_id: row.song_id,
            plays: play_counts.get(&row.song_id).copied().unwrap_or(0),
            likes: like_counts.get(&row.song_id).copied().unwrap_or(0),
            release_time: row.release_time,
            create_time: row.create_time,
        });
    }

    let mut creators: Vec<CreatorFacts> = grouped
        .into_iter()
        .filter(|(_, acc)| !acc.songs.is_empty())
        .map(|(uid, acc)| {
            let public_song_count = acc.songs.len() as i64;
            let first_song_at = acc
                .songs
                .iter()
                .map(|s| s.create_time)
                .min()
                .unwrap_or(now);
            let latest_song_at = acc
                .songs
                .iter()
                .map(|s| s.create_time.max(s.release_time))
                .max()
                .unwrap_or(now);
            let songs = select_bounded_song_facts(acc.songs);

            CreatorFacts {
                uid,
                public_song_count,
                first_song_at,
                latest_song_at,
                follower_count: acc.follower_count,
                has_avatar: acc.has_avatar,
                songs,
            }
        })
        .collect();

    // Deterministic order inside the snapshot so serialization and tests are reproducible.
    creators.sort_by_key(|c| c.uid);

    CreatorCatalogSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        built_at: now,
        creators,
    }
}

/// Retains up to [MAX_SNAPSHOT_SONGS_PER_CREATOR] songs per creator without imposing a ranking
/// formula: takes the top songs by plays, top by likes, and most recent releases.
fn select_bounded_song_facts(songs: Vec<CreatorSongFacts>) -> Vec<CreatorSongFacts> {
    if songs.len() <= MAX_SNAPSHOT_SONGS_PER_CREATOR {
        return songs;
    }

    let mut by_plays: Vec<usize> = (0..songs.len()).collect();
    by_plays.sort_by(|&a, &b| {
        songs[b]
            .plays
            .cmp(&songs[a].plays)
            .then_with(|| songs[b].song_id.cmp(&songs[a].song_id))
    });

    let mut by_likes: Vec<usize> = (0..songs.len()).collect();
    by_likes.sort_by(|&a, &b| {
        songs[b]
            .likes
            .cmp(&songs[a].likes)
            .then_with(|| songs[b].song_id.cmp(&songs[a].song_id))
    });

    let mut by_recent: Vec<usize> = (0..songs.len()).collect();
    by_recent.sort_by(|&a, &b| {
        songs[b]
            .release_time
            .cmp(&songs[a].release_time)
            .then_with(|| songs[b].song_id.cmp(&songs[a].song_id))
    });

    let mut kept_indices = Vec::with_capacity(MAX_SNAPSHOT_SONGS_PER_CREATOR);
    let mut seen = HashSet::with_capacity(MAX_SNAPSHOT_SONGS_PER_CREATOR);
    let sources = [&by_plays, &by_likes, &by_recent];

    for rank in 0..songs.len() {
        for src in sources {
            let idx = src[rank];
            if seen.insert(idx) {
                kept_indices.push(idx);
                if kept_indices.len() == MAX_SNAPSHOT_SONGS_PER_CREATOR {
                    return kept_indices.into_iter().map(|i| songs[i].clone()).collect();
                }
            }
        }
    }

    kept_indices.into_iter().map(|i| songs[i].clone()).collect()
}

/// Reads the hourly derived snapshot from Redis, rebuilding under a singleflight RedLock on miss.
/// Falls back directly to PostgreSQL if Redis or RedLock is temporarily unavailable.
pub async fn get_or_build_snapshot(
    state: &AppState,
    now: DateTime<Utc>,
) -> anyhow::Result<CreatorCatalogSnapshot> {
    match load_from_cache(state.redis_conn.clone()).await {
        Ok(Some(snapshot)) => {
            metrics::counter!("creator_recommend_cache_requests_total", "result" => "hit")
                .increment(1);
            return Ok(snapshot);
        }
        Ok(None) => {
            metrics::counter!("creator_recommend_cache_requests_total", "result" => "miss")
                .increment(1);
        }
        Err(e) => {
            metrics::counter!("creator_recommend_cache_requests_total", "result" => "error")
                .increment(1);
            warn!("Failed to read creator snapshot from Redis, falling back to DB: {e:?}");
            return build_from_db(&state.sql_pool, now).await;
        }
    }

    let lock_guard = match state
        .red_lock
        .lock_with_timeout(
            SNAPSHOT_LOCK_KEY,
            Duration::from_secs(SNAPSHOT_LOCK_TIMEOUT_SECS),
        )
        .await
    {
        Ok(guard) => Some(guard),
        Err(e) => {
            warn!("Failed to acquire creator snapshot lock, rebuilding directly: {e:?}");
            None
        }
    };

    if lock_guard.is_some() {
        if let Ok(Some(snapshot)) = load_from_cache(state.redis_conn.clone()).await {
            return Ok(snapshot);
        }
    }

    let snapshot = build_from_db(&state.sql_pool, now).await?;
    if let Err(e) = save_to_cache(state.redis_conn.clone(), &snapshot).await {
        warn!("Failed to write creator snapshot to Redis: {e:?}");
    }
    drop(lock_guard);
    Ok(snapshot)
}

async fn build_from_db(
    sql_pool: &sqlx::PgPool,
    now: DateTime<Utc>,
) -> anyhow::Result<CreatorCatalogSnapshot> {
    let start = Instant::now();
    let (rows, play_counts, like_counts) = tokio::try_join!(
        CreatorRecommendDao::list_public_creator_songs(sql_pool),
        CreatorRecommendDao::count_plays_for_public_songs(sql_pool),
        CreatorRecommendDao::count_likes_for_public_songs(sql_pool),
    )?;

    let snapshot = build_snapshot(&rows, &play_counts, &like_counts, now);
    metrics::histogram!("creator_recommend_pool_build_duration_seconds")
        .record(start.elapsed().as_secs_f64());
    metrics::gauge!("creator_recommend_pool_size").set(snapshot.creators.len() as f64);

    Ok(snapshot)
}

async fn load_from_cache(
    mut redis: ConnectionManager,
) -> anyhow::Result<Option<CreatorCatalogSnapshot>> {
    let raw: Option<String> = redis.get(SNAPSHOT_CACHE_KEY).await?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    match serde_json::from_str::<CreatorCatalogSnapshot>(&raw) {
        Ok(s) if s.schema_version == SNAPSHOT_SCHEMA_VERSION => Ok(Some(s)),
        Ok(s) => {
            warn!(
                cached_version = s.schema_version,
                expected_version = SNAPSHOT_SCHEMA_VERSION,
                "Ignoring stale creator snapshot schema version"
            );
            Ok(None)
        }
        Err(e) => {
            warn!("Failed to parse cached creator snapshot: {e:?}");
            Ok(None)
        }
    }
}

async fn save_to_cache(
    mut redis: ConnectionManager,
    snapshot: &CreatorCatalogSnapshot,
) -> anyhow::Result<()> {
    let encoded = serde_json::to_string(snapshot)?;
    let _: () = redis
        .set_ex(SNAPSHOT_CACHE_KEY, encoded, SNAPSHOT_TTL_SECS)
        .await?;
    Ok(())
}

/// Clears the cached creator recommendation snapshot so catalog visibility changes take effect immediately.
pub async fn invalidate_snapshot_cache(mut redis: ConnectionManager) {
    if let Err(e) = redis.del(SNAPSHOT_CACHE_KEY).await {
        warn!("Failed to invalidate creator recommendation snapshot cache: {e:?}");
    }
}
