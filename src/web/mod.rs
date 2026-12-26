use crate::web::state::AppState;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use serde::Deserialize;
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tracing::info;

pub mod routes;
pub mod state;

pub mod jwt;
pub mod result;
mod web_metrics;
mod activity;
mod extractors;
pub mod governor;
mod request_id;
mod cors;

#[derive(Deserialize)]
pub struct ServerCfg {
    pub listen: String,
    pub metrics_listen: String,
    pub jwt_secret: String,
    pub allow_origins: Vec<String>,
    pub publish_version_token: String,
    #[serde(default)]
    pub rate_limit: governor::RateLimitCfg,
}

pub async fn run_web_app(
    cfg: ServerCfg,
    app_state: AppState,
    cancel_token: CancellationToken,
) -> anyhow::Result<()> {
    let listener = TcpListener::bind(cfg.listen).await?;

    let (_main_server, _metrics_server) = tokio::join!(
        start_main_server(listener, app_state, cfg.allow_origins, jwt::Keys::new(cfg.jwt_secret.as_bytes()), cfg.publish_version_token, cfg.rate_limit, cancel_token.clone()),
        web_metrics::start_metrics_server(cfg.metrics_listen, cancel_token)
    );

    info!("Web server stopped");
    Ok(())
}


pub async fn start_main_server(
    listener: TcpListener,
    app_state: AppState,
    allow_origins: Vec<String>,
    jwt_keys: jwt::Keys,
    publish_version_token: impl Into<String>,
    rate_limit: governor::RateLimitCfg,
    cancel_token: CancellationToken,
) -> anyhow::Result<()> {
    jwt::initialize_jwt_key(jwt_keys);
    jwt::initialize_version_token(publish_version_token.into());
    info!("HTTP Server started at {}", listener.local_addr()?);

    let allow_origins = allow_origins.iter().map(|x| x.as_str()).collect::<Vec<&str>>();
    // /health stays outside the rate limiter and the metrics layer, so health checks never get
    // a 429 and don't show up in the HTTP metrics. The limiter sits inside the metrics layer, so
    // rejected requests are still counted.
    // Mounted under `/api/vrc` so the production reverse proxy (`api.hachimi.world/<path>` ->
    // `/api/<path>`) exposes `https://api.hachimi.world/vrc/*` without custom proxy rules,
    // while keeping `/vrc/*` outside `routes::api_router()` and `openapi.json`.
    let api = Router::new()
        .nest("/api", routes::router().nest("/vrc", routes::vrc::router().nest("/v2", routes::vrc_v2::router())))
        .route_layer(axum::middleware::from_fn_with_state(
            app_state.clone(),
            activity::track_user_activity,
        ))
        .layer(governor::governor_layer(rate_limit))
        .route_layer(axum::middleware::from_fn(web_metrics::track_metrics));
    let app = Router::new()
        .merge(api)
        .route("/health", get(health))
        .with_state(app_state)
        .layer(request_id::request_id_layer())
        .layer(cors::cors_layer(&allow_origins));

    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            cancel_token.cancelled().await;
            info!("Shutting down web server...");
        })
        .await?;
    Ok(())
}

async fn health() -> impl axum::response::IntoResponse {
    // TODO[refactor]: Check more services
    let mut resp = StatusCode::OK.into_response();
    resp.extensions_mut().insert(request_id::HealthCheckMarker);
    resp
}
