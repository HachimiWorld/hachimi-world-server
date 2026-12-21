//! Creator analytics endpoints under `/api/creator`.
//!
//! All endpoints require authentication (`Claims`) and strictly scope queries to `claims.uid()`
//! (`songs.uploader_uid`) — never accepting an arbitrary user ID parameter and never filtering
//! by the `creators` JMID table.

use crate::db::song::SongId;
use crate::service::creator_analytics::{
    self, AnalyticsRange, CreatorAnalyticsOverviewResp, CreatorSongAnalyticsResp,
};
use crate::web::jwt::Claims;
use crate::web::result::WebResult;
use crate::web::routes::since;
use crate::web::state::AppState;
use crate::{err, ok};
use aide::axum::ApiRouter;
use aide::axum::routing::get_with;
use axum::extract::{Query, State};
use serde::{Deserialize, Serialize};

pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/analytics/overview", get_with(overview, since("261218")))
        .api_route("/analytics/song", get_with(song, since("261218")))
}

/// @since 261218
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OverviewReq {
    /// Time window: `"7d"`, `"30d"` (default), or `"all"`. Unknown values default to `"30d"`.
    #[serde(default)]
    pub range: Option<String>,
}

/// @since 261218
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongAnalyticsReq {
    pub song_id: SongId,
    /// Time window: `"7d"`, `"30d"` (default), or `"all"`. Unknown values default to `"30d"`.
    #[serde(default)]
    pub range: Option<String>,
}

/// Returns aggregated playback and source analytics across all songs uploaded by the signed-in user.
/// @since 261218
async fn overview(
    claims: Claims,
    State(mut state): State<AppState>,
    Query(req): Query<OverviewReq>,
) -> WebResult<CreatorAnalyticsOverviewResp> {
    let range = AnalyticsRange::parse_lenient(req.range.as_deref());
    let resp = creator_analytics::get_overview(
        &mut state.redis_conn,
        &state.red_lock,
        &state.sql_pool,
        claims.uid(),
        range,
    )
    .await?;
    ok!(resp)
}

/// Returns playback and source analytics for a single song owned by the signed-in user.
/// @since 261218
async fn song(
    claims: Claims,
    State(mut state): State<AppState>,
    Query(req): Query<SongAnalyticsReq>,
) -> WebResult<CreatorSongAnalyticsResp> {
    if req.song_id.0 <= 0 {
        err!("not_found", "Song not found");
    }
    let range = AnalyticsRange::parse_lenient(req.range.as_deref());
    let Some(resp) = creator_analytics::get_song_analytics(
        &mut state.redis_conn,
        &state.red_lock,
        &state.sql_pool,
        claims.uid(),
        req.song_id,
        range,
    )
    .await?
    else {
        err!("not_found", "Song not found");
    };
    ok!(resp)
}
