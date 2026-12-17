use crate::db::user::UserId;
use crate::service::analytics;
use crate::util::client_ua::ClientInfo;
use crate::web::state::AppState;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::IntoResponse;
use chrono::Utc;

/// Parsed request-scoped identity and client metadata inserted once by `web_metrics::track_metrics`
/// and reused by inner middleware and handlers (avoiding redundant JWT verification and UA parsing).
///
/// Only for analytics/observability; authorization extractors (`Claims`) still verify tokens independently.
/// @since 261216
#[derive(Debug, Clone)]
pub struct RequestClientContext {
    pub uid: Option<UserId>,
    pub client: ClientInfo,
}

/// Records daily authenticated user activity for non-401/429 `/api/*` requests.
/// Protected by L1 in-memory dedup + L2 Redis dedup marker, so repeat requests cost ~0 I/O.
/// @since 261216
pub async fn track_user_activity(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> impl IntoResponse {
    let ctx = req.extensions().get::<RequestClientContext>().cloned();

    let response = next.run(req).await;

    if let Some(RequestClientContext { uid: Some(uid), client }) = ctx {
        let status = response.status();
        if status != StatusCode::UNAUTHORIZED && status != StatusCode::TOO_MANY_REQUESTS {
            analytics::record_signed_in_activity(
                &state.sql_pool,
                &state.redis_conn,
                &state.daily_seen_cache,
                uid,
                &client,
                false,
                Utc::now(),
            )
            .await;
        }
    }

    response
}
