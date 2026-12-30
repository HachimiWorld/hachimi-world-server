//! VRChat World integration gateway domain service.
//!
//! Owns all fixed-slot state (backed exclusively by Redis under `vrc:{world}:...`),
//! multi-channel ring buffers (#1676), full-site 8-slot true random (#1660),
//! QR-code song request rooms (#1655/#1658), Method 1 R2 `CopyObject` cover publishing,
//! and bounded async `PlayChannel::Vrchat` playback attribution.
//!
//! @since 261217

pub mod channel;
pub mod contributors;
pub mod cover;
pub mod cover_atlas;
pub mod play;
pub mod queue;
pub mod random;
pub mod v2;

use std::sync::Arc;
use std::time::Duration;

use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::config::Config;
use crate::db::song::{Song, SongId};
use crate::service::audio_variant::{self, AudioQuality, AudioVariant};
use crate::service::song::{self, PublicSongDetail};
use crate::web::state::AppState;

/// Default maximum number of concurrent background `record_play` tasks for VRChat audio redirects.
pub const DEFAULT_PLAY_RECORD_CONCURRENCY: usize = 32;

/// Optional `vrc:` section in `config.yaml`. Missing section or fields use safe production defaults
/// so rolling deploys never break existing configs.
/// @since 261217
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VrcCfg {
    /// Filter eligible songs to `.mp3` only until Quest real-device verification confirms FLAC/AAC.
    pub mp3_only: bool,
    /// Minimum seconds between two refreshes of the same `(world, channel)`.
    pub channel_refresh_cooldown_secs: i64,
    /// Age in seconds after which `GET /vrc/channel/list` re-selects the hot and recent channels by
    /// itself, so visitors never have to press refresh to see new songs. `0` turns this off.
    pub channel_auto_refresh_secs: i64,
    /// Age in seconds after which the catalog of `/vrc/v2` is built again. `0` means always.
    pub v2_catalog_refresh_secs: i64,
    /// Minimum seconds an older channel bank must stay intact before the ring buffer may
    /// overwrite it (prevents ABA stomp under rapid consecutive refreshes).
    pub channel_bank_min_residency_secs: i64,
    /// Minimum seconds a random slot stays locked to its current song before re-rolling.
    pub random_lease_secs: i64,
    /// Heartbeat TTL (seconds) for an allocated QR-code queue room.
    pub queue_room_ttl_secs: u64,
    /// Absolute maximum lifetime (seconds) of a room regardless of `/queue/state` polling.
    pub queue_room_max_lifetime_secs: i64,
    /// Idle duration (seconds) without real enqueue/advance activity after which a room may be
    /// evicted if all 128 rooms are occupied.
    pub queue_room_idle_evict_secs: i64,
    /// Maximum room allocations per IP inside `queue_alloc_window_secs`.
    pub queue_alloc_limit_per_window: u64,
    /// Sliding/fixed window (seconds) for per-IP room allocation rate limiting.
    pub queue_alloc_window_secs: u64,
    /// Maximum pending tracks in a single QR-code room queue.
    pub queue_max_pending: usize,
    /// Minimum seconds between two `/vrc/queue/next` advances on the same room (anti-griefing).
    pub queue_advance_cooldown_secs: i64,
    /// Redis cache TTL (seconds) for the uniform public-eligible song ID pool.
    pub catalog_cache_ttl_secs: u64,
    /// Overall timeout (seconds) for a batch of R2 `CopyObject` cover materializations.
    pub cover_copy_batch_timeout_secs: u64,
    /// Per-(world, IP, song) playback deduplication cooldown in seconds (default 15 minutes).
    pub play_cooldown_secs: u64,
    /// Max concurrent background `song_play::record_play` tasks before shedding analytics load.
    pub play_record_concurrency: usize,
    /// Base URL encoded in room QR codes for the mobile song-request H5 page.
    pub jukebox_base_url: String,
}

impl Default for VrcCfg {
    fn default() -> Self {
        Self {
            mp3_only: true,
            channel_refresh_cooldown_secs: 20,
            channel_auto_refresh_secs: 1800,
            v2_catalog_refresh_secs: 300,
            channel_bank_min_residency_secs: 180,
            random_lease_secs: 45,
            queue_room_ttl_secs: 900,
            queue_room_max_lifetime_secs: 6 * 3600,
            queue_room_idle_evict_secs: 1800,
            queue_alloc_limit_per_window: 5,
            queue_alloc_window_secs: 300,
            queue_max_pending: 30,
            queue_advance_cooldown_secs: 5,
            catalog_cache_ttl_secs: 300,
            cover_copy_batch_timeout_secs: 10,
            play_cooldown_secs: 900,
            play_record_concurrency: DEFAULT_PLAY_RECORD_CONCURRENCY,
            jukebox_base_url: "https://hachimi.world/vrc/jukebox".to_string(),
        }
    }
}

impl VrcCfg {
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        if config.get("vrc")?.is_some() {
            config.get_and_parse::<VrcCfg>("vrc")
        } else {
            Ok(Self::default())
        }
    }
}

/// Shared runtime state for the VRChat gateway held on [crate::web::state::AppState].
/// @since 261217
pub struct VrcRuntime {
    pub cfg: VrcCfg,
    pub play_semaphore: Arc<Semaphore>,
}

impl VrcRuntime {
    pub fn new(cfg: VrcCfg) -> Self {
        let permits = cfg.play_record_concurrency.max(1);
        Self {
            cfg,
            play_semaphore: Arc::new(Semaphore::new(permits)),
        }
    }
}

/// Closed allowlist of VRChat worlds served by this gateway.
/// Keeping this closed prevents arbitrary user-supplied `world` strings from exploding Redis key
/// space or Prometheus label cardinality.
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VrcWorld {
    VinylLounge,
}

impl VrcWorld {
    pub const DEFAULT: Self = Self::VinylLounge;

    /// Parses an optional `world` query parameter. Missing or blank values default to
    /// [VrcWorld::VinylLounge]; unknown slugs are rejected.
    pub fn parse(raw: Option<&str>) -> Result<Self, VrcError> {
        match raw.map(str::trim) {
            None | Some("") => Ok(Self::DEFAULT),
            Some(s) if s.eq_ignore_ascii_case("vinyl_lounge") => Ok(Self::VinylLounge),
            Some(_) => Err(VrcError::InvalidWorld),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VinylLounge => "vinyl_lounge",
        }
    }

    /// Configured music wall channels for this world.
    pub const fn channels(self) -> &'static [VrcChannel] {
        match self {
            Self::VinylLounge => &[VrcChannel::Hot, VrcChannel::Recommend, VrcChannel::Recent],
        }
    }

    /// Physical vinyl slots displayed on the wall per channel bank.
    pub const fn wall_size(self) -> usize {
        match self {
            Self::VinylLounge => 20,
        }
    }

    /// Number of rotating banks in the ring buffer (4 banks = 80 flat slots per channel,
    /// eliminating 2-bank ABA overwrite races under rapid refreshes).
    pub const fn channel_banks(self) -> usize {
        match self {
            Self::VinylLounge => 4,
        }
    }

    /// Total flat slot count across all banks for a channel.
    pub const fn total_channel_slots(self) -> usize {
        self.wall_size() * self.channel_banks()
    }

    /// Number of fixed random-playback slots (#1660).
    pub const fn random_slots(self) -> usize {
        match self {
            Self::VinylLounge => 8,
        }
    }

    /// Number of auto-allocated QR-code queue rooms (#1655).
    pub const fn queue_rooms(self) -> usize {
        match self {
            Self::VinylLounge => 128,
        }
    }

    /// Number of rotating audio/cover slots per queue room.
    pub const fn queue_slots(self) -> usize {
        match self {
            Self::VinylLounge => 2,
        }
    }
}

/// Closed allowlist of wall channels.
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VrcChannel {
    Hot,
    Recommend,
    Recent,
}

impl VrcChannel {
    pub fn parse(raw: &str) -> Result<Self, VrcError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "hot" => Ok(Self::Hot),
            "recommend" => Ok(Self::Recommend),
            "recent" => Ok(Self::Recent),
            _ => Err(VrcError::InvalidChannel),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hot => "hot",
            Self::Recommend => "recommend",
            Self::Recent => "recent",
        }
    }

    pub const fn title(self) -> &'static str {
        match self {
            Self::Hot => "本周热榜",
            Self::Recommend => "实时推荐",
            Self::Recent => "最新发布",
        }
    }

    pub const fn play_scene(self) -> play::VrchatPlayScene {
        match self {
            Self::Hot => play::VrchatPlayScene::ChannelHot,
            Self::Recommend => play::VrchatPlayScene::ChannelRecommend,
            Self::Recent => play::VrchatPlayScene::ChannelRecent,
        }
    }
}

/// Typed domain errors for the VRChat gateway.
/// @since 261217
#[derive(Debug, thiserror::Error)]
pub enum VrcError {
    #[error("Unknown VRChat world")]
    InvalidWorld,
    #[error("Unknown channel")]
    InvalidChannel,
    #[error("Invalid slot index")]
    InvalidSlot,
    #[error("Invalid room index")]
    InvalidRoom,
    #[error("Invalid room PIN")]
    InvalidPin,
    #[error("Too many failed PIN attempts for this room")]
    PinRateLimited,
    #[error("Queue advance requested too frequently")]
    AdvanceCooldown,
    #[error("Queue room expired or not allocated")]
    RoomNotFound,
    #[error("All queue rooms are currently occupied")]
    RoomsFull,
    #[error("Too many room allocation requests from this IP")]
    AllocRateLimited,
    #[error("Room queue is full")]
    QueueFull,
    #[error("Resource is busy, please retry")]
    LockBusy,
    #[error("Invalid song id")]
    InvalidSongId,
    #[error("Song not found")]
    SongNotFound,
    #[error("Song is not eligible for VRChat playback")]
    SongNotEligible,
    #[error("No eligible songs available in catalog")]
    EmptyCatalog,
    #[error("Invalid API version")]
    InvalidVersion,
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}

/// Validates the optional `v` wire-contract version parameter (defaults to `1`).
pub fn validate_api_version(version: Option<u8>) -> Result<u8, VrcError> {
    match version.unwrap_or(1) {
        1 => Ok(1),
        _ => Err(VrcError::InvalidVersion),
    }
}

/// Minimal slot binding persisted in Redis so `GET .../audio` resolves with a single Redis GET.
/// @since 261217
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSlot {
    pub slot: usize,
    pub wall_index: Option<usize>,
    pub song_id: SongId,
    pub display_id: String,
    pub title: String,
    pub artist: String,
    pub origin_title: String,
    pub duration_secs: i32,
    pub play_count: i64,
    pub like_count: i64,
    pub tags: Vec<String>,
    pub audio_format: String,
    pub audio_url: String,
    pub cover_url: String,
    pub cover_rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain: Option<f32>,
    pub bound_at: i64,
}

/// Minimal Udon-friendly track object returned in `/vrc/*` JSON payloads.
/// Additive-only evolution: never remove or rename existing keys.
/// @since 261217
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VrcTrackItem {
    pub slot: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_index: Option<usize>,
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub artist: String,
    pub origin_title: String,
    pub duration_secs: i32,
    pub play_count: i64,
    pub like_count: i64,
    pub tags: Vec<String>,
    pub audio_format: String,
    pub cover_rev: String,
    /// Single canonical ReplayGain field (dB). Omitted when unavailable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_gain: Option<f32>,
}

impl From<&StoredSlot> for VrcTrackItem {
    fn from(slot: &StoredSlot) -> Self {
        Self {
            slot: slot.slot,
            wall_index: slot.wall_index,
            id: slot.song_id,
            display_id: slot.display_id.clone(),
            title: slot.title.clone(),
            artist: slot.artist.clone(),
            origin_title: slot.origin_title.clone(),
            duration_secs: slot.duration_secs,
            play_count: slot.play_count,
            like_count: slot.like_count,
            tags: slot.tags.clone(),
            audio_format: slot.audio_format.clone(),
            cover_rev: slot.cover_rev.clone(),
            replay_gain: slot.replay_gain,
        }
    }
}

/// Extracts the lowercase audio file extension (`mp3`, `flac`, `aac`, etc.) from a URL.
pub fn extract_audio_format(audio_url: &str) -> String {
    let path = url::Url::parse(audio_url)
        .ok()
        .map(|u| u.path().to_string())
        .unwrap_or_else(|| audio_url.split(['?', '#']).next().unwrap_or("").to_string());

    path.rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .filter(|ext| !ext.is_empty() && ext.len() <= 8)
        .unwrap_or_else(|| "unknown".to_string())
}

/// The file of a song for VRChat: the uploaded one if it is an MP3, else its MP3 variant once that exists.
/// @since 261230
pub fn vrc_file<'a>(audio_url: &'a str, variants: &'a [AudioVariant]) -> &'a str {
    if extract_audio_format(audio_url) == "mp3" {
        return audio_url;
    }
    variants
        .iter()
        .find(|x| x.quality == AudioQuality::High.as_str())
        .map_or(audio_url, |x| x.url.as_str())
}

/// Replaces `file_url` of the songs with their [vrc_file].
pub(super) async fn with_vrc_files(pool: &PgPool, mut songs: Vec<Song>) -> sqlx::Result<Vec<Song>> {
    let variants = audio_variant::list_current(pool, &songs).await?;
    for song in &mut songs {
        if let Some(variants) = variants.get(&song.id) {
            song.file_url = vrc_file(&song.file_url, variants).to_string();
        }
    }
    Ok(songs)
}

/// Returns whether a song is safe and playable in VRChat under the active `mp3_only` policy.
pub fn is_eligible_song(song: &PublicSongDetail, mp3_only: bool) -> bool {
    song.is_public()
        && song.explicit != Some(true)
        && is_playable_file(vrc_file(&song.audio_url, &song.audio_variants), mp3_only)
}

/// Whether VRChat's players can open this file under the active `mp3_only` policy.
pub fn is_playable_file(audio_url: &str, mp3_only: bool) -> bool {
    if audio_url.trim().is_empty() {
        return false;
    }
    let fmt = extract_audio_format(audio_url);
    if mp3_only {
        fmt == "mp3"
    } else {
        matches!(fmt.as_str(), "mp3" | "flac" | "aac" | "m4a")
    }
}

/// Short deterministic revision token for a cover URL so Udon skips re-downloading unchanged covers.
pub fn compute_cover_rev(cover_url: &str) -> String {
    if cover_url.trim().is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(cover_url.as_bytes());
    hex::encode(&digest[..4])
}

/// Converts a [PublicSongDetail] into a [StoredSlot] ready for Redis persistence.
pub fn song_to_stored_slot(
    song: &PublicSongDetail,
    slot: usize,
    wall_index: Option<usize>,
    bound_at: i64,
) -> StoredSlot {
    let origin_title = song
        .origin_infos
        .iter()
        .find_map(|info| {
            info.origin_work
                .as_ref()
                .map(|w| w.display_title.as_str())
                .or(info.title.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();

    let tags = song
        .tags
        .iter()
        .take(5)
        .map(|t| t.name.clone())
        .collect();

    let audio_url = vrc_file(&song.audio_url, &song.audio_variants);
    StoredSlot {
        slot,
        wall_index,
        song_id: song.id,
        display_id: song.display_id.clone(),
        title: song.title.clone(),
        artist: song.uploader_name.clone(),
        origin_title,
        duration_secs: song.duration_seconds,
        play_count: song.play_count,
        like_count: song.like_count,
        tags,
        audio_format: extract_audio_format(audio_url),
        audio_url: audio_url.to_string(),
        cover_url: song.cover_url.clone(),
        cover_rev: compute_cover_rev(&song.cover_url),
        replay_gain: song.gain.filter(|g| g.is_finite()),
        bound_at,
    }
}

/// Returns a Redis-cached list of all public, non-hidden, non-explicit eligible song IDs for
/// true uniform random sampling (replacing PostgreSQL `TABLESAMPLE SYSTEM_ROWS` physical-page
/// clustering and eliminating redundant per-refresh `is_private` DB round-trips).
pub async fn get_eligible_catalog_ids(state: &AppState) -> Result<Vec<SongId>, VrcError> {
    let mp3_only = state.vrc.cfg.mp3_only;
    let cache_key = format!("vrc:catalog:eligible_ids:{}", if mp3_only { "mp3" } else { "all" });
    let mut redis = state.redis_conn.clone();

    if let Some(raw) = redis
        .get::<_, Option<String>>(&cache_key)
        .await
        .map_err(anyhow::Error::from)?
    {
        if let Ok(ids) = serde_json::from_str::<Vec<i64>>(&raw) {
            return Ok(ids.into_iter().map(SongId).collect());
        }
    }

    let _guard = state
        .red_lock
        .lock_with_timeout("vrc:catalog:eligible_ids:lock", Duration::from_secs(5))
        .await
        .map_err(VrcError::Internal)?;

    if let Some(raw) = redis
        .get::<_, Option<String>>(&cache_key)
        .await
        .map_err(anyhow::Error::from)?
    {
        if let Ok(ids) = serde_json::from_str::<Vec<i64>>(&raw) {
            return Ok(ids.into_iter().map(SongId).collect());
        }
    }

    let songs = song::list_all_public(&state.sql_pool)
        .await
        .map_err(anyhow::Error::from)?;
    let songs = with_vrc_files(&state.sql_pool, songs)
        .await
        .map_err(anyhow::Error::from)?;
    let ids: Vec<i64> = songs
        .into_iter()
        .filter(|s| s.explicit != Some(true) && is_playable_file(&s.file_url, mp3_only))
        .map(|s| s.id.0)
        .collect();

    if !ids.is_empty() {
        let ttl = state.vrc.cfg.catalog_cache_ttl_secs.max(1);
        if let Ok(json) = serde_json::to_string(&ids) {
            let _: Result<(), _> = redis.set_ex(&cache_key, json, ttl).await;
        }
    }

    Ok(ids.into_iter().map(SongId).collect())
}

/// Maps ring-buffer bank index (`0..4`) to its wire label (`"a"`..`"d"`).
pub const fn bank_label(bank: usize) -> &'static str {
    match bank {
        0 => "a",
        1 => "b",
        2 => "c",
        3 => "d",
        _ => "a",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::user::UserId;
    use chrono::Utc;

    fn sample_song(audio_url: &str, explicit: Option<bool>, is_hidden: bool) -> PublicSongDetail {
        PublicSongDetail {
            id: SongId(42),
            display_id: "JM-TEST-001".to_string(),
            title: "Test Track".to_string(),
            subtitle: String::new(),
            description: String::new(),
            tags: vec![],
            duration_seconds: 180,
            lyrics: String::new(),
            audio_url: audio_url.to_string(),
            cover_url: "https://storage.hachimi.world/images/cover/deadbeef.webp".to_string(),
            production_crew: vec![],
            creation_type: 1,
            origin_infos: vec![],
            uploader_uid: UserId(1),
            uploader_name: "Creator".to_string(),
            play_count: 100,
            like_count: 20,
            external_links: vec![],
            create_time: Utc::now(),
            release_time: Utc::now(),
            gain: Some(-7.25),
            explicit,
            is_private: false,
            is_hidden,
            audio_variants: vec![],
        }
    }

    #[test]
    fn private_song_is_not_vrc_eligible() {
        let mut s = sample_song("https://storage.hachimi.world/songs/1.mp3", Some(false), false);
        assert!(is_eligible_song(&s, true));
        s.is_private = true;
        assert!(!is_eligible_song(&s, true));
        assert!(!is_eligible_song(&s, false));
    }

    #[test]
    fn world_allowlist_defaults_and_rejects_unknown() {
        assert_eq!(VrcWorld::parse(None).unwrap(), VrcWorld::VinylLounge);
        assert_eq!(VrcWorld::parse(Some("")).unwrap(), VrcWorld::VinylLounge);
        assert_eq!(
            VrcWorld::parse(Some("  VINYL_LOUNGE ")).unwrap(),
            VrcWorld::VinylLounge
        );
        assert!(matches!(
            VrcWorld::parse(Some("arbitrary_attacker_slug")),
            Err(VrcError::InvalidWorld)
        ));
    }

    #[test]
    fn channel_allowlist_parses_known_only() {
        assert_eq!(VrcChannel::parse("hot").unwrap(), VrcChannel::Hot);
        assert_eq!(VrcChannel::parse("RECOMMEND").unwrap(), VrcChannel::Recommend);
        assert_eq!(VrcChannel::parse("recent").unwrap(), VrcChannel::Recent);
        assert!(matches!(
            VrcChannel::parse("chart"),
            Err(VrcError::InvalidChannel)
        ));
    }

    #[test]
    fn eligibility_respects_mp3_only_hidden_and_explicit() {
        let mp3 = sample_song("https://storage.hachimi.world/songs/a.mp3", None, false);
        let flac = sample_song("https://storage.hachimi.world/songs/a.flac", None, false);
        let explicit = sample_song("https://storage.hachimi.world/songs/a.mp3", Some(true), false);
        let hidden = sample_song("https://storage.hachimi.world/songs/a.mp3", None, true);
        let empty = sample_song("", None, false);

        assert!(is_eligible_song(&mp3, true));
        assert!(!is_eligible_song(&flac, true));
        assert!(is_eligible_song(&flac, false));
        assert!(!is_eligible_song(&explicit, false));
        assert!(!is_eligible_song(&hidden, false));
        assert!(!is_eligible_song(&empty, false));
    }

    #[test]
    fn a_song_that_is_no_mp3_is_played_from_its_mp3_variant() {
        let mut song = sample_song("https://storage.hachimi.world/songs/a.flac", None, false);
        song.audio_variants = vec![AudioVariant {
            quality: "high".to_string(),
            url: "https://storage.hachimi.world/songs/b.mp3".to_string(),
            bitrate_kbps: 320,
            size_bytes: 1,
        }];
        assert!(is_eligible_song(&song, true));
        let stored = song_to_stored_slot(&song, 0, None, 0);
        assert_eq!(stored.audio_url, "https://storage.hachimi.world/songs/b.mp3");
        assert_eq!(stored.audio_format, "mp3");

        // An uploaded MP3 is always used as it is
        song.audio_url = "https://storage.hachimi.world/songs/a.mp3".to_string();
        assert_eq!(song_to_stored_slot(&song, 0, None, 0).audio_url, song.audio_url);
    }

    #[test]
    fn track_item_wire_contract_uses_single_replay_gain_field() {
        let song = sample_song("https://storage.hachimi.world/songs/a.mp3", None, false);
        let stored = song_to_stored_slot(&song, 25, Some(5), 1700000000);
        let item = VrcTrackItem::from(&stored);
        let val = serde_json::to_value(&item).unwrap();

        assert_eq!(val["slot"], 25);
        assert_eq!(val["wall_index"], 5);
        assert_eq!(val["display_id"], "JM-TEST-001");
        assert_eq!(val["audio_format"], "mp3");
        assert_eq!(val["replay_gain"], -7.25);
        assert!(val.get("gain_db").is_none());
        assert!(val.get("gain").is_none());
        assert_eq!(val["cover_rev"].as_str().unwrap().len(), 8);

        let mut nan_song = sample_song("https://storage.hachimi.world/songs/a.mp3", None, false);
        nan_song.gain = Some(f32::NAN);
        let nan_stored = song_to_stored_slot(&nan_song, 0, None, 1700000000);
        assert_eq!(nan_stored.replay_gain, None);
    }
}
