//! Recommended creators service: thin coordinator connecting the strategy-agnostic derived
//! snapshot ([pool]), pluggable ranking ([strategy]), batch entity hydration, and real-time
//! ban/hidden visibility filtering.
//!
//! @since 261216

pub mod pool;
pub mod strategy;

use crate::db::follow::FollowDao;
use crate::db::song::SongId;
use crate::db::user::UserId;
use crate::service::creator_recommend::strategy::{
    CreatorRecommendStrategy, DefaultCreatorStrategy, MAX_RETURNED_SONGS_PER_CREATOR,
    RecommendReason, ViewerContext,
};
use crate::service::song::{self, PublicSongDetail};
use crate::service::user::{self, PublicUserProfile};
use crate::util;
use crate::web::state::AppState;
use chrono::{DateTime, Datelike, Timelike, Utc};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

const ANONYMOUS_GROUP_COUNT: u64 = 32;

/// One recommended creator with their profile, total public song count, and 1–3 representative songs.
///
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecommendedCreatorItem {
    /// Public creator profile. `is_following` is `Some(bool)` when authenticated, `None` for guests.
    pub user: PublicUserProfile,
    /// Total number of public, non-hidden songs uploaded by this creator.
    pub public_song_count: i64,
    /// Up to 3 representative songs, with `lyrics`, `audio_url` and `audio_variants` cleared for compact payloads.
    pub songs: Vec<PublicSongDetail>,
    /// Optional low-cardinality badge (currently `newcomer` for first upload within 30 days).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RecommendReason>,
}

/// Computes the current UTC+8 hourly bucket (`YYYYMMDDHH`), e.g. `2026121710`.
pub fn current_hour_bucket(now: DateTime<Utc>) -> i64 {
    let shanghai = now.with_timezone(&chrono_tz::Asia::Shanghai);
    (shanghai.year() as i64) * 1_000_000
        + (shanghai.month() as i64) * 10_000
        + (shanghai.day() as i64) * 100
        + (shanghai.hour() as i64)
}

/// Stable viewer seed key: per-user for signed-in users, 32 buckets for anonymous visitors.
fn build_viewer_seed_key(viewer_uid: Option<UserId>, client_ip: &str) -> String {
    if let Some(uid) = viewer_uid {
        return format!("u:{}", uid.0);
    }
    let group = match util::convert_ip_to_anonymous_uid(client_ip) {
        Ok(anon) => (anon.unsigned_abs() % ANONYMOUS_GROUP_COUNT) + 1,
        Err(_) => {
            let digest = Sha256::digest(client_ip.as_bytes());
            let prefix = u64::from_le_bytes(digest[..8].try_into().unwrap_or([0; 8]));
            (prefix % ANONYMOUS_GROUP_COUNT) + 1
        }
    };
    format!("a:{group}")
}

/// Fetches up to `limit` recommended creators using the default strategy.
///
/// @since 261216
pub async fn recommend_creators(
    state: &AppState,
    viewer_uid: Option<UserId>,
    client_ip: &str,
    client_seed: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<RecommendedCreatorItem>> {
    recommend_creators_with_strategy(
        state,
        &DefaultCreatorStrategy,
        viewer_uid,
        client_ip,
        client_seed,
        limit,
    )
    .await
}

/// Fetches up to `limit` recommended creators using a caller-supplied [CreatorRecommendStrategy].
pub async fn recommend_creators_with_strategy<S: CreatorRecommendStrategy>(
    state: &AppState,
    strategy: &S,
    viewer_uid: Option<UserId>,
    client_ip: &str,
    client_seed: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<RecommendedCreatorItem>> {
    if limit == 0 {
        return Ok(Vec::new());
    }

    let now = Utc::now();
    let snapshot = pool::get_or_build_snapshot(state, now).await?;
    if snapshot.creators.is_empty() {
        return Ok(Vec::new());
    }

    let followed_uids: HashSet<UserId> = match viewer_uid {
        Some(vid) => {
            let all_uids: Vec<UserId> = snapshot.creators.iter().map(|c| c.uid).collect();
            FollowDao::filter_followed_by(&state.sql_pool, vid, &all_uids).await?
        }
        None => HashSet::new(),
    };

    let ctx = ViewerContext {
        viewer_uid,
        viewer_seed_key: build_viewer_seed_key(viewer_uid, client_ip),
        followed_uids: followed_uids.clone(),
        hour_bucket: current_hour_bucket(now),
        client_seed: client_seed.unwrap_or_default().to_string(),
    };

    let ranked = strategy.rank(&snapshot, &ctx, now);
    hydrate_visible_creators(state, &ranked, viewer_uid, &followed_uids, limit).await
}

/// Hydrates ranked picks in bounded batches until `limit` real-time-visible creators are gathered,
/// filtering out banned users and hidden songs (with backfill from cached Top-5 candidates).
async fn hydrate_visible_creators(
    state: &AppState,
    ranked: &[strategy::CreatorPick],
    viewer_uid: Option<UserId>,
    followed_uids: &HashSet<UserId>,
    limit: usize,
) -> anyhow::Result<Vec<RecommendedCreatorItem>> {
    let mut items = Vec::with_capacity(limit);
    let mut scan_pos = 0usize;

    while items.len() < limit && scan_pos < ranked.len() {
        let remaining = limit - items.len();
        let batch_len = (remaining + 4).min(ranked.len() - scan_pos);
        let slice = &ranked[scan_pos..scan_pos + batch_len];
        scan_pos += batch_len;

        let batch_uids: Vec<UserId> = slice.iter().map(|c| c.uid).collect();
        let batch_song_ids: Vec<SongId> = slice
            .iter()
            .flat_map(|c| c.representative_song_ids.iter().copied())
            .unique()
            .collect();

        let (profiles, public_songs) = tokio::try_join!(
            user::get_common_user_profile(state.redis_conn.clone(), &state.sql_pool, &batch_uids),
            song::get_public_detail_with_cache(
                state.redis_conn.clone(),
                &state.sql_pool,
                &batch_song_ids,
            ),
        )?;

        for pick in slice {
            let Some(mut profile) = profiles.get(&pick.uid).cloned() else {
                continue;
            };
            if profile.is_banned {
                continue;
            }

            let (songs, visible_candidate_count) =
                pick_visible_songs(&pick.representative_song_ids, pick.uid, &public_songs);
            if songs.is_empty() {
                continue;
            }

            // For small catalogs fitting inside the cached candidate slice, reflect real-time hides.
            let effective_song_count =
                if pick.public_song_count <= pick.representative_song_ids.len() as i64 {
                    visible_candidate_count as i64
                } else {
                    pick.public_song_count
                };

            profile.is_following = viewer_uid.map(|_| followed_uids.contains(&pick.uid));
            profile.is_followed_by = None;

            items.push(RecommendedCreatorItem {
                user: profile,
                public_song_count: effective_song_count,
                songs,
                reason: pick.reason,
            });

            if items.len() >= limit {
                break;
            }
        }
    }

    Ok(items)
}

fn pick_visible_songs(
    candidate_ids: &[SongId],
    expected_uploader: UserId,
    public_songs: &HashMap<SongId, PublicSongDetail>,
) -> (Vec<PublicSongDetail>, usize) {
    let visible: Vec<PublicSongDetail> = candidate_ids
        .iter()
        .filter_map(|id| public_songs.get(id).cloned())
        .filter(|s| s.uploader_uid == expected_uploader)
        .collect();
    let visible_count = visible.len();
    let returned = visible
        .into_iter()
        .take(MAX_RETURNED_SONGS_PER_CREATOR)
        .map(trim_song_for_list)
        .collect();
    (returned, visible_count)
}

fn trim_song_for_list(mut data: PublicSongDetail) -> PublicSongDetail {
    data.description = data.description.chars().take(128).collect();
    data.lyrics.clear();
    data.audio_url.clear();
    data.audio_variants.clear();
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anonymous_viewer_key_handles_valid_and_invalid_ips() {
        assert!(build_viewer_seed_key(None, "203.0.113.42").starts_with("a:"));
        assert!(build_viewer_seed_key(None, "not-an-ip").starts_with("a:"));
        assert_eq!(build_viewer_seed_key(Some(UserId(7)), "127.0.0.1"), "u:7");
    }
}
