//! Multi-channel real-time refresh with 4-bank ring buffer (#1676).
//!
//! Each `(world, channel)` maintains 4 rotating banks (`a`/`b`/`c`/`d`, 20 slots each = 80 flat
//! slots) in Redis so consecutive refreshes never stomp on rooms still playing tracks from an
//! older bank. Cover images are materialized to R2 via `CopyObject` *before* the active bank
//! pointer flips in Redis.
//!
//! @since 261217

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::seq::SliceRandom;
use redis::{AsyncCommands, ExistenceCheck, SetExpiry, SetOptions};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::db::song::{ISongDao, SongDao, SongId};
use crate::service::recommend_v2;
use crate::service::song::{self, PublicSongDetail};
use crate::service::vrc::{
    bank_label, cover, get_eligible_catalog_ids, is_eligible_song, song_to_stored_slot, StoredSlot,
    VrcChannel, VrcError, VrcTrackItem, VrcWorld,
};
use crate::web::state::AppState;

const CHANNEL_STATE_TTL_SECS: u64 = 24 * 3600;
/// Pause between two automatic attempts per `(world, channel)`, so a failing database or file host
/// is not asked again by every poll of every VRChat client.
const AUTO_REFRESH_RETRY_SECS: u64 = 60;

/// Why [populate_or_refresh] runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshMode {
    /// Fill a channel that has no stored list yet.
    ColdStart,
    /// Somebody asked for a new selection: always rotate into the next bank.
    Forced,
    /// The stored list is old: rotate only if the selection has really changed.
    Auto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChannelMeta {
    active_bank: usize,
    list_rev: u64,
    updated_at: DateTime<Utc>,
    last_refresh_epoch: i64,
    /// Per-bank population timestamps so the 4-bank ring buffer cannot wrap around and overwrite
    /// a bank that rooms are still actively playing within `channel_bank_min_residency_secs`.
    #[serde(default)]
    bank_populated_at: [i64; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcChannelSummary {
    pub channel: String,
    pub title: String,
    pub buffer: String,
    pub buffer_offset: usize,
    pub list_rev: u64,
    pub updated_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcChannelsResp {
    pub version: u8,
    pub world: String,
    pub channels: Vec<VrcChannelSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcChannelListResp {
    pub version: u8,
    pub world: String,
    pub channel: String,
    pub channel_title: String,
    pub buffer: String,
    pub buffer_offset: usize,
    pub list_rev: u64,
    pub refreshed: bool,
    pub updated_at: DateTime<Utc>,
    pub items: Vec<VrcTrackItem>,
}

fn meta_key(world: VrcWorld, channel: VrcChannel) -> String {
    format!("vrc:{}:ch:{}:meta", world.as_str(), channel.as_str())
}

fn bank_key(world: VrcWorld, channel: VrcChannel, bank: usize) -> String {
    format!(
        "vrc:{}:ch:{}:bank:{}",
        world.as_str(),
        channel.as_str(),
        bank
    )
}

fn slot_key(world: VrcWorld, channel: VrcChannel, slot: usize) -> String {
    format!(
        "vrc:{}:ch:{}:slot:{}",
        world.as_str(),
        channel.as_str(),
        slot
    )
}

fn auto_refresh_key(world: VrcWorld, channel: VrcChannel) -> String {
    format!(
        "vrc:{}:ch:{}:auto_refresh",
        world.as_str(),
        channel.as_str()
    )
}

fn refresh_lock_key(world: VrcWorld, channel: VrcChannel) -> String {
    format!("vrc:{}:ch:{}:refresh", world.as_str(), channel.as_str())
}

async fn read_meta(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<Option<ChannelMeta>, VrcError> {
    let mut redis = state.redis_conn.clone();
    let raw: Option<String> = redis
        .get(meta_key(world, channel))
        .await
        .map_err(anyhow::Error::from)?;
    match raw {
        Some(json) => match serde_json::from_str::<ChannelMeta>(&json) {
            Ok(meta) => Ok(Some(meta)),
            Err(err) => {
                warn!(error = ?err, "Corrupted VRC channel meta in Redis; ignoring");
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

async fn read_bank(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
    bank: usize,
) -> Result<Option<Vec<StoredSlot>>, VrcError> {
    let mut redis = state.redis_conn.clone();
    let raw: Option<String> = redis
        .get(bank_key(world, channel, bank))
        .await
        .map_err(anyhow::Error::from)?;
    match raw {
        Some(json) => match serde_json::from_str::<Vec<StoredSlot>>(&json) {
            Ok(slots) => Ok(Some(slots)),
            Err(err) => {
                warn!(error = ?err, "Corrupted VRC channel bank in Redis; ignoring");
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

async fn read_slot(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
    slot: usize,
) -> Result<Option<StoredSlot>, VrcError> {
    let mut redis = state.redis_conn.clone();
    let raw: Option<String> = redis
        .get(slot_key(world, channel, slot))
        .await
        .map_err(anyhow::Error::from)?;
    match raw {
        Some(json) => match serde_json::from_str::<StoredSlot>(&json) {
            Ok(entry) => Ok(Some(entry)),
            Err(err) => {
                warn!(error = ?err, "Corrupted VRC channel slot in Redis; ignoring");
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

/// Lists all channels configured for `world` along with their current ring-buffer revision.
pub async fn list_channels(state: &AppState, world: VrcWorld) -> Result<VrcChannelsResp, VrcError> {
    let mut summaries = Vec::with_capacity(world.channels().len());
    for &ch in world.channels() {
        let meta = read_meta(state, world, ch).await?;
        let (active_bank, list_rev, updated_at) = match meta {
            Some(m) => (m.active_bank, m.list_rev, Some(m.updated_at)),
            None => (0, 0, None),
        };
        summaries.push(VrcChannelSummary {
            channel: ch.as_str().to_string(),
            title: ch.title().to_string(),
            buffer: bank_label(active_bank).to_string(),
            buffer_offset: active_bank * world.wall_size(),
            list_rev,
            updated_at,
        });
    }
    Ok(VrcChannelsResp {
        version: 2,
        world: world.as_str().to_string(),
        channels: summaries,
    })
}

/// Whether `channel` follows data that changes by itself. `recommend` is a random sample: replacing
/// it unasked would only swap songs under the visitors who are looking at them.
fn follows_live_data(channel: VrcChannel) -> bool {
    matches!(channel, VrcChannel::Hot | VrcChannel::Recent)
}

fn is_auto_refresh_due(
    channel: VrcChannel,
    last_refresh_epoch: i64,
    now_epoch: i64,
    max_age_secs: i64,
) -> bool {
    max_age_secs > 0 && follows_live_data(channel) && now_epoch - last_refresh_epoch >= max_age_secs
}

/// Same songs, files and covers in the same order. Titles and counters may differ.
fn is_same_selection(stored: &[StoredSlot], fresh: &[StoredSlot]) -> bool {
    stored.len() == fresh.len()
        && stored.iter().zip(fresh).all(|(a, b)| {
            a.slot == b.slot
                && a.song_id == b.song_id
                && a.audio_url == b.audio_url
                && a.cover_url == b.cover_url
        })
}

/// Lets one caller per [AUTO_REFRESH_RETRY_SECS] try the automatic refresh.
async fn claim_auto_refresh(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<bool, VrcError> {
    let mut redis = state.redis_conn.clone();
    let opts = SetOptions::default()
        .conditional_set(ExistenceCheck::NX)
        .with_expiration(SetExpiry::EX(AUTO_REFRESH_RETRY_SECS));
    let claimed: Option<String> = redis
        .set_options(auto_refresh_key(world, channel), 1, opts)
        .await
        .map_err(anyhow::Error::from)?;
    Ok(claimed.is_some())
}

/// Returns the active buffer bank for `(world, channel)`, initializing bank `a` on cold start.
///
/// The hot and recent channels are re-selected here once their list is older than
/// `channel_auto_refresh_secs`. The caller who finds it old waits for the new one; everybody else
/// keeps getting the stored list, and so does this caller if the refresh fails.
pub async fn get_channel_list(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<VrcChannelListResp, VrcError> {
    if let Some(meta) = read_meta(state, world, channel).await? {
        if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
            let due = is_auto_refresh_due(
                channel,
                meta.last_refresh_epoch,
                Utc::now().timestamp(),
                state.vrc.cfg.channel_auto_refresh_secs,
            );
            if due && claim_auto_refresh(state, world, channel).await? {
                match populate_or_refresh(state, world, channel, RefreshMode::Auto).await {
                    Ok(resp) => return Ok(resp),
                    Err(err) => warn!(
                        error = ?err,
                        channel = channel.as_str(),
                        "Automatic VRC channel refresh failed; serving the stored list"
                    ),
                }
            }
            return Ok(build_list_resp(world, channel, &meta, &slots, false));
        }
    }
    populate_or_refresh(state, world, channel, RefreshMode::ColdStart).await
}

/// Rotates `(world, channel)` into the next ring-buffer bank unless another refresh is in-flight
/// or the per-channel cooldown window has not elapsed yet.
pub async fn refresh_channel(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<VrcChannelListResp, VrcError> {
    populate_or_refresh(state, world, channel, RefreshMode::Forced).await
}

/// Writes a bank, its slots and then the pointer to it. The pointer goes last so that readers never
/// see a bank that is not complete.
async fn store_bank(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
    meta: &ChannelMeta,
    slots: &[StoredSlot],
) -> Result<(), VrcError> {
    let mut redis = state.redis_conn.clone();
    let bank_json = serde_json::to_string(slots).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(
            bank_key(world, channel, meta.active_bank),
            bank_json,
            CHANNEL_STATE_TTL_SECS,
        )
        .await
        .map_err(anyhow::Error::from)?;

    for entry in slots {
        let entry_json = serde_json::to_string(entry).map_err(anyhow::Error::from)?;
        let _: () = redis
            .set_ex(
                slot_key(world, channel, entry.slot),
                entry_json,
                CHANNEL_STATE_TTL_SECS,
            )
            .await
            .map_err(anyhow::Error::from)?;
    }

    let meta_json = serde_json::to_string(meta).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(meta_key(world, channel), meta_json, CHANNEL_STATE_TTL_SECS)
        .await
        .map_err(anyhow::Error::from)?;
    Ok(())
}

async fn populate_or_refresh(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
    mode: RefreshMode,
) -> Result<VrcChannelListResp, VrcError> {
    let lock_key = refresh_lock_key(world, channel);
    let guard = if mode != RefreshMode::ColdStart {
        state
            .red_lock
            .try_lock(&lock_key)
            .await
            .map_err(VrcError::Internal)?
    } else {
        state
            .red_lock
            .lock_with_timeout(&lock_key, Duration::from_secs(5))
            .await
            .map_err(VrcError::Internal)?
    };

    let Some(_guard) = guard else {
        // Another replica/caller is actively refreshing; return the current bank if available.
        if let Some(meta) = read_meta(state, world, channel).await? {
            if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
                return Ok(build_list_resp(world, channel, &meta, &slots, false));
            }
        }
        return Err(VrcError::Internal(anyhow::anyhow!(
            "Channel refresh already in progress and no cached bank exists"
        )));
    };

    let existing_meta = read_meta(state, world, channel).await?;
    let now = Utc::now();
    let now_epoch = now.timestamp();

    let next_bank = match existing_meta {
        Some(ref meta) => (meta.active_bank + 1) % world.channel_banks(),
        None => 0,
    };

    if let Some(ref meta) = existing_meta {
        if mode == RefreshMode::ColdStart {
            if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
                return Ok(build_list_resp(world, channel, meta, &slots, false));
            }
        } else {
            let within_refresh_cd =
                now_epoch - meta.last_refresh_epoch < state.vrc.cfg.channel_refresh_cooldown_secs;
            let next_bank_ts = meta.bank_populated_at.get(next_bank).copied().unwrap_or(0);
            let target_bank_protected = next_bank_ts > 0
                && now_epoch - next_bank_ts < state.vrc.cfg.channel_bank_min_residency_secs;
            if within_refresh_cd || target_bank_protected {
                if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
                    return Ok(build_list_resp(world, channel, meta, &slots, false));
                }
            }
        }
    }

    // A few spare candidates beyond `wall_size` so cover-copy failures can swap cleanly.
    let candidates = select_songs(state, channel, world.wall_size() + 8).await?;
    if candidates.is_empty() {
        return Err(VrcError::EmptyCatalog);
    }

    let wall_size = world.wall_size();
    let primary_len = candidates.len().min(wall_size);

    // Nothing new: keep the bank, so clients do not download 20 covers again for the same wall.
    // Its keys are still written once more, for fresh titles and counters and a new expiry.
    if let (RefreshMode::Auto, Some(meta)) = (mode, existing_meta.as_ref()) {
        if let Some(stored) = read_bank(state, world, channel, meta.active_bank).await? {
            let bank_offset = meta.active_bank * wall_size;
            let fresh: Vec<StoredSlot> = candidates[..primary_len]
                .iter()
                .enumerate()
                .map(|(i, song)| song_to_stored_slot(song, bank_offset + i, Some(i), now_epoch))
                .collect();
            if is_same_selection(&stored, &fresh) {
                let kept_meta = ChannelMeta {
                    last_refresh_epoch: now_epoch,
                    ..meta.clone()
                };
                store_bank(state, world, channel, &kept_meta, &fresh).await?;
                return Ok(build_list_resp(world, channel, &kept_meta, &fresh, false));
            }
        }
    }

    let offset = next_bank * wall_size;
    let mut selected: Vec<PublicSongDetail> = candidates[..primary_len].to_vec();
    let mut spares: std::collections::VecDeque<PublicSongDetail> =
        candidates[primary_len..].iter().cloned().collect();

    // Write ordering (DDIA): materialize R2 covers *before* updating Redis pointers.
    // Check per-slot copy status; if any song's cover copy fails, swap in a spare candidate or
    // drop that entry so clients never see a new song title paired with a stale cover image.
    let initial_jobs: Vec<(String, String)> = selected
        .iter()
        .enumerate()
        .map(|(wall_index, song)| {
            (
                song.cover_url.clone(),
                cover::channel_cover_key(world, channel, offset + wall_index),
            )
        })
        .collect();
    let statuses = cover::copy_slot_covers_batch(
        state.file_host.as_ref(),
        world,
        "channel",
        initial_jobs,
        state.vrc.cfg.cover_copy_batch_timeout_secs,
    )
    .await;

    let mut stored_slots = Vec::with_capacity(selected.len());
    for (wall_index, (song, status)) in selected.drain(..).zip(statuses).enumerate() {
        let flat_slot = offset + wall_index;
        if status.is_ok() {
            stored_slots.push(song_to_stored_slot(
                &song,
                flat_slot,
                Some(wall_index),
                now_epoch,
            ));
            continue;
        }
        // Try spare candidates to fill this wall position with a verified cover.
        let dest_key = cover::channel_cover_key(world, channel, flat_slot);
        while let Some(spare) = spares.pop_front() {
            let spare_status = cover::copy_slot_cover(
                state.file_host.as_ref(),
                world,
                "channel",
                &spare.cover_url,
                &dest_key,
            )
            .await;
            if spare_status.is_ok() {
                stored_slots.push(song_to_stored_slot(
                    &spare,
                    flat_slot,
                    Some(wall_index),
                    now_epoch,
                ));
                break;
            }
        }
    }

    if stored_slots.is_empty() {
        // Never flip `active_bank` onto a bank with zero verified covers.
        if let Some(ref meta) = existing_meta {
            if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
                return Ok(build_list_resp(world, channel, meta, &slots, false));
            }
        }
        return Err(VrcError::EmptyCatalog);
    }

    let next_rev = existing_meta.as_ref().map_or(1, |m| m.list_rev + 1);
    let mut bank_populated_at = existing_meta
        .as_ref()
        .map_or([0; 4], |m| m.bank_populated_at);
    if let Some(ts) = bank_populated_at.get_mut(next_bank) {
        *ts = now_epoch;
    }

    let new_meta = ChannelMeta {
        active_bank: next_bank,
        list_rev: next_rev,
        updated_at: now,
        last_refresh_epoch: now_epoch,
        bank_populated_at,
    };
    store_bank(state, world, channel, &new_meta, &stored_slots).await?;

    Ok(build_list_resp(
        world,
        channel,
        &new_meta,
        &stored_slots,
        true,
    ))
}

/// Resolves a flat channel slot (`0..80`) to its [StoredSlot] for `GET /vrc/channel/audio`.
///
/// Anti-404 guardrail: if a valid slot index belongs to a bank not yet populated (e.g., cold
/// Redis or before the first refresh), falls back to the corresponding wall index on the active
/// bank rather than returning 404.
pub async fn resolve_channel_audio_slot(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
    slot: usize,
) -> Result<StoredSlot, VrcError> {
    if slot >= world.total_channel_slots() {
        return Err(VrcError::InvalidSlot);
    }

    if let Some(entry) = read_slot(state, world, channel, slot).await? {
        return Ok(entry);
    }

    // Ensure channel has at least one initialized bank, then fall back to the active bank.
    let list = get_channel_list(state, world, channel).await?;
    let active_bank = list.buffer_offset / world.wall_size();
    let wall_index = slot % world.wall_size();
    let fallback_slot = active_bank * world.wall_size() + wall_index;

    if let Some(entry) = read_slot(state, world, channel, fallback_slot).await? {
        return Ok(entry);
    }

    // If the catalog has fewer than `wall_size` tracks, fall back to slot 0 of the active bank.
    if let Some(entry) = read_slot(state, world, channel, active_bank * world.wall_size()).await? {
        return Ok(entry);
    }

    Err(VrcError::EmptyCatalog)
}

fn build_list_resp(
    world: VrcWorld,
    channel: VrcChannel,
    meta: &ChannelMeta,
    slots: &[StoredSlot],
    refreshed: bool,
) -> VrcChannelListResp {
    VrcChannelListResp {
        version: 2,
        world: world.as_str().to_string(),
        channel: channel.as_str().to_string(),
        channel_title: channel.title().to_string(),
        buffer: bank_label(meta.active_bank).to_string(),
        buffer_offset: meta.active_bank * world.wall_size(),
        list_rev: meta.list_rev,
        refreshed,
        updated_at: meta.updated_at,
        items: slots.iter().map(VrcTrackItem::from).collect(),
    }
}

/// Up to `target_candidates` playable songs of `channel` in its order.
pub(super) async fn select_songs(
    state: &AppState,
    channel: VrcChannel,
    target_candidates: usize,
) -> Result<Vec<PublicSongDetail>, VrcError> {
    let mp3_only = state.vrc.cfg.mp3_only;
    let mut picked: Vec<PublicSongDetail> = Vec::with_capacity(target_candidates);
    let mut seen: HashSet<SongId> = HashSet::with_capacity(target_candidates * 2);

    match channel {
        VrcChannel::Hot => {
            // Preserves true 7-day weekly ranking returned by `recommend_v2::get_hot_songs`.
            let hot = recommend_v2::get_hot_songs(&state.redis_conn, &state.sql_pool, 7, 50)
                .await
                .map_err(VrcError::Internal)?;
            let hot_ids: Vec<SongId> = hot.iter().map(|s| s.id).collect();
            let public_ids: HashSet<SongId> = SongDao::list_by_ids(&state.sql_pool, &hot_ids)
                .await
                .map_err(anyhow::Error::from)?
                .into_iter()
                .filter(|s| !s.is_private && !s.is_hidden)
                .map(|s| s.id)
                .collect();
            for song in hot {
                if public_ids.contains(&song.id)
                    && is_eligible_song(&song, mp3_only)
                    && seen.insert(song.id)
                {
                    picked.push(song);
                    if picked.len() >= target_candidates {
                        return Ok(picked);
                    }
                }
            }
            // Supplement with recent public songs if weekly hot plays haven't filled the wall.
            supplement_with_recent(state, mp3_only, target_candidates, &mut picked, &mut seen)
                .await?;
        }
        VrcChannel::Recommend => {
            // True uniform random sampling from the cached public-eligible catalog ID pool.
            let mut catalog_ids = get_eligible_catalog_ids(state).await?;
            catalog_ids.shuffle(&mut rand::rng());
            let sample_ids: Vec<SongId> = catalog_ids.into_iter().take(target_candidates).collect();
            let details = song::get_public_detail_with_cache(
                state.redis_conn.clone(),
                &state.sql_pool,
                &sample_ids,
            )
            .await
            .map_err(VrcError::Internal)?;
            for id in sample_ids {
                if let Some(song) = details.get(&id) {
                    if is_eligible_song(song, mp3_only) && seen.insert(song.id) {
                        picked.push(song.clone());
                        if picked.len() >= target_candidates {
                            return Ok(picked);
                        }
                    }
                }
            }
        }
        VrcChannel::Recent => {
            supplement_with_recent(state, mp3_only, target_candidates, &mut picked, &mut seen)
                .await?;
        }
    }

    Ok(picked)
}

async fn supplement_with_recent(
    state: &AppState,
    mp3_only: bool,
    limit: usize,
    picked: &mut Vec<PublicSongDetail>,
    seen: &mut HashSet<SongId>,
) -> Result<(), VrcError> {
    if picked.len() >= limit {
        return Ok(());
    }
    let rows = SongDao::list_by_create_time_before(&state.sql_pool, Utc::now(), 80)
        .await
        .map_err(anyhow::Error::from)?;
    let ids: Vec<SongId> = rows
        .into_iter()
        .filter(|s| !s.is_private && !s.is_hidden)
        .map(|s| s.id)
        .collect();
    let details =
        song::get_public_detail_with_cache(state.redis_conn.clone(), &state.sql_pool, &ids)
            .await
            .map_err(VrcError::Internal)?;

    for id in ids {
        if let Some(song) = details.get(&id) {
            if is_eligible_song(song, mp3_only) && seen.insert(song.id) {
                picked.push(song.clone());
                if picked.len() >= limit {
                    break;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(slot: usize, song: i64, cover: &str, plays: i64) -> StoredSlot {
        StoredSlot {
            slot,
            wall_index: Some(slot % 20),
            song_id: SongId(song),
            display_id: format!("JM-TEST-{song:03}"),
            title: format!("Song {song}"),
            artist: "Artist".to_string(),
            origin_title: String::new(),
            duration_secs: 120,
            play_count: plays,
            like_count: 0,
            tags: vec![],
            audio_format: "mp3".to_string(),
            audio_url: format!("https://storage.hachimi.world/songs/{song}.mp3"),
            cover_url: cover.to_string(),
            cover_rev: String::new(),
            replay_gain: None,
            bound_at: 0,
        }
    }

    #[test]
    fn only_old_lists_of_live_channels_are_due() {
        assert!(!is_auto_refresh_due(VrcChannel::Hot, 1_000, 2_799, 1_800));
        assert!(is_auto_refresh_due(VrcChannel::Hot, 1_000, 2_800, 1_800));
        assert!(is_auto_refresh_due(VrcChannel::Recent, 1_000, 9_999, 1_800));
        assert!(!is_auto_refresh_due(
            VrcChannel::Recommend,
            1_000,
            9_999,
            1_800
        ));
        assert!(!is_auto_refresh_due(VrcChannel::Hot, 1_000, 9_999, 0));
    }

    #[test]
    fn selection_ignores_counters_but_not_order_or_cover() {
        let stored = [slot(0, 1, "a", 10), slot(1, 2, "b", 5)];
        assert!(is_same_selection(
            &stored,
            &[slot(0, 1, "a", 99), slot(1, 2, "b", 6)]
        ));
        assert!(!is_same_selection(
            &stored,
            &[slot(0, 2, "b", 5), slot(1, 1, "a", 10)]
        ));
        assert!(!is_same_selection(
            &stored,
            &[slot(0, 1, "new", 10), slot(1, 2, "b", 5)]
        ));
        assert!(!is_same_selection(&stored, &stored[..1]));
    }
}
