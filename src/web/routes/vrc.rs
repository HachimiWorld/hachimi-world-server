//! VRChat World integration gateway HTTP routes (internally `/api/vrc/*`, exposed externally
//! as `https://api.hachimi.world/vrc/*` via the production reverse proxy).
//!
//! Mounted on the `/api` router in [crate::web::start_main_server] outside `routes::api_router()`
//! and `openapi.json`, so VRChat's fixed-URL UdonSharp wire contract evolves independently of the
//! mobile/web `WebResponse<T>` API without requiring custom reverse-proxy rules.
//!
//! All endpoints use pure Query parameters (no REST path params, no `.json` suffix) and require
//! only low-cardinality closed-allowlist labels for Prometheus metrics.
//!
//! @since 261217

use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::header::{CACHE_CONTROL, LOCATION};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use tracing::error;

use crate::service::vrc::channel;
use crate::service::vrc::contributors;
use crate::service::vrc::play::{spawn_record_vrc_play, VrchatPlayScene, VrchatPlaySource};
use crate::service::vrc::queue::{self, EnqueueSongReq};
use crate::service::vrc::random;
use crate::service::vrc::{validate_api_version, VrcChannel, VrcError, VrcWorld};
use crate::web::extractors::XRealIP;
use crate::web::state::AppState;

pub const METRIC_VRC_HTTP_REQUESTS_TOTAL: &str = "vrc_http_requests_total";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/channels", get(get_channels))
        .route("/channel/list", get(get_channel_list))
        .route("/channel/refresh", get(refresh_channel))
        .route("/channel/audio", get(get_channel_audio))
        .route("/random/next", get(get_random_next))
        .route("/random/audio", get(get_random_audio))
        .route("/queue/alloc", get(alloc_queue_room))
        .route("/queue/state", get(get_queue_state))
        .route("/queue/next", get(advance_queue_room))
        .route(
            "/queue/enqueue",
            post(enqueue_queue_song).layer(DefaultBodyLimit::max(4 * 1024)),
        )
        .route("/queue/audio", get(get_queue_audio))
        .route("/contributors", get(get_contributors))
}

#[derive(Debug, Deserialize)]
struct WorldQuery {
    #[serde(default)]
    world: Option<String>,
    #[serde(default)]
    v: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct ChannelQuery {
    #[serde(default)]
    world: Option<String>,
    channel: String,
    #[serde(default)]
    v: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct ChannelAudioQuery {
    #[serde(default)]
    world: Option<String>,
    channel: String,
    slot: usize,
    #[serde(default)]
    v: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct RandomSlotQuery {
    #[serde(default)]
    world: Option<String>,
    slot: usize,
    #[serde(default)]
    v: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct QueueStateQuery {
    #[serde(default)]
    world: Option<String>,
    room: usize,
    #[serde(default)]
    v: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct QueueNextQuery {
    #[serde(default)]
    world: Option<String>,
    room: usize,
    after_seq: u64,
    #[serde(default)]
    v: Option<u8>,
}

#[derive(Debug, Deserialize)]
struct QueueAudioQuery {
    #[serde(default)]
    world: Option<String>,
    room: usize,
    slot: usize,
    #[serde(default)]
    v: Option<u8>,
}

pub(super) fn record_http_metric(world: Option<VrcWorld>, endpoint: &'static str, status: StatusCode) {
    let world_label = world.map_or("unknown", VrcWorld::as_str);
    metrics::counter!(
        METRIC_VRC_HTTP_REQUESTS_TOTAL,
        "world" => world_label,
        "endpoint" => endpoint,
        "status" => status.as_u16().to_string(),
    )
    .increment(1);
}

const X_ROBOTS_TAG: HeaderName = HeaderName::from_static("x-robots-tag");

fn json_response<T: serde::Serialize>(
    world: VrcWorld,
    endpoint: &'static str,
    cache_control: &'static str,
    payload: T,
) -> Response {
    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    record_http_metric(Some(world), endpoint, StatusCode::OK);
    resp
}

/// Same as [json_response] but also attaches `X-Robots-Tag: noindex, nofollow` for side-effecting
/// `GET` endpoints (required by VRChat `VRCStringDownloader`) to discourage crawlers from
/// triggering refreshes, random rolls, or room allocations.
fn mutating_get_json_response<T: serde::Serialize>(
    world: VrcWorld,
    endpoint: &'static str,
    payload: T,
) -> Response {
    let mut resp = json_response(world, endpoint, "no-store", payload);
    resp.headers_mut()
        .insert(X_ROBOTS_TAG, HeaderValue::from_static("noindex, nofollow"));
    resp
}

fn is_safe_redirect_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "https" | "http")
        && parsed.host_str().is_some()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

pub(super) fn redirect_response(world: Option<VrcWorld>, endpoint: &'static str, audio_url: &str) -> Response {
    if !is_safe_redirect_url(audio_url) {
        return error_response(
            world,
            endpoint,
            VrcError::Internal(anyhow::anyhow!("Rejected unsafe audio redirect target")),
        );
    }
    match HeaderValue::from_str(audio_url) {
        Ok(loc) => {
            let mut resp = StatusCode::FOUND.into_response();
            resp.headers_mut().insert(LOCATION, loc);
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            record_http_metric(world, endpoint, StatusCode::FOUND);
            resp
        }
        Err(err) => error_response(
            world,
            endpoint,
            VrcError::Internal(anyhow::anyhow!("Invalid audio URL header: {err}")),
        ),
    }
}

pub(super) fn error_response(world: Option<VrcWorld>, endpoint: &'static str, err: VrcError) -> Response {
    let (status, code, msg) = match &err {
        VrcError::InvalidWorld => (StatusCode::BAD_REQUEST, "invalid_world", err.to_string()),
        VrcError::InvalidChannel => (StatusCode::BAD_REQUEST, "invalid_channel", err.to_string()),
        VrcError::InvalidSlot => (StatusCode::BAD_REQUEST, "invalid_slot", err.to_string()),
        VrcError::InvalidRoom => (StatusCode::BAD_REQUEST, "invalid_room", err.to_string()),
        VrcError::InvalidVersion => (StatusCode::BAD_REQUEST, "invalid_version", err.to_string()),
        VrcError::InvalidPin => (StatusCode::FORBIDDEN, "invalid_pin", err.to_string()),
        VrcError::PinRateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "pin_rate_limited",
            err.to_string(),
        ),
        VrcError::AdvanceCooldown => (
            StatusCode::TOO_MANY_REQUESTS,
            "advance_cooldown",
            err.to_string(),
        ),
        VrcError::RoomNotFound => (StatusCode::NOT_FOUND, "room_not_found", err.to_string()),
        VrcError::InvalidSongId => (StatusCode::BAD_REQUEST, "invalid_song_id", err.to_string()),
        VrcError::SongNotFound => (StatusCode::NOT_FOUND, "song_not_found", err.to_string()),
        VrcError::SongNotEligible => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "song_not_eligible",
            err.to_string(),
        ),
        VrcError::QueueFull => (StatusCode::CONFLICT, "queue_full", err.to_string()),
        VrcError::AllocRateLimited => (
            StatusCode::TOO_MANY_REQUESTS,
            "alloc_rate_limited",
            err.to_string(),
        ),
        VrcError::RoomsFull => (
            StatusCode::SERVICE_UNAVAILABLE,
            "rooms_full",
            err.to_string(),
        ),
        VrcError::LockBusy => (
            StatusCode::SERVICE_UNAVAILABLE,
            "lock_busy",
            err.to_string(),
        ),
        VrcError::EmptyCatalog => (
            StatusCode::SERVICE_UNAVAILABLE,
            "empty_catalog",
            err.to_string(),
        ),
        VrcError::Internal(inner) => {
            error!(endpoint, error = ?inner, "Internal error in VRChat gateway");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error".to_string(),
            )
        }
    };

    record_http_metric(world, endpoint, status);
    let mut resp = (status, Json(json!({ "error": code, "message": msg }))).into_response();
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

fn parse_world_and_version(
    world: Option<&str>,
    version: Option<u8>,
) -> Result<VrcWorld, (Option<VrcWorld>, VrcError)> {
    let parsed_world = VrcWorld::parse(world).map_err(|e| (None, e))?;
    validate_api_version(version).map_err(|e| (Some(parsed_world), e))?;
    Ok(parsed_world)
}

async fn get_channels(
    State(state): State<AppState>,
    Query(q): Query<WorldQuery>,
) -> Response {
    const EP: &str = "channels";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match channel::list_channels(&state, world).await {
        Ok(resp) => json_response(world, EP, "no-store", resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn get_channel_list(
    State(state): State<AppState>,
    Query(q): Query<ChannelQuery>,
) -> Response {
    const EP: &str = "channel.list";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    let ch = match VrcChannel::parse(&q.channel) {
        Ok(c) => c,
        Err(e) => return error_response(Some(world), EP, e),
    };
    match channel::get_channel_list(&state, world, ch).await {
        Ok(resp) => json_response(world, EP, "no-store", resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn refresh_channel(
    State(state): State<AppState>,
    Query(q): Query<ChannelQuery>,
) -> Response {
    const EP: &str = "channel.refresh";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    let ch = match VrcChannel::parse(&q.channel) {
        Ok(c) => c,
        Err(e) => return error_response(Some(world), EP, e),
    };
    match channel::refresh_channel(&state, world, ch).await {
        Ok(resp) => mutating_get_json_response(world, EP, resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn get_channel_audio(
    method: Method,
    ip: XRealIP,
    State(state): State<AppState>,
    Query(q): Query<ChannelAudioQuery>,
) -> Response {
    const EP: &str = "channel.audio";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    let ch = match VrcChannel::parse(&q.channel) {
        Ok(c) => c,
        Err(e) => return error_response(Some(world), EP, e),
    };
    let slot = match channel::resolve_channel_audio_slot(&state, world, ch, q.slot).await {
        Ok(s) => s,
        Err(e) => return error_response(Some(world), EP, e),
    };

    // Ignore HEAD probes so AVPro/proxy preflight requests never inflate play counts.
    if method == Method::GET {
        spawn_record_vrc_play(
            &state.vrc.play_semaphore,
            state.redis_conn.clone(),
            state.sql_pool.clone(),
            ip.0,
            slot.song_id,
            VrchatPlaySource {
                world: world.as_str(),
                scene: ch.play_scene(),
                slot: Some(slot.slot),
                room: None,
            },
            state.vrc.cfg.play_cooldown_secs,
        );
    }

    redirect_response(Some(world), EP, &slot.audio_url)
}

async fn get_random_next(
    State(state): State<AppState>,
    Query(q): Query<RandomSlotQuery>,
) -> Response {
    const EP: &str = "random.next";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match random::next_random(&state, world, q.slot).await {
        Ok(resp) => mutating_get_json_response(world, EP, resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn get_random_audio(
    method: Method,
    ip: XRealIP,
    State(state): State<AppState>,
    Query(q): Query<RandomSlotQuery>,
) -> Response {
    const EP: &str = "random.audio";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    let slot = match random::resolve_random_audio_slot(&state, world, q.slot).await {
        Ok(s) => s,
        Err(e) => return error_response(Some(world), EP, e),
    };

    if method == Method::GET {
        spawn_record_vrc_play(
            &state.vrc.play_semaphore,
            state.redis_conn.clone(),
            state.sql_pool.clone(),
            ip.0,
            slot.song_id,
            VrchatPlaySource {
                world: world.as_str(),
                scene: VrchatPlayScene::Random,
                slot: Some(slot.slot),
                room: None,
            },
            state.vrc.cfg.play_cooldown_secs,
        );
    }

    redirect_response(Some(world), EP, &slot.audio_url)
}

async fn alloc_queue_room(
    ip: XRealIP,
    State(state): State<AppState>,
    Query(q): Query<WorldQuery>,
) -> Response {
    const EP: &str = "queue.alloc";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match queue::alloc_room(&state, world, &ip.0).await {
        Ok(resp) => mutating_get_json_response(world, EP, resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn get_queue_state(
    State(state): State<AppState>,
    Query(q): Query<QueueStateQuery>,
) -> Response {
    const EP: &str = "queue.state";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match queue::get_room_state(&state, world, q.room).await {
        Ok(resp) => json_response(world, EP, "no-store", resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn advance_queue_room(
    State(state): State<AppState>,
    Query(q): Query<QueueNextQuery>,
) -> Response {
    const EP: &str = "queue.next";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match queue::advance_room(&state, world, q.room, q.after_seq).await {
        Ok(resp) => mutating_get_json_response(world, EP, resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn enqueue_queue_song(
    ip: XRealIP,
    State(state): State<AppState>,
    Json(req): Json<EnqueueSongReq>,
) -> Response {
    const EP: &str = "queue.enqueue";
    let world = match parse_world_and_version(req.world.as_deref(), req.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match queue::enqueue_song(&state, world, &ip.0, req).await {
        Ok(resp) => json_response(world, EP, "no-store", resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

async fn get_queue_audio(
    method: Method,
    ip: XRealIP,
    State(state): State<AppState>,
    Query(q): Query<QueueAudioQuery>,
) -> Response {
    const EP: &str = "queue.audio";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    let slot = match queue::resolve_queue_audio_slot(&state, world, q.room, q.slot).await {
        Ok(s) => s,
        Err(e) => return error_response(Some(world), EP, e),
    };

    if method == Method::GET {
        spawn_record_vrc_play(
            &state.vrc.play_semaphore,
            state.redis_conn.clone(),
            state.sql_pool.clone(),
            ip.0,
            slot.song_id,
            VrchatPlaySource {
                world: world.as_str(),
                scene: VrchatPlayScene::Queue,
                slot: Some(slot.slot),
                room: Some(q.room),
            },
            state.vrc.cfg.play_cooldown_secs,
        );
    }

    redirect_response(Some(world), EP, &slot.audio_url)
}

async fn get_contributors(
    State(state): State<AppState>,
    Query(q): Query<WorldQuery>,
) -> Response {
    const EP: &str = "contributors";
    let world = match parse_world_and_version(q.world.as_deref(), q.v) {
        Ok(w) => w,
        Err((w, e)) => return error_response(w, EP, e),
    };
    match contributors::get_contributors(&state, world).await {
        Ok(resp) => json_response(world, EP, "public, max-age=3600", resp),
        Err(e) => error_response(Some(world), EP, e),
    }
}

#[cfg(test)]
mod tests {
    use super::is_safe_redirect_url;

    #[test]
    fn redirect_url_guard_rejects_credentials_and_non_http_schemes() {
        assert!(is_safe_redirect_url("https://storage.hachimi.world/songs/a.mp3"));
        assert!(is_safe_redirect_url("http://127.0.0.1:19000/songs/a.mp3"));
        assert!(!is_safe_redirect_url("https://user:pass@storage.hachimi.world/songs/a.mp3"));
        assert!(!is_safe_redirect_url("javascript:alert(1)"));
        assert!(!is_safe_redirect_url("file:///etc/passwd"));
        assert!(!is_safe_redirect_url("/relative/path.mp3"));
    }
}
