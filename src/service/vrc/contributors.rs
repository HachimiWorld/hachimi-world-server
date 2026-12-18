//! Open-source contributors & community credits list for VRChat world plaques.
//!
//! Resolves configured contributor accounts to public usernames only (never exposing email
//! addresses) and caches the response in Redis for 1 hour.
//!
//! @since 261217

use chrono::{DateTime, Utc};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::db::user::{IUserDao, UserDao};
use crate::service::contributor::CommunityCfg;
use crate::service::vrc::{VrcError, VrcWorld};
use crate::web::state::AppState;

const CONTRIBUTORS_CACHE_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcContributorItem {
    pub username: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VrcContributorsResp {
    pub version: u8,
    pub world: String,
    pub updated_at: DateTime<Utc>,
    pub contributors: Vec<VrcContributorItem>,
}

fn cache_key(world: VrcWorld) -> String {
    format!("vrc:{}:contributors", world.as_str())
}

pub async fn get_contributors(
    state: &AppState,
    world: VrcWorld,
) -> Result<VrcContributorsResp, VrcError> {
    let mut redis = state.redis_conn.clone();
    if let Some(cached) = redis
        .get::<_, Option<String>>(cache_key(world))
        .await
        .map_err(anyhow::Error::from)?
    {
        if let Ok(parsed) = serde_json::from_str::<VrcContributorsResp>(&cached) {
            return Ok(parsed);
        }
    }

    let mut contributors = Vec::new();
    match state.config.get_and_parse::<CommunityCfg>("community") {
        Ok(cfg) => {
            for email in cfg.contributors {
                match UserDao::get_by_email(&state.sql_pool, &email).await {
                    Ok(Some(user)) if !user.is_banned => contributors.push(VrcContributorItem {
                        username: user.username,
                    }),
                    Ok(_) => {}
                    Err(err) => {
                        warn!(error = ?err, "Failed to look up contributor for VRChat plaque");
                    }
                }
            }
        }
        Err(err) => {
            warn!(error = ?err, "Community config unavailable for VRChat contributors");
        }
    }

    let resp = VrcContributorsResp {
        version: 2,
        world: world.as_str().to_string(),
        updated_at: Utc::now(),
        contributors,
    };
    if let Ok(json) = serde_json::to_string(&resp) {
        let _: Result<(), _> = redis
            .set_ex(cache_key(world), json, CONTRIBUTORS_CACHE_TTL_SECS)
            .await;
    }
    Ok(resp)
}
