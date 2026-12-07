use crate::db::origin::{OriginArtistId, OriginWorkId};
use crate::ok;
use crate::service::contributor::ensure_contributor;
use crate::service::origin::{
    self, CreateArtistInput, CreateWorkInput, ExternalArtistCandidate, ExternalArtistPreview, ExternalSearchCandidate,
    ExternalWorkPreviewResult, NameInput,
    OriginArtistBrief, OriginArtistDetail, OriginWorkBrief, OriginWorkDetail, UpdateArtistInput,
    UpdateWorkInput, WorkImportResult,
};
use crate::service::song::PublicSongDetail;
use crate::web::jwt::{Claims, OptionalClaims};
use crate::web::result::WebResult;
use crate::web::routes::since;
use crate::web::state::AppState;
use aide::axum::routing::{get_with, post_with};
use aide::axum::ApiRouter;
use axum::extract::{Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};

pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/work/search", get_with(work_search, since("261128")))
        .api_route("/artist/search", get_with(artist_search, since("261128")))
        .api_route("/external/providers", get_with(external_providers, since("261128")))
        .api_route("/external/search", get_with(external_search, since("261128")))
        .api_route("/external/search_artists", get_with(external_search_artists, since("261207")))
        .api_route("/external/preview", get_with(external_preview, since("261208")))
        .api_route("/external/preview_artist", get_with(external_preview_artist, since("261208")))
        .api_route("/work/import", post_with(work_import, since("261128")))
        .api_route("/artist/create", post_with(artist_create, since("261128")))
        .api_route("/work/create", post_with(work_create, since("261128")))
        .api_route("/work/detail", get_with(work_detail, since("261128")))
        .api_route("/work/list_songs", get_with(work_list_songs, since("261128")))
        .api_route("/artist/detail", get_with(artist_detail, since("261128")))
        .api_route("/artist/list_works", get_with(artist_list_works, since("261128")))
        .api_route("/artist/list_songs", get_with(artist_list_songs, since("261128")))
        .api_route("/work/verify", post_with(work_verify, since("261128")))
        .api_route("/work/update", post_with(work_update, since("261128")))
        .api_route("/work/merge", post_with(work_merge, since("261128")))
        .api_route("/work/link_external", post_with(work_link_external, since("261204")))
        .api_route("/work/list", get_with(work_list, since("261129")))
        .api_route("/artist/verify", post_with(artist_verify, since("261128")))
        .api_route("/artist/update", post_with(artist_update, since("261128")))
        .api_route("/artist/merge", post_with(artist_merge, since("261128")))
        .api_route("/artist/link_external", post_with(artist_link_external, since("261207")))
        .api_route("/artist/list", get_with(artist_list, since("261129")))
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchReq {
    pub q: String,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkSearchResp {
    pub items: Vec<OriginWorkBrief>,
    pub total_hits: Option<usize>,
    pub processing_time_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistSearchResp {
    pub items: Vec<OriginArtistBrief>,
    pub total_hits: Option<usize>,
    pub processing_time_ms: u64,
}

async fn work_search(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<SearchReq>,
) -> WebResult<WorkSearchResp> {
    let (items, total_hits, processing_time_ms) = origin::search_works(
        &state,
        &req.q,
        req.limit.unwrap_or(20),
        req.offset.unwrap_or(0),
    )
    .await?;
    ok!(WorkSearchResp {
        items,
        total_hits,
        processing_time_ms,
    })
}

async fn artist_search(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<SearchReq>,
) -> WebResult<ArtistSearchResp> {
    let (items, total_hits, processing_time_ms) = origin::search_artists(
        &state,
        &req.q,
        req.limit.unwrap_or(20),
        req.offset.unwrap_or(0),
    )
    .await?;
    ok!(ArtistSearchResp {
        items,
        total_hits,
        processing_time_ms,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalProvidersResp {
    pub providers: Vec<String>,
}

async fn external_providers(
    _claims: Claims,
    state: State<AppState>,
) -> WebResult<ExternalProvidersResp> {
    let providers = state
        .origin_external
        .enabled_provider_ids()
        .into_iter()
        .map(str::to_string)
        .collect();
    ok!(ExternalProvidersResp { providers })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalSearchReq {
    pub provider: String,
    pub q: String,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalSearchResp {
    pub items: Vec<ExternalSearchCandidate>,
}

async fn external_search(
    _claims: Claims,
    state: State<AppState>,
    Query(req): Query<ExternalSearchReq>,
) -> WebResult<ExternalSearchResp> {
    let items = origin::search_external(&state, &req.provider, &req.q, req.limit.unwrap_or(10)).await?;
    ok!(ExternalSearchResp { items })
}

/// @since 261207
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalArtistSearchResp {
    pub items: Vec<ExternalArtistCandidate>,
}

/// Searches artists on an external provider, with the same query as `/external/search`.
async fn external_search_artists(
    _claims: Claims,
    state: State<AppState>,
    Query(req): Query<ExternalSearchReq>,
) -> WebResult<ExternalArtistSearchResp> {
    let items = origin::search_external_artists(&state, &req.provider, &req.q, req.limit.unwrap_or(10)).await?;
    ok!(ExternalArtistSearchResp { items })
}

/// @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalPreviewReq {
    pub provider: String,
    /// As a search returned it.
    pub external_id: String,
}

/// What importing or linking an external entry would bring, for checking it is the right one first. Writes
/// nothing. A MusicBrainz recording linked to several works returns `choose_works`, as import does. The
/// fetched entry is kept for a few minutes, so linking it right after doesn't fetch it again.
async fn external_preview(
    _claims: Claims,
    state: State<AppState>,
    Query(req): Query<ExternalPreviewReq>,
) -> WebResult<ExternalWorkPreviewResult> {
    let result = origin::preview_external_work(&state, &req.provider, &req.external_id).await?;
    ok!(result)
}

/// [`external_preview`] for an artist found by `/external/search_artists`.
async fn external_preview_artist(
    _claims: Claims,
    state: State<AppState>,
    Query(req): Query<ExternalPreviewReq>,
) -> WebResult<ExternalArtistPreview> {
    let preview = origin::preview_external_artist(&state, &req.provider, &req.external_id).await?;
    ok!(preview)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkImportReq {
    pub provider: String,
    pub external_id: String,
}

/// Imports an external entry as a work, or finds the work it already is. A MusicBrainz recording linked to
/// several works (a medley) returns `choose_works` and writes nothing; import the chosen works one by one.
async fn work_import(
    _claims: Claims,
    state: State<AppState>,
    Json(req): Json<WorkImportReq>,
) -> WebResult<WorkImportResult> {
    let result = origin::import_work(&state, &req.provider, &req.external_id).await?;
    ok!(result)
}

/// Links an external MusicBrainz / VocaDB entry to an existing origin work.
/// @since 261204
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkLinkExternalReq {
    /// The work that receives the external entry's IDs, names and artists.
    pub work_id: OriginWorkId,
    /// Same values as `WorkImportReq.provider`.
    pub provider: String,
    /// Same values as `WorkImportReq.external_id`.
    pub external_id: String,
}

/// Contributor only. Returns `external_id_conflict` when the external entry already belongs to another work,
/// and `choose_works` (writing nothing) when it points at several works; link one of them instead.
async fn work_link_external(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<WorkLinkExternalReq>,
) -> WebResult<WorkImportResult> {
    ensure_contributor(&state, claims.uid()).await?;
    let result = origin::link_external_work(&state, req.work_id, &req.provider, &req.external_id).await?;
    ok!(result)
}

/// Links an external MusicBrainz / VocaDB artist to an existing origin artist. @since 261207
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistLinkExternalReq {
    /// The artist that receives the external artist's IDs and names.
    pub artist_id: OriginArtistId,
    /// Same values as `WorkImportReq.provider`.
    pub provider: String,
    /// `ExternalArtistCandidate.external_id`.
    pub external_id: String,
}

/// Contributor only. Returns `external_id_conflict` when the external artist already belongs to another
/// artist; merge the two instead. An unverified artist takes the external name and becomes verified.
async fn artist_link_external(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<ArtistLinkExternalReq>,
) -> WebResult<OriginArtistDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::link_external_artist(&state, req.artist_id, &req.provider, &req.external_id).await?;
    ok!(detail)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistCreateReq {
    pub canonical_name: String,
    pub default_locale: Option<String>,
    #[serde(default)]
    pub names: Vec<NameInput>,
}

async fn artist_create(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<ArtistCreateReq>,
) -> WebResult<OriginArtistDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::create_artist(
        &state,
        CreateArtistInput {
            canonical_name: req.canonical_name,
            default_locale: req.default_locale,
            names: req.names,
        },
    )
    .await?;
    ok!(detail)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkCreateReq {
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    #[serde(default)]
    pub names: Vec<NameInput>,
    #[serde(default)]
    pub artist_ids: Vec<OriginArtistId>,
    #[serde(default)]
    pub artist_names: Vec<String>,
}

async fn work_create(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<WorkCreateReq>,
) -> WebResult<OriginWorkDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::create_work(
        &state,
        CreateWorkInput {
            canonical_title: req.canonical_title,
            default_locale: req.default_locale,
            release_year: req.release_year,
            reference_url: req.reference_url,
            names: req.names,
            artist_ids: req.artist_ids,
            inline_artist_names: req.artist_names,
        },
    )
    .await?;
    ok!(detail)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkIdReq {
    pub id: OriginWorkId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistIdReq {
    pub id: OriginArtistId,
}

async fn work_detail(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<WorkIdReq>,
) -> WebResult<OriginWorkDetail> {
    let detail = origin::get_work_detail(&state.sql_pool, req.id).await?;
    ok!(detail)
}

async fn artist_detail(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<ArtistIdReq>,
) -> WebResult<OriginArtistDetail> {
    let detail = origin::get_artist_detail(&state.sql_pool, req.id).await?;
    ok!(detail)
}

/// A page of the songs that cite a work.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ByWorkCursorReq {
    pub id: OriginWorkId,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

/// A page of an artist's works or songs.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ByArtistCursorReq {
    pub id: OriginArtistId,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongCursorListResp {
    pub items: Vec<PublicSongDetail>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkCursorListResp {
    pub items: Vec<OriginWorkBrief>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistCursorListResp {
    pub items: Vec<OriginArtistBrief>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ContributorListReq {
    pub status: Option<i16>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
}

async fn work_list(
    claims: Claims,
    state: State<AppState>,
    Query(req): Query<ContributorListReq>,
) -> WebResult<WorkCursorListResp> {
    ensure_contributor(&state, claims.uid()).await?;
    let (items, next_cursor) = origin::list_works_for_contributor(
        &state.sql_pool,
        req.status,
        req.cursor.as_deref(),
        req.limit.unwrap_or(20),
    )
    .await?;
    ok!(WorkCursorListResp { items, next_cursor })
}

async fn artist_list(
    claims: Claims,
    state: State<AppState>,
    Query(req): Query<ContributorListReq>,
) -> WebResult<ArtistCursorListResp> {
    ensure_contributor(&state, claims.uid()).await?;
    let (items, next_cursor) = origin::list_artists_for_contributor(
        &state.sql_pool,
        req.status,
        req.cursor.as_deref(),
        req.limit.unwrap_or(20),
    )
    .await?;
    ok!(ArtistCursorListResp { items, next_cursor })
}

async fn work_list_songs(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<ByWorkCursorReq>,
) -> WebResult<SongCursorListResp> {
    let (items, next_cursor) = origin::list_songs_by_work(
        &state,
        req.id,
        req.cursor.as_deref(),
        req.limit.unwrap_or(20),
    )
    .await?;
    ok!(SongCursorListResp { items, next_cursor })
}

async fn artist_list_works(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<ByArtistCursorReq>,
) -> WebResult<WorkCursorListResp> {
    let (items, next_cursor) = origin::list_works_by_artist(
        &state.sql_pool,
        req.id,
        req.cursor.as_deref(),
        req.limit.unwrap_or(20),
    )
    .await?;
    ok!(WorkCursorListResp { items, next_cursor })
}

async fn artist_list_songs(
    _claims: OptionalClaims,
    state: State<AppState>,
    Query(req): Query<ByArtistCursorReq>,
) -> WebResult<SongCursorListResp> {
    let (items, next_cursor) = origin::list_songs_by_artist(
        &state,
        req.id,
        req.cursor.as_deref(),
        req.limit.unwrap_or(20),
    )
    .await?;
    ok!(SongCursorListResp { items, next_cursor })
}

async fn work_verify(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<WorkIdReq>,
) -> WebResult<OriginWorkDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::verify_work(&state, req.id).await?;
    ok!(detail)
}

async fn artist_verify(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<ArtistIdReq>,
) -> WebResult<OriginArtistDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::verify_artist(&state, req.id).await?;
    ok!(detail)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkUpdateReq {
    pub id: OriginWorkId,
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    #[serde(default)]
    pub names: Option<Vec<NameInput>>,
    #[serde(default)]
    pub artist_ids: Option<Vec<OriginArtistId>>,
}

async fn work_update(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<WorkUpdateReq>,
) -> WebResult<OriginWorkDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::update_work(
        &state,
        UpdateWorkInput {
            id: req.id,
            canonical_title: req.canonical_title,
            default_locale: req.default_locale,
            release_year: req.release_year,
            reference_url: req.reference_url,
            names: req.names,
            artist_ids: req.artist_ids,
        },
    )
    .await?;
    ok!(detail)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistUpdateReq {
    pub id: OriginArtistId,
    pub canonical_name: String,
    pub default_locale: Option<String>,
    #[serde(default)]
    pub names: Option<Vec<NameInput>>,
    #[serde(default)]
    pub clear_avatar: bool,
}

async fn artist_update(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<ArtistUpdateReq>,
) -> WebResult<OriginArtistDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::update_artist(
        &state,
        UpdateArtistInput {
            id: req.id,
            canonical_name: req.canonical_name,
            default_locale: req.default_locale,
            names: req.names,
            clear_avatar: req.clear_avatar,
        },
    )
    .await?;
    ok!(detail)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkMergeReq {
    pub source_id: OriginWorkId,
    pub target_id: OriginWorkId,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ArtistMergeReq {
    pub source_id: OriginArtistId,
    pub target_id: OriginArtistId,
}

async fn work_merge(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<WorkMergeReq>,
) -> WebResult<OriginWorkDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::merge_works(&state, req.source_id, req.target_id).await?;
    ok!(detail)
}

async fn artist_merge(
    claims: Claims,
    state: State<AppState>,
    Json(req): Json<ArtistMergeReq>,
) -> WebResult<OriginArtistDetail> {
    ensure_contributor(&state, claims.uid()).await?;
    let detail = origin::merge_artists(&state, req.source_id, req.target_id).await?;
    ok!(detail)
}
