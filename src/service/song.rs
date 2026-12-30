use crate::db::creator::CreatorDao;
use crate::db::origin::{OriginArtistId, OriginWorkDao, OriginWorkId};
use crate::db::song::{ISongDao, Song, SongDao, SongId, SongOriginInfo, SongProductionCrew};
use crate::db::song_tag::{ISongTagDao, SongTagDao};
use crate::db::user::{IUserDao, UserDao, UserId};
use crate::db::CrudDao;
use crate::service::audio_variant::{self, AudioVariant};
use crate::service::origin::{self, OriginWorkBrief};
use crate::service::song_like;
use crate::web::routes::song::TagItem;
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use itertools::Itertools;
use rand::RngExt;
use redis::aio::ConnectionManager;
use redis::{AsyncTypedCommands, MSetOptions, SetExpiry};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, warn};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublicSongDetail {
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub tags: Vec<TagItem>,
    pub duration_seconds: i32,
    pub lyrics: String,
    pub audio_url: String,
    pub cover_url: String,
    pub production_crew: Vec<SongProductionCrew>,
    /// 0: original, 1: derivative work, 2: tertiary work
    pub creation_type: i32,
    pub origin_infos: Vec<CreationTypeInfo>,
    pub uploader_uid: UserId,
    pub uploader_name: String,
    pub play_count: i64,
    pub like_count: i64,
    pub external_links: Vec<ExternalLink>,
    /// @since 251102
    pub create_time: DateTime<Utc>,
    /// @since 251102
    pub release_time: DateTime<Utc>,
    /// @since 251105
    pub gain: Option<f32>,
    /// @since 251105
    pub explicit: Option<bool>,
    /// Marked private ("only visible to me") by its uploader. Only the uploader (or committee
    /// reviewers when a report case exists) gets it from the detail endpoints; public lists leave
    /// it out.
    /// @since 261222
    pub is_private: bool,
    /// Hidden by the platform. Only its uploader gets it from the detail endpoints; lists leave
    /// it out.
    /// @since 261008
    #[serde(default)]
    pub is_hidden: bool,
    /// `audio_url` in other qualities. Often empty: an MP3 has none, and others get theirs some time
    /// after they are published.
    /// @since 261230
    #[serde(default)]
    pub audio_variants: Vec<AudioVariant>,
}

impl PublicSongDetail {
    /// Publicly visible iff neither marked private by its uploader nor hidden by platform moderation.
    pub const fn is_public(&self) -> bool {
        !self.is_private && !self.is_hidden
    }

    /// Standard user-facing visibility: public to everyone, non-public only to its uploader.
    pub fn is_visible_to(&self, viewer_uid: Option<UserId>) -> bool {
        self.is_public() || viewer_uid == Some(self.uploader_uid)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreationTypeInfo {
    // If `song_id` is Some, the rest fields could be None
    pub song_display_id: Option<String>,
    /// @since 261128
    #[serde(default)]
    pub origin_work_id: Option<OriginWorkId>,
    /// @since 261128
    #[serde(default)]
    pub origin_work: Option<OriginWorkBrief>,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub url: Option<String>,
    pub origin_type: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalLink {
    pub platform: String,
    pub url: String,
}

impl CreationTypeInfo {
    pub fn from_song_origin_info(
        x: SongOriginInfo,
        song_display_id: Option<String>,
        origin_work: Option<OriginWorkBrief>,
    ) -> Self {
        CreationTypeInfo {
            song_display_id,
            origin_work_id: x.origin_work_id,
            origin_work,
            title: x.origin_title.clone(),
            artist: x.origin_artist.clone(),
            url: x.origin_url.clone(),
            origin_type: x.origin_type,
        }
    }
}

/// Loads a song row iff it exists and is publicly visible (`!is_private && !is_hidden`).
///
/// Prefer this over [`SongDao::get_by_id`] in any non-owner, non-moderation path so callers
/// cannot forget a visibility flag.
pub async fn get_public_by_id<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    id: SongId,
) -> sqlx::Result<Option<Song>> {
    Ok(SongDao::get_by_id(executor, id).await?.filter(Song::is_public))
}

/// Loads only the publicly visible song rows among `ids`.
pub async fn list_public_by_ids<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    ids: &[SongId],
) -> sqlx::Result<Vec<Song>> {
    Ok(SongDao::list_by_ids(executor, ids)
        .await?
        .into_iter()
        .filter(Song::is_public)
        .collect())
}

/// Loads all publicly visible song rows from the database.
pub async fn list_all_public<'e>(
    executor: impl sqlx::PgExecutor<'e>,
) -> sqlx::Result<Vec<Song>> {
    Ok(SongDao::list(executor)
        .await?
        .into_iter()
        .filter(Song::is_public)
        .collect())
}

/// Loads up to `limit` recent song rows before `create_time` and retains publicly visible ones.
pub async fn list_public_by_create_time_before<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    create_time: DateTime<Utc>,
    limit: i64,
) -> sqlx::Result<Vec<Song>> {
    Ok(SongDao::list_by_create_time_before(executor, create_time, limit)
        .await?
        .into_iter()
        .filter(Song::is_public)
        .collect())
}

/// Loads a song row iff it exists and is visible to `viewer_uid` (public, or uploaded by `viewer_uid`).
pub async fn get_visible_by_id<'e>(
    executor: impl sqlx::PgExecutor<'e>,
    id: SongId,
    viewer_uid: Option<UserId>,
) -> sqlx::Result<Option<Song>> {
    Ok(SongDao::get_by_id(executor, id)
        .await?
        .filter(|song| song.is_visible_to(viewer_uid)))
}

/// Checks via the song detail cache whether `viewer_uid` may interact with `song_id`
/// (e.g. recording play history or liking). Returns `false` when the song exists and is
/// non-public to `viewer_uid`.
pub async fn can_viewer_interact(
    redis: ConnectionManager,
    sql_pool: &PgPool,
    song_id: SongId,
    viewer_uid: Option<UserId>,
) -> anyhow::Result<bool> {
    let mut details = get_detail_with_cache(redis, sql_pool, &[song_id]).await?;
    Ok(details
        .remove(&song_id)
        .is_none_or(|song| song.is_visible_to(viewer_uid)))
}

/// The song unless it is private or hidden.
pub async fn get_public_detail_with_cache_by_display_id(
    redis: ConnectionManager,
    sql_pool: &PgPool,
    song_display_id: &str,
) -> Result<Option<PublicSongDetail>, anyhow::Error> {
    Ok(get_detail_with_cache_by_display_id(redis, sql_pool, song_display_id).await?.filter(|x| x.is_public()))
}

/// The song, hidden or not.
pub async fn get_detail_with_cache_by_display_id(
    mut redis: ConnectionManager,
    sql_pool: &PgPool,
    song_display_id: &str,
) -> Result<Option<PublicSongDetail>, anyhow::Error> {
    let cache_key_display_id = format!("song:detail:{}", song_display_id);
    let cache: Option<String> = redis.get(&cache_key_display_id).await?;

    if let Some(cache) = cache {
        if cache == "null" {
            return Ok(None);
        } else if let Ok(v) = serde_json::from_str::<PublicSongDetail>(&cache) {
            return Ok(Some(v));
            // If parse failed, continue to fallback
        }
    }

    let data = get_from_db_by_display_id(&redis, sql_pool, song_display_id).await?;
    match data {
        Some(data) => {
            // Set cache both for id and display_id
            let cache_key = format!("song:detail:{}", data.id);
            let _: () = redis.set_ex(cache_key, serde_json::to_string(&data)?, 30 * 60).await?;
            let _: () = redis.set_ex(cache_key_display_id, serde_json::to_string(&data)?, 30 * 60).await?;
            Ok(Some(data))
        }
        None => {
            // Not exists to forbid cache-through
            let _: () = redis.set_ex(cache_key_display_id, "null", 30 * 60).await?;
            Ok(None)
        }
    }
}

/// The songs that exist and are publicly visible, by id.
pub async fn get_public_detail_with_cache(
    redis: ConnectionManager,
    sql_pool: &PgPool,
    song_id_list: &[SongId],
) -> Result<HashMap<SongId, PublicSongDetail>, anyhow::Error> {
    let mut songs = get_detail_with_cache(redis, sql_pool, song_id_list).await?;
    songs.retain(|_, x| x.is_public());
    Ok(songs)
}

/// The songs that exist, hidden or not, by id.
pub async fn get_detail_with_cache(
    mut redis: ConnectionManager,
    sql_pool: &PgPool,
    song_id_list: &[SongId],
) -> Result<HashMap<SongId, PublicSongDetail>, anyhow::Error> {
    if song_id_list.is_empty() { return Ok(HashMap::new()) }
    let start = Instant::now();
    let cache_keys = song_id_list.iter().map(|id| format!("song:detail:{}", id))
        .collect::<Vec<_>>();

    let cache: Vec<Option<String>> = redis.mget(&cache_keys).await?;
    let mut cached: HashMap<SongId, PublicSongDetail> = HashMap::with_capacity(song_id_list.len());

    let mut missed_ids: Vec<SongId> = vec![];
    for (idx, x) in cache.iter().enumerate() {
        let song_id = song_id_list[idx];
        match x {
            Some(cache) => {
                // Cached
                if cache == "null" {
                    // Skip this item
                    continue;
                } else {
                    match serde_json::from_str::<PublicSongDetail>(&cache) {
                        Ok(x) => {
                            cached.insert(song_id, x);
                        }
                        Err(e) => {
                            // Written by another version of the server: read it from the database.
                            warn!("Failed to parse cache for song id {}, falling back to DB: {e:?}", song_id);
                            missed_ids.push(song_id);
                        }
                    }
                }
            }
            None => {
                missed_ids.push(song_id);
            }
        }
    }

    // Not cached, fetch from database
    let fetched = get_from_db_by_ids(sql_pool, &missed_ids).await?
        .into_iter().map(|x| (x.id, x))
        .collect::<HashMap<_, _>>();

    let cache_to_save_items = missed_ids.iter().map(|song_id| {
        let cache_key = format!("song:detail:{}", song_id);
        let item = fetched.get(song_id);
        let cache_items = match item {
            Some(data) => {
                // Set cache both for id and display_id
                let cache_key_display_id = format!("song:detail:{}", data.display_id);
                let v = serde_json::to_string(&data)?;
                vec![
                    (cache_key, v.clone()),
                    (cache_key_display_id, v)
                ]
            }
            None => {
                vec![(cache_key, "null".to_string())]
            }
        };
        Ok::<_, anyhow::Error>(cache_items)
    })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter().flatten().collect::<Vec<_>>();

    if !cache_to_save_items.is_empty() {
        redis.mset_ex(&cache_to_save_items, MSetOptions::default().with_expiration(SetExpiry::EX(rand::random_range(30 * 60..40 * 60)))).await?;
    }

    // Assemble the cached and fetch
    cached.extend(fetched);

    debug!("Get public detail with cache spent {} ms", start.elapsed().as_millis());
    Ok(cached)
}

pub async fn get_public_detail_with_cache_legacy(
    mut redis: ConnectionManager,
    sql_pool: &PgPool,
    song_id_list: &[SongId],
) -> Result<Vec<Option<PublicSongDetail>>, anyhow::Error> {
    if song_id_list.is_empty() { 
        return Ok(vec![]);
    }
    let cache_keys = song_id_list.iter().map(|id| format!("song:detail:{}", id))
        .collect::<Vec<_>>();

    let cache: Vec<Option<String>> = redis.mget(&cache_keys).await?;
    let mut result: Vec<Option<PublicSongDetail>> = Vec::with_capacity(song_id_list.len());

    for (idx, x) in cache.iter().enumerate() {
        let song_id = song_id_list[idx];
        let parsed = match x {
            Some(raw) if raw == "null" => {
                result.push(None);
                continue;
            }
            Some(raw) => match serde_json::from_str::<PublicSongDetail>(raw) {
                Ok(detail) => Some(detail),
                Err(e) => {
                    warn!("Failed to parse cache for song id {}, falling back to DB: {e:?}", song_id);
                    None
                }
            },
            None => None,
        };

        if let Some(detail) = parsed {
            result.push(detail.is_public().then_some(detail));
            continue;
        }

        // Not cached or failed to parse: fetch from database and refresh cache
        let data = get_from_db_by_id(&redis, sql_pool, song_id).await?;
        let cache_key = format!("song:detail:{}", song_id);
        match data {
            Some(data) => {
                let cache_key_display_id = format!("song:detail:{}", data.display_id);
                let _: () = redis.set_ex(cache_key, serde_json::to_string(&data)?, rand::random_range(30 * 60..40 * 60)).await?;
                let _: () = redis.set_ex(cache_key_display_id, serde_json::to_string(&data)?, rand::random_range(30 * 60..40 * 60)).await?;
                result.push(data.is_public().then_some(data))
            }
            None => {
                let _: () = redis.set_ex(cache_key, "null", rand::random_range(30 * 60..40 * 60)).await?;
                result.push(None)
            }
        }
    }

    Ok(result)
}

async fn get_from_db_by_display_id(
    redis: &ConnectionManager,
    sql_pool: &PgPool,
    song_display_id: &str,
) -> anyhow::Result<Option<PublicSongDetail>> {
    // Fallback to database
    let song = if let Some(x) = SongDao::get_by_display_id(sql_pool, song_display_id).await? {
        x
    } else {
        // Song does not exist in the database
        return Ok(None)
    };

    assemble_from_db(redis, sql_pool, song).await
}

async fn get_from_db_by_id(
    redis: &ConnectionManager,
    sql_pool: &PgPool,
    song_id: SongId,
) -> anyhow::Result<Option<PublicSongDetail>> {
    let song = if let Some(x) = SongDao::get_by_id(sql_pool, song_id).await? {
        x
    } else {
        // Song does not exist in the database
        return Ok(None)
    };
    assemble_from_db(redis, sql_pool, song).await
}

async fn get_from_db_by_ids(
    sql_pool: &PgPool,
    song_ids: &[SongId],
) -> anyhow::Result<Vec<PublicSongDetail>> {
    if song_ids.is_empty() {
        return Ok(vec![]);
    }
    
    let songs = SongDao::list_by_ids(sql_pool, song_ids).await?;

    assemble_from_db_batch(sql_pool, &songs).await
}

async fn assemble_from_db_batch(
    sql_pool: &PgPool,
    songs: &[Song],
) -> anyhow::Result<Vec<PublicSongDetail>> {
    if songs.is_empty() { 
        return Ok(vec![]);
    }
    
    // WTF did I write?
    let song_ids = Arc::new(songs.iter().map(|x| x.id).collect_vec());

    let a = tokio::spawn({
        let sql_pool = sql_pool.clone();
        let song_ids = Arc::clone(&song_ids);
        async move {
            let tag_id_map = SongTagDao::list_by_song_ids(&sql_pool, &song_ids).await?;
            let tag_ids = tag_id_map.values().flatten().cloned().collect_vec();
            let tags_ref = SongTagDao::list_by_ids(&sql_pool, &tag_ids).await?
                .into_iter().map(|x| (x.id, x))
                .collect::<HashMap<_, _>>();
            Ok::<_, anyhow::Error>((tag_id_map, tag_ids, tags_ref))
        }
    });

    let user_ids = songs.iter().map(|x| x.uploader_uid).collect_vec();
    let b = tokio::spawn({
        let sql_pool = sql_pool.clone();
        async move {
            let uploader_users_map = UserDao::list_by_ids(&sql_pool, &user_ids).await?
                .into_iter().map(|x| (x.id, x))
                .collect::<HashMap<_, _>>();
            Ok::<_, anyhow::Error>(uploader_users_map)
        }
    });
    let c = tokio::spawn({
        let sql_pool = sql_pool.clone();
        let song_ids = Arc::clone(&song_ids);
        async move {
            let origin_infos = SongDao::list_origin_info_by_song_ids(&sql_pool, &song_ids).await?;
            let origin_info_ref = SongDao::list_by_ids(
                &sql_pool,
                &origin_infos.iter().filter_map(|x| x.origin_song_id).collect::<Vec<_>>(),
            ).await?
                .into_iter().map(|x| (x.id, x))
                .collect::<HashMap<_, _>>();
            let origin_work_ids: Vec<OriginWorkId> = origin_infos
                .iter()
                .filter_map(|x| x.origin_work_id)
                .collect();
            let origin_work_map = origin::build_work_briefs(&sql_pool, &origin_work_ids).await?;

            let origin_info_map = origin_infos
                .into_iter().into_group_map_by(|x| x.song_id);
            Ok::<_, anyhow::Error>((origin_info_ref, origin_work_map, origin_info_map))
        }
    });

    let d = tokio::spawn({
        let sql_pool = sql_pool.clone();
        let song_ids = Arc::clone(&song_ids);
        async move {
            let external_links_map = SongDao::list_external_link_by_song_ids(&sql_pool, &song_ids).await?
                .into_iter().into_group_map_by(|x| x.song_id);
            Ok::<_, anyhow::Error>(external_links_map)
        }
    });

    let play_counts_map_fut = SongDao::count_plays_batch(sql_pool, &song_ids);

    let f = tokio::spawn({
        let sql_pool = sql_pool.clone();
        let song_ids = Arc::clone(&song_ids);
        async move {
            let production_crew = SongDao::list_production_crew_by_song_ids(&sql_pool, &song_ids).await?
                .into_iter().into_group_map_by(|x| x.song_id);
            Ok::<_, anyhow::Error>(production_crew)
        }
    });

    let like_counts_map_fut = SongDao::count_likes_batch(sql_pool, &song_ids);
    let audio_variants_map_fut = audio_variant::list_current(sql_pool, songs);

    let (a, b, c, d, e, f, g, h) = tokio::join!(a, b, c, d, play_counts_map_fut, f, like_counts_map_fut, audio_variants_map_fut);
    let (
        (mut tag_id_map, _tag_ids, tags_ref),
        uploader_users_map,
        (origin_info_ref, origin_work_map, mut origin_info_map),
        mut external_links_map,
        mut play_counts_map,
        mut production_crew,
        mut like_counts_map,
        mut audio_variants_map
    ) = (a??, b??, c??, d??, e?, f??, g?, h?);


    let result = songs.into_iter().map(|song| {
        let tag_ids = tag_id_map.remove(&song.id).unwrap_or_else(|| vec![]);
        let tags = tag_ids.into_iter().filter_map(|tag_id| {
            tags_ref.get(&tag_id).cloned()
        }).map(|x| TagItem {
            id: x.id,
            name: x.name,
            description: x.description,
        }).collect_vec();

        let production_crew = production_crew.remove(&song.id).unwrap_or_else(|| vec![]);
        let origin_infos = origin_info_map.remove(&song.id).unwrap_or_else(|| vec![])
            .into_iter().map(|info| {
            let id = info.origin_song_id;
            let display_id = id.and_then(|x| origin_info_ref.get(&x).map(|x| x.display_id.clone()));
            let origin_work = info.origin_work_id.and_then(|wid| origin_work_map.get(&wid).cloned());
            CreationTypeInfo::from_song_origin_info(info, display_id, origin_work)
        }).collect_vec();
        let play_count = play_counts_map.remove(&song.id).unwrap_or(0);
        let like_count = like_counts_map.remove(&song.id).unwrap_or(0);
        let external_links = external_links_map.remove(&song.id).unwrap_or_else(|| vec![])
            .into_iter().map(|x| ExternalLink { platform: x.platform, url: x.url })
            .collect_vec();
        let uploader_name = uploader_users_map.get(&song.uploader_uid)
            .map(|x| x.username.clone())
            .unwrap_or("unknown".to_string()).clone();

        let data = PublicSongDetail {
            id: song.id,
            display_id: song.display_id.clone(),
            title: song.title.clone(),
            subtitle: song.subtitle.clone(),
            description: song.description.clone(),
            tags,
            duration_seconds: song.duration_seconds,
            lyrics: song.lyrics.clone(),
            audio_url: song.file_url.clone(),
            cover_url: song.cover_art_url.clone(),
            production_crew,
            creation_type: song.creation_type,
            origin_infos,
            uploader_uid: song.uploader_uid,
            uploader_name,
            play_count,
            like_count,
            external_links,
            create_time: song.create_time,
            release_time: song.release_time,
            gain: song.gain,
            explicit: song.explicit,
            is_private: song.is_private,
            is_hidden: song.is_hidden,
            audio_variants: audio_variants_map.remove(&song.id).unwrap_or_default(),
        };
        data
    }).collect_vec();

    Ok(result)
}

async fn assemble_from_db(
    redis: &ConnectionManager,
    sql_pool: &PgPool,
    song: Song,
) -> anyhow::Result<Option<PublicSongDetail>> {
    let tag_ids = SongDao::list_tags_by_song_id(sql_pool, song.id).await?;
    let tags = SongTagDao::list_by_ids(sql_pool, &tag_ids).await?.into_iter().map(|x|
        TagItem {
            id: x.id,
            name: x.name,
            description: x.description,
        }
    ).collect();

    let uploader_name = UserDao::get_by_id(sql_pool, song.uploader_uid).await?
        .map(|x| x.username).unwrap_or_else(|| "Invalid".to_string());

    let origin_infos = SongDao::list_origin_info_by_song_id(sql_pool, song.id).await?;
    let mut id_display_map = HashMap::new();

    for origin_song_id in origin_infos.iter().filter_map(|x| x.origin_song_id) {
        match SongDao::get_by_id(sql_pool, origin_song_id).await? {
            Some(y) => {
                id_display_map.insert(origin_song_id, y.display_id);
            }
            None => {
                // TODO: Consider to use other way to indicate the song was deleted
                id_display_map.insert(origin_song_id, "deleted".to_string());
            }
        }
    }

    let origin_work_ids: Vec<OriginWorkId> = origin_infos
        .iter()
        .filter_map(|x| x.origin_work_id)
        .collect();
    let origin_work_map = origin::build_work_briefs(sql_pool, &origin_work_ids).await?;

    let origin_infos_mapped = origin_infos.into_iter().map(|x| {
        let id = x.origin_song_id;
        let origin_work = x.origin_work_id.and_then(|wid| origin_work_map.get(&wid).cloned());
        CreationTypeInfo::from_song_origin_info(x, id.and_then(|x| id_display_map.get(&x).cloned()), origin_work)
    }).collect();

    let production_crew = SongDao::list_production_crew_by_song_id(sql_pool, song.id).await?;

    let like_count = song_like::get_song_likes(&redis, sql_pool, song.id).await?;
    let play_count = SongDao::count_plays(sql_pool, song.id).await?;

    let external_links = SongDao::list_external_link_by_song_id(sql_pool, song.id).await?
        .into_iter().map(|x| ExternalLink {
        platform: x.platform,
        url: x.url,
    }).collect();
    let audio_variants = audio_variant::list_current(sql_pool, std::slice::from_ref(&song)).await?
        .remove(&song.id).unwrap_or_default();
    let data = PublicSongDetail {
        id: song.id,
        display_id: song.display_id.to_string(),
        title: song.title.to_string(),
        subtitle: song.subtitle.to_string(), // What?
        description: song.description.to_string(),
        tags: tags,
        duration_seconds: song.duration_seconds,
        lyrics: song.lyrics.to_string(),
        audio_url: song.file_url.to_string(),
        cover_url: song.cover_art_url.to_string(),
        production_crew: production_crew,
        creation_type: song.creation_type,
        origin_infos: origin_infos_mapped,
        uploader_uid: song.uploader_uid,
        uploader_name: uploader_name,
        play_count: play_count,
        like_count: like_count,
        external_links: external_links,
        create_time: song.create_time,
        release_time: song.release_time,
        gain: song.gain,
        explicit: song.explicit,
        is_private: song.is_private,
        is_hidden: song.is_hidden,
        audio_variants,
    };

    Ok(Some(data))
}


/// Pattern: JM-AAAA-000
pub fn generate_song_display_id() -> String {
    let mut rng = rand::rng();

    let letters: String = (0..4)
        .map(|_| rng.random_range(b'A'..=b'Z') as char)
        .collect();

    let numbers: String = (0..3)
        .map(|_| rng.random_range(b'0'..=b'9') as char)
        .collect();

    format!("JM-{}-{}", letters, numbers)
}
#[derive(Debug, thiserror::Error)]
pub enum SetPrivateError {
    #[error("song not found")]
    NotFound,
    #[error("you are not allowed to modify this song")]
    PermissionDenied,
    #[error("this song is hidden by moderation; submit a modification to restore it first")]
    SongHiddenByPlatform,
}

async fn recompute_visibility_dependents_tx(
    tx: &mut sqlx::PgTransaction<'_>,
    song_id: SongId,
    uploader_uid: UserId,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    crate::db::origin::SongOriginQueryDao::advisory_xact_lock_shared(tx, origin::ORIGIN_MERGE_LOCK_KEY).await?;
    let origins = SongDao::list_origin_info_by_song_id(&mut **tx, song_id).await?;
    let work_ids: Vec<OriginWorkId> = origins.into_iter().filter_map(|o| o.origin_work_id).collect();
    if !work_ids.is_empty() {
        origin::recount_cited_works_tx(tx, &work_ids).await?;
    }
    CreatorDao::recompute_song_stats_for_user(tx, uploader_uid, now).await?;
    Ok(())
}

/// Toggles uploader-controlled `is_private` inside `tx`. Blocked while `is_hidden` is set so
/// creator visibility and platform moderation never collide. Call [refresh_after_visibility_change]
/// after committing when the second element (`changed`) is `true`.
/// @since 261222
pub async fn set_private(
    tx: &mut sqlx::PgTransaction<'_>,
    operator_uid: UserId,
    song_id: SongId,
    private: bool,
) -> crate::service::errors::ServiceResult<(Song, bool), SetPrivateError> {
    use crate::service::errors::ServiceError;

    let Some(mut song) = SongDao::get_by_id_for_update(&mut **tx, song_id)
        .await
        .map_err(anyhow::Error::from)?
    else {
        return Err(ServiceError::BusinessError(SetPrivateError::NotFound));
    };
    if song.uploader_uid != operator_uid {
        return Err(ServiceError::BusinessError(SetPrivateError::PermissionDenied));
    }
    if song.is_hidden {
        return Err(ServiceError::BusinessError(SetPrivateError::SongHiddenByPlatform));
    }
    if song.is_private == private {
        return Ok((song, false));
    }

    let now = Utc::now();
    SongDao::set_private(&mut **tx, song_id, private, now)
        .await
        .map_err(anyhow::Error::from)?;
    song.is_private = private;
    song.update_time = now;

    recompute_visibility_dependents_tx(tx, song_id, song.uploader_uid, now).await?;
    Ok((song, true))
}

/// Hides or shows a song for everyone but its uploader, in the caller's transaction. Returns the
/// song if it exists. Call [refresh_after_visibility_change] after committing.
/// @since 261008
pub async fn set_hidden(tx: &mut sqlx::PgTransaction<'_>, song_id: SongId, hidden: bool) -> anyhow::Result<Option<Song>> {
    if !SongDao::set_hidden(&mut **tx, song_id, hidden).await? {
        return Ok(None);
    }
    let song = SongDao::get_by_id(&mut **tx, song_id).await?;
    if let Some(ref s) = song {
        recompute_visibility_dependents_tx(tx, song_id, s.uploader_uid, Utc::now()).await?;
    }
    Ok(song)
}

/// Clears cached `/song/page_by_user` pages for `uploader_uid`.
pub async fn clear_user_songs_cache(mut redis: ConnectionManager, uploader_uid: UserId) {
    let pattern = format!("user_songs:{uploader_uid}:*");
    let keys_res: Result<Vec<String>, _> = match redis.scan_match(&pattern).await {
        Ok(iter) => iter.try_collect().await,
        Err(e) => Err(e),
    };
    match keys_res {
        Ok(keys) if !keys.is_empty() => {
            if let Err(e) = redis.del(&keys).await {
                warn!(uploader_uid = uploader_uid.0, "Failed to clear user_songs cache: {e:?}");
            }
        }
        Ok(_) => {}
        Err(e) => warn!(uploader_uid = uploader_uid.0, "Failed to scan user_songs cache: {e:?}"),
    }
}

/// Clears the cached details of a song. Failures are logged: caches expire on their own.
pub async fn clear_detail_cache(mut redis: ConnectionManager, song_id: SongId, display_id: &str) {
    let keys = [format!("song:detail:{song_id}"), format!("song:detail:{display_id}")];
    if let Err(e) = redis.del(&keys).await {
        warn!(song_id = song_id.0, "Failed to clear song detail caches: {e:?}");
    }
}

/// Updates the search index and clears cached details and lists after [set_hidden] or [set_private]
/// commits. Failures are logged: the database is already right, and caches expire on their own.
/// @since 261008
pub async fn refresh_after_visibility_change(state: &crate::web::state::AppState, song: &Song) {
    let index_result = if !song.is_public() {
        crate::search::song::delete_song_document(&state.meilisearch, &[song.id]).await.map_err(anyhow::Error::from)
    } else {
        crate::search::song::add_or_replace_document(&state.meilisearch, &state.sql_pool, &[song.id]).await
    };
    if let Err(e) = index_result {
        warn!(song_id = song.id.0, "Failed to update the song search index: {e:?}");
    }
    if let Ok(origins) = SongDao::list_origin_info_by_song_id(&state.sql_pool, song.id).await {
        let work_ids: Vec<OriginWorkId> = origins.into_iter().filter_map(|o| o.origin_work_id).collect();
        if !work_ids.is_empty() {
            let links = OriginWorkDao::list_artists_by_work_ids(&state.sql_pool, &work_ids)
                .await
                .unwrap_or_default();
            let artist_ids: Vec<OriginArtistId> = links.into_iter().map(|l| l.artist_id).collect();
            origin::refresh_origin_search(state, &work_ids, &artist_ids).await;
        }
    }
    let mut redis = state.redis_conn.clone();
    let keys = [
        format!("song:detail:{}", song.id),
        format!("song:detail:{}", song.display_id),
        "vrc:catalog:eligible_ids:mp3".to_string(),
        "vrc:catalog:eligible_ids:all".to_string(),
        "vrc:v2:catalog".to_string(),
    ];
    if let Err(e) = redis.del(&keys).await {
        warn!(song_id = song.id.0, "Failed to clear song detail/vrc caches: {e:?}");
    }
    crate::service::vrc::v2::spawn_refresh(state).await;
    clear_user_songs_cache(state.redis_conn.clone(), song.uploader_uid).await;
    crate::service::creator_recommend::pool::invalidate_snapshot_cache(state.redis_conn.clone()).await;
    if let Err(e) = crate::service::recommend_v2::notify_update(song.id, state.redis_conn.clone()).await {
        warn!(song_id = song.id.0, "Failed to clear song list caches: {e:?}");
    }
}
