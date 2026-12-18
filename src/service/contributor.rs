use crate::common;
use crate::config::Config;
use crate::db::user::{IUserDao, UserDao, UserId};
use crate::util::redlock::RedLock;
use crate::web::result::{CommonError, WebError};
use crate::web::state::AppState;
use anyhow::bail;
use metrics::counter;
use redis::aio::ConnectionManager;
use redis::AsyncTypedCommands;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::HashSet;
use std::time::Duration;
use tracing::warn;

const CONTRIBUTORS_CACHE_KEY: &str = "contributors";
const CONTRIBUTORS_CACHE_TTL_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommunityCfg {
    pub contributors: Vec<String>,
}

pub async fn ensure_contributor(
    state: &AppState,
    uid: UserId,
) -> Result<(), WebError<CommonError>> {
    let config = state.config.clone();
    let pool = &state.sql_pool;
    let redis = state.redis_conn.clone();
    let is_contributor = check_contributor(&config, redis, &state.red_lock, pool, uid).await?;

    if is_contributor {
        Ok(())
    } else {
        Err(common!("permission_denied", "You are not a contributor"))
    }
}

/// Resolves all configured community contributor UIDs, using a 10-minute Redis cache once all
/// configured contributor emails exist in `users`.
/// @since 261218
pub async fn list_contributor_uids(
    config: &Config,
    mut redis: ConnectionManager,
    red_lock: &RedLock,
    pool: &PgPool,
) -> anyhow::Result<HashSet<UserId>> {
    if let Some(uids) = get_contributors_from_cache(&mut redis).await? {
        return Ok(uids);
    }

    let lock = red_lock.lock_with_timeout("lock:contributors", Duration::from_secs(30)).await?;
    if lock.is_none() {
        counter!("check_contributor_lock_timeout_count").increment(1);
        bail!("Can't get lock")
    }
    if let Some(uids) = get_contributors_from_cache(&mut redis).await? {
        return Ok(uids);
    }

    let cfg: CommunityCfg = config.get_and_parse("community")?;
    let mut contributor_uids = HashSet::new();
    let mut all_resolved = true;
    for email in &cfg.contributors {
        if let Some(user) = UserDao::get_by_email(pool, email).await? {
            contributor_uids.insert(user.id);
        } else {
            all_resolved = false;
            warn!("Contributor {} was configured but not found in database", email);
        }
    }
    // Only cache once every configured contributor email exists in DB so newly registered
    // contributors (e.g. during bootstrap or tests) aren't hidden by a stale partial cache.
    if all_resolved {
        redis
            .set_ex(
                CONTRIBUTORS_CACHE_KEY,
                serde_json::to_string(&contributor_uids)?,
                CONTRIBUTORS_CACHE_TTL_SECS,
            )
            .await?;
    }

    Ok(contributor_uids)
}

pub async fn check_contributor(
    config: &Config,
    redis: ConnectionManager,
    red_lock: &RedLock,
    pool: &PgPool,
    uid: UserId,
) -> anyhow::Result<bool> {
    Ok(list_contributor_uids(config, redis, red_lock, pool).await?.contains(&uid))
}

async fn get_contributors_from_cache(redis: &mut ConnectionManager) -> anyhow::Result<Option<HashSet<UserId>>> {
    let contributors_cache = redis.get(CONTRIBUTORS_CACHE_KEY).await?;
    if let Some(contributors) = contributors_cache {
        let contributor_uids: HashSet<UserId> = serde_json::from_str(&contributors)?;
        counter!("check_contributor_cache_hit_count").increment(1);
        Ok(Some(contributor_uids))
    } else {
        counter!("check_contributor_cache_missed_count").increment(1);
        Ok(None)
    }
}
