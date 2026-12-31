//! Unauthenticated email unsubscribe & token-authenticated preference management endpoints.
//!
//! - `POST /api/email/unsubscribe`: RFC 8058 One-Click Unsubscribe (`List-Unsubscribe-Post: List-Unsubscribe=One-Click`).
//!   Returns HTTP `200 OK` on valid token and HTTP `400 Bad Request` on invalid/expired token.
//! - `GET /api/email/unsubscribe`: Link-scanner safe! Never mutates database state; redirects (`302 Found`)
//!   to the static web preference page (`/account/unsubscribe/?token=...`).
//! - `GET /api/email/preferences_by_token` & `POST /api/email/update_preferences_by_token`: Read and update
//!   email subscription categories from the static web page without requiring account sign-in or exposing PII.

use crate::service::email_preferences::{
    self, append_token_query, delivery_extras_cfg, resolve_unsubscribe_secret, EmailPreferenceItem,
    EmailPreferencesPatch, PreferenceSource,
};
use crate::web::result::WebResult;
use crate::web::routes::since;
use crate::web::state::AppState;
use crate::{err, ok};
use aide::axum::routing::{get_with, post_with};
use aide::axum::ApiRouter;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Json;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use tracing::error;

/// @since 261219
pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .route("/unsubscribe", get(unsubscribe_redirect).post(one_click_unsubscribe))
        .api_route(
            "/preferences_by_token",
            get_with(get_preferences_by_token, since("261219")),
        )
        .api_route(
            "/update_preferences_by_token",
            post_with(update_preferences_by_token, since("261219")),
        )
}

#[derive(Debug, Default, Deserialize)]
struct OptionalTokenQuery {
    token: Option<String>,
}

/// @since 261219
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TokenQueryReq {
    pub token: String,
}

/// @since 261219
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TokenEmailPreferencesResp {
    /// Target scope key of the email link (e.g. `activity_digest`, `comment`, `campaign`).
    pub scope: String,
    pub items: Vec<EmailPreferenceItem>,
}

/// @since 261219
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdateTokenEmailPreferencesReq {
    pub token: String,
    /// Map of category key -> desired enabled state; omitted categories remain unchanged.
    pub updates: BTreeMap<String, bool>,
}

/// `GET /api/email/unsubscribe?token=...`: never mutates state so mail link scanners and anti-phishing
/// crawlers cannot accidentally unsubscribe users. Redirects to the static account page.
async fn unsubscribe_redirect(
    State(state): State<AppState>,
    Query(query): Query<OptionalTokenQuery>,
) -> Response {
    let page_base = delivery_extras_cfg(&state.config)
        .map(|c| c.unsubscribe_page_url)
        .unwrap_or_else(|_| "https://hachimi.world/account/unsubscribe/".to_string());

    let target = match query.token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(token) => append_token_query(&page_base, token),
        None => page_base,
    };
    (StatusCode::FOUND, [(header::LOCATION, target)]).into_response()
}

/// `POST /api/email/unsubscribe?token=...`: RFC 8058 One-Click Unsubscribe.
/// Accepts any request body media type (`application/x-www-form-urlencoded`, `multipart/form-data`, etc.)
/// so Gmail, Apple Mail, Yahoo, and other compliant mail receivers never hit `415 Unsupported Media Type`.
async fn one_click_unsubscribe(
    State(state): State<AppState>,
    Query(query): Query<OptionalTokenQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = query
        .token
        .filter(|s| !s.trim().is_empty())
        .or_else(|| extract_form_token(&headers, &body));

    let Some(token) = token else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "ok": false,
                "data": { "code": "invalid_token", "msg": "Missing unsubscribe token" }
            })),
        )
            .into_response();
    };

    let secret = match resolve_unsubscribe_secret(&state.config) {
        Ok(s) => s,
        Err(e) => {
            error!("Failed to resolve unsubscribe HMAC secret: {e:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "ok": false,
                    "data": { "code": "internal_error", "msg": "Internal server error" }
                })),
            )
                .into_response();
        }
    };

    let claims = match email_preferences::verify_unsubscribe_token_for_user(
        &state.sql_pool,
        &secret,
        &token,
        Utc::now(),
    )
    .await
    {
        Ok(Ok(claims)) => claims,
        Ok(Err(_)) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "ok": false,
                    "data": { "code": "invalid_token", "msg": "Invalid or expired unsubscribe token" }
                })),
            )
                .into_response();
        }
        Err(e) => {
            error!("Failed to verify one-click unsubscribe token: {e:#}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "ok": false,
                    "data": { "code": "internal_error", "msg": "Internal server error" }
                })),
            )
                .into_response();
        }
    };

    if let Err(e) = email_preferences::unsubscribe_scope(
        &state.sql_pool,
        claims.u,
        claims.c,
        PreferenceSource::OneClickPost,
        claims.cid,
    )
    .await
    {
        error!(uid = claims.u.0, "Failed to persist one-click email unsubscribe: {e:#}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "data": { "code": "internal_error", "msg": "Internal server error" }
            })),
        )
            .into_response();
    }

    (StatusCode::OK, Json(json!({ "ok": true }))).into_response()
}

fn extract_form_token(headers: &HeaderMap, body: &Bytes) -> Option<String> {
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !ct.to_ascii_lowercase().starts_with("application/x-www-form-urlencoded") {
        return None;
    }
    serde_urlencoded::from_bytes::<OptionalTokenQuery>(body)
        .ok()
        .and_then(|q| q.token)
        .filter(|s| !s.trim().is_empty())
}

async fn get_preferences_by_token(
    State(state): State<AppState>,
    Query(req): Query<TokenQueryReq>,
) -> WebResult<TokenEmailPreferencesResp> {
    let secret = resolve_unsubscribe_secret(&state.config)?;
    let Ok(claims) = email_preferences::verify_unsubscribe_token_for_user(
        &state.sql_pool,
        &secret,
        &req.token,
        Utc::now(),
    )
    .await?
    else {
        err!("invalid_token", "Invalid or expired unsubscribe token");
    };
    let preferences = email_preferences::get_preferences(&state.sql_pool, claims.u).await?;
    ok!(TokenEmailPreferencesResp {
        scope: claims.c.as_str().to_string(),
        items: preferences.items(),
    })
}

async fn update_preferences_by_token(
    State(state): State<AppState>,
    Json(req): Json<UpdateTokenEmailPreferencesReq>,
) -> WebResult<TokenEmailPreferencesResp> {
    let secret = resolve_unsubscribe_secret(&state.config)?;
    let Ok(claims) = email_preferences::verify_unsubscribe_token_for_user(
        &state.sql_pool,
        &secret,
        &req.token,
        Utc::now(),
    )
    .await?
    else {
        err!("invalid_token", "Invalid or expired unsubscribe token");
    };
    let patch = match EmailPreferencesPatch::try_from_raw(&req.updates) {
        Ok(p) => p,
        Err(unknown) => err!("invalid_category", "Unknown email preference category: {unknown}"),
    };
    let preferences = email_preferences::update_preferences(
        &state.sql_pool,
        claims.u,
        patch,
        PreferenceSource::WebPage,
        claims.cid,
    )
    .await?;
    ok!(TokenEmailPreferencesResp {
        scope: claims.c.as_str().to_string(),
        items: preferences.items(),
    })
}
