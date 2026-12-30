//! Full-site 8-slot true random radio (#1660).
//!
//! Persists all 8 slot bindings and the recent-20 deduplication history in Redis so server
//! restarts or rolling deploys never drop active slots or return 404. Each slot enforces a
//! configurable lease (default 45s) to stop concurrent room owners from thrashing a shared slot.
//!
//! @since 261217

use std::collections::HashSet;
use std::time::Duration;

use chrono::Utc;
use rand::seq::SliceRandom;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::db::song::SongId;
use crate::service::song::{self, PublicSongDetail};
use crate::service::vrc::{
    cover, get_eligible_catalog_ids, is_eligible_song, song_to_stored_slot, StoredSlot, VrcError,
    VrcTrackItem, VrcWorld,
};
use crate::web::state::AppState;

const RANDOM_STATE_TTL_SECS: u64 = 24 * 3600;
const RANDOM_RECENT_WINDOW: isize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcRandomNextResp {
    pub version: u8,
    pub world: String,
    pub reused: bool,
    pub lease_secs: i64,
    #[serde(flatten)]
    pub track: VrcTrackItem,
}

fn slot_key(world: VrcWorld, slot: usize) -> String {
    format!("vrc:{}:random:slot:{}", world.as_str(), slot)
}

fn recent_key(world: VrcWorld) -> String {
    format!("vrc:{}:random:recent", world.as_str())
}

fn slot_lock_key(world: VrcWorld, slot: usize) -> String {
    format!("vrc:{}:random:slot:{}:lock", world.as_str(), slot)
}

async fn read_slot(
    state: &AppState,
    world: VrcWorld,
    slot: usize,
) -> Result<Option<StoredSlot>, VrcError> {
    let mut redis = state.redis_conn.clone();
    let raw: Option<String> = redis
        .get(slot_key(world, slot))
        .await
        .map_err(anyhow::Error::from)?;
    match raw {
        Some(json) => match serde_json::from_str::<StoredSlot>(&json) {
            Ok(entry) => Ok(Some(entry)),
            Err(err) => {
                warn!(error = ?err, "Corrupted VRC random slot in Redis; ignoring");
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

/// Draws and binds a random full-site song to `slot` (`0..8`), honoring the 45s per-slot lease
/// and recent-20 deduplication window.
pub async fn next_random(
    state: &AppState,
    world: VrcWorld,
    slot: usize,
) -> Result<VrcRandomNextResp, VrcError> {
    if slot >= world.random_slots() {
        return Err(VrcError::InvalidSlot);
    }

    let guard = state
        .red_lock
        .lock_with_timeout(&slot_lock_key(world, slot), Duration::from_secs(5))
        .await
        .map_err(VrcError::Internal)?;

    let now_epoch = Utc::now().timestamp();
    let lease_secs = state.vrc.cfg.random_lease_secs;

    let Some(_guard) = guard else {
        if let Some(existing) = read_slot(state, world, slot).await? {
            return Ok(VrcRandomNextResp {
                version: 2,
                world: world.as_str().to_string(),
                reused: true,
                lease_secs,
                track: VrcTrackItem::from(&existing),
            });
        }
        return Err(VrcError::LockBusy);
    };

    if let Some(existing) = read_slot(state, world, slot).await? {
        if now_epoch - existing.bound_at < lease_secs {
            return Ok(VrcRandomNextResp {
                version: 2,
                world: world.as_str().to_string(),
                reused: true,
                lease_secs,
                track: VrcTrackItem::from(&existing),
            });
        }
    }

    let bound = bind_fresh_random_slot(state, world, slot, now_epoch).await?;
    Ok(VrcRandomNextResp {
        version: 2,
        world: world.as_str().to_string(),
        reused: false,
        lease_secs,
        track: VrcTrackItem::from(&bound),
    })
}

/// Resolves a random slot (`0..8`) for `GET /vrc/random/audio`.
///
/// Anti-404 guardrail: if Redis is cold and the slot is unbound, automatically binds an eligible
/// track on demand instead of returning 404.
pub async fn resolve_random_audio_slot(
    state: &AppState,
    world: VrcWorld,
    slot: usize,
) -> Result<StoredSlot, VrcError> {
    if slot >= world.random_slots() {
        return Err(VrcError::InvalidSlot);
    }

    if let Some(entry) = read_slot(state, world, slot).await? {
        return Ok(entry);
    }

    let guard = state
        .red_lock
        .lock_with_timeout(&slot_lock_key(world, slot), Duration::from_secs(5))
        .await
        .map_err(VrcError::Internal)?;

    if let Some(entry) = read_slot(state, world, slot).await? {
        return Ok(entry);
    }
    let Some(_guard) = guard else {
        return Err(VrcError::LockBusy);
    };

    bind_fresh_random_slot(state, world, slot, Utc::now().timestamp()).await
}

async fn bind_fresh_random_slot(
    state: &AppState,
    world: VrcWorld,
    slot: usize,
    now_epoch: i64,
) -> Result<StoredSlot, VrcError> {
    let mut redis = state.redis_conn.clone();
    // Single Redis MGET across all 8 slots instead of 8 serial round-trips.
    let all_slot_keys: Vec<String> = (0..world.random_slots())
        .map(|idx| slot_key(world, idx))
        .collect();
    let raw_slots: Vec<Option<String>> = redis
        .mget(&all_slot_keys)
        .await
        .map_err(anyhow::Error::from)?;
    let mut active_ids = HashSet::new();
    for raw in raw_slots.into_iter().flatten() {
        if let Ok(entry) = serde_json::from_str::<StoredSlot>(&raw) {
            active_ids.insert(entry.song_id);
        }
    }

    let recent_raw: Vec<i64> = redis
        .lrange(recent_key(world), 0, RANDOM_RECENT_WINDOW - 1)
        .await
        .unwrap_or_default();
    let recent_ids: HashSet<SongId> = recent_raw.into_iter().map(SongId).collect();

    let candidates = fetch_random_candidates(state, &active_ids, &recent_ids).await?;
    if candidates.is_empty() {
        return Err(VrcError::EmptyCatalog);
    }

    // Try up to 3 candidates if R2 cover materialization fails so we avoid serving a new title
    // with the previous track's cover image.
    let dest_key = cover::random_cover_key(world, slot);
    let mut chosen_stored: Option<StoredSlot> = None;
    for candidate in candidates.iter().take(3) {
        let status = cover::copy_slot_cover(
            state.file_host.as_ref(),
            world,
            "random",
            &candidate.cover_url,
            &dest_key,
        )
        .await;
        if status.is_ok() {
            chosen_stored = Some(song_to_stored_slot(candidate, slot, None, now_epoch));
            break;
        }
    }

    let stored = match chosen_stored {
        Some(s) => s,
        None => {
            // All cover attempts failed; clear cover_rev so clients don't intentionally fetch stale art.
            let mut fallback = song_to_stored_slot(&candidates[0], slot, None, now_epoch);
            fallback.cover_rev.clear();
            fallback
        }
    };

    let json = serde_json::to_string(&stored).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(slot_key(world, slot), json, RANDOM_STATE_TTL_SECS)
        .await
        .map_err(anyhow::Error::from)?;

    let rk = recent_key(world);
    let _: Result<isize, _> = redis.lpush(&rk, stored.song_id.0).await;
    let _: Result<(), _> = redis.ltrim(&rk, 0, RANDOM_RECENT_WINDOW - 1).await;
    let _: Result<bool, _> = redis.expire(&rk, RANDOM_STATE_TTL_SECS as i64).await;

    Ok(stored)
}

async fn fetch_random_candidates(
    state: &AppState,
    active_ids: &HashSet<SongId>,
    recent_ids: &HashSet<SongId>,
) -> Result<Vec<PublicSongDetail>, VrcError> {
    let mp3_only = state.vrc.cfg.mp3_only;
    let mut catalog_ids = get_eligible_catalog_ids(state).await?;
    if catalog_ids.is_empty() {
        return Ok(Vec::new());
    }
    catalog_ids.shuffle(&mut rand::rng());

    let ordered_ids = prioritize_random_ids(&catalog_ids, active_ids, recent_ids, 12);

    let details = song::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &ordered_ids,
    )
    .await
    .map_err(VrcError::Internal)?;

    let mut pool = Vec::with_capacity(ordered_ids.len());
    for id in ordered_ids {
        if let Some(song) = details.get(&id) {
            if is_eligible_song(song, mp3_only) {
                pool.push(song.clone());
            }
        }
    }
    Ok(pool)
}

/// Orders candidate song IDs so unseen songs come first, then inactive songs, and finally falls
/// back to the full catalog when the catalog is smaller than the exclusion set.
fn prioritize_random_ids(
    catalog_ids: &[SongId],
    active_ids: &HashSet<SongId>,
    recent_ids: &HashSet<SongId>,
    limit: usize,
) -> Vec<SongId> {
    let mut ordered: Vec<SongId> = catalog_ids
        .iter()
        .copied()
        .filter(|id| !active_ids.contains(id) && !recent_ids.contains(id))
        .take(limit)
        .collect();
    if ordered.len() < 4.min(limit) {
        for &id in catalog_ids {
            if !active_ids.contains(&id) && !ordered.contains(&id) {
                ordered.push(id);
                if ordered.len() >= limit {
                    break;
                }
            }
        }
    }
    if ordered.is_empty() {
        ordered.extend(catalog_ids.iter().copied().take(limit));
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::user::UserId;

    fn song_with_id(id: i64) -> PublicSongDetail {
        PublicSongDetail {
            id: SongId(id),
            display_id: format!("JM-RND-{id:03}"),
            title: format!("Song {id}"),
            subtitle: String::new(),
            description: String::new(),
            tags: vec![],
            duration_seconds: 120,
            lyrics: String::new(),
            audio_url: format!("https://storage.hachimi.world/songs/{id}.mp3"),
            cover_url: format!("https://storage.hachimi.world/images/cover/{id}.webp"),
            production_crew: vec![],
            creation_type: 1,
            origin_infos: vec![],
            uploader_uid: UserId(1),
            uploader_name: "Artist".to_string(),
            play_count: 1,
            like_count: 0,
            external_links: vec![],
            create_time: Utc::now(),
            release_time: Utc::now(),
            gain: None,
            explicit: None,
            is_private: false,
            is_hidden: false,
            audio_variants: vec![],
        }
    }

    #[test]
    fn dedup_prefers_unseen_then_inactive_then_fallback() {
        let catalog = vec![SongId(1), SongId(2), SongId(3)];
        let active: HashSet<SongId> = [SongId(1)].into_iter().collect();
        let recent: HashSet<SongId> = [SongId(2)].into_iter().collect();

        let ordered = prioritize_random_ids(&catalog, &active, &recent, 4);
        assert_eq!(ordered[0], SongId(3));

        // When all inactive tracks are in recent, still avoid active slots.
        let recent_all: HashSet<SongId> = [SongId(2), SongId(3)].into_iter().collect();
        let ordered2 = prioritize_random_ids(&catalog, &active, &recent_all, 4);
        assert_eq!(ordered2[0], SongId(2));

        // When every song is active, gracefully fall back rather than failing.
        let active_all: HashSet<SongId> = [SongId(1), SongId(2), SongId(3)].into_iter().collect();
        let ordered3 = prioritize_random_ids(&catalog, &active_all, &recent_all, 4);
        assert_eq!(ordered3[0], SongId(1));
    }

    #[test]
    fn random_next_response_has_no_duplicate_slot_key() {
        let stored = song_to_stored_slot(&song_with_id(7), 3, None, 1700000000);
        let resp = VrcRandomNextResp {
            version: 2,
            world: "vinyl_lounge".to_string(),
            reused: false,
            lease_secs: 45,
            track: VrcTrackItem::from(&stored),
        };
        let raw = serde_json::to_string(&resp).unwrap();
        assert_eq!(raw.matches("\"slot\":").count(), 1, "raw json: {raw}");
        assert!(raw.contains("\"slot\":3"), "raw json: {raw}");
    }
}
