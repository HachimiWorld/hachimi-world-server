use crate::service::{content_check, creator, creator_analytics, email_outbox, mailer};
use crate::util::client_ua::parse_user_agent;
use crate::web::activity::RequestClientContext;
use crate::web::jwt::try_extract_bearer_uid;
use crate::web::result::BusinessErrorCode;
use axum::extract::{MatchedPath, Request};
use axum::http::header;
use axum::middleware::Next;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use metrics_exporter_prometheus::{Matcher, PrometheusBuilder, PrometheusHandle};
use std::future::ready;
use std::time::Instant;
use tokio::net::ToSocketAddrs;
use tokio_util::sync::CancellationToken;
use tracing::{info, Span};

const UNMATCHED_PATH_LABEL: &str = "<unmatched>";
const MAX_ERROR_CODE_LEN: usize = 48;

pub async fn start_metrics_server(
    addr: impl ToSocketAddrs,
    cancel_token: CancellationToken,
) -> anyhow::Result<()> {
    let app = metrics_app();
    let listener = tokio::net::TcpListener::bind(addr).await?;
    info!("Metrics server listening on {}", listener.local_addr()?);

    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            cancel_token.cancelled().await;
            info!("Shutting down metrics server...");
        })
        .await?;
    Ok(())
}

fn metrics_app() -> Router {
    let recorder_handle = setup_metrics_recorder();
    Router::new().route("/metrics", get(move || ready(recorder_handle.render())))
}

fn setup_metrics_recorder() -> PrometheusHandle {
    prometheus_builder().install_recorder().unwrap()
}

fn prometheus_builder() -> PrometheusBuilder {
    const EXPONENTIAL_SECONDS: &[f64] = &[
        0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
    ];
    const UPLOAD_SECONDS: &[f64] = &[
        0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
    ];
    const IMAGE_PROCESSING_SECONDS: &[f64] = &[
        0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
    ];
    const IMAGE_VALIDATION_SECONDS: &[f64] = &[
        0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
    ];
    const DB_QUERY_SECONDS: &[f64] = &[
        0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
    ];

    // Histograms without buckets are exported as summaries, which can't be combined across the
    // instances that run side by side during a rollout. Give each new histogram its buckets here.
    PrometheusBuilder::new()
        .set_buckets_for_metric(
            Matcher::Full("http_requests_duration_seconds".to_string()),
            EXPONENTIAL_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full(content_check::METRIC_DURATION.to_string()),
            content_check::DURATION_BUCKETS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("upload_image_duration_secs".to_string()),
            UPLOAD_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("avatar_processing_duration_secs".to_string()),
            IMAGE_PROCESSING_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("image_scale_down_to_webp_duration_secs".to_string()),
            IMAGE_PROCESSING_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("image_validation_duration_secs".to_string()),
            IMAGE_VALIDATION_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("song_cover_prepare_duration_secs".to_string()),
            IMAGE_PROCESSING_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("recommend_get_from_db_duration_seconds".to_string()),
            DB_QUERY_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("recommend_random_get_from_db_duration_seconds".to_string()),
            DB_QUERY_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full("creator_recommend_pool_build_duration_seconds".to_string()),
            DB_QUERY_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full(creator_analytics::METRIC_QUERY_DURATION.to_string()),
            DB_QUERY_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full(creator_analytics::METRIC_ROLLUP_DURATION.to_string()),
            DB_QUERY_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full(creator::METRIC_RECONCILE_DURATION.to_string()),
            DB_QUERY_SECONDS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full(mailer::METRIC_AUTH_EMAIL_SEND_DURATION.to_string()),
            mailer::AUTH_EMAIL_DURATION_BUCKETS,
        )
        .unwrap()
        .set_buckets_for_metric(
            Matcher::Full(email_outbox::METRIC_OUTBOX_SEND_DURATION.to_string()),
            email_outbox::OUTBOX_DURATION_BUCKETS,
        )
        .unwrap()
}

/// Ensures business error codes used as Prometheus labels are strictly bounded snake_case tokens.
fn sanitize_error_code(raw: &str) -> &str {
    if !raw.is_empty()
        && raw.len() <= MAX_ERROR_CODE_LEN
        && raw
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        raw
    } else {
        "other"
    }
}

pub async fn track_metrics(mut req: Request, next: Next) -> impl IntoResponse {
    let start = Instant::now();
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned())
        .unwrap_or_else(|| UNMATCHED_PATH_LABEL.to_owned());
    let method = req.method().clone();

    let ua = req
        .headers()
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok());
    let client = parse_user_agent(ua);
    let platform = client.platform;

    let auth = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let uid = try_extract_bearer_uid(auth);
    if let Some(uid) = uid {
        Span::current().record("uid", uid.0);
    }

    req.extensions_mut()
        .insert(RequestClientContext { uid, client });

    let response = next.run(req).await;

    let latency = start.elapsed().as_secs_f64();
    let status = response.status().as_u16().to_string();

    let labels = [
        ("method", method.to_string()),
        ("path", path.clone()),
        ("status", status),
    ];

    metrics::counter!("http_requests_total", &labels).increment(1);
    metrics::histogram!("http_requests_duration_seconds", &labels).record(latency);
    metrics::counter!("client_requests_total", "platform" => platform.as_str()).increment(1);

    if let Some(BusinessErrorCode(raw_code)) = response.extensions().get::<BusinessErrorCode>() {
        let code = sanitize_error_code(raw_code);
        metrics::counter!(
            "http_business_errors_total",
            "path" => path,
            "code" => code.to_owned(),
        )
        .increment(1);
    }

    response
}

#[cfg(test)]
mod tests {
    use super::{prometheus_builder, sanitize_error_code};
    use crate::service::content_check;
    use crate::web::result::{CommonError, WebError};
    use axum::body::Body;
    use axum::http::{header, Request};
    use axum::routing::get;
    use axum::Router;
    use std::time::Duration;
    use tower::ServiceExt;

    #[test]
    fn exports_content_checks_with_buckets() {
        let recorder = prometheus_builder().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            content_check::record_metrics("user.bio", false, &["sexual".to_string()], Some(540), Duration::from_millis(400));
            content_check::record_metrics("user.bio", true, &[], None, Duration::from_secs(3));
            content_check::record_metrics("user.username", false, &[], Some(530), Duration::from_millis(80));
        });
        let out = recorder.handle().render();

        assert!(out.contains(r#"content_check_total{subject="user.bio",outcome="block"} 1"#), "{out}");
        assert!(out.contains(r#"content_check_total{subject="user.bio",outcome="error"} 1"#), "{out}");
        assert!(out.contains(r#"content_check_total{subject="user.username",outcome="pass"} 1"#), "{out}");
        assert!(out.contains(r#"content_check_blocked_total{subject="user.bio",question="sexual"} 1"#), "{out}");
        assert!(out.contains(r#"content_check_input_tokens_total{subject="user.bio"} 540"#), "{out}");
        // A histogram, not a summary: the 400 ms check falls in the 0.5 s bucket
        assert!(out.contains(r#"content_check_duration_seconds_bucket{subject="user.bio",outcome="block",le="0.5"} 1"#), "{out}");
        assert!(out.contains(r#"content_check_duration_seconds_bucket{subject="user.bio",outcome="block",le="0.25"} 0"#), "{out}");
        assert!(!out.contains("content_check_duration_seconds{"), "{out}");
    }

    #[test]
    fn exports_all_application_histograms_with_buckets() {
        let names = [
            "http_requests_duration_seconds",
            "content_check_duration_seconds",
            "upload_image_duration_secs",
            "avatar_processing_duration_secs",
            "image_scale_down_to_webp_duration_secs",
            "image_validation_duration_secs",
            "song_cover_prepare_duration_secs",
            "recommend_get_from_db_duration_seconds",
            "recommend_random_get_from_db_duration_seconds",
            "creator_recommend_pool_build_duration_seconds",
            "auth_email_send_duration_seconds",
        ];
        let recorder = prometheus_builder().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            for name in names {
                metrics::histogram!(name).record(0.2);
            }
        });
        let out = recorder.handle().render();

        for name in names {
            assert!(
                out.contains(&format!("{name}_bucket{{")),
                "expected histogram buckets for {name}, got:\n{out}"
            );
            assert!(
                !out.contains(&format!("{name}{{quantile=")),
                "histogram {name} unexpectedly exported as summary:\n{out}"
            );
        }
    }

    #[test]
    fn sanitizes_business_error_codes_for_labels() {
        assert_eq!(sanitize_error_code("invalid_cursor"), "invalid_cursor");
        assert_eq!(sanitize_error_code("err_404"), "err_404");
        assert_eq!(sanitize_error_code(""), "other");
        assert_eq!(sanitize_error_code("Invalid Upper"), "other");
        assert_eq!(sanitize_error_code("user/12345"), "other");
        assert_eq!(sanitize_error_code(&"a".repeat(49)), "other");
    }

    // Same layering as start_main_server: the limiter sits inside the metrics layer, so
    // rejected requests are counted under their route with status 429, and /health sits
    // outside both, so it isn't counted.
    #[tokio::test(flavor = "current_thread")]
    async fn counts_rate_limited_requests_per_route() {
        use crate::web::governor::{governor_layer, RateLimitCfg};

        let recorder = prometheus_builder().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let api = Router::new()
            .nest("/api", Router::new().route("/song/{id}", get(|| async { "ok" })))
            .layer(governor_layer(RateLimitCfg { per_second: 1, burst_size: 1 }))
            .route_layer(axum::middleware::from_fn(super::track_metrics));
        let app = Router::new().merge(api).route("/health", get(|| async { "ok" }));

        for uri in ["/api/song/1", "/api/song/1", "/health"] {
            let req = Request::get(uri)
                .header("x-real-ip", "1.2.3.4")
                .header(header::USER_AGENT, "HachimiWorld-android/1.9.1 (Pixel)")
                .body(Body::empty())
                .unwrap();
            app.clone().oneshot(req).await.unwrap();
        }
        let out = recorder.handle().render();

        assert!(out.contains(r#"http_requests_total{method="GET",path="/api/song/{id}",status="200"} 1"#), "{out}");
        assert!(out.contains(r#"http_requests_total{method="GET",path="/api/song/{id}",status="429"} 1"#), "{out}");
        assert!(out.contains(r#"client_requests_total{platform="android"} 2"#), "{out}");
        assert!(!out.contains("/health"), "{out}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn counts_business_errors_with_route_and_sanitized_code() {
        let recorder = prometheus_builder().build_recorder();
        let _guard = metrics::set_default_local_recorder(&recorder);

        let api = Router::new()
            .nest(
                "/api",
                Router::new()
                    .route(
                        "/item/{id}",
                        get(|| async {
                            Result::<&'static str, WebError<CommonError>>::Err(WebError::common(
                                "not_found",
                                "missing",
                            ))
                        }),
                    )
                    .route(
                        "/bad_code",
                        get(|| async {
                            Result::<&'static str, WebError<CommonError>>::Err(WebError::common(
                                "Dynamic/Code!",
                                "bad",
                            ))
                        }),
                    ),
            )
            .route_layer(axum::middleware::from_fn(super::track_metrics));

        for uri in ["/api/item/42", "/api/bad_code"] {
            let req = Request::get(uri).body(Body::empty()).unwrap();
            let resp = api.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), 200);
        }
        let out = recorder.handle().render();

        assert!(
            out.contains(r#"http_business_errors_total{path="/api/item/{id}",code="not_found"} 1"#),
            "{out}"
        );
        assert!(
            out.contains(r#"http_business_errors_total{path="/api/bad_code",code="other"} 1"#),
            "{out}"
        );
    }
}
