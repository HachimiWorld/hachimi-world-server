use crate::db::CrudDao;
use chrono::{DateTime, Utc};
use crate::db::user::UserId;
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgExecutor};

macro_rules! query_creators {
    () => {
        sqlx::query_as!(
            Creator, r#"
            SELECT
                id,
                user_id as "user_id: _",
                jmid_prefix as "jmid_prefix?",
                active,
                create_time,
                update_time
            FROM creators
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            Creator, r#"
            SELECT
                id,
                user_id as "user_id: _",
                jmid_prefix as "jmid_prefix?",
                active,
                create_time,
                update_time
            FROM creators
            "# + $extra,
            $($arg),*
        )
    };
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct Creator {
    pub id: i64,
    pub user_id: UserId,
    /// Custom JMID prefix reserved or owned by this creator. `None` for creators who have not
    /// claimed a custom prefix yet (e.g. legacy random-JMID uploaders once backfilled).
    pub jmid_prefix: Option<String>,
    /// Whether `jmid_prefix` is active (activated on first approved submission with that prefix).
    pub active: bool,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
}

pub struct CreatorDao;

impl<'e, E> CrudDao<'e, E> for CreatorDao
where
    E: PgExecutor<'e>,
{
    type Entity = Creator;
    type Id = i64;

    async fn list(_executor: E) -> sqlx::Result<Vec<Self::Entity>> {
        todo!()
    }

    async fn page(_executor: E, _page: i64, _size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        todo!()
    }

    async fn get_by_id(executor: E, id: i64) -> sqlx::Result<Option<Creator>> {
        query_creators!("WHERE id = $1", id)
            .fetch_optional(executor)
            .await
    }

    async fn update_by_id(executor: E, value: &Self::Entity) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE creators SET
                user_id = $1,
                jmid_prefix = $2,
                active = $3,
                create_time = $4,
                update_time = $5
            WHERE id = $6",
            value.user_id as UserId,
            value.jmid_prefix,
            value.active,
            value.create_time,
            value.update_time,
            value.id,
        ).execute(executor).await?;
        Ok(())
    }

    async fn insert(executor: E, value: &Self::Entity) -> sqlx::Result<i64> {
        sqlx::query!(
            "INSERT INTO creators (user_id, jmid_prefix, active, create_time, update_time) VALUES ($1, $2, $3, $4, $5) RETURNING id",
            value.user_id as UserId,
            value.jmid_prefix,
            value.active,
            value.create_time,
            value.update_time
        ).fetch_one(executor).await
            .map(|x| x.id)
    }

    async fn delete_by_id(executor: E, id: i64) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM creators WHERE id = $1", id)
            .execute(executor)
            .await?;
        Ok(())
    }
}

impl<'e> CreatorDao {

    pub async fn get_by_user_id(executor: impl PgExecutor<'e>, user_id: UserId) -> sqlx::Result<Option<Creator>> {
        query_creators!("WHERE user_id = $1", user_id as UserId)
            .fetch_optional(executor)
            .await
    }

    pub async fn get_by_jmid_prefix(executor: impl PgExecutor<'e>, jmid_prefix: &str) -> sqlx::Result<Option<Creator>> {
        query_creators!("WHERE jmid_prefix = $1", jmid_prefix)
            .fetch_optional(executor)
            .await
    }

    /// Reserves `jmid_prefix` (with `active = false`) on an existing creator row whose prefix is
    /// currently `NULL`. Returns `true` if the row was updated, `false` if already claimed.
    pub async fn reserve_jmid_prefix(
        executor: impl PgExecutor<'e>,
        id: i64,
        jmid_prefix: &str,
        now: DateTime<Utc>,
    ) -> sqlx::Result<bool> {
        sqlx::query!(
            "UPDATE creators
             SET jmid_prefix = $1, active = false, update_time = $2
             WHERE id = $3 AND jmid_prefix IS NULL",
            jmid_prefix,
            now,
            id,
        )
        .execute(executor)
        .await
        .map(|r| r.rows_affected() > 0)
    }

    /// Activates a creator's pending `jmid_prefix` without touching unrelated columns.
    pub async fn activate_jmid_prefix(
        executor: impl PgExecutor<'e>,
        id: i64,
        now: DateTime<Utc>,
    ) -> sqlx::Result<()> {
        sqlx::query!(
            "UPDATE creators SET active = true, update_time = $1 WHERE id = $2",
            now,
            id,
        )
        .execute(executor)
        .await?;
        Ok(())
    }
}