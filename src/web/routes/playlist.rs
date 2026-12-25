use crate::db::playlist::{FavoritePlaylist, IPlaylistDao, Playlist, PlaylistDao, PlaylistId, PlaylistSong};
use crate::db::song::{SongDao, SongId};
use crate::db::CrudDao;
use crate::db::user::UserId;
use crate::service::content_check::{self, ContentChecker, ImageUpload, Verdict};
use crate::service::playlist;
use crate::service::playlist::{GetDetailError, PlaylistMetadata};
use crate::service::upload::ResizeType;
use crate::service::user::PublicUserProfile;
use crate::util::IsBlank;
use crate::web::jwt::{Claims, OptionalClaims};
use crate::web::result::{CommonError, WebError, WebResult};
use crate::web::state::AppState;
use crate::{common, err, ok, search, service};
use anyhow::Context;
use async_backtrace::framed;
use aide::axum::routing::{get, post, get_with, post_with};
use crate::web::routes::since;
use aide::axum::ApiRouter;
use axum::extract::{DefaultBodyLimit, Multipart, Query, State};
use axum::Json;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, PgTransaction};
use std::collections::HashMap;

pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/set_cover", post(set_cover).layer(DefaultBodyLimit::max(10 * 1024 * 1024)))
        .api_route("/detail", get_with(detail, since("260121")))
        .api_route("/detail_private", get(detail_private))
        .api_route("/list", get(list))
        .api_route("/list_public_by_user", get_with(list_public_by_user, since("260121")))
        .api_route("/list_containing", get(list_containing))
        .api_route("/create", post(create))
        .api_route("/update", post(update))
        .api_route("/delete", post(delete))
        .api_route("/add_song", post(add_song))
        .api_route("/remove_song", post(remove_song))
        .api_route("/change_order", post(change_order))
        .api_route("/search", get_with(search, since("260121")))
        .api_route("/favorite/page", get_with(page_favorites, since("260122")))
        .api_route("/favorite/add", post_with(add_favorite, since("260122")))
        .api_route("/favorite/remove", post_with(remove_favorite, since("260122")))
        .api_route("/favorite/check", get_with(check_favorite, since("260122")))
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DetailReq {
    pub id: PlaylistId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DetailResp {
    pub playlist_info: PlaylistItem,
    /// Songs that can be played, by `order_index`.
    pub songs: Vec<SongItem>,
    /// @since 260121
    pub creator_profile: PublicUserProfile,
    /// Songs in the playlist that were deleted or hidden, to show as unavailable in their place.
    /// @since 261008
    pub unavailable_songs: Vec<UnavailableSongItem>,
}

/// @since 261008
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnavailableSongItem {
    pub song_id: SongId,
    pub order_index: i32,
    pub add_time: DateTime<Utc>,
}

// Basic song information
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongItem {
    pub song_id: SongId,
    pub song_display_id: String,
    pub title: String,
    pub subtitle: String,
    pub cover_url: String,
    pub uploader_name: String,
    pub uploader_uid: UserId,
    pub duration_seconds: i32,
    pub order_index: i32,
    pub add_time: DateTime<Utc>,
}

/// @since 260121
#[framed]
async fn detail(
    claims: Claims,
    state: State<AppState>,
    req: Query<DetailReq>,
) -> WebResult<DetailResp> {
    match playlist::get_detail(&state, Some(claims.uid()), req.id).await {
        Ok(x) => ok!(x),
        Err(e) => match e {
            GetDetailError::NotFound { .. } => err!("not_found", "Playlist not found"),
            GetDetailError::NotOwner { .. } => err!("not_owner", "You are not the owner of this playlist"),
            e => Err(e)?
        }
    }
}

#[framed]
async fn detail_private(
    claims: Claims,
    state: State<AppState>,
    req: Query<DetailReq>,
) -> WebResult<DetailResp> {
    match playlist::get_detail(&state, Some(claims.uid()), req.id).await {
        Ok(x) => ok!(x),
        Err(e) => match e {
            GetDetailError::NotFound { .. } => err!("not_found", "Playlist not found"),
            GetDetailError::NotOwner { .. } => err!("not_owner", "You are not the owner of this playlist"),
            e => Err(e)?
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListResp {
    pub playlists: Vec<PlaylistItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlaylistItem {
    pub id: PlaylistId,
    pub name: String,
    pub cover_url: Option<String>,
    pub description: Option<String>,
    pub create_time: DateTime<Utc>,
    pub is_public: bool,
    pub songs_count: i64,
    /// @since 260122
    pub update_time: DateTime<Utc>,
    /// Hidden by the platform; only its owner sees it.
    /// @since 261008
    pub is_hidden: bool,
}

#[framed]
async fn list(
    claims: Claims,
    state: State<AppState>,
) -> WebResult<ListResp> {
    let playlists = PlaylistDao::list_by_user(&state.sql_pool, claims.uid()).await?;
    let playlist_ids = playlists.iter().map(|x| x.id).collect_vec();
    let count = PlaylistDao::count_songs(&state.sql_pool, &playlist_ids).await?;
    let mut result = Vec::<PlaylistItem>::new();

    for x in playlists {
        let item = PlaylistItem {
            id: x.id,
            name: x.name,
            cover_url: x.cover_url,
            description: x.description,
            create_time: x.create_time,
            update_time: x.update_time,
            is_public: x.is_public,
            songs_count: count.get(&x.id).cloned().unwrap_or(0),
            is_hidden: x.is_hidden,
        };
        result.push(item);
    }
    ok!(ListResp {
        playlists: result
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListPublicByUserReq {
    pub user_id: UserId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListPublicByUserResp {
    pub playlists: Vec<PlaylistMetadata>,
}

#[framed]
async fn list_public_by_user(
    OptionalClaims(claims): OptionalClaims,
    state: State<AppState>,
    req: Query<ListPublicByUserReq>,
) -> WebResult<ListPublicByUserResp> {
    // Guests can see the public playlists on anyone's profile too. The owner also sees their private ones.
    let viewer = claims.map(|c| c.uid());
    let playlists = PlaylistDao::list_by_user(&state.sql_pool, req.user_id).await?;
    let public_playlists = playlists.into_iter()
        .filter(|x| x.is_public || Some(x.user_id) == viewer)
        .collect_vec();

    let playlist_ids = public_playlists.iter().map(|x| x.id).collect_vec();
    let playlists = playlist::list_playlist_metadata(state.redis_conn.clone(), &state.sql_pool, &playlist_ids, false).await?;

    let result = ListPublicByUserResp { playlists };

    ok!(result)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListContainingReq {
    pub song_id: SongId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ListContainingResp {
    pub playlist_ids: Vec<PlaylistId>,
}

async fn list_containing(
    claims: Claims,
    state: State<AppState>,
    req: Query<ListContainingReq>,
) -> WebResult<ListContainingResp> {
    let playlists = PlaylistDao::list_containing(&state.sql_pool, req.song_id, claims.uid()).await?;

    let result = playlists
        .into_iter()
        .map(|x| x.id)
        .collect_vec();

    ok!(ListContainingResp {playlist_ids: result})
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatePlaylistReq {
    pub name: String,
    // pub use_song_cover: bool,
    // pub cover_temp_id: Option<String>,
    pub description: Option<String>,
    pub is_public: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatePlaylistResp {
    pub id: PlaylistId,
}

#[framed]
async fn create(
    claims: Claims,
    state: State<AppState>,
    req: Json<CreatePlaylistReq>,
) -> WebResult<CreatePlaylistResp> {
    // Validate input
    if req.name.is_blank() || req.name.chars().count() > 32 {
        err!("invalid_name", "Playlist name invalid")
    }
    if let Some(ref desc) = req.description && desc.chars().count() > 300 {
        err!("description_too_long", "Playlist description is too long")
    }

    let uid = claims.uid();

    // TODO[security](playlist): We don't have lock, so there must be some data racing issues
    let count = PlaylistDao::count_by_user(&state.sql_pool, uid).await?;
    if count > 256 {
        err!("too_many_playlists", "You have too many playlists")
    }

    let entity = Playlist {
        id: PlaylistId(0),
        name: req.name.clone(),
        description: req.description.clone(),
        user_id: uid,
        cover_url: None,
        custom_cover: false,
        is_public: req.is_public,
        is_hidden: false,
        create_time: Utc::now(),
        update_time: Utc::now(),
    };
    let id = if let Some(checker) = &state.content_checker {
        // Inserted first so the checks can name the playlist, and rolled back if they block it.
        // A blocked playlist's checks keep an id that is never used.
        let mut tx = state.sql_pool.begin().await?;
        let id = PlaylistDao::insert(&mut *tx, &entity).await?;
        check_playlist_text(checker, &state.sql_pool, uid, id, None, &req.name, req.description.as_deref()).await?;
        tx.commit().await?;
        id
    } else {
        PlaylistDao::insert(&state.sql_pool, &entity).await?
    };

    if req.is_public {
        // Write behind, data consistence is not guaranteed.
        search::playlist::add_or_replace_document(
            &state.meilisearch,
            &state.sql_pool,
            &[id],
        ).await?;
    } else {
        // Ensure it won't be searchable.
        let _ = search::playlist::delete_playlist_document(&state.meilisearch, &[id]).await;
    }

    ok!(CreatePlaylistResp { id })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UpdatePlaylistReq {
    pub id: PlaylistId,
    pub name: String,
    // pub use_song_cover: bool,
    // pub cover_temp_id: Option<String>,
    pub description: Option<String>,
    pub is_public: bool,
}

#[framed]
async fn update(
    claims: Claims,
    state: State<AppState>,
    req: Json<UpdatePlaylistReq>,
) -> WebResult<()> {
    // Validate input
    if req.name.is_blank() || req.name.chars().count() > 32 {
        err!("invalid_name", "Playlist name invalid")
    }
    if let Some(ref desc) = req.description && desc.chars().count() > 300 {
        err!("description_too_long", "Playlist description is too long")
    }

    let playlist = check_ownership(&claims, &state.sql_pool, req.id).await?;

    if let Some(checker) = &state.content_checker {
        check_playlist_text(checker, &state.sql_pool, claims.uid(), playlist.id, Some(&playlist), &req.name, req.description.as_deref()).await?;
    }

    PlaylistDao::update_by_id(
        &state.sql_pool,
        &Playlist {
            name: req.name.clone(),
            description: req.description.clone(),
            is_public: req.is_public,
            update_time: Utc::now(),
            ..playlist
        },
    ).await?;

    // Update search document if needed.
    if req.is_public {
        search::playlist::add_or_replace_document(
            &state.meilisearch,
            &state.sql_pool,
            &[req.id],
        ).await?;
    } else {
        let _ = search::playlist::delete_playlist_document(&state.meilisearch, &[req.id]).await;
    }

    ok!(())
}

/// Checks the name and description, leaving out what `current` already has, so existing playlists
/// are never blocked; an empty description has nothing to check. Users aren't told why.
async fn check_playlist_text(
    checker: &ContentChecker,
    pool: &PgPool,
    uid: UserId,
    playlist_id: PlaylistId,
    current: Option<&Playlist>,
    name: &str,
    description: Option<&str>,
) -> Result<(), WebError<CommonError>> {
    let name_check = async {
        if current.is_some_and(|x| x.name == name) {
            return Ok(Verdict::Pass);
        }
        checker.check_text(pool, content_check::SUBJECT_PLAYLIST_NAME, uid, Some(playlist_id.0), name).await
    };
    let description_check = async {
        match description {
            Some(desc) if !desc.is_blank() && current.is_none_or(|x| x.description.as_deref() != Some(desc)) => {
                checker.check_text(pool, content_check::SUBJECT_PLAYLIST_DESCRIPTION, uid, Some(playlist_id.0), desc).await
            }
            _ => Ok(Verdict::Pass),
        }
    };
    let (name_verdict, description_verdict) = tokio::join!(name_check, description_check);
    if name_verdict? != Verdict::Pass {
        err!("name_rejected", "Playlist name contains inappropriate content");
    }
    if description_verdict? != Verdict::Pass {
        err!("description_rejected", "Playlist description contains inappropriate content");
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeletePlaylistReq {
    pub id: PlaylistId,
}

#[framed]
async fn delete(
    claims: Claims,
    state: State<AppState>,
    req: Json<DeletePlaylistReq>,
) -> WebResult<()> {
    let mut tx = state.sql_pool.begin().await?;
    let playlist = check_ownership_for_update(&claims, &mut tx, req.id).await?;
    PlaylistDao::delete_cascade_by_id(&mut tx, playlist.id).await?;
    tx.commit().await?;

    if let Err(error) = search::playlist::delete_playlist_document(&state.meilisearch, &[playlist.id]).await {
        tracing::warn!(playlist_id = playlist.id.0, ?error, "Failed to remove the playlist from the search index");
    }

    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AddSongReq {
    pub playlist_id: PlaylistId,
    pub song_id: SongId,
}

#[framed]
async fn add_song(
    claims: Claims,
    state: State<AppState>,
    req: Json<AddSongReq>,
) -> WebResult<()> {
    let mut tx = state.sql_pool.begin().await?;
    let mut playlist = check_ownership_for_update(&claims, &mut tx, req.playlist_id).await?;

    let song = SongDao::get_by_id(&mut *tx, req.song_id).await?
        .filter(|x| x.is_public() || x.uploader_uid == claims.uid())
        .ok_or_else(|| common!("song_not_found", "Song not found"))?;

    let songs = PlaylistDao::list_songs(&mut *tx, playlist.id).await?;
    if songs.len() >= 1000 {
        err!("playlist_full", "The playlist is full")
    }
    let existed = songs.iter().any(|x| x.song_id == song.id);
    if existed {
        err!("song_existed", "Song {} already exists in the playlist {}", song.id, playlist.id);
    }
    let target_order = songs.len() as i32;
    playlist.update_time = Utc::now();

    PlaylistDao::add_song(
        &mut *tx,
        &PlaylistSong {
            playlist_id: playlist.id,
            song_id: song.id,
            order_index: target_order,
            add_time: Utc::now(),
        },
    ).await?;
    PlaylistDao::update_by_id(&mut *tx, &playlist).await?;
    PlaylistDao::refresh_default_covers(&mut *tx, &[playlist.id]).await?;
    tx.commit().await?;
    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemoveSongReq {
    pub playlist_id: PlaylistId,
    pub song_id: SongId,
}

#[framed]
async fn remove_song(
    claims: Claims,
    state: State<AppState>,
    req: Json<RemoveSongReq>,
) -> WebResult<()> {
    let mut tx = state.sql_pool.begin().await?;
    let playlist = check_ownership_for_update(&claims, &mut tx, req.playlist_id).await?;
    PlaylistDao::remove_song(&mut *tx, playlist.id, req.song_id).await?;
    PlaylistDao::refresh_default_covers(&mut *tx, &[playlist.id]).await?;
    tx.commit().await?;
    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangeOrderReq {
    pub playlist_id: PlaylistId,
    pub song_id: SongId,
    /// Start from 0
    pub target_order: usize,
}

#[framed]
async fn change_order(
    claims: Claims,
    state: State<AppState>,
    req: Json<ChangeOrderReq>,
) -> WebResult<()> {
    let mut tx = state.sql_pool.begin().await?;
    let playlist = check_ownership_for_update(&claims, &mut tx, req.playlist_id).await?;

    let mut songs = PlaylistDao::list_songs(&mut *tx, playlist.id).await?;
    songs.sort_by(|a, b| a.order_index.cmp(&b.order_index));

    let src_index = songs.iter().position(|x| x.song_id == req.song_id)
        .ok_or_else(|| common!("song_not_found", "Song not found"))?;

    // Move to target order_index
    if src_index == req.target_order {
        ok!(())
    }
    // Reorder
    if req.target_order > src_index {
        // move down
        songs[src_index..=req.target_order].rotate_left(1);
    } else {
        // move up
        songs[req.target_order..=src_index].rotate_right(1);
    }
    // Apply order
    for (i, song) in songs.iter_mut().enumerate() {
        song.order_index = i as i32;
    }

    PlaylistDao::update_songs_orders(&mut tx, &songs).await?;
    tx.commit().await?;
    ok!(())
}

async fn check_ownership(
    claims: &Claims,
    pool: &PgPool,
    playlist_id: PlaylistId,
) -> Result<Playlist, WebError<CommonError>> {
    require_owner(claims, PlaylistDao::get_by_id(pool, playlist_id).await?)
}

/// Locks the playlist before changing its song associations or deleting it.
async fn check_ownership_for_update(
    claims: &Claims,
    tx: &mut PgTransaction<'_>,
    playlist_id: PlaylistId,
) -> Result<Playlist, WebError<CommonError>> {
    require_owner(claims, PlaylistDao::get_by_id_for_update(tx, playlist_id).await?)
}

fn require_owner(claims: &Claims, playlist: Option<Playlist>) -> Result<Playlist, WebError<CommonError>> {
    let playlist = playlist.ok_or_else(|| common!("not_found", "Playlist not found"))?;
    if playlist.user_id != claims.uid() {
        err!("not_owner", "You are not the owner of this playlist")
    }
    Ok(playlist)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetCoverReq {
    pub playlist_id: PlaylistId,
}

async fn set_cover(
    claims: Claims,
    state: State<AppState>,
    mut multipart: Multipart,
) -> WebResult<()> {
    let body_field = multipart.next_field().await?
        .with_context(|| "No data field found")?;
    let json = body_field.text().await?;
    let req: SetCoverReq = serde_json::from_str(&json).with_context(|| "Invalid JSON body")?;

    let mut playlist = check_ownership(&claims, &state.sql_pool, req.playlist_id).await?;

    let data_field = multipart
        .next_field()
        .await?
        .with_context(|| "No data field found")?;
    let bytes = data_field.bytes().await?;

    // Validate image
    if bytes.len() > 8 * 1024 * 1024 {
        err!("image_too_large", "Image size must be less than 8MB");
    }

    // Off the async workers: encoding takes long enough to stall other requests
    let webp = tokio::task::spawn_blocking({
        let bytes = bytes.clone();
        move || service::upload::scale_down_to_webp(512, 512, bytes, ResizeType::Crop, 80f32)
    }).await.context("Failed to scale the cover")?
        .map_err(|_| common!("invalid_image", "The image is not supported"))?;

    let sha1 = openssl::sha::sha1(&webp);
    let filename = format!("images/playlist/{}.webp", hex::encode(sha1));

    // Held until the cover is saved, so the user's uploads are checked one at a time
    let _lock = if let Some(checker) = &state.content_checker {
        let (verdict, lock) = content_check::check_image_upload(checker, &state, ImageUpload {
            subject: content_check::SUBJECT_PLAYLIST_COVER,
            actor_uid: claims.uid(),
            target_id: Some(playlist.id.0),
            uploaded: &bytes,
            webp: &webp,
            key: &filename,
            blocked_dir: "playlist",
        }).await?;
        if verdict != Verdict::Pass {
            err!("cover_rejected", "Cover contains inappropriate content");
        }
        Some(lock)
    } else {
        None
    };

    // Upload image
    let result = state.file_host.upload(Bytes::from(webp), &filename).await?;

    playlist.cover_url = Some(result.public_url);
    playlist.custom_cover = true;
    playlist.update_time = Utc::now();
    PlaylistDao::update_by_id(&state.sql_pool, &playlist).await?;

    if playlist.is_public {
        search::playlist::add_or_replace_document(
            &state.meilisearch,
            &state.sql_pool,
            &[playlist.id],
        ).await?;
    }

    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchReq {
    pub q: String,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub sort_by: Option<String>,
    pub user_id: Option<UserId>,
}

type SearchPlaylistItem = PlaylistMetadata;

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchResp {
    pub hits: Vec<SearchPlaylistItem>,
    pub query: String,
    pub processing_time_ms: u64,
    pub total_hits: Option<usize>,
    pub limit: usize,
    pub offset: usize,
}

#[framed]
async fn search(
    state: State<AppState>,
    req: Query<SearchReq>,
) -> WebResult<SearchResp> {
    if req.q.is_blank() {
        err!("invalid_query", "Query must not be blank")
    }

    let sort_method = match req.sort_by.as_deref() {
        Some("relevance") | None => None,
        Some("create_time_desc") => Some(search::playlist::SearchSortMethod::CreateTimeDesc),
        Some("create_time_asc") => Some(search::playlist::SearchSortMethod::CreateTimeAsc),
        Some("update_time_desc") => Some(search::playlist::SearchSortMethod::UpdateTimeDesc),
        Some("update_time_asc") => Some(search::playlist::SearchSortMethod::UpdateTimeAsc),
        Some(other) => err!("invalid_sort_method", "Invalid sort method: {}", other),
    };

    let filter = req.user_id.map(|uid| format!("user_id = {}", uid));

    let search_query = search::playlist::SearchQuery {
        q: req.q.clone(),
        limit: req.limit.map(|x| x.clamp(1, 50)),
        offset: req.offset,
        filter,
        sort_method,
    };

    let result = search::playlist::search_playlists(state.meilisearch.as_ref(), &search_query).await?;
    let hit_ids: Vec<PlaylistId> = result.hits.into_iter().map(|x| x.id).collect();

    // In the order Meilisearch ranked them
    let hits = playlist::list_playlist_metadata(state.redis_conn.clone(), &state.sql_pool, &hit_ids, false).await?;

    ok!(SearchResp {
        hits,
        query: result.query,
        processing_time_ms: result.processing_time_ms,
        total_hits: result.hits_info.total_hits,
        limit: result.hits_info.limit,
        offset: result.hits_info.offset,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageFavoritesReq {
    pub page_index: i64,
    pub page_size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageFavoritesResp {
    pub data: Vec<FavoritePlaylistItem>,
    pub page_index: i64,
    pub page_size: i64,
    /// Total favorites, including unavailable playlists.
    pub total: i64,
    /// Favorites on this page whose playlists have been deleted or hidden.
    /// @since 261115
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<UnavailableFavoritePlaylistItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FavoritePlaylistItem {
    pub metadata: PlaylistMetadata,
    pub order_index: i32,
    pub add_time: DateTime<Utc>,
}

/// @since 261115
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UnavailableFavoritePlaylistItem {
    pub playlist_id: PlaylistId,
    pub order_index: i32,
    pub add_time: DateTime<Utc>,
}

async fn page_favorites(
    claims: Claims,
    state: State<AppState>,
    req: Query<PageFavoritesReq>,
) -> WebResult<PageFavoritesResp> {
    let page_index = req.page_index.max(0);
    let page_size = req.page_size.clamp(1, 50);
    let count = PlaylistDao::count_favorites(&state.sql_pool, claims.uid()).await?;
    if count == 0 {
        ok!(PageFavoritesResp { data: vec![], page_index, page_size, total: 0, unavailable: vec![] })
    }
    // Newest first, as the DAO returns them
    let items = PlaylistDao::page_favorites(&state.sql_pool, claims.uid(), page_index, page_size).await?;
    let playlist_ids: Vec<PlaylistId> = items.iter().map(|x| x.playlist_id).collect();
    let mut playlists: HashMap<PlaylistId, _> =
        playlist::list_playlist_metadata(state.redis_conn.clone(), &state.sql_pool, &playlist_ids, false).await?
            .into_iter()
            .map(|x| (x.id, x))
            .collect();
    let mut data = Vec::new();
    let mut unavailable = Vec::new();
    for item in items {
        match playlists.remove(&item.playlist_id) {
            Some(metadata) => data.push(FavoritePlaylistItem {
                metadata,
                order_index: item.order_index,
                add_time: item.add_time,
            }),
            None => unavailable.push(UnavailableFavoritePlaylistItem {
                playlist_id: item.playlist_id,
                order_index: item.order_index,
                add_time: item.add_time,
            }),
        }
    }
    ok!(PageFavoritesResp { data, page_index, page_size, total: count, unavailable })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AddFavoriteReq {
    pub playlist_id: PlaylistId,
}

async fn add_favorite(
    claims: Claims,
    state: State<AppState>,
    req: Json<AddFavoriteReq>,
) -> WebResult<()> {
    let mut tx = state.sql_pool.begin().await?;
    PlaylistDao::get_by_id_for_update(&mut tx, req.playlist_id).await?
        .filter(|playlist| !playlist.is_hidden)
        .ok_or_else(|| common!("not_found", "Playlist not found"))?;

    let favorites = PlaylistDao::page_favorites(&mut *tx, claims.uid(), 0, i64::MAX).await?;
    if favorites.len() > 1000 {
        err!("too_many_favorites", "You have too many favorite playlists")
    }
    if favorites.iter().any(|x| x.playlist_id == req.playlist_id) {
        err!("already_favorited", "Playlist is already in your favorites")
    }

    let value = FavoritePlaylist {
        user_id: claims.uid(),
        playlist_id: req.playlist_id,
        order_index: favorites.len() as i32,
        add_time: Utc::now(),
    };

    PlaylistDao::add_favorite(&mut *tx, &value).await?;
    tx.commit().await?;
    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AddFavoriteResp {
    pub playlist_id: PlaylistId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RemoveFavoriteReq {
    pub playlist_id: PlaylistId,
}

async fn remove_favorite(
    claims: Claims,
    state: State<AppState>,
    req: Json<RemoveFavoriteReq>,
) -> WebResult<()> {
    PlaylistDao::remove_favorite(&state.sql_pool, claims.uid(), req.playlist_id).await?;
    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CheckFavoriteReq {
    pub playlist_id: PlaylistId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CheckFavoriteResp {
    pub playlist_id: PlaylistId,
    pub is_favorite: bool,
    pub add_time: Option<DateTime<Utc>>,
}

async fn check_favorite(
    claims: Claims,
    state: State<AppState>,
    req: Query<CheckFavoriteReq>,
) -> WebResult<CheckFavoriteResp> {
    let result = PlaylistDao::get_favorite(&state.sql_pool, claims.uid(), req.playlist_id).await?;
    ok!(CheckFavoriteResp {
        playlist_id: req.playlist_id,
        is_favorite: result.is_some(),
        add_time: result.map(|x| x.add_time),
    })
}
