use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;
use uuid::Uuid;

/// Queue ordering rank stored in `email_outbox.dispatch_rank` (smaller rank dispatches earlier).
/// Intentionally does not implement `Ord` so service code expresses lane semantics via
/// [crate::service::mailer::EmailKind] rather than comparing raw integers.
/// @since 270102
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, sqlx::Type)]
#[serde(transparent)]
#[sqlx(transparent)]
pub struct DispatchRank(i16);

impl DispatchRank {
    pub const fn new(rank: i16) -> Self {
        Self(rank)
    }

    pub const fn as_i16(self) -> i16 {
        self.0
    }
}

macro_rules! query_email_outbox {
    () => {
        sqlx::query_as!(
            EmailOutbox, r#"
            SELECT
                id,
                to_address,
                subject,
                body,
                kind,
                dispatch_rank AS "dispatch_rank: DispatchRank",
                html_body,
                list_unsubscribe_url,
                available_time,
                attempt_count,
                sent_time,
                dead_time,
                error_kind,
                last_error,
                create_time
            FROM email_outbox
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            EmailOutbox, r#"
            SELECT
                id,
                to_address,
                subject,
                body,
                kind,
                dispatch_rank AS "dispatch_rank: DispatchRank",
                html_body,
                list_unsubscribe_url,
                available_time,
                attempt_count,
                sent_time,
                dead_time,
                error_kind,
                last_error,
                create_time
            FROM email_outbox
            "# + $extra,
            $($arg),*
        )
    };
}

/// @since 261006
#[derive(sqlx::FromRow)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailOutbox {
    /// UUIDv7
    pub id: Uuid,
    pub to_address: String,
    pub subject: String,
    /// Plain text
    pub body: String,
    /// Closed lane tag: `security` | `transactional` | `activity_digest` | `campaign`.
    /// Nullable during Step 1 expand migration (`None` = legacy `transactional` row).
    /// @since 270102
    pub kind: Option<String>,
    /// Derived queue sort rank (smaller rank dispatches earlier).
    /// Nullable during Step 1 expand migration (`None` = legacy `transactional` row).
    /// @since 270102
    pub dispatch_rank: Option<DispatchRank>,
    /// Optional pre-rendered HTML body; when `None`, wrapped with `general_notification_zh.html`.
    /// @since 270102
    pub html_body: Option<String>,
    /// Validated HTTPS (or localhost test HTTP) one-click unsubscribe URL for RFC 8058 headers.
    /// @since 270102
    pub list_unsubscribe_url: Option<String>,
    /// Not sent before this.
    pub available_time: DateTime<Utc>,
    pub attempt_count: i32,
    pub sent_time: Option<DateTime<Utc>>,
    /// When it was given up.
    pub dead_time: Option<DateTime<Utc>>,
    /// Structured terminal/retry failure class (`hard_bounce`, `policy_block`, `soft_bounce`, `suppressed`, `config_error`).
    /// @since 270102
    pub error_kind: Option<String>,
    pub last_error: Option<String>,
    pub create_time: DateTime<Utc>,
}

pub struct EmailOutboxDao;

impl EmailOutboxDao {
    pub async fn insert<'e>(executor: impl PgExecutor<'e>, value: &EmailOutbox) -> sqlx::Result<()> {
        sqlx::query!("INSERT INTO email_outbox(
                id,
                to_address,
                subject,
                body,
                kind,
                dispatch_rank,
                html_body,
                list_unsubscribe_url,
                available_time,
                attempt_count,
                sent_time,
                dead_time,
                error_kind,
                last_error,
                create_time
            ) VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
            value.id,
            value.to_address,
            value.subject,
            value.body,
            value.kind,
            value.dispatch_rank.map(DispatchRank::as_i16),
            value.html_body,
            value.list_unsubscribe_url,
            value.available_time,
            value.attempt_count,
            value.sent_time,
            value.dead_time,
            value.error_kind,
            value.last_error,
            value.create_time
        ).execute(executor).await?;
        Ok(())
    }

    pub async fn get_by_id<'e>(executor: impl PgExecutor<'e>, id: Uuid) -> sqlx::Result<Option<EmailOutbox>> {
        query_email_outbox!("WHERE id = $1", id)
            .fetch_optional(executor)
            .await
    }

    /// Neither sent nor dead, with `available_time` at or before `time`.
    /// Ordered by `dispatch_rank ASC NULLS FIRST` (so legacy/rolling-deploy NULL rows are never
    /// starved behind bulk lanes), then `available_time ASC` and `id ASC`.
    pub async fn list_pending_available_at<'e>(
        executor: impl PgExecutor<'e>,
        time: DateTime<Utc>,
        limit: i64,
    ) -> sqlx::Result<Vec<EmailOutbox>> {
        query_email_outbox!(
            "WHERE sent_time IS NULL AND dead_time IS NULL AND available_time <= $1
            ORDER BY dispatch_rank ASC NULLS FIRST, available_time ASC, id ASC
            LIMIT $2",
            time, limit
        ).fetch_all(executor).await
    }

    /// Checks whether any pending email ranked ahead of `before_rank` (`dispatch_rank IS NULL`
    /// from legacy/old replicas or `dispatch_rank < before_rank`) is currently due.
    /// Used by the relay to preempt bulk/digest waves when a mandatory email arrives.
    /// @since 270102
    pub async fn exists_pending_before_rank_at<'e>(
        executor: impl PgExecutor<'e>,
        time: DateTime<Utc>,
        before_rank: DispatchRank,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            r#"SELECT EXISTS(
                SELECT 1 FROM email_outbox
                WHERE sent_time IS NULL AND dead_time IS NULL
                  AND (dispatch_rank IS NULL OR dispatch_rank < $2)
                  AND available_time <= $1
            ) AS "exists!""#,
            time,
            before_rank.as_i16()
        )
        .fetch_one(executor)
        .await
        .map(|x| x.exists)
    }

    pub async fn exists_pending_available_at<'e>(executor: impl PgExecutor<'e>, time: DateTime<Utc>) -> sqlx::Result<bool> {
        sqlx::query!(
            r#"SELECT EXISTS(
                SELECT 1 FROM email_outbox
                WHERE sent_time IS NULL AND dead_time IS NULL AND available_time <= $1
            ) AS "exists!""#,
            time
        ).fetch_one(executor).await.map(|x| x.exists)
    }

    /// Writes the delivery fields: everything except the email payload itself.
    pub async fn update_delivery<'e>(executor: impl PgExecutor<'e>, value: &EmailOutbox) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE email_outbox SET
                available_time = $2,
                attempt_count = $3,
                sent_time = $4,
                dead_time = $5,
                error_kind = $6,
                last_error = $7
            WHERE id = $1",
            value.id,
            value.available_time,
            value.attempt_count,
            value.sent_time,
            value.dead_time,
            value.error_kind,
            value.last_error
        ).execute(executor).await?;
        Ok(())
    }

    /// Deletes up to `limit` emails sent before `before`. Returns how many were deleted.
    pub async fn delete_sent_before<'e>(executor: impl PgExecutor<'e>, before: DateTime<Utc>, limit: i64) -> sqlx::Result<u64> {
        sqlx::query!(
            "DELETE FROM email_outbox WHERE id IN (
                SELECT id FROM email_outbox WHERE sent_time < $1 LIMIT $2
            )",
            before, limit
        ).execute(executor).await.map(|x| x.rows_affected())
    }

    /// Deletes up to `limit` emails given up before `before`. Returns how many were deleted.
    pub async fn delete_dead_before<'e>(executor: impl PgExecutor<'e>, before: DateTime<Utc>, limit: i64) -> sqlx::Result<u64> {
        sqlx::query!(
            "DELETE FROM email_outbox WHERE id IN (
                SELECT id FROM email_outbox WHERE dead_time < $1 LIMIT $2
            )",
            before, limit
        ).execute(executor).await.map(|x| x.rows_affected())
    }

    /// Deletes the emails in `ids` that haven't been sent or given up yet, so they are never sent.
    /// Returns how many were deleted.
    /// @since 261105
    pub async fn delete_pending_by_ids<'e>(executor: impl PgExecutor<'e>, ids: &[Uuid]) -> sqlx::Result<u64> {
        if ids.is_empty() { return Ok(0) }
        sqlx::query!(
            "DELETE FROM email_outbox WHERE id = ANY($1) AND sent_time IS NULL AND dead_time IS NULL",
            ids
        ).execute(executor).await.map(|x| x.rows_affected())
    }
}
