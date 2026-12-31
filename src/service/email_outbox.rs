//! Transactional outbox for notification emails. Producers call [enqueue], [enqueue_security], or
//! [enqueue_with_options] inside the transaction of the change the email describes, and the relay
//! sends committed emails in the background ordered by priority, retrying transient failures with
//! backoff while stopping immediately on permanent hard bounces or anti-spam policy blocks.
//!
//! Verification code emails don't go through here, as the user is waiting for them; bulk/digest
//! lanes yield whenever a direct verification code send is active.

use crate::db::email_outbox::{EmailOutbox, EmailOutboxDao};
use crate::service::email_preferences::{
    self, delivery_extras_cfg, REASON_HARD_BOUNCE,
};
use crate::service::mailer::{
    self, classify_email_provider, DeliveryErrorKind, EmailConfig, NotificationEmail,
    OutboxMailPayload, SmtpDeliveryError, SmtpTransportPool, ValidatedUnsubscribeUrl,
};
pub use crate::service::mailer::{
    EmailKind, PRIORITY_ACTIVITY_DIGEST, PRIORITY_CAMPAIGN, PRIORITY_SECURITY,
    PRIORITY_TRANSACTIONAL,
};
use crate::util::redlock::RedLock;
use crate::web::state::AppState;
use chrono::{DateTime, Duration, Utc};
use metrics::{counter, histogram};
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Instant;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use uuid::Uuid;

pub const METRIC_OUTBOX_SEND_TOTAL: &str = "email_outbox_send_total";
pub const METRIC_OUTBOX_SEND_DURATION: &str = "email_outbox_send_duration_seconds";
pub const OUTBOX_DURATION_BUCKETS: &[f64] = &[
    0.05, 0.1, 0.25, 0.5, 1.0, 2.0, 4.0, 7.0, 10.0, 15.0,
];

/// Checks for due emails this often, besides being woken by [wake_relay].
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
/// Stops taking new emails after this long in one run, so a run ends well within the 30s lock.
const RUN_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);
const BATCH_SIZE: i64 = 20;
const RELAY_LOCK_NAME: &str = "email_outbox:relay";
/// Max attempts for mandatory security and transactional emails on transient soft bounces.
const MAX_ATTEMPTS: i32 = 8;
/// Max attempts for optional bulk/digest emails on transient soft bounces.
const MAX_BULK_ATTEMPTS: i32 = 3;
const DEFAULT_BULK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(1500);
const AUTH_YIELD_PAUSE: std::time::Duration = std::time::Duration::from_millis(250);

const CLEANUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);
const CLEANUP_BATCH: i64 = 1000;
const SENT_RETENTION_DAYS: i64 = 30;
const DEAD_RETENTION_DAYS: i64 = 90;

static RELAY_WAKE: Notify = Notify::const_new();

/// Extended options when enqueueing an email into the transactional outbox.
/// @since 261219
#[derive(Debug, Clone)]
pub struct EnqueueOptions {
    pub kind: EmailKind,
    pub available_time: DateTime<Utc>,
    pub html_body: Option<String>,
    pub list_unsubscribe_url: Option<ValidatedUnsubscribeUrl>,
}

impl EnqueueOptions {
    pub fn transactional_at(available_time: DateTime<Utc>) -> Self {
        Self {
            kind: EmailKind::Transactional,
            available_time,
            html_body: None,
            list_unsubscribe_url: None,
        }
    }

    pub fn security_at(available_time: DateTime<Utc>) -> Self {
        Self {
            kind: EmailKind::Security,
            available_time,
            html_body: None,
            list_unsubscribe_url: None,
        }
    }
}

/// Adds a transactional email (`priority = 10`) to the outbox. It is sent after `tx` commits, and
/// never if it rolls back. Call [wake_relay] after committing to send it right away.
pub async fn enqueue(tx: &mut Transaction<'_, Postgres>, to: &str, email: NotificationEmail) -> sqlx::Result<Uuid> {
    enqueue_at(tx, to, email, Utc::now()).await
}

/// [enqueue], but not sent before `available_time`.
/// @since 261105
pub async fn enqueue_at(
    tx: &mut Transaction<'_, Postgres>,
    to: &str,
    email: NotificationEmail,
    available_time: DateTime<Utc>,
) -> sqlx::Result<Uuid> {
    enqueue_with_options(tx, to, email, EnqueueOptions::transactional_at(available_time)).await
}

/// Enqueues a high-priority account security email (`priority = 0`) that always preempts
/// transactional, digest, and campaign queues.
/// @since 261219
pub async fn enqueue_security(
    tx: &mut Transaction<'_, Postgres>,
    to: &str,
    email: NotificationEmail,
) -> sqlx::Result<Uuid> {
    enqueue_security_at(tx, to, email, Utc::now()).await
}

/// [enqueue_security], but not sent before `available_time`.
/// @since 261219
pub async fn enqueue_security_at(
    tx: &mut Transaction<'_, Postgres>,
    to: &str,
    email: NotificationEmail,
    available_time: DateTime<Utc>,
) -> sqlx::Result<Uuid> {
    enqueue_with_options(tx, to, email, EnqueueOptions::security_at(available_time)).await
}

/// Enqueues an email with explicit priority lane, optional HTML body, and validated RFC 8058
/// `List-Unsubscribe` URL.
/// @since 261219
pub async fn enqueue_with_options(
    tx: &mut Transaction<'_, Postgres>,
    to: &str,
    email: NotificationEmail,
    options: EnqueueOptions,
) -> sqlx::Result<Uuid> {
    let now = Utc::now();
    let id = Uuid::now_v7();
    EmailOutboxDao::insert(&mut **tx, &EmailOutbox {
        id,
        to_address: to.to_string(),
        subject: email.subject,
        body: email.body,
        kind: options.kind.as_str().to_string(),
        priority: options.kind.priority(),
        html_body: options.html_body,
        list_unsubscribe_url: options.list_unsubscribe_url.map(|u| u.as_str().to_string()),
        available_time: options.available_time,
        attempt_count: 0,
        sent_time: None,
        dead_time: None,
        error_kind: None,
        last_error: None,
        create_time: now,
    }).await?;
    Ok(id)
}

/// Lets the relay send newly committed emails now instead of at the next poll.
pub fn wake_relay() {
    RELAY_WAKE.notify_one();
}

/// How long to wait after the `attempt`th failed attempt.
fn retry_delay(attempt: i32) -> Duration {
    match attempt {
        1 => Duration::minutes(1),
        2 => Duration::minutes(5),
        3 => Duration::minutes(30),
        _ => Duration::hours(2),
    }
}

pub fn start_relay(state: AppState, cancel_token: CancellationToken) {
    tokio::spawn(async move {
        let mut last_cleanup: Option<Instant> = None;
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => break,
                _ = RELAY_WAKE.notified() => {}
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
            let email_cfg = match state.config.get_and_parse::<EmailConfig>("email") {
                Ok(x) => x,
                Err(e) => {
                    error!("Failed to read email config, emails are not sent: {e:?}");
                    continue;
                }
            };
            let bulk_interval = if email_cfg.disabled {
                std::time::Duration::ZERO
            } else {
                delivery_extras_cfg(&state.config)
                    .map(|c| std::time::Duration::from_millis(c.bulk_min_interval_ms))
                    .unwrap_or(DEFAULT_BULK_INTERVAL)
            };
            if let Err(e) = relay_with_pacing(&state.sql_pool, &state.red_lock, &email_cfg, bulk_interval).await {
                error!("Failed to relay emails: {e:?}");
            }
            if last_cleanup.is_none_or(|x| x.elapsed() >= CLEANUP_INTERVAL) {
                last_cleanup = Some(Instant::now());
                if let Err(e) = cleanup(&state.sql_pool).await {
                    error!("Failed to clean up the email outbox: {e:?}");
                }
            }
        }
    });
}

/// Sends due emails until none are left or the run budget is used. Skips if another replica is
/// relaying. Returns how many emails were attempted (including suppressed skips).
pub async fn relay(pool: &PgPool, red_lock: &RedLock, email_cfg: &EmailConfig) -> anyhow::Result<usize> {
    let bulk_interval = if email_cfg.disabled {
        std::time::Duration::ZERO
    } else {
        DEFAULT_BULK_INTERVAL
    };
    relay_with_pacing(pool, red_lock, email_cfg, bulk_interval).await
}

/// [relay] with an explicit minimum interval between bulk/digest (`priority >= 20`) SMTP sends.
/// @since 261219
pub async fn relay_with_pacing(
    pool: &PgPool,
    red_lock: &RedLock,
    email_cfg: &EmailConfig,
    bulk_min_interval: std::time::Duration,
) -> anyhow::Result<usize> {
    // Checked first so idle polls don't take the lock
    if !EmailOutboxDao::exists_pending_available_at(pool, Utc::now()).await? {
        return Ok(0);
    }
    let Some(_guard) = red_lock.try_lock(RELAY_LOCK_NAME).await? else {
        return Ok(0);
    };

    let started = Instant::now();
    let transport_pool = SmtpTransportPool::new();
    let mut last_bulk_send: Option<Instant> = None;
    let mut attempted = 0;
    loop {
        let due = EmailOutboxDao::list_pending_available_at(pool, Utc::now(), BATCH_SIZE).await?;
        let batch_len = due.len();
        if batch_len == 0 {
            return Ok(attempted);
        }
        let mut preempted_for_high_priority = false;

        for email in due {
            if started.elapsed() >= RUN_BUDGET {
                return Ok(attempted);
            }

            let is_optional_bulk = email.priority >= PRIORITY_ACTIVITY_DIGEST;
            if is_optional_bulk {
                // Mid-batch preemption: if a security or transactional email became due while
                // draining bulk/digest items, re-query so the high-priority email sends first.
                if EmailOutboxDao::exists_higher_priority_pending_at(
                    pool,
                    Utc::now(),
                    PRIORITY_ACTIVITY_DIGEST,
                )
                .await?
                {
                    preempted_for_high_priority = true;
                    break;
                }

                // Yield while a direct OTP verification code is actively transmitting on the shared default MTA.
                let uses_default_mta = email_cfg
                    .lanes
                    .get(EmailKind::from_stored(&email.kind))
                    .transport
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none();
                if uses_default_mta && mailer::is_auth_send_active() {
                    if started.elapsed() + AUTH_YIELD_PAUSE >= RUN_BUDGET {
                        return Ok(attempted);
                    }
                    tokio::time::sleep(AUTH_YIELD_PAUSE).await;
                }

                // Pre-send hard-bounce suppression check for optional bulk/digest emails.
                if email_preferences::is_address_suppressed(pool, &email.to_address).await? {
                    record_suppressed_skip(pool, email).await?;
                    attempted += 1;
                    continue;
                }

                if !bulk_min_interval.is_zero()
                    && let Some(prev) = last_bulk_send
                {
                    let elapsed = prev.elapsed();
                    if elapsed < bulk_min_interval {
                        let wait = bulk_min_interval - elapsed;
                        if started.elapsed() + wait >= RUN_BUDGET {
                            return Ok(attempted);
                        }
                        tokio::time::sleep(wait).await;
                    }
                }
            }

            let send_started = Instant::now();
            let result = send(email_cfg, &transport_pool, &email).await;
            let elapsed_secs = send_started.elapsed().as_secs_f64();
            if is_optional_bulk {
                last_bulk_send = Some(Instant::now());
            }
            record_attempt(pool, email, result, elapsed_secs).await?;
            attempted += 1;
        }

        if !preempted_for_high_priority && (batch_len as i64) < BATCH_SIZE {
            return Ok(attempted);
        }
    }
}

async fn send(
    email_cfg: &EmailConfig,
    transport_pool: &SmtpTransportPool,
    email: &EmailOutbox,
) -> Result<(), SmtpDeliveryError> {
    let list_unsubscribe_url = match &email.list_unsubscribe_url {
        Some(raw) => Some(ValidatedUnsubscribeUrl::parse(raw).map_err(|e| SmtpDeliveryError {
            kind: DeliveryErrorKind::ConfigError,
            smtp_code: None,
            message: e.to_string(),
        })?),
        None => None,
    };
    let email_cfg = email_cfg.clone();
    let transport_pool = transport_pool.clone();
    let to = email.to_address.clone();
    let payload = OutboxMailPayload {
        kind: EmailKind::from_stored(&email.kind),
        subject: email.subject.clone(),
        plain_body: email.body.clone(),
        html_body: email.html_body.clone(),
        list_unsubscribe_url,
    };
    tokio::task::spawn_blocking(move || {
        mailer::send_outbox_with_pool_blocking(&email_cfg, &transport_pool, &to, &payload)
    })
    .await
    .map_err(|join_err| SmtpDeliveryError {
        kind: DeliveryErrorKind::SoftBounce,
        smtp_code: None,
        message: format!("mailer worker task failed: {join_err}"),
    })?
}

async fn record_suppressed_skip(pool: &PgPool, mut email: EmailOutbox) -> sqlx::Result<()> {
    let now = Utc::now();
    let kind_label = EmailKind::sanitize_label(&email.kind);
    let provider_bucket = classify_email_provider(&email.to_address);
    email.dead_time = Some(now);
    email.error_kind = Some("suppressed".to_string());
    email.last_error = Some("skipped: recipient address is suppressed due to previous hard bounce".to_string());
    EmailOutboxDao::update_delivery(pool, &email).await?;
    counter!(
        METRIC_OUTBOX_SEND_TOTAL,
        "kind" => kind_label,
        "provider_bucket" => provider_bucket,
        "outcome" => "skipped"
    )
    .increment(1);
    Ok(())
}

async fn record_attempt(
    pool: &PgPool,
    mut email: EmailOutbox,
    result: Result<(), SmtpDeliveryError>,
    elapsed_secs: f64,
) -> sqlx::Result<()> {
    let now = Utc::now();
    let kind_label = EmailKind::sanitize_label(&email.kind);
    let provider_bucket = classify_email_provider(&email.to_address);
    email.attempt_count += 1;

    let outcome_label = match result {
        Ok(()) => {
            email.sent_time = Some(now);
            email.error_kind = None;
            email.last_error = None;
            // Self-heal stale hard-bounce suppressions when a mandatory security/transactional
            // email later delivers successfully to the same recipient address.
            if email.priority < PRIORITY_ACTIVITY_DIGEST {
                match email_preferences::clear_hard_bounce_suppression(pool, &email.to_address).await {
                    Ok(true) => info!(
                        id = %email.id,
                        kind = kind_label,
                        "Cleared previous hard-bounce suppression after successful mandatory delivery"
                    ),
                    Ok(false) => {}
                    Err(clear_err) => warn!(
                        id = %email.id,
                        "Failed to clear hard-bounce suppression after delivery: {clear_err:#}"
                    ),
                }
            }
            "ok"
        }
        Err(err) => {
            let error_kind = err.kind;
            let error_msg = err.message;
            email.error_kind = Some(error_kind.as_str().to_string());
            email.last_error = Some(error_msg.clone());

            match error_kind {
                DeliveryErrorKind::HardBounce => {
                    error!(
                        id = %email.id,
                        kind = kind_label,
                        smtp_code = ?err.smtp_code,
                        "Permanent hard bounce on attempt {}, suppressing address without retry: {error_msg}",
                        email.attempt_count
                    );
                    email.dead_time = Some(now);
                    if let Err(sup_err) = email_preferences::record_address_suppression(
                        pool,
                        &email.to_address,
                        REASON_HARD_BOUNCE,
                        err.smtp_code,
                        Some(&error_msg),
                        now,
                    )
                    .await
                    {
                        warn!(id = %email.id, "Failed to persist hard-bounce suppression: {sup_err:#}");
                    }
                }
                DeliveryErrorKind::PolicyBlock | DeliveryErrorKind::ConfigError => {
                    error!(
                        id = %email.id,
                        kind = kind_label,
                        error_kind = error_kind.as_str(),
                        "Non-retryable email failure on attempt {}: {error_msg}",
                        email.attempt_count
                    );
                    email.dead_time = Some(now);
                }
                DeliveryErrorKind::SoftBounce => {
                    let max_attempts = if email.priority >= PRIORITY_ACTIVITY_DIGEST {
                        MAX_BULK_ATTEMPTS
                    } else {
                        MAX_ATTEMPTS
                    };
                    if email.attempt_count >= max_attempts {
                        error!(
                            id = %email.id,
                            kind = kind_label,
                            "Gave up sending an email after {} attempts: {error_msg}",
                            email.attempt_count
                        );
                        email.dead_time = Some(now);
                    } else {
                        warn!(
                            id = %email.id,
                            kind = kind_label,
                            "Failed to send an email, attempt {}: {error_msg}",
                            email.attempt_count
                        );
                        email.available_time = now + retry_delay(email.attempt_count);
                    }
                }
            }

            error_kind.as_str()
        }
    };

    EmailOutboxDao::update_delivery(pool, &email).await?;

    counter!(
        METRIC_OUTBOX_SEND_TOTAL,
        "kind" => kind_label,
        "provider_bucket" => provider_bucket,
        "outcome" => outcome_label
    )
    .increment(1);
    histogram!(
        METRIC_OUTBOX_SEND_DURATION,
        "kind" => kind_label,
        "provider_bucket" => provider_bucket,
        "outcome" => outcome_label
    )
    .record(elapsed_secs);

    Ok(())
}

/// Deletes emails sent more than 30 days ago and ones given up more than 90 days ago, as they hold
/// email addresses. Returns how many were deleted.
pub async fn cleanup(pool: &PgPool) -> sqlx::Result<u64> {
    let now = Utc::now();
    let mut total = 0;
    loop {
        let deleted = EmailOutboxDao::delete_sent_before(pool, now - Duration::days(SENT_RETENTION_DAYS), CLEANUP_BATCH).await?;
        total += deleted;
        if (deleted as i64) < CLEANUP_BATCH { break; }
    }
    loop {
        let deleted = EmailOutboxDao::delete_dead_before(pool, now - Duration::days(DEAD_RETENTION_DAYS), CLEANUP_BATCH).await?;
        total += deleted;
        if (deleted as i64) < CLEANUP_BATCH { break; }
    }
    if total > 0 {
        info!("Deleted {total} old emails from the outbox");
    }
    Ok(total)
}
