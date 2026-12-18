use crate::db::CrudDao;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgExecutor, Result};

define_id!(
    /// `users.id`
    UserId
);

macro_rules! query_users {
    () => {
        sqlx::query_as!(
            User, r#"
            SELECT id as "id: _",
                username,
                email,
                password_hash,
                avatar_url,
                bio,
                gender,
                is_banned,
                last_login_time,
                create_time,
                update_time,
                follower_count,
                following_count,
                register_source,
                register_source_extra
            FROM users
            "#
        )
    };
    ($extra:literal $(, $arg:expr)* $(,)?) => {
        sqlx::query_as!(
            User, r#"
            SELECT id as "id: _",
                username,
                email,
                password_hash,
                avatar_url,
                bio,
                gender,
                is_banned,
                last_login_time,
                create_time,
                update_time,
                follower_count,
                following_count,
                register_source,
                register_source_extra
            FROM users
            "# + $extra,
            $($arg),*
        )
    };
}

#[derive(Debug, Clone, FromRow, Serialize, Deserialize)]
pub struct User {
    pub id: UserId,
    pub username: String,
    pub email: String,
    pub password_hash: String,
    pub avatar_url: Option<String>,
    pub bio: Option<String>,
    pub gender: Option<i32>,
    pub is_banned: bool,
    pub last_login_time: Option<DateTime<Utc>>,
    pub create_time: DateTime<Utc>,
    pub update_time: DateTime<Utc>,
    /// Derived: how many users follow them, counted from `follows`, which is the source of
    /// truth. Changed with the follow or unfollow, in the same transaction. `None`, read as 0, for
    /// users from before the count was added who haven't been followed since.
    pub follower_count: Option<i64>,
    /// Derived: how many users they follow, kept like [User::follower_count].
    pub following_count: Option<i64>,
    /// Immutable registration attribution (`<channel>.<scene>`, e.g. `app.song_like`,
    /// `website.song_page`). `None` for accounts created before 261217.
    pub register_source: Option<String>,
    /// Optional bounded JSONB context captured at registration (e.g. `song_id`, `inviter_uid`).
    pub register_source_extra: Option<serde_json::Value>,
}

pub struct UserDao;

pub trait IUserDao<'e, E>: CrudDao<'e, E>
where E: PgExecutor<'e> {
    fn list_by_ids(executor: E, ids: &[UserId]) -> impl Future<Output = Result<Vec<User>>>;
    fn get_by_email(executor: E, email: &str) -> impl Future<Output = Result<Option<User>>>;
    fn get_by_username(executor: E, username: &str) -> impl Future<Output = Result<Option<User>>>;
}

impl <'e, E> CrudDao<'e, E> for UserDao
where E: PgExecutor<'e> {
    type Entity = User;
    type Id = UserId;

    async fn list(executor: E) -> Result<Vec<User>> {
        query_users!()
            .fetch_all(executor)
            .await
    }

    async fn page(executor: E, page: i64, size: i64) -> Result<Vec<User>> {
        Ok(query_users!("LIMIT $1 OFFSET $2", size, (page - 1) * size)
            .fetch_all(executor)
            .await?)
    }

    async fn get_by_id(executor: E, id: UserId) -> Result<Option<User>> {
        Ok(query_users!("WHERE id = $1", id as UserId)
            .fetch_optional(executor)
            .await?)
    }

    async fn insert(executor: E, value: &User) -> Result<UserId> {
        let result = sqlx::query!(
            r#"INSERT INTO users(username, email, password_hash, avatar_url, bio, gender, is_banned, last_login_time, create_time, update_time, follower_count, following_count, register_source, register_source_extra) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) RETURNING id as "id: UserId""#,
            value.username,
            value.email,
            value.password_hash,
            value.avatar_url,
            value.bio,
            value.gender,
            value.is_banned,
            value.last_login_time,
            value.create_time,
            value.update_time,
            value.follower_count,
            value.following_count,
            value.register_source,
            value.register_source_extra,
        ).fetch_one(executor).await?;

        Ok(result.id)
    }

    async fn update_by_id(executor: E, value: &User) -> Result<()> {
        sqlx::query!(
            "UPDATE users SET username = $1, email = $2, password_hash = $3, avatar_url = $4, bio = $5, gender = $6, is_banned = $7, last_login_time = $8, create_time = $9, update_time = $10 WHERE id = $11",
            value.username,
            value.email,
            value.password_hash,
            value.avatar_url,
            value.bio,
            value.gender,
            value.is_banned,
            value.last_login_time,
            value.create_time,
            value.update_time,
            value.id as UserId
        ).execute(executor).await?;
        Ok(())
    }

    async fn delete_by_id(executor: E, id: UserId) -> Result<()> {
        sqlx::query!("DELETE FROM users WHERE id = $1", id as UserId)
            .execute(executor)
            .await?;
        Ok(())
    }
}

impl <'e, E> IUserDao<'e, E> for UserDao 
where E: PgExecutor<'e> {
    async fn list_by_ids(executor: E, ids: &[UserId]) -> Result<Vec<User>> {
        if ids.is_empty() { return Ok(vec![]) }
        query_users!("WHERE id = ANY($1)", ids as &[UserId])
            .fetch_all(executor)
            .await
    }
    async fn get_by_email(executor: E, email: &str) -> Result<Option<User>> {
        query_users!("WHERE email = $1", email)
            .fetch_optional(executor)
            .await
    }

    async fn get_by_username(executor: E, username: &str) -> Result<Option<User>> {
        query_users!("WHERE username = $1", username)
            .fetch_optional(executor)
            .await
    }
}