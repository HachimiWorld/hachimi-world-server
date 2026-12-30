use crate::db::song::{ISongDao, SongDao, SongId};
use crate::service::song;
use crate::service::song::PublicSongDetail;
use crate::util;
use crate::util::redlock::RedLock;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use futures::TryStreamExt;
use itertools::Itertools;
use metrics::histogram;
use rand::prelude::SliceRandom;
use redis::aio::ConnectionManager;
use redis::{AsyncIter, AsyncTypedCommands};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Pool, Postgres};
use std::ops::Sub;
use std::time::{Duration, Instant};
use tracing::warn;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentSongRedisCache {
    pub songs: Vec<PublicSongDetail>,
    pub create_time: DateTime<Utc>,
}

async fn get_recent_songs_unfiltered(
    lock: RedLock,
    redis: ConnectionManager,
    pool: &PgPool,
    cursor: Option<DateTime<Utc>>, limit: i32, after: bool,
) -> anyhow::Result<Vec<PublicSongDetail>> {
    let cache = get_from_cache(redis.clone(), cursor, limit, after).await?;

    match cache {
        Some(cache) => {
            Ok(cache)
        }
        None => {
            let lock_name = build_recent_redis_key(cursor, limit, after);
            let guard = lock.lock_with_timeout(&lock_name, Duration::from_secs(10)).await?;

            // Double-check if the cache is available now
            // TODO: Rewrite this use redis based RwLock? Or we can just use memory RwLock for single instance because the service instances wont be too many.
            let cache = get_from_cache(redis.clone(), cursor, limit, after).await?;
            if let Some(cache) = cache {
                return Ok(cache);
            }

            // Or get it from the database
            let songs = get_recent_from_db(redis.clone(), pool, cursor, limit, after).await?;
            save_cache(redis, &songs, cursor, limit, after).await?;
            drop(guard);
            Ok(songs)
        }
    }
}

async fn get_from_cache(mut redis: ConnectionManager, cursor: Option<DateTime<Utc>>, limit: i32, after: bool) -> anyhow::Result<Option<Vec<PublicSongDetail>>> {
    let cache: Option<String> = redis.get(build_recent_redis_key(cursor, limit, after)).await?;
    match cache {
        Some(cache) => {
            match serde_json::from_str::<RecentSongRedisCache>(&cache) {
                Ok(x) => {
                    Ok(Some(x.songs))
                }
                Err(e) => {
                    warn!("Got recent songs data from cache but could not be parsed: {e:?}");
                    Ok(None)
                }
            }
        }
        None => {
            Ok(None)
        }
    }
}

async fn save_cache(mut redis: ConnectionManager, songs: &[PublicSongDetail], cursor: Option<DateTime<Utc>>, limit: i32, after: bool) -> anyhow::Result<()> {
    let cache = RecentSongRedisCache { songs: songs.to_vec(), create_time: Utc::now() };
    let value = serde_json::to_string(&cache)?;

    // Cache for 5 minutes
    let _: () = redis.set_ex(build_recent_redis_key(cursor, limit, after), value, 300).await?;
    Ok(())
}

fn build_recent_redis_key(cursor: Option<DateTime<Utc>>, limit: i32, after: bool) -> String {
    let cursor_str = cursor.map(|x| x.date_naive().to_string())
        .unwrap_or("latest".to_string());
    format!(
        "songs:recent_v2:cursor={cursor}:limit={limit}:after={after}",
        cursor = cursor_str
    )
}

async fn get_recent_from_db(redis: ConnectionManager, pool: &PgPool, cursor: Option<DateTime<Utc>>, limit: i32, after: bool) -> anyhow::Result<Vec<PublicSongDetail>> {
    let cursor = cursor.unwrap_or_else(|| Utc::now());
    let start = Instant::now();
    let recent_songs: Vec<_> = if after {
        SongDao::list_by_create_time_after(pool, cursor, limit as i64).await?
    } else {
        SongDao::list_by_create_time_before(pool, cursor, limit as i64).await?
    };
    
    let songs_ids = recent_songs.iter().map(|x| x.id).collect::<Vec<_>>();
    let songs_map = song::get_public_detail_with_cache(redis.clone(), pool, &songs_ids).await?;
    let songs_ordered = songs_ids.into_iter().filter_map(|id| songs_map.get(&id).cloned())
        .map(|mut data| {
            data.description = data.description.chars().take(128).collect();
            data.lyrics.clear();
            data.audio_url.clear();
            data.audio_variants.clear();
            data
        })
        .collect_vec();
    
    histogram!("recommend_get_from_db_duration_seconds").record(start.elapsed().as_secs_f64());
    Ok(songs_ordered)
}

pub async fn notify_update(song_id: SongId, mut redis: ConnectionManager) -> anyhow::Result<()> {
    // Just delete the cache
    // TODO: Use event based notification
    let keys: AsyncIter<String> = redis.scan_match("songs:recent_v2:cursor=latest:*").await?;
    let keys = keys.try_collect::<Vec<_>>().await?;

    if !keys.is_empty() {
        redis.del(&keys).await?;
    }
    redis.del(format!("song:detail:{}", song_id)).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecommendRedisCache {
    pub songs: Vec<PublicSongDetail>,
    pub create_time: DateTime<Utc>,
}

pub async fn get_recommend_anonymous(
    ip: &str,
    lock: RedLock,
    redis: ConnectionManager,
    pool: &PgPool,
) -> anyhow::Result<Vec<PublicSongDetail>> {
    let anonymous_uid = util::convert_ip_to_anonymous_uid(&ip)?;
    // 32 groups
    let hash = anonymous_uid % 32 + 1;

    get_recommend(-hash, lock, redis, pool).await
}

/// Return random 30 songs for a user in one day
async fn get_recommend_unfiltered(
    cache_key: i64,
    lock: RedLock,
    redis: ConnectionManager,
    pool: &PgPool,
) -> anyhow::Result<Vec<PublicSongDetail>> {
    // Refresh at 06:00+8
    let date = Utc::now().with_timezone(&chrono_tz::Asia::Shanghai).sub(TimeDelta::hours(6)).date_naive();
    let cache = get_from_cache_recommend(redis.clone(), cache_key, &date).await?;
    match cache {
        Some(cache) => Ok(cache),
        None => {
            let guard = lock.lock_with_timeout(
                &format!("lock:songs:recommend:{}", cache_key),
                Duration::from_secs(10),
            ).await?;

            let cache = get_from_cache_recommend(redis.clone(), cache_key, &date).await?;
            if let Some(cache) = cache {
                return Ok(cache);
            }

            let mut songs = get_from_db_recommend(redis.clone(), pool).await?;
            songs.shuffle(&mut rand::rng());

            save_cache_recommend(redis, cache_key, &songs, &date).await?;
            drop(guard);
            Ok(songs)
        }
    }
}

async fn get_from_cache_recommend(
    mut redis: ConnectionManager,
    cache_key: i64,
    date: &NaiveDate,
) -> anyhow::Result<Option<Vec<PublicSongDetail>>> {
    let cache: Option<String> = redis.get(format!("songs:recommend:{}:{}", cache_key, date)).await?;
    match cache {
        Some(cache) => match serde_json::from_str::<RecommendRedisCache>(&cache) {
            Ok(x) => Ok(Some(x.songs)),
            Err(e) => {
                warn!("Got recommend songs data from cache but could not be parsed: {e:?}");
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

async fn save_cache_recommend(
    mut redis: ConnectionManager,
    cache_key: i64,
    songs: &[PublicSongDetail],
    date: &NaiveDate,
) -> anyhow::Result<()> {
    let cache = RecommendRedisCache {
        songs: songs.to_vec(),
        create_time: Utc::now(),
    };
    let value = serde_json::to_string(&cache)?;

    // Cache for 1 day
    let _: () = redis
        .set_ex(format!("songs:recommend:{}:{}", cache_key, date.to_string()), value, 86400)
        .await?;
    Ok(())
}

async fn get_from_db_recommend(
    redis: ConnectionManager,
    pool: &PgPool,
) -> anyhow::Result<Vec<PublicSongDetail>> {
    let start = Instant::now();
    let random_song_ids: Vec<SongId> = SongDao::list_random(pool, 30).await?;

    let songs = song::get_public_detail_with_cache(redis.clone(), pool, &random_song_ids).await?
        .into_iter()
        .map(|(_, mut data)| {
            data.description = data.description.chars().take(128).collect();
            data.lyrics.clear();
            data.audio_url.clear();
            data.audio_variants.clear();
            data
        })
        .collect::<Vec<_>>();
    histogram!("recommend_random_get_from_db_duration_seconds").record(start.elapsed().as_secs_f64());
    Ok(songs)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotWeeklyRedisCache {
    pub songs: Vec<PublicSongDetail>,
    pub create_time: DateTime<Utc>,
}

async fn get_hot_songs_unfiltered(redis: &ConnectionManager, pool: &Pool<Postgres>, day_delta: i64, limit: i64) -> anyhow::Result<Vec<PublicSongDetail>> {
    let cache = get_from_cache_hot(redis.clone(), day_delta, limit).await?;
    if let Some(cache) = cache {
        return Ok(cache);
    }

    let songs = get_from_db_hot_weekly(redis, pool, day_delta, limit).await?;
    save_cache_hot(redis.clone(), &songs, day_delta, limit).await?;
    Ok(songs)
}

async fn get_from_cache_hot(mut redis: ConnectionManager, day_delta: i64, limit: i64) -> anyhow::Result<Option<Vec<PublicSongDetail>>> {
    let cache: Option<String> = redis.get(format!("songs:hot:{}:{}", day_delta, limit)).await?;
    match cache {
        Some(cache) => match serde_json::from_str::<HotWeeklyRedisCache>(&cache) {
            Ok(x) => Ok(Some(x.songs)),
            Err(e) => {
                warn!("Got hot weekly songs data from cache but could not be parsed: {e:?}");
                Ok(None)
            }
        },
        None => Ok(None),
    }
}

async fn save_cache_hot(mut redis: ConnectionManager, songs: &[PublicSongDetail], day_delta: i64, limit: i64) -> anyhow::Result<()> {
    let cache = HotWeeklyRedisCache {
        songs: songs.to_vec(),
        create_time: Utc::now(),
    };
    let value = serde_json::to_string(&cache)?;

    // Cache for 1 hour
    let _: () = redis.set_ex(format!("songs:hot:{}:{}", day_delta, limit), value, 3600).await?;
    Ok(())
}

async fn get_from_db_hot_weekly(redis: &ConnectionManager, pool: &Pool<Postgres>, day_delta: i64, limit: i64) -> anyhow::Result<Vec<PublicSongDetail>> {
    let time_ago = Utc::now().sub(TimeDelta::days(day_delta));
    let result = sqlx::query!(r#"
        SELECT s.title, sp.song_id AS "song_id: SongId", count(*) AS play_count
        FROM song_plays sp
                 JOIN songs s ON sp.song_id = s.id
        WHERE sp.create_time > $1
        GROUP BY sp.song_id, s.title
        ORDER BY play_count DESC
        LIMIT $2
    "#, time_ago, limit).fetch_all(pool).await?;
    
    let song_ids = &result.iter().map(|x| x.song_id).collect::<Vec<_>>();
    let songs_map = song::get_public_detail_with_cache(redis.clone(), pool, song_ids).await?;
    let songs = song_ids
        .iter()
        .filter_map(|id| songs_map.get(id).cloned())
        .collect();
    Ok(songs)
}
/// Songs hidden after a list was cached are dropped when it's read.
async fn retain_visible(redis: &ConnectionManager, pool: &PgPool, mut songs: Vec<PublicSongDetail>) -> anyhow::Result<Vec<PublicSongDetail>> {
    let ids: Vec<SongId> = songs.iter().map(|x| x.id).collect();
    let visible = song::get_public_detail_with_cache(redis.clone(), pool, &ids).await?;
    songs.retain(|x| visible.contains_key(&x.id));
    Ok(songs)
}

pub async fn get_recent_songs(
    lock: RedLock,
    redis: ConnectionManager,
    pool: &PgPool,
    cursor: Option<DateTime<Utc>>, limit: i32, after: bool,
) -> anyhow::Result<Vec<PublicSongDetail>> {
    let songs = get_recent_songs_unfiltered(lock, redis.clone(), pool, cursor, limit, after).await?;
    retain_visible(&redis, pool, songs).await
}

/// `cache_key` is the user id, or a negative group number for anonymous users.
pub async fn get_recommend(cache_key: i64, lock: RedLock, redis: ConnectionManager, pool: &PgPool) -> anyhow::Result<Vec<PublicSongDetail>> {
    let songs = get_recommend_unfiltered(cache_key, lock, redis.clone(), pool).await?;
    retain_visible(&redis, pool, songs).await
}

pub async fn get_hot_songs(redis: &ConnectionManager, pool: &Pool<Postgres>, day_delta: i64, limit: i64) -> anyhow::Result<Vec<PublicSongDetail>> {
    let songs = get_hot_songs_unfiltered(redis, pool, day_delta, limit).await?;
    retain_visible(redis, pool, songs).await
}
