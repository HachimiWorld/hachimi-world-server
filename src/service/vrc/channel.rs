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
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::db::song::{ISongDao, SongDao, SongId};
use crate::service::song::{self, PublicSongDetail};
use crate::service::vrc::{
    bank_label, cover, is_eligible_song, song_to_stored_slot, StoredSlot, VrcChannel, VrcError,
    VrcTrackItem, VrcWorld,
};
use crate::service::recommend_v2;
use crate::web::state::AppState;

const CHANNEL_STATE_TTL_SECS: u64 = 24 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChannelMeta {
    active_bank: usize,
    list_rev: u64,
    updated_at: DateTime<Utc>,
    last_refresh_epoch: i64,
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

/// Returns the active buffer bank for `(world, channel)`, initializing bank `a` on cold start.
pub async fn get_channel_list(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<VrcChannelListResp, VrcError> {
    if let Some(meta) = read_meta(state, world, channel).await? {
        if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
            return Ok(build_list_resp(world, channel, &meta, &slots, false));
        }
    }
    populate_or_refresh(state, world, channel, false).await
}

/// Rotates `(world, channel)` into the next ring-buffer bank unless another refresh is in-flight
/// or the per-channel cooldown window has not elapsed yet.
pub async fn refresh_channel(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<VrcChannelListResp, VrcError> {
    populate_or_refresh(state, world, channel, true).await
}

async fn populate_or_refresh(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
    force_rotate: bool,
) -> Result<VrcChannelListResp, VrcError> {
    let lock_key = refresh_lock_key(world, channel);
    let guard = if force_rotate {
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

    if let Some(ref meta) = existing_meta {
        if !force_rotate {
            if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
                return Ok(build_list_resp(world, channel, meta, &slots, false));
            }
        } else if now_epoch - meta.last_refresh_epoch
            < state.vrc.cfg.channel_refresh_cooldown_secs
        {
            if let Some(slots) = read_bank(state, world, channel, meta.active_bank).await? {
                return Ok(build_list_resp(world, channel, meta, &slots, false));
            }
        }
    }

    let songs = fetch_eligible_songs_for_channel(state, world, channel).await?;
    if songs.is_empty() {
        return Err(VrcError::EmptyCatalog);
    }

    let next_bank = match existing_meta {
        Some(ref meta) => (meta.active_bank + 1) % world.channel_banks(),
        None => 0,
    };
    let next_rev = existing_meta.as_ref().map_or(1, |m| m.list_rev + 1);
    let offset = next_bank * world.wall_size();

    let mut stored_slots = Vec::with_capacity(songs.len());
    let mut cover_jobs = Vec::with_capacity(songs.len());
    for (wall_index, song) in songs.iter().enumerate() {
        let flat_slot = offset + wall_index;
        let stored = song_to_stored_slot(song, flat_slot, Some(wall_index), now_epoch);
        let dest_key = cover::channel_cover_key(world, channel, flat_slot);
        cover_jobs.push((stored.cover_url.clone(), dest_key));
        stored_slots.push(stored);
    }

    // Write ordering (DDIA): materialize R2 covers *before* updating Redis pointers so no client
    // sees the new `list_rev` while its fixed cover key still serves the previous song's artwork.
    cover::copy_slot_covers_batch(state.file_host.as_ref(), world, "channel", cover_jobs).await;

    let mut redis = state.redis_conn.clone();
    let bank_json = serde_json::to_string(&stored_slots).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(
            bank_key(world, channel, next_bank),
            bank_json,
            CHANNEL_STATE_TTL_SECS,
        )
        .await
        .map_err(anyhow::Error::from)?;

    for entry in &stored_slots {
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

    let new_meta = ChannelMeta {
        active_bank: next_bank,
        list_rev: next_rev,
        updated_at: now,
        last_refresh_epoch: now_epoch,
    };
    let meta_json = serde_json::to_string(&new_meta).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(meta_key(world, channel), meta_json, CHANNEL_STATE_TTL_SECS)
        .await
        .map_err(anyhow::Error::from)?;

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

async fn fetch_eligible_songs_for_channel(
    state: &AppState,
    world: VrcWorld,
    channel: VrcChannel,
) -> Result<Vec<PublicSongDetail>, VrcError> {
    let mp3_only = state.vrc.cfg.mp3_only;
    let limit = world.wall_size();
    let mut picked: Vec<PublicSongDetail> = Vec::with_capacity(limit);
    let mut seen: HashSet<SongId> = HashSet::with_capacity(limit * 2);

    match channel {
        VrcChannel::Hot => {
            let mut hot = recommend_v2::get_hot_songs(&state.redis_conn, &state.sql_pool, 7, 50)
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
            // `get_hot_songs` returns HashMap iteration order; sort deterministically by plays.
            hot.sort_by(|a, b| {
                b.play_count
                    .cmp(&a.play_count)
                    .then_with(|| b.like_count.cmp(&a.like_count))
                    .then_with(|| b.id.0.cmp(&a.id.0))
            });
            for song in hot {
                if public_ids.contains(&song.id)
                    && is_eligible_song(&song, mp3_only)
                    && seen.insert(song.id)
                {
                    picked.push(song);
                    if picked.len() >= limit {
                        return Ok(picked);
                    }
                }
            }
            // Supplement with recent public songs if weekly hot plays haven't filled all 20 slots.
            supplement_with_recent(state, mp3_only, limit, &mut picked, &mut seen).await?;
        }
        VrcChannel::Recommend => {
            let random_ids = SongDao::list_random(&state.sql_pool, 64)
                .await
                .map_err(anyhow::Error::from)?;
            let public_ids: Vec<SongId> = SongDao::list_by_ids(&state.sql_pool, &random_ids)
                .await
                .map_err(anyhow::Error::from)?
                .into_iter()
                .filter(|s| !s.is_private && !s.is_hidden)
                .map(|s| s.id)
                .collect();
            let details = song::get_public_detail_with_cache(
                state.redis_conn.clone(),
                &state.sql_pool,
                &public_ids,
            )
            .await
            .map_err(VrcError::Internal)?;
            let mut candidates: Vec<PublicSongDetail> = details
                .into_values()
                .filter(|s| is_eligible_song(s, mp3_only))
                .collect();
            candidates.shuffle(&mut rand::rng());
            for song in candidates {
                if seen.insert(song.id) {
                    picked.push(song);
                    if picked.len() >= limit {
                        return Ok(picked);
                    }
                }
            }
            supplement_with_recent_shuffled(state, mp3_only, limit, &mut picked, &mut seen).await?;
        }
        VrcChannel::Recent => {
            supplement_with_recent(state, mp3_only, limit, &mut picked, &mut seen).await?;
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

async fn supplement_with_recent_shuffled(
    state: &AppState,
    mp3_only: bool,
    limit: usize,
    picked: &mut Vec<PublicSongDetail>,
    seen: &mut HashSet<SongId>,
) -> Result<(), VrcError> {
    if picked.len() >= limit {
        return Ok(());
    }
    let mut extras = Vec::new();
    let mut local_seen = seen.clone();
    supplement_with_recent(state, mp3_only, limit * 2, &mut extras, &mut local_seen).await?;
    extras.shuffle(&mut rand::rng());
    for song in extras {
        if seen.insert(song.id) {
            picked.push(song);
            if picked.len() >= limit {
                break;
            }
        }
    }
    Ok(())
}
