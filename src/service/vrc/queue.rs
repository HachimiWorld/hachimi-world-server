//! QR-code mobile song-request rooms (#1655/#1658).
//!
//! - 128 auto-allocated rooms (`0..128`) claimed atomically via Redis Lua (`SET NX EX 900`
//!   together with initial room state and stale slot cleanup), with per-IP rate limiting and
//!   idle-room eviction when the pool is full (so unauthenticated `/queue/state` polling cannot
//!   squat all 128 rooms forever).
//! - One-time 4-digit `pin` returned *only* on `GET /vrc/queue/alloc`; `GET /vrc/queue/state`
//!   never exposes `pin` and honors an absolute room lifetime cap.
//! - Lock-free atomic failed-PIN rate limiting before acquiring `room_lock` or touching Postgres.
//! - 2-slot rotation (`slot = 0..1`, `seq % 2`) for both `302` audio redirects and Method 1
//!   R2 `CopyObject` cover publishing.
//!
//! @since 261217

use std::collections::VecDeque;
use std::time::Duration;

use chrono::Utc;
use rand::RngExt;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::warn;

use crate::db::song::{SongDao, SongId};
use crate::db::CrudDao;
use crate::service::song;
use crate::service::vrc::{
    cover, is_eligible_song, song_to_stored_slot, StoredSlot, VrcError, VrcTrackItem, VrcWorld,
};
use crate::web::state::AppState;

pub const METRIC_VRC_QUEUE_ACTIVE_ROOMS: &str = "vrc_queue_active_rooms";

const MAX_REQUESTER_CHARS: usize = 32;
const MAX_MESSAGE_CHARS: usize = 120;
const PIN_FAIL_MAX_PER_WINDOW: u64 = 10;
const PIN_FAIL_WINDOW_SECS: u64 = 300;

/// Atomic Redis Lua script:
/// 1. Scans `room_count` slots starting at `start_idx`, claiming the first free lease via `SET NX EX`,
///    initializing `state_key` and deleting any stale `slot:*` keys in the same atomic execution.
/// 2. If all rooms are occupied, evicts the stalest room whose lifetime exceeded `max_lifetime` OR
///    whose `last_activity_at` has been idle for `idle_evict_secs` (preventing unauthenticated
///    `/queue/state` polling from permanently squatting the pool).
const ALLOC_ROOM_LUA: &str = r#"
local prefix = ARGV[1]
local room_count = tonumber(ARGV[2])
local start_idx = tonumber(ARGV[3])
local lease_val = ARGV[4]
local initial_state = ARGV[5]
local ttl = tonumber(ARGV[6])
local slot_count = tonumber(ARGV[7])
local now_epoch = tonumber(ARGV[8])
local max_lifetime = tonumber(ARGV[9])
local idle_evict = tonumber(ARGV[10])

local claimed = -1
local active = 0
local evict_room = -1
local evict_oldest_activity = now_epoch + 1

for offset = 0, room_count - 1 do
    local room = (start_idx + offset) % room_count
    local lkey = prefix .. room .. ":lease"
    if claimed == -1 then
        if redis.call("SET", lkey, lease_val, "NX", "EX", ttl) then
            claimed = room
            redis.call("SET", prefix .. room .. ":state", initial_state, "EX", ttl)
            for s = 0, slot_count - 1 do
                redis.call("DEL", prefix .. room .. ":slot:" .. s)
            end
            active = active + 1
        else
            active = active + 1
            local raw = redis.call("GET", lkey)
            if raw then
                local ok, parsed = pcall(cjson.decode, raw)
                if ok and type(parsed) == "table" then
                    local created = tonumber(parsed["created_at"]) or 0
                    local last_act = tonumber(parsed["last_activity_at"]) or created
                    if (now_epoch - created >= max_lifetime) or (now_epoch - last_act >= idle_evict) then
                        if last_act < evict_oldest_activity then
                            evict_oldest_activity = last_act
                            evict_room = room
                        end
                    end
                end
            end
        end
    else
        if redis.call("EXISTS", lkey) == 1 then
            active = active + 1
        end
    end
end

if claimed == -1 and evict_room ~= -1 then
    claimed = evict_room
    redis.call("SET", prefix .. claimed .. ":lease", lease_val, "EX", ttl)
    redis.call("SET", prefix .. claimed .. ":state", initial_state, "EX", ttl)
    for s = 0, slot_count - 1 do
        redis.call("DEL", prefix .. claimed .. ":slot:" .. s)
    end
end

return {claimed, active}
"#;

/// Atomic per-IP / per-room rate-limit increment with first-hit expiry.
const RATE_LIMIT_INCR_LUA: &str = r#"
local count = redis.call("INCR", KEYS[1])
if count == 1 then
    redis.call("EXPIRE", KEYS[1], tonumber(ARGV[1]))
end
return count
"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RoomLease {
    pin: String,
    created_at: i64,
    #[serde(default)]
    last_activity_at: i64,
}

impl RoomLease {
    fn is_lifetime_expired(&self, now_epoch: i64, max_lifetime_secs: i64) -> bool {
        max_lifetime_secs > 0 && now_epoch - self.created_at >= max_lifetime_secs
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcQueueTrack {
    pub seq: u64,
    pub slot: usize,
    pub requester_name: String,
    pub message: String,
    pub queued_at: i64,
    pub track: VrcTrackItem,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredQueueEntry {
    song_id: SongId,
    requester_name: String,
    message: String,
    queued_at: i64,
    stored: StoredSlot,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StoredRoomState {
    track_seq: u64,
    #[serde(default)]
    last_advanced_at: i64,
    now_playing: Option<VrcQueueTrack>,
    queue: VecDeque<StoredQueueEntry>,
}

/// Returned *only* by `GET /vrc/queue/alloc`. Contains the one-time 4-digit `pin`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcQueueAllocResp {
    pub version: u8,
    pub world: String,
    pub room: usize,
    pub pin: String,
    pub lease_ttl_secs: u64,
    pub jukebox_url: String,
}

/// Public room state polled by UdonSharp every 6-8s. Intentionally omits `pin` at the type level.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcQueueStateResp {
    pub version: u8,
    pub world: String,
    pub room: usize,
    pub track_seq: u64,
    pub active_slot: usize,
    pub now_playing: Option<VrcQueueTrack>,
    pub queue: Vec<VrcQueuePendingItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcQueuePendingItem {
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub artist: String,
    pub duration_secs: i32,
    pub requester_name: String,
    pub message: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EnqueueSongReq {
    #[serde(default)]
    pub world: Option<String>,
    #[serde(default)]
    pub v: Option<u8>,
    pub room: usize,
    pub pin: String,
    pub song_id: SongId,
    #[serde(default)]
    pub requester_name: String,
    #[serde(default)]
    pub message: String,
}

fn room_prefix(world: VrcWorld) -> String {
    format!("vrc:{}:queue:room:", world.as_str())
}

fn lease_key(world: VrcWorld, room: usize) -> String {
    format!("{}{}:lease", room_prefix(world), room)
}

fn state_key(world: VrcWorld, room: usize) -> String {
    format!("{}{}:state", room_prefix(world), room)
}

fn slot_key(world: VrcWorld, room: usize, slot: usize) -> String {
    format!("{}{}:slot:{}", room_prefix(world), room, slot)
}

fn room_lock_key(world: VrcWorld, room: usize) -> String {
    format!("vrc:{}:queue:room:{}:lock", world.as_str(), room)
}

fn alloc_rl_key(world: VrcWorld, ip: &str) -> String {
    let digest = Sha256::digest(ip.as_bytes());
    format!(
        "vrc:{}:queue:alloc_rl:{}",
        world.as_str(),
        hex::encode(&digest[..8])
    )
}

fn pin_fail_rl_key(world: VrcWorld, room: usize, ip: &str) -> String {
    let digest = Sha256::digest(ip.as_bytes());
    format!(
        "vrc:{}:queue:room:{}:pin_rl:{}",
        world.as_str(),
        room,
        hex::encode(&digest[..8])
    )
}

fn generate_pin() -> String {
    let num: u16 = rand::rng().random_range(0..10_000);
    format!("{num:04}")
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Strips control characters, Unicode BiDi/zero-width spoofing characters, and `<`/`>` brackets
/// so user-supplied nicknames/messages cannot inject Unity TextMeshPro rich-text tags.
fn sanitize_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '<' | '>'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

/// Atomically claims an idle room in `0..128` for a VRChat room instance and returns its one-time
/// 4-digit PIN. Enforces per-IP allocation rate limiting and evicts stale idle rooms if full.
pub async fn alloc_room(
    state: &AppState,
    world: VrcWorld,
    ip: &str,
) -> Result<VrcQueueAllocResp, VrcError> {
    let mut redis = state.redis_conn.clone();
    let rl_count: u64 = redis::Script::new(RATE_LIMIT_INCR_LUA)
        .key(alloc_rl_key(world, ip))
        .arg(state.vrc.cfg.queue_alloc_window_secs)
        .invoke_async(&mut redis)
        .await
        .map_err(anyhow::Error::from)?;

    if rl_count > state.vrc.cfg.queue_alloc_limit_per_window {
        return Err(VrcError::AllocRateLimited);
    }

    let pin = generate_pin();
    let now_epoch = Utc::now().timestamp();
    let lease_json = serde_json::to_string(&RoomLease {
        pin: pin.clone(),
        created_at: now_epoch,
        last_activity_at: now_epoch,
    })
    .map_err(anyhow::Error::from)?;
    let initial_state_json =
        serde_json::to_string(&StoredRoomState::default()).map_err(anyhow::Error::from)?;

    let room_count = world.queue_rooms();
    let start_idx: usize = rand::rng().random_range(0..room_count);
    let ttl = state.vrc.cfg.queue_room_ttl_secs;

    let res: Vec<i64> = redis::Script::new(ALLOC_ROOM_LUA)
        .arg(room_prefix(world))
        .arg(room_count as i64)
        .arg(start_idx as i64)
        .arg(lease_json)
        .arg(initial_state_json)
        .arg(ttl as i64)
        .arg(world.queue_slots() as i64)
        .arg(now_epoch)
        .arg(state.vrc.cfg.queue_room_max_lifetime_secs)
        .arg(state.vrc.cfg.queue_room_idle_evict_secs)
        .invoke_async(&mut redis)
        .await
        .map_err(anyhow::Error::from)?;

    let claimed = *res.first().unwrap_or(&-1);
    let active = *res.get(1).unwrap_or(&0);
    metrics::gauge!(METRIC_VRC_QUEUE_ACTIVE_ROOMS, "world" => world.as_str()).set(active as f64);

    if claimed < 0 {
        return Err(VrcError::RoomsFull);
    }

    let room = claimed as usize;
    let jukebox_url = format!(
        "{}?world={}&room={}&pin={}",
        state.vrc.cfg.jukebox_base_url.trim_end_matches('/'),
        world.as_str(),
        room,
        pin
    );

    Ok(VrcQueueAllocResp {
        version: 2,
        world: world.as_str().to_string(),
        room,
        pin,
        lease_ttl_secs: ttl,
        jukebox_url,
    })
}

/// Polls room state and extends its heartbeat TTL while within the absolute lifetime cap.
/// Never returns `pin`.
pub async fn get_room_state(
    state: &AppState,
    world: VrcWorld,
    room: usize,
) -> Result<VrcQueueStateResp, VrcError> {
    if room >= world.queue_rooms() {
        return Err(VrcError::InvalidRoom);
    }

    let mut redis = state.redis_conn.clone();
    let lease = read_active_lease(
        &mut redis,
        world,
        room,
        Utc::now().timestamp(),
        state.vrc.cfg.queue_room_max_lifetime_secs,
    )
    .await?;
    let _ = lease;

    let ttl = state.vrc.cfg.queue_room_ttl_secs as i64;
    let _: Result<bool, _> = redis.expire(lease_key(world, room), ttl).await;
    let _: Result<bool, _> = redis.expire(state_key(world, room), ttl).await;
    for slot in 0..world.queue_slots() {
        let _: Result<bool, _> = redis.expire(slot_key(world, room, slot), ttl).await;
    }

    let stored = load_room_state(&mut redis, world, room).await?;
    Ok(to_state_resp(world, room, &stored))
}

/// Enqueues a song from the mobile H5 page after verifying the room's 4-digit PIN.
///
/// Validates PIN and enforces atomic per-(room, IP) failed-attempt rate limiting *before*
/// acquiring `room_lock` or querying Postgres, preventing lock contention, TOCTOU brute-force
/// bypass, and song-ID enumeration oracles.
pub async fn enqueue_song(
    state: &AppState,
    world: VrcWorld,
    ip: &str,
    req: EnqueueSongReq,
) -> Result<VrcQueueStateResp, VrcError> {
    if req.room >= world.queue_rooms() {
        return Err(VrcError::InvalidRoom);
    }

    let mut redis = state.redis_conn.clone();
    let now_epoch = Utc::now().timestamp();
    let pin_rl = pin_fail_rl_key(world, req.room, ip);

    // Pre-lock fast check: verify room lease and PIN without contesting `room_lock`.
    let pre_lease = read_active_lease(
        &mut redis,
        world,
        req.room,
        now_epoch,
        state.vrc.cfg.queue_room_max_lifetime_secs,
    )
    .await?;

    if !constant_time_eq(&pre_lease.pin, req.pin.trim()) {
        // Atomic INCR+EXPIRE eliminates check-then-increment TOCTOU under concurrent brute-force.
        let fails: u64 = redis::Script::new(RATE_LIMIT_INCR_LUA)
            .key(&pin_rl)
            .arg(PIN_FAIL_WINDOW_SECS)
            .invoke_async(&mut redis)
            .await
            .map_err(anyhow::Error::from)?;
        if fails > PIN_FAIL_MAX_PER_WINDOW {
            return Err(VrcError::PinRateLimited);
        }
        return Err(VrcError::InvalidPin);
    }

    // Even if the caller supplied the right PIN, reject if this IP is already locked out.
    let existing_fails: u64 = redis.get(&pin_rl).await.unwrap_or(0);
    if existing_fails >= PIN_FAIL_MAX_PER_WINDOW {
        return Err(VrcError::PinRateLimited);
    }

    let Some(_guard) = state
        .red_lock
        .lock_with_timeout(&room_lock_key(world, req.room), Duration::from_secs(5))
        .await
        .map_err(VrcError::Internal)?
    else {
        return Err(VrcError::LockBusy);
    };

    // Re-verify lease and PIN inside the lock in case the room was evicted concurrently.
    let mut lease = read_active_lease(
        &mut redis,
        world,
        req.room,
        now_epoch,
        state.vrc.cfg.queue_room_max_lifetime_secs,
    )
    .await?;
    if !constant_time_eq(&lease.pin, req.pin.trim()) {
        return Err(VrcError::InvalidPin);
    }

    if req.song_id.0 <= 0 {
        return Err(VrcError::SongNotFound);
    }
    let Some(song_row) = SongDao::get_by_id(&state.sql_pool, req.song_id)
        .await
        .map_err(anyhow::Error::from)?
    else {
        return Err(VrcError::SongNotFound);
    };
    if song_row.is_private || song_row.is_hidden {
        return Err(VrcError::SongNotFound);
    }

    let mut details = song::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &[req.song_id],
    )
    .await
    .map_err(VrcError::Internal)?;
    let Some(song_detail) = details.remove(&req.song_id) else {
        return Err(VrcError::SongNotFound);
    };
    if !is_eligible_song(&song_detail, state.vrc.cfg.mp3_only) {
        return Err(VrcError::SongNotEligible);
    }

    let mut room_state = load_room_state(&mut redis, world, req.room).await?;
    if room_state.queue.len() >= state.vrc.cfg.queue_max_pending {
        return Err(VrcError::QueueFull);
    }

    let requester_name = {
        let s = sanitize_text(&req.requester_name, MAX_REQUESTER_CHARS);
        if s.is_empty() {
            "匿名基米".to_string()
        } else {
            s
        }
    };
    let message = sanitize_text(&req.message, MAX_MESSAGE_CHARS);

    let entry = StoredQueueEntry {
        song_id: song_detail.id,
        requester_name,
        message,
        queued_at: now_epoch,
        stored: song_to_stored_slot(&song_detail, 0, None, now_epoch),
    };

    let ttl = state.vrc.cfg.queue_room_ttl_secs;
    if room_state.now_playing.is_none() {
        activate_entry(state, &mut redis, world, req.room, &mut room_state, entry, ttl).await?;
    } else {
        room_state.queue.push_back(entry);
    }

    lease.last_activity_at = now_epoch;
    persist_lease_and_state(&mut redis, world, req.room, &lease, &room_state, ttl).await?;
    Ok(to_state_resp(world, req.room, &room_state))
}

/// Idempotently advances the room to the next queued song when the current track finishes.
/// Requires `after_seq`, enforces per-room advance cooldown, and extends lease TTL *only* on a
/// valid state transition.
pub async fn advance_room(
    state: &AppState,
    world: VrcWorld,
    room: usize,
    after_seq: u64,
) -> Result<VrcQueueStateResp, VrcError> {
    if room >= world.queue_rooms() {
        return Err(VrcError::InvalidRoom);
    }

    let Some(_guard) = state
        .red_lock
        .lock_with_timeout(&room_lock_key(world, room), Duration::from_secs(5))
        .await
        .map_err(VrcError::Internal)?
    else {
        return Err(VrcError::LockBusy);
    };

    let mut redis = state.redis_conn.clone();
    let now_epoch = Utc::now().timestamp();
    let ttl = state.vrc.cfg.queue_room_ttl_secs;
    let mut lease = read_active_lease(
        &mut redis,
        world,
        room,
        now_epoch,
        state.vrc.cfg.queue_room_max_lifetime_secs,
    )
    .await?;

    let mut room_state = load_room_state(&mut redis, world, room).await?;
    if after_seq != room_state.track_seq {
        return Ok(to_state_resp(world, room, &room_state));
    }
    if room_state.now_playing.is_none() && room_state.queue.is_empty() {
        return Ok(to_state_resp(world, room, &room_state));
    }

    if now_epoch - room_state.last_advanced_at < state.vrc.cfg.queue_advance_cooldown_secs {
        return Err(VrcError::AdvanceCooldown);
    }

    if let Some(next_entry) = room_state.queue.pop_front() {
        activate_entry(state, &mut redis, world, room, &mut room_state, next_entry, ttl).await?;
    } else if room_state.now_playing.is_some() {
        room_state.now_playing = None;
        room_state.track_seq += 1;
        // Clean up finished slot keys so stale audio URLs are no longer served.
        for slot in 0..world.queue_slots() {
            let _: Result<i64, _> = redis.del(slot_key(world, room, slot)).await;
        }
    }
    room_state.last_advanced_at = now_epoch;
    lease.last_activity_at = now_epoch;

    persist_lease_and_state(&mut redis, world, room, &lease, &room_state, ttl).await?;
    Ok(to_state_resp(world, room, &room_state))
}

/// Resolves a room's rotating audio slot (`0..1`) for `GET /vrc/queue/audio`.
pub async fn resolve_queue_audio_slot(
    state: &AppState,
    world: VrcWorld,
    room: usize,
    slot: usize,
) -> Result<StoredSlot, VrcError> {
    if room >= world.queue_rooms() {
        return Err(VrcError::InvalidRoom);
    }
    if slot >= world.queue_slots() {
        return Err(VrcError::InvalidSlot);
    }

    let mut redis = state.redis_conn.clone();
    let raw: Option<String> = redis
        .get(slot_key(world, room, slot))
        .await
        .map_err(anyhow::Error::from)?;
    let Some(json) = raw else {
        return Err(VrcError::RoomNotFound);
    };
    let entry = serde_json::from_str::<StoredSlot>(&json).map_err(anyhow::Error::from)?;
    Ok(entry)
}

async fn read_active_lease(
    redis: &mut redis::aio::ConnectionManager,
    world: VrcWorld,
    room: usize,
    now_epoch: i64,
    max_lifetime_secs: i64,
) -> Result<RoomLease, VrcError> {
    let raw: Option<String> = redis
        .get(lease_key(world, room))
        .await
        .map_err(anyhow::Error::from)?;
    let Some(raw) = raw else {
        return Err(VrcError::RoomNotFound);
    };
    let lease: RoomLease = serde_json::from_str(&raw).map_err(anyhow::Error::from)?;
    if lease.is_lifetime_expired(now_epoch, max_lifetime_secs) {
        return Err(VrcError::RoomNotFound);
    }
    Ok(lease)
}

async fn activate_entry(
    state: &AppState,
    redis: &mut redis::aio::ConnectionManager,
    world: VrcWorld,
    room: usize,
    room_state: &mut StoredRoomState,
    mut entry: StoredQueueEntry,
    ttl: u64,
) -> Result<(), VrcError> {
    let next_seq = room_state.track_seq + 1;
    let slot = (next_seq as usize) % world.queue_slots();
    entry.stored.slot = slot;
    entry.stored.bound_at = Utc::now().timestamp();

    // Materialize cover in R2 *before* flipping Redis slot/state.
    let dest_key = cover::queue_cover_key(world, room, slot);
    let cover_status = cover::copy_slot_cover(
        state.file_host.as_ref(),
        world,
        "queue",
        &entry.stored.cover_url,
        &dest_key,
    )
    .await;
    if !cover_status.is_ok() {
        entry.stored.cover_rev.clear();
    }

    let slot_json = serde_json::to_string(&entry.stored).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(slot_key(world, room, slot), slot_json, ttl)
        .await
        .map_err(anyhow::Error::from)?;

    room_state.track_seq = next_seq;
    room_state.now_playing = Some(VrcQueueTrack {
        seq: next_seq,
        slot,
        requester_name: entry.requester_name,
        message: entry.message,
        queued_at: entry.queued_at,
        track: VrcTrackItem::from(&entry.stored),
    });
    Ok(())
}

async fn load_room_state(
    redis: &mut redis::aio::ConnectionManager,
    world: VrcWorld,
    room: usize,
) -> Result<StoredRoomState, VrcError> {
    let raw: Option<String> = redis
        .get(state_key(world, room))
        .await
        .map_err(anyhow::Error::from)?;
    match raw {
        Some(json) => match serde_json::from_str(&json) {
            Ok(parsed) => Ok(parsed),
            Err(err) => {
                warn!(
                    world = world.as_str(),
                    room,
                    error = ?err,
                    "Corrupted VRC queue room state in Redis; resetting room state"
                );
                Ok(StoredRoomState::default())
            }
        },
        None => Ok(StoredRoomState::default()),
    }
}

async fn persist_lease_and_state(
    redis: &mut redis::aio::ConnectionManager,
    world: VrcWorld,
    room: usize,
    lease: &RoomLease,
    room_state: &StoredRoomState,
    ttl: u64,
) -> Result<(), VrcError> {
    let lease_json = serde_json::to_string(lease).map_err(anyhow::Error::from)?;
    let state_json = serde_json::to_string(room_state).map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(lease_key(world, room), lease_json, ttl)
        .await
        .map_err(anyhow::Error::from)?;
    let _: () = redis
        .set_ex(state_key(world, room), state_json, ttl)
        .await
        .map_err(anyhow::Error::from)?;
    Ok(())
}

fn to_state_resp(world: VrcWorld, room: usize, stored: &StoredRoomState) -> VrcQueueStateResp {
    let active_slot = (stored.track_seq as usize) % world.queue_slots();
    let queue = stored
        .queue
        .iter()
        .map(|entry| VrcQueuePendingItem {
            id: entry.song_id,
            display_id: entry.stored.display_id.clone(),
            title: entry.stored.title.clone(),
            artist: entry.stored.artist.clone(),
            duration_secs: entry.stored.duration_secs,
            requester_name: entry.requester_name.clone(),
            message: entry.message.clone(),
        })
        .collect();
    VrcQueueStateResp {
        version: 2,
        world: world.as_str().to_string(),
        room,
        track_seq: stored.track_seq,
        active_slot,
        now_playing: stored.now_playing.clone(),
        queue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_state_wire_contract_never_contains_pin() {
        let resp = to_state_resp(VrcWorld::VinylLounge, 7, &StoredRoomState::default());
        let val = serde_json::to_value(&resp).unwrap();
        assert!(val.get("pin").is_none());
        assert_eq!(val["world"], "vinyl_lounge");
        assert_eq!(val["room"], 7);
        assert_eq!(val["track_seq"], 0);
        assert_eq!(val["active_slot"], 0);
    }

    #[test]
    fn constant_time_pin_comparison() {
        assert!(constant_time_eq("0429", "0429"));
        assert!(!constant_time_eq("0429", "0428"));
        assert!(!constant_time_eq("0429", "042"));
    }

    #[test]
    fn sanitize_text_strips_tmp_tags_controls_and_bidi_overrides() {
        assert_eq!(
            sanitize_text("  <size=5000>Yaco\n\r\u{202E}Test</size>  ", 32),
            "size=5000YacoTest/size"
        );
        assert_eq!(sanitize_text("\u{FEFF}\u{200B}Hello", 32), "Hello");
        assert_eq!(sanitize_text("1234567890", 5), "12345");
    }

    #[test]
    fn room_lease_enforces_absolute_lifetime_cap() {
        let lease = RoomLease {
            pin: "1234".to_string(),
            created_at: 1000,
            last_activity_at: 1000,
        };
        assert!(!lease.is_lifetime_expired(1500, 600));
        assert!(lease.is_lifetime_expired(1600, 600));
        assert!(!lease.is_lifetime_expired(9999, 0));
    }
}
