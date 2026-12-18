use crate::web::routes::auth::TurnstileCfg;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tracing::warn;

const STATUS_INIT: &str = "0";
const STATUS_SUCCESS: &str = "1";
const STATUS_FAILURE: &str = "2";
const CAPTCHA_TTL_SECS: u64 = 300;
const TURNSTILE_VERIFY_URL: &str = "https://challenges.cloudflare.com/turnstile/v0/siteverify";
const TURNSTILE_TIMEOUT: Duration = Duration::from_secs(10);

/// State of a captcha challenge key, polled by desktop / external-browser fallback flows.
/// @since 261217
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CaptchaStatus {
    Pending,
    Passed,
    Failed,
    Expired,
}

#[derive(Debug, Deserialize)]
struct TurnstileSiteverifyResp {
    success: bool,
    #[serde(default, rename = "error-codes")]
    error_codes: Vec<String>,
}

pub async fn generate_new_captcha(
    redis: &mut redis::aio::ConnectionManager,
    cfg: &TurnstileCfg,
) -> anyhow::Result<String> {
    let key = uuid::Uuid::new_v4().to_string();
    let initial_status = if cfg.mock { STATUS_SUCCESS } else { STATUS_INIT };
    let _: () = redis
        .set_ex(build_captcha_redis_key(&key), initial_status, CAPTCHA_TTL_SECS)
        .await?;
    Ok(key)
}

pub async fn submit_captcha(
    cfg: &TurnstileCfg,
    redis: &mut redis::aio::ConnectionManager,
    captcha_key: &str,
    token: &str,
) -> anyhow::Result<bool> {
    submit_captcha_with_url(cfg, redis, captcha_key, token, TURNSTILE_VERIFY_URL).await
}

pub async fn submit_captcha_with_url(
    cfg: &TurnstileCfg,
    redis: &mut redis::aio::ConnectionManager,
    captcha_key: &str,
    token: &str,
    verify_url: &str,
) -> anyhow::Result<bool> {
    if token.trim().is_empty() {
        return Ok(false);
    }

    let redis_key = build_captcha_redis_key(captcha_key);
    let status: Option<String> = redis.get(&redis_key).await?;
    match status.as_deref() {
        // Allow retry when a previous attempt on the same page failed before expiry.
        Some(STATUS_INIT | STATUS_FAILURE) => {
            if cfg.mock {
                let _: () = redis
                    .set_ex(redis_key, STATUS_SUCCESS, CAPTCHA_TTL_SECS)
                    .await?;
                return Ok(true);
            }

            let passed = verify_turnstile_token(verify_url, &cfg.secret_key, token).await?;
            let next_status = if passed { STATUS_SUCCESS } else { STATUS_FAILURE };
            let _: () = redis
                .set_ex(redis_key, next_status, CAPTCHA_TTL_SECS)
                .await?;
            Ok(passed)
        }
        Some(STATUS_SUCCESS) => Ok(true),
        _ => Ok(false),
    }
}

async fn verify_turnstile_token(
    verify_url: &str,
    secret_key: &str,
    token: &str,
) -> anyhow::Result<bool> {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .timeout(TURNSTILE_TIMEOUT)
            .build()
            .expect("reqwest client")
    });

    let verify_resp = CLIENT
        .post(verify_url)
        .json(&json!({
            "secret": secret_key,
            "response": token,
        }))
        .send()
        .await?;

    if !verify_resp.status().is_success() {
        warn!(status = %verify_resp.status(), "Turnstile siteverify returned non-2xx HTTP status");
        return Ok(false);
    }

    let parsed: TurnstileSiteverifyResp = verify_resp.json().await?;
    if !parsed.success {
        warn!(error_codes = ?parsed.error_codes, "Turnstile siteverify rejected token");
    }
    Ok(parsed.success)
}

/// Checks whether `captcha_key` has passed without consuming it yet (used when a downstream
/// bounded check such as a 6-digit email OTP may need an immediate typo retry).
pub async fn verify_captcha(
    redis: &mut redis::aio::ConnectionManager,
    captcha_key: &str,
) -> anyhow::Result<bool> {
    Ok(get_captcha_status(redis, captcha_key).await? == CaptchaStatus::Passed)
}

/// Atomically checks and consumes `captcha_key` so a single solved captcha cannot be replayed
/// across multiple password-login attempts.
/// @since 261217
pub async fn consume_captcha(
    redis: &mut redis::aio::ConnectionManager,
    captcha_key: &str,
) -> anyhow::Result<bool> {
    let redis_key = build_captcha_redis_key(captcha_key);
    let status: Option<String> = redis::cmd("GETDEL").arg(&redis_key).query_async(redis).await?;
    Ok(status.as_deref() == Some(STATUS_SUCCESS))
}

/// Deletes `captcha_key` after the guarded registration or password-reset operation completes.
/// @since 261217
pub async fn invalidate_captcha(
    redis: &mut redis::aio::ConnectionManager,
    captcha_key: &str,
) -> anyhow::Result<()> {
    let _: () = redis.del(build_captcha_redis_key(captcha_key)).await?;
    Ok(())
}

/// Reads the current lifecycle state of `captcha_key` without mutating it.
/// @since 261217
pub async fn get_captcha_status(
    redis: &mut redis::aio::ConnectionManager,
    captcha_key: &str,
) -> anyhow::Result<CaptchaStatus> {
    let status: Option<String> = redis.get(build_captcha_redis_key(captcha_key)).await?;
    Ok(match status.as_deref() {
        Some(STATUS_INIT) => CaptchaStatus::Pending,
        Some(STATUS_SUCCESS) => CaptchaStatus::Passed,
        Some(STATUS_FAILURE) => CaptchaStatus::Failed,
        _ => CaptchaStatus::Expired,
    })
}

pub fn build_captcha_redis_key(captcha_key: &str) -> String {
    format!("auth:captcha:{}", captcha_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use tokio::net::TcpListener;

    async fn spawn_mock_siteverify(response_body: serde_json::Value) -> String {
        let app = Router::new().route(
            "/siteverify",
            post(move || {
                let body = response_body.clone();
                async move { Json(body) }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}/siteverify")
    }

    #[tokio::test]
    async fn turnstile_verify_handles_error_response() {
        let url = spawn_mock_siteverify(json!({
            "success": false,
            "error-codes": ["invalid-input-response"]
        }))
        .await;
        assert!(!verify_turnstile_token(&url, "secret", "bad-token").await.unwrap());
    }

    #[tokio::test]
    async fn turnstile_verify_handles_ok_response() {
        let url = spawn_mock_siteverify(json!({
            "success": true
        }))
        .await;
        assert!(verify_turnstile_token(&url, "secret", "good-token").await.unwrap());
    }
}
