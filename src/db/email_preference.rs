use crate::db::user::UserId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;

macro_rules! query_user_email_preferences {
    () => {
        sqlx::query_as!(
            UserEmailPreference, r#"
            SELECT
                user_id as "user_id: _",
                category,
                enabled,
                updated_at
            FROM user_email_preferences
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            UserEmailPreference, r#"
            SELECT
                user_id as "user_id: _",
                category,
                enabled,
                updated_at
            FROM user_email_preferences
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_email_preference_events {
    () => {
        sqlx::query_as!(
            EmailPreferenceEvent, r#"
            SELECT
                id,
                user_id as "user_id: _",
                category,
                enabled,
                via,
                attribution,
                create_time
            FROM email_preference_events
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            EmailPreferenceEvent, r#"
            SELECT
                id,
                user_id as "user_id: _",
                category,
                enabled,
                via,
                attribution,
                create_time
            FROM email_preference_events
            "# + $extra,
            $($arg),*
        )
    };
}

/// Source-of-truth current per-category email preference state for a user.
/// Categories without a row default to their adapter's `default_enabled()`.
/// @since 270102
#[derive(sqlx::FromRow, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserEmailPreference {
    pub user_id: UserId,
    pub category: String,
    pub enabled: bool,
    pub updated_at: DateTime<Utc>,
}

/// Append-only record of an email preference state transition.
/// `attribution` is an opaque envelope passed in by the upstream caller (e.g. embedded in
/// an unsubscribe link) and stored verbatim without interpretation by the email module.
/// @since 270102
#[derive(sqlx::FromRow, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailPreferenceEvent {
    pub id: i64,
    pub user_id: UserId,
    pub category: String,
    pub enabled: bool,
    pub via: String,
    pub attribution: Option<String>,
    pub create_time: DateTime<Utc>,
}

/// Source-of-truth suppression record keyed by `SHA-256(lower(btrim(email)))`.
/// @since 270102
#[derive(sqlx::FromRow, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmailAddressSuppression {
    pub email_sha256: String,
    pub reason: String,
    pub last_smtp_code: Option<i32>,
    pub last_error: Option<String>,
    pub first_suppressed_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub struct UserEmailPreferenceDao;

impl UserEmailPreferenceDao {
    pub async fn list_by_user_id<'e>(
        executor: impl PgExecutor<'e>,
        user_id: UserId,
    ) -> sqlx::Result<Vec<UserEmailPreference>> {
        query_user_email_preferences!(
            "WHERE user_id = $1 ORDER BY category",
            user_id as UserId
        )
        .fetch_all(executor)
        .await
    }

    pub async fn upsert<'e>(
        executor: impl PgExecutor<'e>,
        value: &UserEmailPreference,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "INSERT INTO user_email_preferences (
                user_id,
                category,
                enabled,
                updated_at
            ) VALUES ($1, $2, $3, $4)
            ON CONFLICT (user_id, category) DO UPDATE SET
                enabled = EXCLUDED.enabled,
                updated_at = EXCLUDED.updated_at",
            value.user_id as UserId,
            value.category,
            value.enabled,
            value.updated_at,
        )
        .execute(executor)
        .await?;
        Ok(())
    }
}

pub struct EmailPreferenceEventDao;

impl EmailPreferenceEventDao {
    pub async fn insert<'e>(
        executor: impl PgExecutor<'e>,
        user_id: UserId,
        category: &str,
        enabled: bool,
        via: &str,
        attribution: Option<&str>,
        create_time: DateTime<Utc>,
    ) -> sqlx::Result<i64> {
        sqlx::query!(
            "INSERT INTO email_preference_events (
                user_id,
                category,
                enabled,
                via,
                attribution,
                create_time
            ) VALUES ($1, $2, $3, $4, $5, $6)
            RETURNING id",
            user_id as UserId,
            category,
            enabled,
            via,
            attribution,
            create_time,
        )
        .fetch_one(executor)
        .await
        .map(|row| row.id)
    }

    pub async fn list_by_user_id<'e>(
        executor: impl PgExecutor<'e>,
        user_id: UserId,
        limit: i64,
    ) -> sqlx::Result<Vec<EmailPreferenceEvent>> {
        query_email_preference_events!(
            "WHERE user_id = $1 ORDER BY create_time DESC, id DESC LIMIT $2",
            user_id as UserId,
            limit
        )
        .fetch_all(executor)
        .await
    }

    pub async fn list_by_attribution<'e>(
        executor: impl PgExecutor<'e>,
        attribution: &str,
        limit: i64,
    ) -> sqlx::Result<Vec<EmailPreferenceEvent>> {
        query_email_preference_events!(
            "WHERE attribution = $1 ORDER BY create_time DESC, id DESC LIMIT $2",
            attribution,
            limit
        )
        .fetch_all(executor)
        .await
    }
}

pub struct EmailAddressSuppressionDao;

impl EmailAddressSuppressionDao {
    pub async fn exists_by_hash<'e>(
        executor: impl PgExecutor<'e>,
        email_sha256: &str,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            r#"SELECT EXISTS(
                SELECT 1 FROM email_address_suppressions WHERE email_sha256 = $1
            ) AS "exists!""#,
            email_sha256
        )
        .fetch_one(executor)
        .await
        .map(|row| row.exists)
    }

    pub async fn upsert<'e>(
        executor: impl PgExecutor<'e>,
        value: &EmailAddressSuppression,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "INSERT INTO email_address_suppressions (
                email_sha256,
                reason,
                last_smtp_code,
                last_error,
                first_suppressed_at,
                updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (email_sha256) DO UPDATE SET
                reason = EXCLUDED.reason,
                last_smtp_code = EXCLUDED.last_smtp_code,
                last_error = EXCLUDED.last_error,
                updated_at = EXCLUDED.updated_at",
            value.email_sha256,
            value.reason,
            value.last_smtp_code,
            value.last_error,
            value.first_suppressed_at,
            value.updated_at,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    pub async fn delete_by_hash_and_reason<'e>(
        executor: impl PgExecutor<'e>,
        email_sha256: &str,
        reason: &str,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            "DELETE FROM email_address_suppressions WHERE email_sha256 = $1 AND reason = $2",
            email_sha256,
            reason
        )
        .execute(executor)
        .await
        .map(|res| res.rows_affected() > 0)
    }
}
