use crate::db::report::ReportCaseDao;
use crate::db::song::{ISongDao, SongDao, SongId};
use crate::db::song_tag::{ISongTagDao, SongTag, SongTagDao};
use crate::db::CrudDao;
use crate::db::user::UserId;
use crate::service::errors::ServiceError;
use crate::service::song::{PublicSongDetail, SetPrivateError};
use crate::service::song_play::{
    self, PlayActor, PlayChannel, PlayCooldown, PlaySourceSpec, RecordPlayOutcome,
    RecordPlayParams,
};
use crate::service::tag_recommend;
use crate::service::{committee, recommend_v2, song, song_like};
use crate::util::{self, IsBlank};
use crate::web::extractors::XRealIP;
use crate::web::jwt::{Claims, OptionalClaims};
use crate::web::result::WebResult;
use crate::web::routes::publish;
use crate::web::state::AppState;
use crate::{err, ok, search};
use async_backtrace::framed;
use axum::extract::{DefaultBodyLimit, Query, State};
use aide::axum::routing::{get, post, get_with, post_with};
use crate::web::routes::{since, since_experimental};
use aide::axum::ApiRouter;
use axum::Json;
use chrono::{DateTime, TimeDelta, Utc};
use itertools::Itertools;
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use std::ops::Sub;
use std::time::Duration;
use tracing::log::warn;

pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        // Core operations
        .api_route("/upload_audio_file", post(publish::upload_audio_file).layer(DefaultBodyLimit::max(20 * 1024 * 1024)))
        .api_route("/upload_cover_image", post(publish::upload_cover_image).layer(DefaultBodyLimit::max(10 * 1024 * 1024)))
        .api_route("/delete", post(publish::delete))
        .api_route("/publish", post(publish::publish))
        .api_route("/set_private", post_with(set_private, since("261222")))
        .api_route("/detail", get(detail))
        .api_route("/detail_by_id", get(detail_by_id))
        .api_route("/page_by_user", get(page_by_user))
        .api_route("/preview_play", post_with(preview_play, since("261216")))
        // Discovery
        .api_route("/search", get(search))
        .api_route("/recent_v2", get(recent_v2))
        .api_route("/hot/weekly", get(hot_weekly))
        .api_route("/recommend", get(recommend))
        .api_route("/recommend_anonymous", get(recommend_anonymous))
        // Tags
        .api_route("/tag/create", post(tag_create))
        .api_route("/tag/search", get(tag_search))
        .api_route("/tag/recommend", get(tag_recommend))
        .api_route("/tag/recommend_anonymous", get(tag_recommend_anonymous))
        .nest("/likes", ApiRouter::new()
            .api_route("/like", post_with(like, since_experimental("250328")))
            .api_route("/unlike", post_with(unlike, since_experimental("250328")))
            .api_route("/status", get_with(likes_status, since_experimental("250328")))
            .api_route("/page_my_likes", get_with(page_my_likes, since_experimental("250328"))),
        )
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DetailReq {
    /// Actually the JMID
    pub id: String,
}

pub type DetailResp = PublicSongDetail;

/// @since 261222
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetPrivateReq {
    pub song_id: SongId,
    pub is_private: bool,
}

/// Sets or clears uploader-controlled `is_private` ("only visible to me") on a song.
/// Blocked while the song is hidden by platform moderation (`is_hidden`).
/// @since 261222
#[framed]
async fn set_private(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<SetPrivateReq>,
) -> WebResult<DetailResp> {
    let mut tx = state.sql_pool.begin().await?;
    let (updated_song, changed) = match song::set_private(&mut tx, claims.uid(), req.song_id, req.is_private).await {
        Ok(res) => res,
        Err(ServiceError::BusinessError(SetPrivateError::NotFound)) => {
            err!("not_found", "Song not found")
        }
        Err(ServiceError::BusinessError(SetPrivateError::PermissionDenied)) => {
            err!("permission_denied", "You are not allowed to modify this song")
        }
        Err(ServiceError::BusinessError(SetPrivateError::SongHiddenByPlatform)) => {
            err!("song_is_hidden", "This song is hidden by moderation; submit a modification to restore it first")
        }
        Err(ServiceError::Other(e)) => return Err(e.into()),
    };
    tx.commit().await?;

    if changed {
        song::refresh_after_visibility_change(&state, &updated_song).await;
    }

    let mut details = song::get_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &[updated_song.id],
    )
    .await?;
    match details.remove(&updated_song.id) {
        Some(detail) => ok!(detail),
        None => err!("not_found", "Song not found"),
    }
}

#[framed]
/// A non-public song is returned only to its uploader (or a committee reviewer when a report case exists).
async fn detail(
    state: State<AppState>,
    claims: OptionalClaims,
    params: Query<DetailReq>,
) -> WebResult<DetailResp> {
    let data = song::get_detail_with_cache_by_display_id(
        state.redis_conn.clone(),
        &state.sql_pool,
        &params.id,
    ).await?;
    match data {
        Some(x) if can_view_song(&state, &x, &claims).await? => ok!(x),
        _ => err!("not_found", "Song not found"),
    }
}

async fn can_view_song(
    state: &AppState,
    song: &DetailResp,
    claims: &OptionalClaims,
) -> anyhow::Result<bool> {
    let viewer_uid = claims.0.as_ref().map(Claims::uid);
    if song.is_visible_to(viewer_uid) {
        return Ok(true);
    }
    let Some(uid) = viewer_uid else {
        return Ok(false);
    };
    // Committee reviewers and contributors may inspect a non-public song when a report case exists,
    // preventing authors from switching a reported song to `is_private` to block moderation playback.
    if ReportCaseDao::get_by_target(&state.sql_pool, "song", song.id.0).await?.is_some()
        && committee::access(state, uid).await?.can_view
    {
        return Ok(true);
    }
    Ok(false)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DetailByIdReq {
    pub id: SongId,
}

/// A non-public song is returned only to its uploader (or a committee reviewer when a report case exists).
async fn detail_by_id(
    state: State<AppState>,
    claims: OptionalClaims,
    params: Query<DetailByIdReq>,
) -> WebResult<DetailResp> {
    let mut data = song::get_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &[params.id],
    ).await?;
    match data.remove(&params.id) {
        Some(x) if can_view_song(&state, &x, &claims).await? => ok!(x),
        _ => err!("not_found", "Song not found"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageByUserReq {
    pub user_id: UserId,
    pub page: Option<i64>,
    pub size: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageByUserResp {
    pub songs: Vec<DetailResp>,
    pub total: i64,
    pub page: i64,
    pub size: i64,
}

pub struct DeleteReq {
    pub song_id: SongId,
}

#[framed]
async fn page_by_user(
    state: State<AppState>,
    claims: OptionalClaims,
    req: Query<PageByUserReq>,
) -> WebResult<PageByUserResp> {
    let page = req.page.unwrap_or(0).max(0);
    let size = req.size.unwrap_or(20).min(50);
    let is_owner = claims.0.as_ref().is_some_and(|c| c.uid() == req.user_id);

    if is_owner {
        page_all_by_user(&state, req.user_id, page, size).await
    } else {
        page_public_by_user(&state, req.user_id, page, size).await
    }
}

async fn page_all_by_user(
    state: &AppState,
    user_id: UserId,
    page: i64,
    size: i64,
) -> WebResult<PageByUserResp> {
    let songs = SongDao::page_all_by_user(&state.sql_pool, user_id, page, size).await?;
    let song_ids = songs.iter().map(|x| x.id).collect::<Vec<SongId>>();
    let total = SongDao::count_all_by_user(&state.sql_pool, user_id).await?;

    let details = song::get_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &song_ids,
    )
    .await?;
    let songs: Vec<PublicSongDetail> = song_ids
        .iter()
        .filter_map(|id| details.get(id).cloned())
        .collect();
    ok!(PageByUserResp { songs, total, page, size })
}

async fn page_public_by_user(
    state: &AppState,
    user_id: UserId,
    page: i64,
    size: i64,
) -> WebResult<PageByUserResp> {
    // Try to get from the cache first
    if let Some(cached) = page_by_user_cache(state.redis_conn.clone(), user_id, page, size).await? {
        ok!(cached)
    }

    // Acquire lock
    let lock = state.red_lock.lock_with_timeout(&format!("user_songs_lock:{}", user_id), Duration::from_secs(10)).await?;

    // If the lock is gotten, try to get from the cache again
    if let Some(cached) = page_by_user_cache(state.redis_conn.clone(), user_id, page, size).await? {
        ok!(cached)
    }

    let songs = SongDao::page_public_by_user(&state.sql_pool, user_id, page, size).await?;
    let song_ids = songs.iter().map(|x| x.id).collect::<Vec<SongId>>();
    let total = SongDao::count_public_by_user(&state.sql_pool, user_id).await?;

    let songs = song::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &song_ids,
    ).await?;
    let songs: Vec<PublicSongDetail> = song_ids.iter().filter_map(|id| songs.get(id).cloned()).collect();
    let resp = PageByUserResp { songs, total, page, size };

    // Cache for 5 minutes
    set_page_by_user_cache(state.redis_conn.clone(), user_id, page, size, resp.clone()).await?;

    drop(lock);
    ok!(resp)
}

async fn page_by_user_cache(mut redis: ConnectionManager, user_id: UserId, page: i64, size: i64) -> anyhow::Result<Option<PageByUserResp>> {
    let cache_key = format!("user_songs:{}:{}:{}", user_id, page, size);
    if let Some(cached) = redis.get::<_, Option<String>>(&cache_key).await? {
        match serde_json::from_str::<PageByUserResp>(&cached) {
            Ok(x) => {
                Ok(Some(x))
            }
            Err(e) => {
                warn!("Failed to parse cache: {:?}", e);
                Ok(None)
            }
        }
    } else {
        Ok(None)
    }
}

async fn set_page_by_user_cache(mut redis: ConnectionManager, user_id: UserId, page: i64, size: i64, resp: PageByUserResp) -> anyhow::Result<()> {
    let cache_key = format!("user_songs:{}:{}:{}", user_id, page, size);
    let _: () = redis.set_ex(&cache_key, serde_json::to_string(&resp)?, 300).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchReq {
    pub q: String,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub filter: Option<String>,
    /// Since 260114
    pub sort_by: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchResp {
    pub hits: Vec<SearchSongItem>,
    pub query: String,
    pub processing_time_ms: u64,
    pub total_hits: Option<usize>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchSongItem {
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub artist: String,
    pub duration_seconds: i32,
    pub play_count: i64,
    pub like_count: i64,
    pub cover_art_url: String,
    /// Deprecated since 260114.
    /// Use detail endpoint to get audio URL
    #[schemars(extend("deprecated" = true))]
    pub audio_url: String,
    pub uploader_uid: UserId,
    pub uploader_name: String,
    /// since 251105
    pub explicit: Option<bool>,
    /// since 260114
    pub original_artists: Vec<String>,
    /// since 260114
    pub original_titles: Vec<String>,
}

#[framed]
async fn search(
    state: State<AppState>,
    req: Query<SearchReq>,
) -> WebResult<SearchResp> {
    // Validate search
    if req.q.is_blank() && req.filter.is_blank() {
        err!("invalid_query", "Query must not be blank")
    }

    let sort_method = match req.sort_by.as_deref() {
        Some("relevance") | None => None,
        Some("release_time_desc") => Some(search::song::SearchSortMethod::ReleaseTimeDesc),
        Some("release_time_asc") => Some(search::song::SearchSortMethod::ReleaseTimeAsc),
        Some("play_count_desc") => Some(search::song::SearchSortMethod::PlayCountDesc),
        Some("play_count_asc") => Some(search::song::SearchSortMethod::PlayCountAsc),
        Some(other) => {
            err!("invalid_sort_method", "Invalid sort method: {}", other)
        }
    };

    let search_query = search::song::SearchQuery {
        q: req.q.clone(),
        limit: req.limit,
        offset: req.offset,
        filter: req.filter.clone(),
        sort_method,
    };

    let result = search::song::search_songs(state.meilisearch.as_ref(), &search_query).await?;
    let hit_ids: Vec<SongId> = result.hits.into_iter().map(|x| x.id).collect();

    let details = song::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &hit_ids,
    ).await?
        .into_iter()
        .map(|(_, song)| SearchSongItem {
            id: song.id,
            display_id: song.display_id,
            title: song.title,
            subtitle: song.subtitle,
            description: song.description,
            artist: song.uploader_name.clone(),
            duration_seconds: song.duration_seconds,
            play_count: song.play_count,
            like_count: song.like_count,
            cover_art_url: song.cover_url,
            audio_url: song.audio_url,
            uploader_uid: song.uploader_uid,
            uploader_name: song.uploader_name,
            explicit: song.explicit,
            original_artists: song.origin_infos.iter().filter_map(|x| x.artist.clone()).collect_vec(),
            original_titles: song.origin_infos.iter().filter_map(|x| x.title.clone()).collect_vec(),
        })
        .collect::<Vec<_>>();

    ok!(SearchResp {
        hits: details,
        query: result.query,
        processing_time_ms: result.processing_time_ms,
        total_hits: result.hits_info.total_hits,
        limit: result.hits_info.limit,
        offset: result.hits_info.offset,
    })
}

/// Since 251102
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecentReq {
    pub cursor: Option<DateTime<Utc>>,
    pub limit: Option<i32>,
    pub after: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecentResp {
    pub songs: Vec<DetailResp>,
}

#[framed]
async fn recent_v2(
    state: State<AppState>,
    req: Query<RecentReq>,
) -> WebResult<RecentResp> {
    // Validate input
    let limit = req.limit.unwrap_or(50);
    if limit > 50 || limit < 0 {
        err!("invalid_limit", "Limit must be between 0 and 50")
    }
    if limit == 0 {
        ok!(RecentResp {songs: vec![]});
    }

    let after = req.after.unwrap_or(false);

    // ----
    let songs = recommend_v2::get_recent_songs(
        state.red_lock.clone(),
        state.redis_conn.clone(),
        &state.sql_pool,
        req.cursor,
        limit,
        after,
    ).await?;

    ok!(RecentResp {songs})
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct HotResp {
    pub songs: Vec<DetailResp>,
}

#[framed]
async fn hot_weekly(
    state: State<AppState>
) -> WebResult<HotResp> {
    let songs = recommend_v2::get_hot_songs(&state.redis_conn, &state.sql_pool, 7, 50).await?;
    ok!(HotResp {songs})
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecommendResp {
    pub songs: Vec<DetailResp>,
}

async fn recommend(
    claims: Claims,
    state: State<AppState>,
) -> WebResult<RecommendResp> {
    let recommend = recommend_v2::get_recommend(claims.uid().0, state.red_lock.clone(), state.redis_conn.clone(), &state.sql_pool).await?;
    let resp = RecommendResp { songs: recommend };
    ok!(resp)
}

async fn recommend_anonymous(
    ip: XRealIP,
    state: State<AppState>,
) -> WebResult<RecommendResp> {
    let recommend = recommend_v2::get_recommend_anonymous(&ip.0, state.red_lock.clone(), state.redis_conn.clone(), &state.sql_pool).await?;
    let resp = RecommendResp { songs: recommend };
    ok!(resp)
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LikeReq {
    pub song_id: SongId,
    pub playback_position_secs: Option<i32>,
}

#[framed]
async fn like(
    claims: Claims,
    state: State<AppState>,
    req: Json<LikeReq>,
) -> WebResult<()> {
    if !song::can_viewer_interact(
        state.redis_conn.clone(),
        &state.sql_pool,
        req.song_id,
        Some(claims.uid()),
    )
    .await?
    {
        err!("not_found", "Song not found");
    }

    song_like::like(
        &state.redis_conn, &state.sql_pool,
        claims.uid(), req.song_id,
        req.playback_position_secs
    ).await?;
    ok!(())
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnlikeReq {
    pub song_id: SongId,
}

#[framed]
async fn unlike(
    claims: Claims,
    state: State<AppState>,
    req: Json<UnlikeReq>,
) -> WebResult<()> {
    song_like::unlike(
        &state.redis_conn,
        &state.sql_pool,
        claims.uid(), req.song_id
    ).await?;
    ok!(())
}

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LikeStatusReq {
    pub song_id: SongId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct LikeStatusResp {
    pub liked: bool,
}

#[framed]
async fn likes_status(
    claims: Claims,
    state: State<AppState>,
    req: Query<LikeStatusReq>,
) -> WebResult<LikeStatusResp> {
    let liked = song_like::is_liked(
        &state.redis_conn,
        &state.sql_pool,
        claims.uid(), req.song_id,
    ).await?;
    ok!(LikeStatusResp { liked })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MyLikesReq {
    pub page_index: i64,
    pub page_size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MyLikesResp {
    /// Likes of songs that can be played.
    pub data: Vec<MyLikeItem>,
    pub page_size: i64,
    pub page_index: i64,
    pub total: i64,
    /// Likes on this page of songs that were deleted or hidden, to show as unavailable.
    /// @since 261008
    pub unavailable: Vec<UnavailableLikeItem>,
}

/// @since 261008
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnavailableLikeItem {
    pub song_id: SongId,
    pub liked_time: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MyLikeItem {
    pub song_data: PublicSongDetail,
    pub liked_time: DateTime<Utc>,
}

#[framed]
async fn page_my_likes(
    claims: Claims,
    state: State<AppState>,
    req: Query<MyLikesReq>,
) -> WebResult<MyLikesResp> {
    // Validate
    if req.page_index < 0 {
        err!("invalid_page_index", "Page index must be non-negative")
    }
    if req.page_size <= 0 || req.page_size > 50 {
        err!("invalid_page_size", "Page size must be between 1 and 50")
    }

    // Process
    let (total, songs) = song_like::page_by_user(
        &state.redis_conn,
        &state.sql_pool,
        claims.uid(),
        req.page_index,
        req.page_size,
    ).await?;
    let song_ids = songs.iter().map(|song| song.song_id).collect::<Vec<_>>();
    let song_details = song::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &song_ids,
    ).await?;
    let mut composed = Vec::with_capacity(songs.len());
    let mut unavailable = vec![];
    for like in songs {
        match song_details.get(&like.song_id).cloned() {
            Some(x) => composed.push(MyLikeItem { song_data: x, liked_time: like.create_time }),
            None => unavailable.push(UnavailableLikeItem { song_id: like.song_id, liked_time: like.create_time }),
        }
    }
    ok!(MyLikesResp {
        data: composed,
        unavailable,
        page_size: req.page_size,
        page_index: req.page_index,
        total
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagSearchReq {
    pub query: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagSearchResp {
    pub result: Vec<TagItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagItem {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
}

#[framed]
async fn tag_search(
    _claims: Claims, // Consider removing auth
    state: State<AppState>,
    req: Query<TagSearchReq>,
) -> WebResult<TagSearchResp> {
    // Validate
    if req.query.is_blank() {
        ok!(TagSearchResp { result: vec![] })
    }

    // TODO[opt](tag): Replace with real full-text search
    let result = SongTagDao::search_by_prefix(&state.sql_pool, &req.query).await?
        .into_iter().map(|x| TagItem {
        id: x.id,
        name: x.name,
        description: x.description,
    }).collect();
    ok!(TagSearchResp {result})
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagCreateReq {
    pub name: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagCreateResp {
    pub id: i64,
}

#[framed]
async fn tag_create(_claims: Claims, state: State<AppState>, req: Json<TagCreateReq>) -> WebResult<TagCreateResp> {
    // TODO[feat](song-tag): Need audit procedure
    if req.name.is_empty() || req.name.chars().count() > 10 {
        err!("invalid_name", "Invalid name")
    }

    // TODO[data-racing]: Add a mutex lock for these two operations
    if SongTagDao::get_by_name(&state.sql_pool, req.name.as_str()).await?.is_some() {
        err!("name_exists", "Tag name already exists")
    }

    let id = SongTagDao::insert(
        &state.sql_pool,
        &SongTag {
            id: 0,
            name: req.name.clone(),
            description: req.description.clone(),
            is_active: true,
            create_time: Utc::now(),
            update_time: Utc::now(),
        },
    ).await?;

    ok!(TagCreateResp { id })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagRecommendItem {
    pub id: i64,
    pub name: String,
    pub description: Option<String>,
    pub score: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagRecommendResp {
    pub result: Vec<TagRecommendItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TagRecommendRedisCache {
    pub result: Vec<TagRecommendItem>,
    pub create_time: DateTime<Utc>,
}

#[framed]
async fn tag_recommend(
    claims: Claims,
    mut state: State<AppState>,
) -> WebResult<TagRecommendResp> {
    // Resets at 6:00 UTC+8 every day
    let date = Utc::now().with_timezone(&chrono_tz::Asia::Shanghai).sub(TimeDelta::hours(6)).date_naive();
    let cache_key = format!("tags:recommend:{}:{}", claims.uid(), date);

    if let Some(cached) = state.redis_conn.get::<_, Option<String>>(&cache_key).await? {
        if let Ok(cache) = serde_json::from_str::<TagRecommendRedisCache>(&cached) {
            ok!(TagRecommendResp { result: cache.result })
        }
    }

    let since = Utc::now() - chrono::TimeDelta::days(30);
    let mut tags = tag_recommend::recommend_tags(&state.sql_pool, claims.uid(), 50, since).await?;
    // If it's empty, return random tags
    if tags.is_empty() {
        tags = SongTagDao::get_random_tags(&state.sql_pool, 20).await?
            .into_iter()
            .map(|x| (x, 0))
            .collect_vec();
    }

    let result = tags
        .into_iter()
        .map(|(t, score)| TagRecommendItem {
            id: t.id,
            name: t.name,
            description: t.description,
            score,
        })
        .collect::<Vec<_>>();

    let _: () = state.redis_conn.set_ex(
        &cache_key,
        serde_json::to_string(&TagRecommendRedisCache {
            result: result.clone(),
            create_time: Utc::now(),
        })?,
        86400,
    ).await?;

    ok!(TagRecommendResp { result })
}

/// This is global tag recommendation for all anonymous users, per day
async fn tag_recommend_anonymous(
    _ip: XRealIP,
    mut state: State<AppState>,
) -> WebResult<TagRecommendResp> {
    // Resets at 6:00 UTC+8 every day
    let date = Utc::now().with_timezone(&chrono_tz::Asia::Shanghai).sub(TimeDelta::hours(6)).date_naive();
    let cache_key = format!("tags:recommend:anonymous:{}", date);

    if let Some(cached) = state.redis_conn.get::<_, Option<String>>(&cache_key).await? {
        if let Ok(cache) = serde_json::from_str::<TagRecommendRedisCache>(&cached) {
            ok!(TagRecommendResp { result: cache.result })
        }
    }

    // For anonymous users, we can only recommend hot tags
    let mut tags = tag_recommend::get_hot_tags(&state.sql_pool, 10000, 20).await?;

    // If it's empty, return random tags
    if tags.is_empty() {
        tags = SongTagDao::get_random_tags(&state.sql_pool, 20).await?
            .into_iter()
            .map(|x| (x, 0))
            .collect_vec();
    }

    let result = tags
        .into_iter()
        .map(|(t, score)| TagRecommendItem {
            id: t.id,
            name: t.name,
            description: t.description,
            score,
        })
        .collect::<Vec<_>>();

    let _: () = state.redis_conn.set_ex(
        &cache_key,
        serde_json::to_string(&TagRecommendRedisCache {
            result: result.clone(),
            create_time: Utc::now(),
        })?,
        86400,
    ).await?;

    ok!(TagRecommendResp { result })
}

const WEB_PREVIEW_COOLDOWN_SECS: u64 = 300;
const METRIC_WEB_PREVIEW_PLAYS_TOTAL: &str = "web_preview_plays_total";

/// Closed low-cardinality referrer classification for website song previews.
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReferrerKind {
    Search,
    Bilibili,
    Social,
    Direct,
    Other,
}

impl ReferrerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Bilibili => "bilibili",
            Self::Social => "social",
            Self::Direct => "direct",
            Self::Other => "other",
        }
    }

    /// Normalizes a raw string into a bounded [ReferrerKind]. Empty/blank values yield `None`;
    /// unrecognized values fall back to [ReferrerKind::Other] so raw URLs never persist or fail.
    pub fn normalize(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "search" => Some(Self::Search),
            "bilibili" => Some(Self::Bilibili),
            "social" => Some(Self::Social),
            "direct" => Some(Self::Direct),
            "other" => Some(Self::Other),
            _ => Some(Self::Other),
        }
    }
}

fn deserialize_optional_referrer_kind<'de, D>(
    deserializer: D,
) -> Result<Option<ReferrerKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.as_deref().and_then(ReferrerKind::normalize))
}

/// Anti-corruption layer adapter turning `/song/preview_play` payloads into a
/// validated [PlaySourceSpec] locked to [PlayChannel::WebPreview] and scene `"song_page"`.
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WebPreviewPlaySource {
    pub referrer_kind: Option<ReferrerKind>,
}

impl WebPreviewPlaySource {
    pub fn from_request(referrer_kind: Option<ReferrerKind>) -> Self {
        Self { referrer_kind }
    }
}

impl PlaySourceSpec for WebPreviewPlaySource {
    fn channel(&self) -> PlayChannel {
        PlayChannel::WebPreview
    }

    fn scene(&self) -> &'static str {
        "song_page"
    }

    fn extra(&self) -> Option<serde_json::Value> {
        self.referrer_kind
            .map(|kind| serde_json::json!({ "referrer_kind": kind }))
    }
}

/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PreviewPlayReq {
    pub song_id: SongId,
    /// Optional low-cardinality referrer classification (`search`, `bilibili`, `social`, `direct`, `other`).
    /// @since 261216
    #[serde(default, deserialize_with = "deserialize_optional_referrer_kind")]
    pub referrer_kind: Option<ReferrerKind>,
}

/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PreviewPlayResp {
    /// `true` when recorded into `song_plays`; `false` when deduplicated within the 5-minute cooldown.
    pub recorded: bool,
}

fn record_web_preview_metric(outcome: RecordPlayOutcome, referrer_kind: Option<ReferrerKind>) {
    let outcome_label = match outcome {
        RecordPlayOutcome::Recorded => "recorded",
        RecordPlayOutcome::CooldownSkipped => "cooldown_skipped",
    };
    let referrer_label = referrer_kind.map(ReferrerKind::as_str).unwrap_or("none");
    metrics::counter!(
        METRIC_WEB_PREVIEW_PLAYS_TOTAL,
        "outcome" => outcome_label,
        "referrer_kind" => referrer_label,
    )
    .increment(1);
}

/// Records an effective website preview play for a public, visible song.
/// Uses an isolated 5-minute IP+song cooldown and does not contribute to App `dau_anonymous`.
/// @since 261216
#[framed]
async fn preview_play(
    ip: XRealIP,
    State(mut state): State<AppState>,
    Json(req): Json<PreviewPlayReq>,
) -> WebResult<PreviewPlayResp> {
    if req.song_id.0 <= 0 {
        err!("not_found", "Song not found");
    }

    if song::get_public_by_id(&state.sql_pool, req.song_id)
        .await?
        .is_none()
    {
        err!("not_found", "Song not found");
    }

    let anonymous_uid = util::convert_ip_to_anonymous_uid(&ip.0)?;
    let source = WebPreviewPlaySource::from_request(req.referrer_kind);
    let cooldown = PlayCooldown::scoped(
        "web_preview",
        &anonymous_uid.to_string(),
        req.song_id,
        WEB_PREVIEW_COOLDOWN_SECS,
    );

    let outcome = song_play::record_play(
        &mut state.redis_conn,
        &state.sql_pool,
        RecordPlayParams {
            song_id: req.song_id,
            actor: PlayActor::Anonymous(anonymous_uid),
            source,
            cooldown: Some(cooldown),
            update_user_history: false,
        },
    )
    .await?;

    record_web_preview_metric(outcome, req.referrer_kind);

    ok!(PreviewPlayResp {
        recorded: outcome == RecordPlayOutcome::Recorded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use metrics_exporter_prometheus::PrometheusBuilder;
    use serde_json::json;

    #[test]
    fn web_preview_source_locks_channel_and_scene() {
        let with_ref = WebPreviewPlaySource::from_request(Some(ReferrerKind::Bilibili));
        assert_eq!(with_ref.channel(), PlayChannel::WebPreview);
        assert_eq!(with_ref.scene(), "song_page");
        assert_eq!(with_ref.source_type(), "web_preview.song_page");
        assert_eq!(with_ref.extra(), Some(json!({ "referrer_kind": "bilibili" })));

        let without_ref = WebPreviewPlaySource::from_request(None);
        assert_eq!(without_ref.channel(), PlayChannel::WebPreview);
        assert_eq!(without_ref.source_type(), "web_preview.song_page");
        assert_eq!(without_ref.extra(), None);
    }

    #[test]
    fn preview_play_req_normalizes_referrer_kind_and_drops_raw_urls() {
        let omitted: PreviewPlayReq = serde_json::from_value(json!({ "song_id": 10 })).unwrap();
        assert_eq!(omitted.song_id, SongId(10));
        assert_eq!(omitted.referrer_kind, None);

        let null_val: PreviewPlayReq =
            serde_json::from_value(json!({ "song_id": 10, "referrer_kind": null })).unwrap();
        assert_eq!(null_val.referrer_kind, None);

        let blank_val: PreviewPlayReq =
            serde_json::from_value(json!({ "song_id": 10, "referrer_kind": "   " })).unwrap();
        assert_eq!(blank_val.referrer_kind, None);

        for (raw, expected) in [
            ("search", ReferrerKind::Search),
            ("  SEARCH ", ReferrerKind::Search),
            ("bilibili", ReferrerKind::Bilibili),
            ("social", ReferrerKind::Social),
            ("direct", ReferrerKind::Direct),
            ("other", ReferrerKind::Other),
            ("https://google.com/search?q=secret", ReferrerKind::Other),
            ("unrecognized_future_source", ReferrerKind::Other),
        ] {
            let parsed: PreviewPlayReq =
                serde_json::from_value(json!({ "song_id": 10, "referrer_kind": raw })).unwrap();
            assert_eq!(parsed.referrer_kind, Some(expected), "raw={raw}");
        }
    }

    #[test]
    fn web_preview_metric_exports_closed_labels() {
        let recorder = PrometheusBuilder::new().build_recorder();
        metrics::with_local_recorder(&recorder, || {
            record_web_preview_metric(RecordPlayOutcome::Recorded, Some(ReferrerKind::Search));
            record_web_preview_metric(RecordPlayOutcome::CooldownSkipped, None);
        });
        let out = recorder.handle().render();
        assert!(
            out.contains(r#"web_preview_plays_total{outcome="recorded",referrer_kind="search"} 1"#),
            "{out}"
        );
        assert!(
            out.contains(r#"web_preview_plays_total{outcome="cooldown_skipped",referrer_kind="none"} 1"#),
            "{out}"
        );
    }
}