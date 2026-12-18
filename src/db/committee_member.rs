use chrono::{DateTime, Utc};
use crate::db::user::UserId;
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;
use std::collections::HashSet;

macro_rules! query_committee_members {
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            CommitteeMember, r#"
            SELECT
                uid as "uid: _",
                appointed_by_uid as "appointed_by_uid: _",
                create_time
            FROM committee_members
            "# + $extra,
            $($arg),*
        )
    };
}

/// @since 261008
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitteeMember {
    pub uid: UserId,
    pub appointed_by_uid: UserId,
    pub create_time: DateTime<Utc>,
}

pub struct CommitteeMemberDao;

impl CommitteeMemberDao {
    pub async fn get<'e>(executor: impl PgExecutor<'e>, uid: UserId) -> sqlx::Result<Option<CommitteeMember>> {
        query_committee_members!("WHERE uid = $1", uid as UserId)
            .fetch_optional(executor).await
    }

    /// Oldest appointment first.
    pub async fn list_all<'e>(executor: impl PgExecutor<'e>) -> sqlx::Result<Vec<CommitteeMember>> {
        query_committee_members!("ORDER BY create_time, uid")
            .fetch_all(executor).await
    }

    /// Returns the subset of `uids` who are currently committee members.
    /// @since 261218
    pub async fn filter_member_uids<'e>(
        executor: impl PgExecutor<'e>,
        uids: &[UserId],
    ) -> sqlx::Result<HashSet<UserId>> {
        if uids.is_empty() {
            return Ok(HashSet::new());
        }
        let rows = sqlx::query_scalar!(
            r#"SELECT uid as "uid: UserId" FROM committee_members WHERE uid = ANY($1)"#,
            uids as &[UserId],
        )
        .fetch_all(executor)
        .await?;
        Ok(rows.into_iter().collect())
    }

    pub async fn insert<'e>(executor: impl PgExecutor<'e>, value: &CommitteeMember) -> sqlx::Result<()> {
        sqlx::query!(
            "INSERT INTO committee_members (uid, appointed_by_uid, create_time) VALUES ($1, $2, $3)",
            value.uid as UserId, value.appointed_by_uid as UserId, value.create_time
        ).execute(executor).await?;
        Ok(())
    }

    /// Returns whether a member was removed.
    pub async fn delete<'e>(executor: impl PgExecutor<'e>, uid: UserId) -> sqlx::Result<bool> {
        sqlx::query!("DELETE FROM committee_members WHERE uid = $1", uid as UserId)
            .execute(executor).await.map(|x| x.rows_affected() > 0)
    }
}
