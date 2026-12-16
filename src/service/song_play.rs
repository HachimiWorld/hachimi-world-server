//! Core song playback recording and play-count caching.
//!
//! `song_plays` is an append-only fact log: this module owns the shared envelope
//! (`song_id`, actor, timestamp, [PlayChannel], Redis cooldown deduplication, and optional
//! `user_play_history` sync), while each caller domain defines its own scene and structured
//! `source_extra` payload by implementing [PlaySourceSpec].

use std::time::Duration;
use chrono::Utc;
use redis::aio::ConnectionManager;
use redis::{AsyncCommands, ExistenceCheck, SetExpiry, SetOptions};
use sqlx::PgPool;

use crate::db::song::{ISongDao, SongDao, SongId, SongPlay};
use crate::db::user::UserId;
use crate::db::user_play_history::{IUserPlayHistoryExt, UserPlayHistoryDao};
use crate::service::errors::ServiceResult;
use crate::util::redlock::RedLock;

pub const DEFAULT_TOUCH_COOLDOWN_SECS: u64 = 60;

/// Top-level playback channel registry used as the namespace prefix of `song_plays.source_type`.
///
/// Centralized here so namespaces never collide across domains and downstream analytics / charts
/// have a single source of truth for channel-level filtering (e.g. `LIKE 'app.%'`).
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlayChannel {
    App,
    Vrchat,
    Radio,
    WebPreview,
}

impl PlayChannel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::App => "app",
            Self::Vrchat => "vrchat",
            Self::Radio => "radio",
            Self::WebPreview => "web_preview",
        }
    }
}

/// Producer-owned playback source specification persisted into `song_plays`.
///
/// Each domain (App `/play_history/touch*`, VRChat gateway, FM radio, website preview, etc.)
/// implements this trait for its own strongly typed source struct/enum so `song_play` stays
/// decoupled from upstream domain schemas.
/// @since 261216
pub trait PlaySourceSpec {
    /// Top-level channel prefix (e.g. [PlayChannel::App], [PlayChannel::Vrchat]).
    fn channel(&self) -> PlayChannel;

    /// Low-cardinality scene within the channel (e.g. `"playlist"`, `"home.hot_weekly"`, `"chart"`).
    /// Requiring `&'static str` prevents high-cardinality dynamic values from leaking into `source_type`.
    fn scene(&self) -> &'static str;

    /// Optional low-cardinality structured JSONB context (must be a non-empty JSON object; empty
    /// objects or non-objects are normalized to SQL `NULL`).
    fn extra(&self) -> Option<serde_json::Value> {
        None
    }

    /// Fully qualified namespaced `source_type` written to `song_plays.source_type`.
    fn source_type(&self) -> String {
        format!("{}.{}", self.channel().as_str(), self.scene())
    }
}

/// Actor associated with a play record.
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayActor {
    User(UserId),
    Anonymous(i64),
    /// Shared/server-driven playback without a single user or IP (e.g. VRChat room or FM radio).
    None,
}

/// Redis deduplication cooldown for [record_play].
/// @since 261216
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayCooldown {
    pub key: String,
    pub ttl_secs: u64,
}

impl PlayCooldown {
    /// Preserves the legacy `/play_history/touch*` key format (`play:touch_cooldown:{uid}:{song_id}`).
    pub fn app_touch(actor_key: i64, song_id: SongId) -> Self {
        Self {
            key: format!("play:touch_cooldown:{}:{}", actor_key, song_id),
            ttl_secs: DEFAULT_TOUCH_COOLDOWN_SECS,
        }
    }

    /// Scoped deduplication key for non-app callers (e.g. VRChat 15-30m CD, FM radio channel CD).
    pub fn scoped(scope: &str, subject: &str, song_id: SongId, ttl_secs: u64) -> Self {
        Self {
            key: format!("play:cooldown:{}:{}:{}", scope, subject, song_id),
            ttl_secs,
        }
    }
}

/// Input parameters for [record_play].
/// @since 261216
#[derive(Debug, Clone)]
pub struct RecordPlayParams<S: PlaySourceSpec> {
    pub song_id: SongId,
    pub actor: PlayActor,
    pub source: S,
    pub cooldown: Option<PlayCooldown>,
    /// When `true` and `actor` is [PlayActor::User], also refreshes `user_play_history` atomically.
    pub update_user_history: bool,
}

/// Outcome of [record_play].
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordPlayOutcome {
    Recorded,
    CooldownSkipped,
}

/// Records a song play with optional Redis deduplication and optional `user_play_history` sync.
/// @since 261216
pub async fn record_play<S: PlaySourceSpec>(
    redis: &mut ConnectionManager,
    sql_pool: &PgPool,
    params: RecordPlayParams<S>,
) -> anyhow::Result<RecordPlayOutcome> {
    if let Some(cd) = &params.cooldown {
        if cd.ttl_secs > 0 && is_on_cooldown(redis, &cd.key, cd.ttl_secs).await? {
            return Ok(RecordPlayOutcome::CooldownSkipped);
        }
    }

    let (user_id, anonymous_uid) = match params.actor {
        PlayActor::User(uid) => (Some(uid), None),
        PlayActor::Anonymous(anon_uid) => (None, Some(anon_uid)),
        PlayActor::None => (None, None),
    };

    let row = SongPlay {
        id: 0,
        song_id: params.song_id,
        user_id,
        anonymous_uid,
        create_time: Utc::now(),
        source_type: Some(params.source.source_type()),
        source_extra: normalize_extra(params.source.extra()),
    };

    if let (Some(uid), true) = (user_id, params.update_user_history) {
        let mut tx = sql_pool.begin().await?;
        SongDao::insert_plays(&mut *tx, &[row]).await?;
        UserPlayHistoryDao::delete_and_insert(&mut tx, uid, params.song_id).await?;
        tx.commit().await?;
    } else {
        SongDao::insert_plays(sql_pool, &[row]).await?;
    }

    Ok(RecordPlayOutcome::Recorded)
}

/// Only persists non-empty JSON objects; empty objects or non-objects normalize to SQL `NULL`.
fn normalize_extra(extra: Option<serde_json::Value>) -> Option<serde_json::Value> {
    match extra {
        Some(serde_json::Value::Object(map)) if !map.is_empty() => {
            Some(serde_json::Value::Object(map))
        }
        _ => None,
    }
}

async fn is_on_cooldown(
    redis: &mut ConnectionManager,
    cooldown_key: &str,
    ttl_secs: u64,
) -> anyhow::Result<bool> {
    let cooldown_absent: bool = redis
        .set_options(
            cooldown_key,
            0,
            SetOptions::default()
                .conditional_set(ExistenceCheck::NX)
                .with_expiration(SetExpiry::EX(ttl_secs)),
        )
        .await?;
    Ok(!cooldown_absent)
}

pub async fn get_play_count(
    redis: &mut ConnectionManager,
    red_lock: &RedLock,
    sql_pool: &PgPool,
    song_id: SongId,
) -> ServiceResult<i64, ()> {
    let cache = get_plays_cache(redis, song_id).await?;
    if let Some(x) = cache {
        return Ok(x);
    }

    let guard = red_lock.lock_with_timeout("lock:song_plays", Duration::from_secs(10)).await?;
    let cache = get_plays_cache(redis, song_id).await?;
    if let Some(x) = cache {
        return Ok(x);
    }

    let plays_db = SongDao::count_plays(sql_pool, song_id).await?;
    set_plays_cache(redis, song_id, plays_db).await?;
    drop(guard);
    Ok(plays_db)
}

async fn get_plays_cache(redis: &mut ConnectionManager, song_id: SongId) -> anyhow::Result<Option<i64>> {
    Ok(redis.get(format!("song:plays:{}", song_id)).await?)
}

async fn set_plays_cache(redis: &mut ConnectionManager, song_id: SongId, value: i64) -> anyhow::Result<()> {
    let _: () = redis.set_ex(format!("song:plays:{}", song_id), value, 300).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct DummyVrcChart {
        world: &'static str,
        slot: u8,
    }

    impl PlaySourceSpec for DummyVrcChart {
        fn channel(&self) -> PlayChannel {
            PlayChannel::Vrchat
        }

        fn scene(&self) -> &'static str {
            "chart"
        }

        fn extra(&self) -> Option<serde_json::Value> {
            Some(json!({ "world": self.world, "slot": self.slot }))
        }
    }

    #[test]
    fn play_channel_names_are_stable() {
        assert_eq!(PlayChannel::App.as_str(), "app");
        assert_eq!(PlayChannel::Vrchat.as_str(), "vrchat");
        assert_eq!(PlayChannel::Radio.as_str(), "radio");
        assert_eq!(PlayChannel::WebPreview.as_str(), "web_preview");
    }

    #[test]
    fn play_source_spec_formats_namespaced_source_type() {
        let src = DummyVrcChart {
            world: "hachimi_vinyl_lounge",
            slot: 0,
        };
        assert_eq!(src.source_type(), "vrchat.chart");
        assert_eq!(
            normalize_extra(src.extra()),
            Some(json!({ "world": "hachimi_vinyl_lounge", "slot": 0 }))
        );
    }

    #[test]
    fn normalize_extra_drops_empty_and_non_objects() {
        assert_eq!(normalize_extra(None), None);
        assert_eq!(normalize_extra(Some(json!({}))), None);
        assert_eq!(normalize_extra(Some(json!([]))), None);
        assert_eq!(normalize_extra(Some(json!("raw"))), None);
        assert_eq!(normalize_extra(Some(json!(123))), None);
        assert_eq!(
            normalize_extra(Some(json!({ "slot": 2 }))),
            Some(json!({ "slot": 2 }))
        );
    }
}
