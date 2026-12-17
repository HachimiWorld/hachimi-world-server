use crate::util::client_ua::parse_platform;
use axum::http::{header, HeaderName, Request, Response};
use std::time::Duration;
use tower::layer::util::{Identity, Stack};
use tower::ServiceBuilder;
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::{DefaultOnRequest, HttpMakeClassifier, OnResponse, TraceLayer};
use tracing::{debug, error, info, info_span, Span};

const REQUEST_ID_HEADER: &str = "x-request-id";
static X_REQUEST_ID: HeaderName = HeaderName::from_static(REQUEST_ID_HEADER);

#[derive(Clone, Copy, Debug)]
pub struct ApiOnResponse;

impl<B> OnResponse<B> for ApiOnResponse {
    fn on_response(self, response: &Response<B>, latency: Duration, _span: &Span) {
        let status = response.status().as_u16();
        let latency_ms = latency.as_secs_f64() * 1000.0;
        let is_health = response
            .extensions()
            .get::<HealthCheckMarker>()
            .is_some();
        if is_health {
            debug!(status, latency_ms, "finished processing health check");
        } else {
            info!(status, latency_ms, "finished processing request");
        }
    }
}

/// Marker attached to `/health` responses so [ApiOnResponse] logs them at `DEBUG` instead of `INFO`.
#[derive(Clone, Copy, Debug)]
pub struct HealthCheckMarker;

pub fn request_id_layer<T>() -> ServiceBuilder<
    Stack<
        PropagateRequestIdLayer,
        Stack<
            TraceLayer<HttpMakeClassifier, fn(&Request<T>) -> Span, DefaultOnRequest, ApiOnResponse>,
            Stack<SetRequestIdLayer<MakeRequestUuid>, Identity>,
        >,
    >,
> {
    ServiceBuilder::new()
        .layer(set_request_id_layer())
        .layer(trace_layer())
        // send headers from request to response headers
        .layer(propagate_request_id_layer())
}

pub fn set_request_id_layer() -> SetRequestIdLayer<MakeRequestUuid> {
    SetRequestIdLayer::new(X_REQUEST_ID.clone(), MakeRequestUuid)
}

pub fn trace_layer<T>(
) -> TraceLayer<HttpMakeClassifier, fn(&Request<T>) -> Span, DefaultOnRequest, ApiOnResponse> {
    TraceLayer::new_for_http()
        .make_span_with(make_http_span as fn(&Request<T>) -> Span)
        .on_response(ApiOnResponse)
}

fn make_http_span<T>(request: &Request<T>) -> Span {
    let request_id = request.headers().get(REQUEST_ID_HEADER);
    let method = request.method();
    let endpoint = request.uri().path();
    let ua = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    let client_platform = parse_platform(ua).as_str();

    match request_id {
        Some(request_id) => info_span!(
            "http_request",
            request_id = ?request_id,
            method = %method,
            endpoint = %endpoint,
            client_platform = client_platform,
            uid = tracing::field::Empty,
        ),
        None => {
            error!("could not extract request_id");
            info_span!(
                "http_request",
                method = %method,
                endpoint = %endpoint,
                client_platform = client_platform,
                uid = tracing::field::Empty,
            )
        }
    }
}

pub fn propagate_request_id_layer() -> PropagateRequestIdLayer {
    PropagateRequestIdLayer::new(X_REQUEST_ID.clone())
}
