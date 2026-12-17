//! Pure, stateless creator ranking strategy operating on [CreatorCatalogSnapshot].
//!
//! No database, Redis, or HTTP I/O lives here. Swapping the recommendation algorithm only
//! requires providing another [CreatorRecommendStrategy] implementation.
//!
//! @since 261216

use crate::db::song::SongId;
use crate::db::user::UserId;
use crate::service::creator_recommend::pool::{
    CreatorCatalogSnapshot, CreatorFacts, CreatorSongFacts,
};
use chrono::{DateTime, TimeDelta, Utc};
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// Number of representative song IDs retained per ranked creator (up to 3 are returned; the extra
/// 2 act as real-time backfill if a track is hidden before the hourly snapshot expires).
pub const MAX_CANDIDATE_SONGS_PER_CREATOR: usize = 5;
pub const MAX_RETURNED_SONGS_PER_CREATOR: usize = 3;

const NEWCOMER_WINDOW_DAYS: i64 = 30;
const RECENT_ACTIVITY_WINDOW_DAYS: i64 = 30;
/// Gentle downweight for creators the viewer already follows (per product decision).
const FOLLOWED_WEIGHT_FACTOR: f64 = 0.65;
/// Temperature scaling the exponential weight curve during weighted random permutation.
const WEIGHT_TEMPERATURE: f64 = 0.35;

/// Optional low-cardinality display badge emitted by a strategy.
///
/// Only emitted when meaningful to the UI (e.g. `newcomer` for first upload within 30 days);
/// clients must treat unknown future values gracefully.
///
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RecommendReason {
    Newcomer,
}

/// Viewer-specific ranking inputs.
#[derive(Debug, Clone)]
pub struct ViewerContext {
    /// Signed-in viewer UID; excluded from results when present.
    pub viewer_uid: Option<UserId>,
    /// Stable viewer key for deterministic hourly rotation (user ID or anonymous bucket).
    pub viewer_seed_key: String,
    /// Subset of snapshot creators already followed by the viewer.
    pub followed_uids: HashSet<UserId>,
    /// Hourly UTC+8 rotation bucket, e.g. `2026121710`.
    pub hour_bucket: i64,
    /// Optional client-supplied refresh seed (e.g. "换一批").
    pub client_seed: String,
}

/// One ranked creator pick produced by [CreatorRecommendStrategy::rank].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatorPick {
    pub uid: UserId,
    pub public_song_count: i64,
    pub reason: Option<RecommendReason>,
    pub representative_song_ids: Vec<SongId>,
}

/// Extension point for creator recommendation algorithms.
///
/// Operates solely on the strategy-agnostic [CreatorCatalogSnapshot] so new ranking models can be
/// plugged in or A/B tested without changing DAOs, Redis cache schemas, or entity hydration.
pub trait CreatorRecommendStrategy: Send + Sync {
    fn rank(
        &self,
        snapshot: &CreatorCatalogSnapshot,
        ctx: &ViewerContext,
        now: DateTime<Utc>,
    ) -> Vec<CreatorPick>;
}

/// Default pragmatic strategy:
/// - Admits every creator with >= 1 public song (excludes self).
/// - Picks representative songs: 1 highest-engagement + 1 latest release (if distinct) + top rest.
/// - Runs one deterministic Efraimidis-Spirakis weighted shuffle across the pool (with a gentle
///   `0.65x` weight for already-followed creators).
/// - Guarantees newcomer visibility: if any newcomer (first upload <= 30d) exists and none landed
///   in the first 3 cards, promotes the highest-ranked newcomer to slot #2 (index 1).
#[derive(Debug, Clone, Default)]
pub struct DefaultCreatorStrategy;

impl DefaultCreatorStrategy {
    /// Log-smoothed single-song quality score (likes weigh more than passive plays).
    pub fn song_score(plays: i64, likes: i64) -> f64 {
        let p = plays.max(0) as f64;
        let l = likes.max(0) as f64;
        (1.0 + p).ln() + 2.5 * (1.0 + l).ln()
    }

    fn select_representative_songs(songs: &[CreatorSongFacts]) -> Vec<SongId> {
        if songs.is_empty() {
            return Vec::new();
        }

        let mut by_score: Vec<(&CreatorSongFacts, f64)> = songs
            .iter()
            .map(|s| (s, Self::song_score(s.plays, s.likes)))
            .collect();
        by_score.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.0.release_time.cmp(&a.0.release_time))
                .then_with(|| b.0.song_id.cmp(&a.0.song_id))
        });

        let signature_id = by_score[0].0.song_id;
        let latest_id = songs
            .iter()
            .max_by(|a, b| {
                a.release_time
                    .cmp(&b.release_time)
                    .then_with(|| a.create_time.cmp(&b.create_time))
                    .then_with(|| a.song_id.cmp(&b.song_id))
            })
            .map(|s| s.song_id);

        let mut picked = Vec::with_capacity(MAX_CANDIDATE_SONGS_PER_CREATOR);
        picked.push(signature_id);
        if let Some(latest) = latest_id {
            if latest != signature_id {
                picked.push(latest);
            }
        }
        for (song, _) in by_score {
            if picked.len() >= MAX_CANDIDATE_SONGS_PER_CREATOR {
                break;
            }
            if !picked.contains(&song.song_id) {
                picked.push(song.song_id);
            }
        }
        picked
    }

    fn creator_score(creator: &CreatorFacts, now: DateTime<Utc>) -> f64 {
        let mut song_scores: Vec<f64> = creator
            .songs
            .iter()
            .map(|s| Self::song_score(s.plays, s.likes))
            .collect();
        song_scores.sort_by(|a, b| b.total_cmp(a));

        let top_n = song_scores.len().min(3);
        let avg_top3 = if top_n > 0 {
            song_scores[..top_n].iter().sum::<f64>() / top_n as f64
        } else {
            0.0
        };
        let max_song = song_scores.first().copied().unwrap_or(0.0);

        let followers = creator.follower_count.max(0) as f64;
        let catalog_bonus = (creator.public_song_count.clamp(0, 10) as f64) * 0.15;
        let recency_bonus = if creator.latest_song_at >= now - TimeDelta::days(RECENT_ACTIVITY_WINDOW_DAYS) {
            1.0
        } else {
            0.0
        };
        let avatar_bonus = if creator.has_avatar { 0.2 } else { 0.0 };

        0.6 * avg_top3
            + 0.25 * max_song
            + 0.5 * (1.0 + followers).ln()
            + catalog_bonus
            + recency_bonus
            + avatar_bonus
    }

    fn make_rng(ctx: &ViewerContext) -> StdRng {
        let mut hasher = Sha256::new();
        hasher.update(b"creator_recommend:v2:");
        hasher.update(ctx.hour_bucket.to_le_bytes());
        hasher.update(b":");
        hasher.update(ctx.viewer_seed_key.as_bytes());
        hasher.update(b":");
        hasher.update(ctx.client_seed.as_bytes());
        let digest: [u8; 32] = hasher.finalize().into();
        StdRng::from_seed(digest)
    }
}

impl CreatorRecommendStrategy for DefaultCreatorStrategy {
    fn rank(
        &self,
        snapshot: &CreatorCatalogSnapshot,
        ctx: &ViewerContext,
        now: DateTime<Utc>,
    ) -> Vec<CreatorPick> {
        let newcomer_cutoff = now - TimeDelta::days(NEWCOMER_WINDOW_DAYS);
        let mut rng = Self::make_rng(ctx);

        // Efraimidis-Spirakis weighted random permutation without replacement:
        // key = ln(u) / weight (larger / closer to 0 ranks earlier).
        let mut keyed: Vec<(f64, CreatorPick)> = snapshot
            .creators
            .iter()
            .filter(|c| !c.songs.is_empty() && ctx.viewer_uid != Some(c.uid))
            .map(|creator| {
                let score = Self::creator_score(creator, now);
                let mut weight = (score * WEIGHT_TEMPERATURE).clamp(-10.0, 20.0).exp();
                if ctx.followed_uids.contains(&creator.uid) {
                    weight *= FOLLOWED_WEIGHT_FACTOR;
                }
                let u: f64 = rng.random_range(f64::EPSILON..1.0);
                let sort_key = u.ln() / weight.max(1e-6);

                let reason = (creator.first_song_at >= newcomer_cutoff)
                    .then_some(RecommendReason::Newcomer);

                (
                    sort_key,
                    CreatorPick {
                        uid: creator.uid,
                        public_song_count: creator.public_song_count,
                        reason,
                        representative_song_ids: Self::select_representative_songs(&creator.songs),
                    },
                )
            })
            .collect();

        keyed.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.uid.cmp(&b.1.uid)));
        let mut picks: Vec<CreatorPick> = keyed.into_iter().map(|(_, pick)| pick).collect();

        // Ensure first-screen newcomer visibility without needing complex multi-bucket matrices:
        // if any newcomer exists and none is already in the top 3, promote the best one to slot #2.
        let top_window = picks.len().min(3);
        let has_early_newcomer = picks[..top_window]
            .iter()
            .any(|p| p.reason == Some(RecommendReason::Newcomer));
        if !has_early_newcomer {
            if let Some(pos) = picks
                .iter()
                .position(|p| p.reason == Some(RecommendReason::Newcomer))
            {
                let newcomer = picks.remove(pos);
                picks.insert(1.min(picks.len()), newcomer);
            }
        }

        picks
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::creator_recommend::PublicCreatorSongRow;
    use crate::service::creator_recommend::pool::build_snapshot;
    use std::collections::HashMap;

    fn row(
        song_id: i64,
        uid: i64,
        days_ago: i64,
        followers: i64,
        has_avatar: bool,
        now: DateTime<Utc>,
    ) -> PublicCreatorSongRow {
        let ts = now - TimeDelta::days(days_ago);
        PublicCreatorSongRow {
            song_id: SongId(song_id),
            uploader_uid: UserId(uid),
            release_time: ts,
            create_time: ts,
            follower_count: followers,
            has_avatar,
        }
    }

    fn base_ctx() -> ViewerContext {
        ViewerContext {
            viewer_uid: None,
            viewer_seed_key: "u:999".to_string(),
            followed_uids: HashSet::new(),
            hour_bucket: 2026121710,
            client_seed: String::new(),
        }
    }

    #[test]
    fn admits_single_song_creators_and_promotes_newcomer_into_first_screen() {
        let now = Utc::now();
        let rows = vec![
            // Single-song newcomer with low engagement
            row(1, 10, 5, 0, false, now),
            // Established high-engagement creators
            row(2, 20, 120, 200, true, now),
            row(3, 30, 100, 180, true, now),
            row(4, 40, 90, 150, true, now),
            row(5, 50, 80, 120, true, now),
        ];
        let plays = HashMap::from([
            (SongId(1), 5),
            (SongId(2), 50_000),
            (SongId(3), 45_000),
            (SongId(4), 40_000),
            (SongId(5), 35_000),
        ]);
        let likes = HashMap::from([(SongId(2), 300), (SongId(3), 250)]);

        let snapshot = build_snapshot(&rows, &plays, &likes, now);
        let picks = DefaultCreatorStrategy.rank(&snapshot, &base_ctx(), now);
        assert_eq!(picks.len(), 5);

        let top3_has_newcomer = picks[..3]
            .iter()
            .any(|p| p.uid == UserId(10) && p.reason == Some(RecommendReason::Newcomer));
        assert!(top3_has_newcomer, "newcomer should appear in first 3 slots");

        // Non-newcomers carry no UI badge (`reason == None`)
        assert!(picks
            .iter()
            .filter(|p| p.uid != UserId(10))
            .all(|p| p.reason.is_none()));
    }

    #[test]
    fn picks_signature_then_latest_then_remaining_top_up_to_five() {
        let now = Utc::now();
        let rows = vec![
            row(1, 100, 200, 10, true, now), // signature
            row(2, 100, 150, 10, true, now),
            row(3, 100, 100, 10, true, now),
            row(4, 100, 80, 10, true, now),
            row(5, 100, 50, 10, true, now),
            row(6, 100, 1, 10, true, now), // latest, low plays
        ];
        let plays = HashMap::from([
            (SongId(1), 10_000),
            (SongId(2), 5_000),
            (SongId(3), 3_000),
            (SongId(4), 2_000),
            (SongId(5), 1_000),
            (SongId(6), 10),
        ]);
        let likes = HashMap::from([(SongId(1), 100)]);

        let snapshot = build_snapshot(&rows, &plays, &likes, now);
        let picks = DefaultCreatorStrategy.rank(&snapshot, &base_ctx(), now);
        assert_eq!(
            picks[0].representative_song_ids,
            vec![SongId(1), SongId(6), SongId(2), SongId(3), SongId(4)]
        );
    }

    #[test]
    fn excludes_self_and_rotates_deterministically_by_seed() {
        let now = Utc::now();
        let rows: Vec<_> = (1..=12).map(|i| row(i, i, 100, 5, true, now)).collect();
        let plays: HashMap<_, _> = (1..=12).map(|i| (SongId(i), 500)).collect();
        let snapshot = build_snapshot(&rows, &plays, &HashMap::new(), now);

        let mut ctx_a = base_ctx();
        ctx_a.viewer_uid = Some(UserId(3));
        let r1 = DefaultCreatorStrategy.rank(&snapshot, &ctx_a, now);
        let r2 = DefaultCreatorStrategy.rank(&snapshot, &ctx_a, now);
        assert_eq!(r1, r2);
        assert!(r1.iter().all(|p| p.uid != UserId(3)));

        let mut ctx_b = ctx_a;
        ctx_b.client_seed = "h1".to_string();
        let r3 = DefaultCreatorStrategy.rank(&snapshot, &ctx_b, now);
        let uids_1: Vec<_> = r1.iter().map(|p| p.uid).collect();
        let uids_3: Vec<_> = r3.iter().map(|p| p.uid).collect();
        assert_ne!(uids_1, uids_3);
    }

    #[test]
    fn gentle_follow_downweight_tilts_unfollowed_ahead_without_removing_followed() {
        let now = Utc::now();
        let rows = vec![row(1, 1, 100, 10, true, now), row(2, 2, 100, 10, true, now)];
        let plays = HashMap::from([(SongId(1), 1_000), (SongId(2), 1_000)]);
        let snapshot = build_snapshot(&rows, &plays, &HashMap::new(), now);

        let mut unfollowed_first = 0;
        let trials = 200;
        for h in 0..trials {
            let ctx = ViewerContext {
                viewer_uid: Some(UserId(999)),
                viewer_seed_key: format!("u:999:{h}"),
                followed_uids: HashSet::from([UserId(1)]),
                hour_bucket: 2026121700 + h,
                client_seed: String::new(),
            };
            let picks = DefaultCreatorStrategy.rank(&snapshot, &ctx, now);
            assert_eq!(picks.len(), 2, "followed creator must still be retained");
            if picks[0].uid == UserId(2) {
                unfollowed_first += 1;
            }
        }
        assert!(
            unfollowed_first > trials / 2 && unfollowed_first < trials,
            "expected gentle tilt toward unfollowed creator, got {unfollowed_first}/{trials}"
        );
    }
}
