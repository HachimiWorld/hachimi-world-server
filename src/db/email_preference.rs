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
                source,
                source_campaign_id,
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
                source,
                source_campaign_id,
                updated_at
            FROM user_email_preferences
            "# + $extra,
            $($arg),*
        )
    };
}

macro_rules! query_email_address_suppressions {
    () => {
        sqlx::query_as!(
            EmailAddressSuppression, r#"
            SELECT
                email_sha256,
                reason,
                last_smtp_code,
                last_error,
                first_suppressed_at,
                updated_at
            FROM email_address_suppressions
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            EmailAddressSuppression, r#"
            SELECT
                email_sha256,
                reason,
                last_smtp_code,
                last_error,
                first_suppressed_at,
                updated_at
            FROM email_address_suppressions
            "# + $extra,
            $($arg),*
        )
    };
}

/// Source-of-truth per-category email preference for a user.
/// Categories without a row default to `enabled = true`.
/// @since 261219
#[derive(sqlx::FromRow, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserEmailPreference {
    pub user_id: UserId,
    pub category: String,
    pub enabled: bool,
    pub source: String,
    pub source_campaign_id: Option<i64>,
    pub updated_at: DateTime<Utc>,
}

/// Source-of-truth suppression record keyed by `SHA-256(lower(btrim(email)))`.
/// @since 261219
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

    pub async fn get_by_user_and_category<'e>(
        executor: impl PgExecutor<'e>,
        user_id: UserId,
        category: &str,
    ) -> sqlx::Result<Option<UserEmailPreference>> {
        query_user_email_preferences!(
            "WHERE user_id = $1 AND category = $2",
            user_id as UserId,
            category
        )
        .fetch_optional(executor)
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
                source,
                source_campaign_id,
                updated_at
            ) VALUES ($1, $2, $3, $4, $5, $6)
            ON CONFLICT (user_id, category) DO UPDATE SET
                enabled = EXCLUDED.enabled,
                source = EXCLUDED.source,
                source_campaign_id = EXCLUDED.source_campaign_id,
                updated_at = EXCLUDED.updated_at",
            value.user_id as UserId,
            value.category,
            value.enabled,
            value.source,
            value.source_campaign_id,
            value.updated_at,
        )
        .execute(executor)
        .await?;
        Ok(())
    }
}

pub struct EmailAddressSuppressionDao;

impl EmailAddressSuppressionDao {
    pub async fn get_by_hash<'e>(
        executor: impl PgExecutor<'e>,
        email_sha256: &str,
    ) -> sqlx::Result<Option<EmailAddressSuppression>> {
        query_email_address_suppressions!("WHERE email_sha256 = $1", email_sha256)
            .fetch_optional(executor)
            .await
    }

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

    pub async fn delete_by_hash<'e>(
        executor: impl PgExecutor<'e>,
        email_sha256: &str,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            "DELETE FROM email_address_suppressions WHERE email_sha256 = $1",
            email_sha256
        )
        .execute(executor)
        .await
        .map(|res| res.rows_affected() > 0)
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
