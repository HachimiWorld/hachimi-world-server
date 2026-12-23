use crate::db::CrudDao;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgExecutor;

macro_rules! query_versions {
    () => {
        sqlx::query_as!(
            Version, r#"
            SELECT
                id,
                version_name,
                version_number,
                changelog,
                variant,
                url,
                size,
                sha256,
                public_metadata,
                release_time,
                create_time,
                update_time
            FROM version
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            Version, r#"
            SELECT
                id,
                version_name,
                version_number,
                changelog,
                variant,
                url,
                size,
                sha256,
                public_metadata,
                release_time,
                create_time,
                update_time
            FROM version
            "# + $extra,
            $($arg),*
        )
    };
}

#[derive(sqlx::FromRow)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Version {
    pub id: i64,
    pub version_name: String,
    pub version_number: i32,
    pub changelog: String,
    pub variant: String,
    pub url: String,
    /// Package size in bytes. `None` for versions published before 261001.
    /// @since 261001
    pub size: Option<i64>,
    /// Lowercase hex SHA-256 of the package. `None` for versions published before 261001.
    /// @since 261001
    pub sha256: Option<String>,
    /// Optional structured public package metadata (safe to expose publicly). `None` for legacy rows.
    /// @since 261222
    pub public_metadata: Option<serde_json::Value>,
    pub release_time: DateTime<Utc>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
}

pub struct VersionDao;

impl<'e, E> CrudDao<'e, E> for VersionDao
where
    E: PgExecutor<'e>,
{
    type Entity = Version;
    type Id = i64;

    async fn list(_executor: E) -> sqlx::Result<Vec<Self::Entity>> {
        todo!()
    }

    async fn page(executor: E, page_index: i64, page_size: i64) -> sqlx::Result<Vec<Self::Entity>> {
        query_versions!("ORDER BY release_time DESC LIMIT $1 OFFSET $2", page_size, page_index * page_size)
            .fetch_all(executor)
            .await
    }

    async fn get_by_id(executor: E, id: i64) -> sqlx::Result<Option<Self::Entity>> {
        query_versions!("WHERE id = $1", id)
            .fetch_optional(executor).await
    }

    async fn update_by_id(executor: E, value: &Self::Entity) -> sqlx::Result<()> {
        sqlx::query!("
            UPDATE version SET 
                version_name = $1,
                version_number = $2,
                changelog = $3,
                variant = $4,
                url = $5,
                size = $6,
                sha256 = $7,
                public_metadata = $8,
                release_time = $9,
                update_time = $10
            WHERE id = $11",
            value.version_name, 
            value.version_number, 
            value.changelog, 
            value.variant, 
            value.url, 
            value.size,
            value.sha256,
            value.public_metadata,
            value.release_time, 
            value.update_time, 
            value.id
        ).execute(executor).await?;
        Ok(())
    }

    async fn insert(executor: E, value: &Self::Entity) -> sqlx::Result<i64> {
        sqlx::query!("INSERT INTO version(
                version_name,
                version_number,
                changelog,
                variant,
                url,
                size,
                sha256,
                public_metadata,
                release_time,
                create_time,
                update_time
            ) VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) RETURNING id",
            value.version_name,
            value.version_number,
            value.changelog,
            value.variant,
            value.url,
            value.size,
            value.sha256,
            value.public_metadata,
            value.release_time,
            value.create_time,
            value.update_time
        ).fetch_one(executor).await.map(|x| x.id)
    }

    async fn delete_by_id(executor: E, id: i64) -> sqlx::Result<()> {
        sqlx::query!("DELETE FROM version WHERE id = $1", id).execute(executor).await?;
        Ok(())
    }
}

impl<'e> VersionDao {
    pub async fn get_latest_version(executor: impl PgExecutor<'e>, variant: &str, end_time: DateTime<Utc>) -> sqlx::Result<Option<Version>> {
        query_versions!("WHERE variant = $1 AND release_time <= $2 ORDER BY release_time DESC LIMIT 1", variant, end_time)
            .fetch_optional(executor)
            .await
    }

    /// Counts versions released at or before `end_time`, optionally filtered by variant.
    pub async fn count_released(executor: impl PgExecutor<'e>, variant: Option<&str>, end_time: DateTime<Utc>) -> sqlx::Result<i64> {
        sqlx::query!(
            "SELECT COUNT(*) FROM version WHERE ($1::TEXT IS NULL OR variant = $1) AND release_time <= $2",
            variant, end_time
        )
            .fetch_one(executor)
            .await
            .map(|x| x.count.unwrap_or(0))
    }

    /// Pages versions released at or before `end_time`, newest first, optionally filtered by variant.
    pub async fn page_released(
        executor: impl PgExecutor<'e>,
        variant: Option<&str>,
        end_time: DateTime<Utc>,
        page_index: i64,
        page_size: i64,
    ) -> sqlx::Result<Vec<Version>> {
        query_versions!(
            "WHERE ($1::TEXT IS NULL OR variant = $1) AND release_time <= $2 ORDER BY release_time DESC, version_number DESC, id DESC LIMIT $3 OFFSET $4",
            variant, end_time, page_size, page_index * page_size
        )
            .fetch_all(executor)
            .await
    }
}