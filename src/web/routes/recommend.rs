//! Recommendation discovery routes (`/api/recommend/*`).
//!
//! New recommendation endpoints live under `/recommend` so future discovery feeds (songs, tags,
//! playlists, origin works, artists, etc.) share one cohesive namespace.
//!
//! @since 261216

use crate::service::creator_recommend::{self, RecommendedCreatorItem};
use crate::web::extractors::XRealIP;
use crate::web::jwt::OptionalClaims;
use crate::web::result::WebResult;
use crate::web::routes::since;
use crate::web::state::AppState;
use crate::{err, ok};
use aide::axum::routing::get_with;
use aide::axum::ApiRouter;
use async_backtrace::framed;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};

const DEFAULT_CREATORS_LIMIT: i64 = 8;
const MAX_CREATORS_LIMIT: i64 = 30;
const MAX_SEED_BYTES: usize = 64;

/// @since 261216
pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new().api_route("/creators", get_with(creators, since("261216")))
}

/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecommendCreatorsReq {
    /// Number of creators to return (1..=30, default 8).
    pub limit: Option<i64>,
    /// Optional client-chosen refresh seed (e.g. in-place "换一批" rotation), at most 64 bytes.
    pub seed: Option<String>,
}

/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecommendCreatorsResp {
    pub items: Vec<RecommendedCreatorItem>,
}

/// Returns recommended creators together with up to 3 representative songs each.
///
/// Creators are derived strictly from users with >= 1 public, non-hidden song (`songs.uploader_uid`),
/// not from the `creators` table (which only tracks custom JMID prefix reservations).
/// Works for both signed-in users (`user.is_following` populated, self excluded) and guests.
#[framed]
async fn creators(
    claims: OptionalClaims,
    ip: XRealIP,
    state: State<AppState>,
    Query(req): Query<RecommendCreatorsReq>,
) -> WebResult<RecommendCreatorsResp> {
    let limit = req.limit.unwrap_or(DEFAULT_CREATORS_LIMIT);
    if !(1..=MAX_CREATORS_LIMIT).contains(&limit) {
        err!(
            "invalid_limit",
            "Limit must be between 1 and {MAX_CREATORS_LIMIT}"
        )
    }

    if let Some(ref seed) = req.seed {
        if seed.len() > MAX_SEED_BYTES {
            err!("invalid_seed", "Seed must be at most {MAX_SEED_BYTES} bytes")
        }
    }

    let viewer_uid = claims.0.map(|c| c.uid());
    let items = creator_recommend::recommend_creators(
        &state,
        viewer_uid,
        &ip.0,
        req.seed.as_deref(),
        limit as usize,
    )
    .await?;

    ok!(RecommendCreatorsResp { items })
}
