use crate::db::user::UserId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;

define_id!(
    /// `received_mentions.id`
    /// @since 261216
    ReceivedMentionId
);

macro_rules! query_received_mentions {
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            ReceivedMention, r#"
            SELECT
                id as "id: _",
                target_uid as "target_uid: _",
                actor_uid as "actor_uid: _",
                source_type,
                source_id,
                is_visible,
                create_time
            FROM received_mentions
            "# + $extra,
            $($arg),*
        )
    };
}

/// A derived inbox row notifying `target_uid` that `actor_uid` mentioned them in a comment,
/// moment, or future mention source.
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReceivedMention {
    pub id: ReceivedMentionId,
    pub target_uid: UserId,
    pub actor_uid: UserId,
    /// Such as `comment` or `moment`.
    pub source_type: String,
    pub source_id: i64,
    /// Derived from the source row's `is_hidden` and `delete_time`; updated in the same
    /// transaction whenever source visibility changes.
    pub is_visible: bool,
    pub create_time: DateTime<Utc>,
}

/// Where a page continues before: the previous page's last row, or for the first page, a point
/// after every row. Always a value, never `$1 IS NULL OR ...`, so Postgres keeps the cursor as an
/// index condition under generic plans.
fn before_or_end(before: Option<(DateTime<Utc>, ReceivedMentionId)>) -> (DateTime<Utc>, ReceivedMentionId) {
    before.unwrap_or((DateTime::<Utc>::MAX_UTC, ReceivedMentionId(i64::MAX)))
}

pub struct ReceivedMentionDao;

impl ReceivedMentionDao {
    /// Inserts inbox rows for `target_uids` mentioned in `(source_type, source_id)`. Duplicate
    /// `(source_type, source_id, target_uid)` pairs are ignored.
    pub async fn insert_many<'e>(
        executor: impl PgExecutor<'e>,
        source_type: &str,
        source_id: i64,
        actor_uid: UserId,
        target_uids: &[UserId],
        create_time: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        if target_uids.is_empty() {
            return Ok(());
        }
        sqlx::query!(
            "INSERT INTO received_mentions (target_uid, actor_uid, source_type, source_id, is_visible, create_time)
            SELECT uid, $1, $2, $3, TRUE, $4 FROM UNNEST($5::bigint[]) AS uid
            ON CONFLICT (source_type, source_id, target_uid) DO NOTHING",
            actor_uid as UserId,
            source_type,
            source_id,
            create_time,
            target_uids as &[UserId],
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    /// Updates the derived `is_visible` flag for every mention belonging to `(source_type, source_id)`.
    pub async fn set_source_visible<'e>(
        executor: impl PgExecutor<'e>,
        source_type: &str,
        source_id: i64,
        is_visible: bool,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE received_mentions SET is_visible = $3 WHERE source_type = $1 AND source_id = $2",
            source_type,
            source_id,
            is_visible,
        )
        .execute(executor)
        .await?;
        Ok(())
    }

    /// Visible mentions for `target_uid` created after `after`, counted up to `limit`.
    pub async fn count_visible_after<'e>(
        executor: impl PgExecutor<'e>,
        target_uid: UserId,
        after: DateTime<Utc>,
        limit: i64,
    ) -> sqlx::Result<i64> {
        sqlx::query_scalar!(
            r#"SELECT COUNT(*) AS "count!" FROM (
                SELECT 1 FROM received_mentions
                WHERE target_uid = $1 AND is_visible AND create_time > $2
                LIMIT $3
            ) AS unread"#,
            target_uid as UserId,
            after,
            limit,
        )
        .fetch_one(executor)
        .await
    }

    /// Visible mentions for `target_uid`, newest first, continuing before `before`.
    pub async fn page_visible_by_target<'e>(
        executor: impl PgExecutor<'e>,
        target_uid: UserId,
        before: Option<(DateTime<Utc>, ReceivedMentionId)>,
        limit: i64,
    ) -> sqlx::Result<Vec<ReceivedMention>> {
        let (before_time, before_id) = before_or_end(before);
        query_received_mentions!(
            "WHERE target_uid = $1 AND is_visible
                AND (create_time, id) < ($2, $3)
            ORDER BY create_time DESC, id DESC
            LIMIT $4",
            target_uid as UserId,
            before_time,
            before_id as ReceivedMentionId,
            limit,
        )
        .fetch_all(executor)
        .await
    }
}
