//! Routes of [crate::service::vrc::v2], mounted under `/vrc/v2` next to the first generation.
//!
//! `world` only labels statistics here. A world this server does not know works the same and is
//! counted as `other`, so building a new world does not need a server release.
//!
//! @since 261227

use axum::Router;
use axum::extract::{Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Deserialize;

use crate::db::song::SongId;
use crate::service::vrc::play::{
    OTHER_WORLD, VrchatPlayScene, VrchatPlaySource, spawn_record_vrc_play,
};
use crate::service::vrc::{VrcError, VrcWorld, v2};
use crate::web::extractors::XRealIP;
use crate::web::routes::vrc::{error_response, record_http_metric, redirect_response};
use crate::web::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/catalog", get(get_catalog))
        .route("/audio", get(get_audio))
}

#[derive(Debug, Deserialize)]
struct CatalogQuery {
    #[serde(default)]
    world: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AudioQuery {
    /// Parsed by hand, so that a wrong one is answered with the same JSON as other errors.
    #[serde(default)]
    id: String,
    #[serde(default)]
    world: Option<String>,
}

fn known_world(raw: Option<&str>) -> Option<VrcWorld> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
    VrcWorld::parse(Some(raw)).ok()
}

async fn get_catalog(State(state): State<AppState>, Query(q): Query<CatalogQuery>) -> Response {
    const EP: &str = "v2.catalog";
    let world = known_world(q.world.as_deref());
    match v2::get_catalog(&state).await {
        Ok(body) => {
            let mut resp = (StatusCode::OK, body).into_response();
            resp.headers_mut().insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            resp.headers_mut().insert(
                CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=60"),
            );
            record_http_metric(world, EP, StatusCode::OK);
            resp
        }
        Err(e) => error_response(world, EP, e),
    }
}

async fn get_audio(
    method: Method,
    ip: XRealIP,
    State(state): State<AppState>,
    Query(q): Query<AudioQuery>,
) -> Response {
    const EP: &str = "v2.audio";
    let world = known_world(q.world.as_deref());
    let Ok(id) = q.id.trim().parse().map(SongId) else {
        return error_response(world, EP, VrcError::InvalidSongId);
    };
    let audio_url = match v2::resolve_audio(&state, id).await {
        Ok(url) => url,
        Err(e) => return error_response(world, EP, e),
    };

    // HEAD probes are not plays.
    if method == Method::GET {
        spawn_record_vrc_play(
            &state.vrc.play_semaphore,
            state.redis_conn.clone(),
            state.sql_pool.clone(),
            ip.0,
            id,
            VrchatPlaySource {
                world: world.map_or(OTHER_WORLD, VrcWorld::as_str),
                scene: VrchatPlayScene::Song,
                slot: None,
                room: None,
            },
            state.vrc.cfg.play_cooldown_secs,
        );
    }

    redirect_response(world, EP, &audio_url)
}
