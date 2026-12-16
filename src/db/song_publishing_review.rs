use crate::db::user::UserId;
use crate::db::CrudDao;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{query, FromRow, PgExecutor};
use std::str::FromStr;

macro_rules! query_song_publishing_reviews {
    () => {
        sqlx::query_as!(
            SongPublishingReview, r#"
            SELECT
                id,
                user_id as "user_id: _",
                song_display_id,
                data,
                submit_time,
                update_time,
                review_time,
                review_comment,
                status,
                type,
                comment,
                revision,
                check_status,
                check_data
            FROM song_publishing_review
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            SongPublishingReview, r#"
            SELECT
                id,
                user_id as "user_id: _",
                song_display_id,
                data,
                submit_time,
                update_time,
                review_time,
                review_comment,
                status,
                type,
                comment,
                revision,
                check_status,
                check_data
            FROM song_publishing_review
            "# + $extra,
            $($arg),*
        )
    };
}

/// Machine content-check status stored in `song_publishing_review.check_status`.
/// @since 261215
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
    strum::EnumString, strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum PublishContentCheckStatus {
    Pending,
    Passed,
    Flagged,
    Failed,
    Skipped,
}

impl PublishContentCheckStatus {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Checked parts of a song publish/modify review.
/// @since 261215
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
    schemars::JsonSchema, strum::EnumString, strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SongReviewCheckField {
    Metadata,
    Lyrics,
    Cover,
}

/// @since 261215
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FieldFlaggedReason {
    pub field: SongReviewCheckField,
    pub blocked_by: Vec<String>,
}

/// Strongly-typed payload persisted in `song_publishing_review.check_data`.
/// @since 261215
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReviewCheckData {
    #[serde(default)]
    pub flagged_reasons: Vec<FieldFlaggedReason>,
    #[serde(default)]
    pub errored_fields: Vec<SongReviewCheckField>,
    #[serde(default)]
    pub content_check_ids: Vec<i64>,
    #[serde(default)]
    pub done_time: Option<DateTime<Utc>>,
    #[serde(default)]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct SongPublishingReview {
    pub id: i64,
    pub user_id: UserId,
    pub song_display_id: String,
    pub data: Value,
    pub submit_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
    pub review_time: Option<DateTime<Utc>>,
    pub review_comment: Option<String>,
    /// 0: pending, 1: approved, 2: rejected
    pub status: i32,
    /// 0: create, 1: modify
    /// @since 251114
    pub r#type: i32,
    /// @since 251114
    pub comment: Option<String>,
    /// Optimistic snapshot version, incremented whenever a pending review snapshot is updated.
    /// @since 261215
    pub revision: i32,
    /// Async machine content-check status (`pending` | `passed` | `flagged` | `failed` | `skipped`).
    /// @since 261215
    pub check_status: Option<String>,
    /// Serialized [ReviewCheckData].
    /// @since 261215
    pub check_data: Option<Value>,
}

impl SongPublishingReview {
    pub fn parsed_check_status(&self) -> Option<PublishContentCheckStatus> {
        PublishContentCheckStatus::from_str(self.check_status.as_deref()?).ok()
    }

    pub fn parsed_check_data(&self) -> ReviewCheckData {
        self.check_data
            .clone()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub fn set_check_state(
        &mut self,
        status: PublishContentCheckStatus,
        data: &ReviewCheckData,
    ) -> serde_json::Result<()> {
        self.check_status = Some(status.as_str().to_string());
        self.check_data = Some(serde_json::to_value(data)?);
        Ok(())
    }

    pub fn skip_if_check_pending(&mut self) {
        if self.parsed_check_status() == Some(PublishContentCheckStatus::Pending) {
            self.check_status = Some(PublishContentCheckStatus::Skipped.as_str().to_string());
        }
    }
}

pub const STATUS_PENDING: i32 = 0;
pub const STATUS_APPROVED: i32 = 1;
pub const STATUS_REJECTED: i32 = 2;

pub const TYPE_CREATE: i32 = 0;
pub const TYPE_MODIFY: i32 = 1;

#[derive(Debug, Clone)]
pub struct PendingCheckSummary {
    pub count: i64,
    pub oldest_time: Option<DateTime<Utc>>,
}

pub struct SongPublishingReviewDao;

pub trait ISongPublishingReviewDao<'e, E>: CrudDao<'e, E>
where
    E: PgExecutor<'e>,
{
    fn count(executor: E) -> impl Future<Output = sqlx::Result<i64>> + Send;
    fn page_by_user(executor: E, user_id: UserId, page_size: i64, page_index: i64) -> impl Future<Output = sqlx::Result<Vec<Self::Entity>>> + Send;
    fn count_by_user(executor: E, user_id: UserId) -> impl Future<Output = sqlx::Result<i64>> + Send;
    fn count_by_user_and_status(executor: E, user_id: UserId, status: i32) -> impl Future<Output = sqlx::Result<i64>> + Send;
    fn list_by_jmid(executor: E, jmid: &str) -> impl Future<Output = sqlx::Result<Vec<Self::Entity>>> + Send;
    fn swap_jmid(executor: E, old_jmid: &str, new_jmid: &str) -> impl Future<Output = sqlx::Result<u64>> + Send;
}

impl<'e, E> CrudDao<'e, E> for SongPublishingReviewDao
where
    E: PgExecutor<'e>,
{
    type Entity = SongPublishingReview;
    type Id = i64;

    async fn list(executor: E) -> sqlx::Result<Vec<Self::Entity>> {
        query_song_publishing_reviews!().fetch_all(executor).await
    }

    async fn page(executor: E, page: i64, size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_song_publishing_reviews!("ORDER BY id DESC LIMIT $1 OFFSET $2", size, page * size)
            .fetch_all(executor)
            .await
    }

    async fn get_by_id(executor: E, id: i64) -> sqlx::Result<Option<Self::Entity>> {
        query_song_publishing_reviews!("WHERE id = $1", id)
            .fetch_optional(executor)
            .await
    }

    async fn update_by_id(executor: E, value: &Self::Entity) -> sqlx::Result<()> {
        query!(
            "UPDATE song_publishing_review SET
                user_id = $1,
                song_display_id = $2,
                data = $3,
                submit_time = $4,
                update_time = $5,
                review_time = $6,
                review_comment = $7,
                status = $8,
                type = $9,
                comment = $10,
                revision = $11,
                check_status = $12,
                check_data = $13
            WHERE id = $14",
            value.user_id as UserId,
            value.song_display_id,
            value.data,
            value.submit_time,
            value.update_time,
            value.review_time,
            value.review_comment,
            value.status,
            value.r#type,
            value.comment,
            value.revision,
            value.check_status,
            value.check_data,
            value.id,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    async fn insert(executor: E, value: &Self::Entity) -> sqlx::Result<i64> {
        query!(
            "INSERT INTO song_publishing_review (
                user_id, song_display_id, data, submit_time, update_time, review_time,
                review_comment, status, type, comment, revision, check_status, check_data
            ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
            RETURNING id",
            value.user_id as UserId,
            value.song_display_id,
            value.data,
            value.submit_time,
            value.update_time,
            value.review_time,
            value.review_comment,
            value.status,
            value.r#type,
            value.comment,
            value.revision,
            value.check_status,
            value.check_data,
        )
        .fetch_one(executor)
        .await
        .map(|r| r.id)
    }

    async fn delete_by_id(executor: E, id: i64) -> sqlx::Result<()> {
        query!("DELETE FROM song_publishing_review WHERE id = $1", id)
            .execute(executor)
            .await?;
        Ok(())
    }
}

impl<'e, E> ISongPublishingReviewDao<'e, E> for SongPublishingReviewDao
where
    E: PgExecutor<'e>,
{
    async fn count(executor: E) -> sqlx::Result<i64> {
        sqlx::query!("SELECT COUNT(*) FROM song_publishing_review")
            .fetch_one(executor)
            .await
            .map(|r| r.count.unwrap_or(0))
    }

    async fn page_by_user(executor: E, user_id: UserId, page_index: i64, page_size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_song_publishing_reviews!(
            "WHERE user_id = $1 ORDER BY id DESC LIMIT $2 OFFSET $3",
            user_id as UserId, page_size, page_index * page_size
        )
        .fetch_all(executor)
        .await
    }

    async fn count_by_user(executor: E, user_id: UserId) -> sqlx::Result<i64> {
        sqlx::query!("SELECT COUNT(*) FROM song_publishing_review WHERE user_id = $1", user_id as UserId)
            .fetch_one(executor)
            .await
            .map(|r| r.count.unwrap_or(0))
    }

    async fn count_by_user_and_status(executor: E, user_id: UserId, status: i32) -> sqlx::Result<i64> {
        sqlx::query!("SELECT COUNT(*) FROM song_publishing_review WHERE user_id = $1 AND status = $2", user_id as UserId, status)
            .fetch_one(executor)
            .await
            .map(|r| r.count.unwrap_or(0))
    }

    async fn list_by_jmid(executor: E, jmid: &str) -> sqlx::Result<Vec<Self::Entity>> {
        query_song_publishing_reviews!("WHERE song_display_id = $1", jmid)
            .fetch_all(executor)
            .await
    }

    async fn swap_jmid(executor: E, old_jmid: &str, new_jmid: &str) -> sqlx::Result<u64> {
        let r = query!("UPDATE song_publishing_review SET song_display_id = $1 WHERE song_display_id = $2", new_jmid, old_jmid)
            .execute(executor)
            .await?;
        Ok(r.rows_affected())
    }
}

impl<'e> SongPublishingReviewDao {
    /// @since 261215
    pub async fn get_by_id_for_update(executor: impl PgExecutor<'e>, id: i64) -> sqlx::Result<Option<SongPublishingReview>> {
        query_song_publishing_reviews!("WHERE id = $1 FOR UPDATE", id)
            .fetch_optional(executor)
            .await
    }

    /// @since 261215
    pub async fn list_by_display_id_type_status_for_update(
        executor: impl PgExecutor<'e>,
        song_display_id: &str,
        r#type: i32,
        status: i32,
    ) -> sqlx::Result<Vec<SongPublishingReview>> {
        query_song_publishing_reviews!(
            "WHERE song_display_id = $1 AND type = $2 AND status = $3 ORDER BY id FOR UPDATE",
            song_display_id,
            r#type,
            status
        )
        .fetch_all(executor)
        .await
    }

    /// @since 261215
    pub async fn exists_by_status_and_check_status(
        executor: impl PgExecutor<'e>,
        status: i32,
        check_status: &str,
    ) -> sqlx::Result<bool> {
        sqlx::query_scalar!(
            r#"SELECT EXISTS(
                SELECT 1 FROM song_publishing_review
                WHERE status = $1 AND check_status = $2
            ) AS "exists!""#,
            status,
            check_status
        )
        .fetch_one(executor)
        .await
    }

    /// @since 261215
    pub async fn list_by_status_and_check_status(
        executor: impl PgExecutor<'e>,
        status: i32,
        check_status: &str,
        limit: i64,
    ) -> sqlx::Result<Vec<SongPublishingReview>> {
        query_song_publishing_reviews!(
            "WHERE status = $1 AND check_status = $2 ORDER BY id LIMIT $3",
            status,
            check_status,
            limit
        )
        .fetch_all(executor)
        .await
    }

    /// @since 261215
    pub async fn summarize_by_status_and_check_status(
        executor: impl PgExecutor<'e>,
        status: i32,
        check_status: &str,
    ) -> sqlx::Result<PendingCheckSummary> {
        sqlx::query_as!(
            PendingCheckSummary,
            r#"SELECT COUNT(*) AS "count!", MIN(update_time) AS oldest_time
            FROM song_publishing_review WHERE status = $1 AND check_status = $2"#,
            status,
            check_status
        )
        .fetch_one(executor)
        .await
    }
}
