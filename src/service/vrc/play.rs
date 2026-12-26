//! VRChat playback attribution (`PlayChannel::Vrchat`), bounded async backpressure,
//! low-cardinality Prometheus metrics, and isolated per-world `dau_vrchat` HLL.
//!
//! @since 261217

use std::sync::Arc;

use chrono::Utc;
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use serde_json::json;
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tracing::warn;

use crate::db::song::SongId;
use crate::service::song_play::{
    self, PlayActor, PlayChannel, PlayCooldown, PlaySourceSpec, RecordPlayOutcome,
    RecordPlayParams,
};
#[cfg(test)]
use crate::service::vrc::VrcWorld;
use crate::util;

pub const METRIC_VRC_PLAYS_TOTAL: &str = "vrc_plays_total";
pub const METRIC_VRC_DAU: &str = "daily_active_vrchat_user";
/// Label for worlds this server does not know (`/vrc/v2` serves them all the same).
/// @since 261227
pub const OTHER_WORLD: &str = "other";
const DAU_KEY_TTL_SECS: i64 = 48 * 3600;

/// Closed low-cardinality scene within [PlayChannel::Vrchat].
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VrchatPlayScene {
    ChannelHot,
    ChannelRecommend,
    ChannelRecent,
    Random,
    Queue,
    /// Played by song id (`/vrc/v2/audio`).
    /// @since 261227
    Song,
}

impl VrchatPlayScene {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChannelHot => "channel.hot",
            Self::ChannelRecommend => "channel.recommend",
            Self::ChannelRecent => "channel.recent",
            Self::Random => "random",
            Self::Queue => "queue",
            Self::Song => "song",
        }
    }
}

/// Strongly typed [PlaySourceSpec] for VRChat audio redirects.
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VrchatPlaySource {
    /// Slug of a known world or [OTHER_WORLD]. Never text from a request: it becomes a metrics label.
    pub world: &'static str,
    pub scene: VrchatPlayScene,
    /// Slot of the first-generation endpoints.
    pub slot: Option<usize>,
    pub room: Option<usize>,
}

impl PlaySourceSpec for VrchatPlaySource {
    fn channel(&self) -> PlayChannel {
        PlayChannel::Vrchat
    }

    fn scene(&self) -> &'static str {
        self.scene.as_str()
    }

    fn extra(&self) -> Option<serde_json::Value> {
        let mut extra = json!({ "world": self.world });
        if let Some(room) = self.room {
            extra["room"] = json!(room);
        }
        if let Some(slot) = self.slot {
            extra["slot"] = json!(slot);
        }
        Some(extra)
    }
}

pub fn record_vrc_play_metric(world: &'static str, scene: VrchatPlayScene, outcome: &'static str) {
    metrics::counter!(
        METRIC_VRC_PLAYS_TOTAL,
        "world" => world,
        "scene" => scene.as_str(),
        "outcome" => outcome,
    )
    .increment(1);
}

/// Spawns a bounded background task to record a VRChat playback event without adding latency to
/// the `302 Found` audio redirect path.
///
/// When `semaphore` has no available permits, analytics load is shed immediately
/// (`outcome="dropped_backpressure"`) so a burst of VRChat room joins never starves core DB/Redis
/// capacity.
pub fn spawn_record_vrc_play(
    semaphore: &Arc<Semaphore>,
    redis: ConnectionManager,
    sql_pool: PgPool,
    ip: String,
    song_id: SongId,
    source: VrchatPlaySource,
    cooldown_secs: u64,
) -> bool {
    let Ok(permit) = semaphore.clone().try_acquire_owned() else {
        record_vrc_play_metric(source.world, source.scene, "dropped_backpressure");
        return false;
    };

    tokio::spawn(async move {
        let _permit = permit;
        let mut redis = redis;
        record_vrc_play_now(&mut redis, &sql_pool, &ip, song_id, source, cooldown_secs).await;
    });
    true
}

/// Executes the VRChat play write + isolated `dau_vrchat` HLL update.
pub async fn record_vrc_play_now(
    redis: &mut ConnectionManager,
    sql_pool: &PgPool,
    ip: &str,
    song_id: SongId,
    source: VrchatPlaySource,
    cooldown_secs: u64,
) {
    let (actor, subject, valid_ip) = match util::convert_ip_to_anonymous_uid(ip) {
        Ok(anon_uid) => (PlayActor::Anonymous(anon_uid), anon_uid.to_string(), true),
        Err(_) => (PlayActor::None, "unknown".to_string(), false),
    };

    let cooldown = PlayCooldown::scoped(
        "vrchat",
        &format!("{}:{}", source.world, subject),
        song_id,
        cooldown_secs,
    );

    match song_play::record_play(
        redis,
        sql_pool,
        RecordPlayParams {
            song_id,
            actor,
            source,
            cooldown: Some(cooldown),
            update_user_history: false,
        },
    )
    .await
    {
        Ok(RecordPlayOutcome::Recorded) => {
            record_vrc_play_metric(source.world, source.scene, "recorded");
        }
        Ok(RecordPlayOutcome::CooldownSkipped) => {
            record_vrc_play_metric(source.world, source.scene, "cooldown_skipped");
        }
        Err(err) => {
            warn!(
                world = source.world,
                scene = source.scene.as_str(),
                song_id = %song_id,
                error = ?err,
                "Failed to record VRChat song play"
            );
            record_vrc_play_metric(source.world, source.scene, "error");
        }
    }

    // Track VRChat DAU in its own per-world HyperLogLog so App `dau_anonymous` is never polluted.
    // Skip malformed IP strings so invalid headers cannot inflate HLL cardinality.
    if !valid_ip {
        return;
    }
    let dau_key = format!(
        "dau_vrchat:hll:{}:{}",
        source.world,
        Utc::now().date_naive()
    );
    match redis.pfadd::<_, _, bool>(&dau_key, ip).await {
        Ok(added) => {
            let _: Result<bool, _> = redis.expire(&dau_key, DAU_KEY_TTL_SECS).await;
            if added {
                if let Ok(count) = redis.pfcount::<_, i64>(&dau_key).await {
                    metrics::gauge!(METRIC_VRC_DAU, "world" => source.world)
                        .set(count as f64);
                }
            }
        }
        Err(err) => {
            warn!(
                world = source.world,
                error = ?err,
                "Failed to update dau_vrchat HLL"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics_exporter_prometheus::PrometheusBuilder;

    #[test]
    fn vrchat_play_source_formats_channel_scene_and_extra() {
        let ch = VrchatPlaySource {
            world: VrcWorld::VinylLounge.as_str(),
            scene: VrchatPlayScene::ChannelHot,
            slot: Some(3),
            room: None,
        };
        assert_eq!(ch.channel(), PlayChannel::Vrchat);
        assert_eq!(ch.source_type(), "vrchat.channel.hot");
        assert_eq!(
            ch.extra(),
            Some(json!({ "world": "vinyl_lounge", "slot": 3 }))
        );

        let queue = VrchatPlaySource {
            world: VrcWorld::VinylLounge.as_str(),
            scene: VrchatPlayScene::Queue,
            slot: Some(1),
            room: Some(12),
        };
        assert_eq!(queue.source_type(), "vrchat.queue");
        assert_eq!(
            queue.extra(),
            Some(json!({ "world": "vinyl_lounge", "room": 12, "slot": 1 }))
        );
    }

    #[test]
    fn vrc_play_metrics_emit_closed_labels() {
        let recorder = PrometheusBuilder::new().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            record_vrc_play_metric(
                VrcWorld::VinylLounge.as_str(),
                VrchatPlayScene::Random,
                "dropped_backpressure",
            );
            record_vrc_play_metric(
                VrcWorld::VinylLounge.as_str(),
                VrchatPlayScene::ChannelHot,
                "recorded",
            );
        });
        let out = recorder.handle().render();
        assert!(
            out.contains(
                r#"vrc_plays_total{outcome="dropped_backpressure",scene="random",world="vinyl_lounge"} 1"#
            ) || out.contains(
                r#"vrc_plays_total{world="vinyl_lounge",scene="random",outcome="dropped_backpressure"} 1"#
            ),
            "{out}"
        );
        assert!(out.contains("recorded"), "{out}");
    }
}
