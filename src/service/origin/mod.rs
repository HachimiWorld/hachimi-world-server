pub mod avatar;
pub mod config;
pub mod external;

use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistExternalId, OriginArtistId, OriginArtistName,
    OriginWork, OriginWorkArtist, OriginWorkDao, OriginWorkExternalId, OriginWorkId,
    OriginWorkName, SongOriginQueryDao, CREATED_VIA_BACKFILL, CREATED_VIA_IMPORT, CREATED_VIA_LEGACY_FALLBACK, CREATED_VIA_MANUAL,
    STATUS_MERGED, STATUS_UNVERIFIED, STATUS_VERIFIED,
};
use crate::db::song::{ISongDao, SongId, SongOriginInfo};
use crate::search;
use crate::search::origin_artist::OriginArtistSearchQuery;
use crate::search::origin_work::OriginWorkSearchQuery;
use crate::service::errors::{ServiceError, ServiceResult};
use crate::service::origin::avatar::spawn_artist_enrichment;
use crate::service::origin::external::adapter::{ExternalArtistBundle, ExternalFetchError, ExternalImportBundle};
use crate::service::song::{self as song_service, PublicSongDetail};
use crate::util::IsBlank;
use crate::web::result::{CommonError, WebError};
use crate::web::state::AppState;
use chrono::Utc;
use itertools::Itertools;
use redis::AsyncTypedCommands;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool, PgTransaction};
use std::collections::{HashMap, HashSet};
use tracing::{info, warn};

const PRIORITY_WORK_PROVIDERS: &[&str] = &[
    "mb_work",
    "vocadb_song",
    "iswc",
    "isrc",
    "niconico_smid",
    "bilibili_bvid",
    "mb_recording",
];

const PRIORITY_ARTIST_PROVIDERS: &[&str] = &["mb_artist", "vocadb_artist", "wikidata"];
/// `source` of a name someone typed that an external entry later replaced as the canonical one.
const NAME_SOURCE_TYPED: &str = "typed";

pub const ORIGIN_MERGE_LOCK_KEY: i64 = 0x4857_4F52_4947_494Eu64 as i64;

fn ext_id_advisory_key(scope: &str, provider: &str, external_id: &str) -> i64 {
    let digest = openssl::sha::sha1(format!("origin_lock:{scope}:{provider}:{external_id}").as_bytes());
    let key = i64::from_be_bytes(digest[..8].try_into().unwrap());
    if key == ORIGIN_MERGE_LOCK_KEY {
        key ^ 1
    } else {
        key
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OriginError {
    #[error("origin entity not found")]
    NotFound,
    #[error("artist not found")]
    ArtistNotFound,
    #[error("{0}")]
    InvalidInput(String),
    #[error("invalid cursor")]
    InvalidCursor,
    #[error("external provider not found or disabled")]
    ProviderNotFound,
    #[error("cannot merge entity into itself")]
    CannotMergeSelf,
    #[error("already merged")]
    AlreadyMerged,
    #[error("operation in progress")]
    OperationInProgress,
    #[error("{0}")]
    MultipleWorks(String),
    #[error("external IDs conflict across multiple existing entries: {0:?}")]
    ExternalIdConflict(Vec<i64>),
    /// The external provider failed or answered with something unusable (rate limit, outage,
    /// unexpected payload). The cause is logged, not returned. @since 261204
    #[error("external provider unavailable: {0}")]
    ProviderUnavailable(String),
}

/// An upstream failure is the provider's problem, not ours: log it and return a stable code.
fn provider_unavailable(provider_id: &str, err: anyhow::Error) -> ServiceError<OriginError> {
    warn!(provider = provider_id, error = ?err, "External origin provider failed");
    ServiceError::BusinessError(OriginError::ProviderUnavailable(provider_id.to_string()))
}

fn map_fetch_error(provider_id: &str, err: ExternalFetchError) -> ServiceError<OriginError> {
    match err {
        ExternalFetchError::NotFound(_) => ServiceError::BusinessError(OriginError::NotFound),
        ExternalFetchError::MultipleWorks(m) => {
            ServiceError::BusinessError(OriginError::MultipleWorks(m))
        }
        ExternalFetchError::InvalidInput(m) => {
            ServiceError::BusinessError(OriginError::InvalidInput(m))
        }
        ExternalFetchError::Other(e) => provider_unavailable(provider_id, e),
    }
}

impl From<ServiceError<OriginError>> for WebError<CommonError> {
    fn from(err: ServiceError<OriginError>) -> Self {
        match err {
            ServiceError::BusinessError(e) => {
                let (code, msg) = match e {
                    OriginError::NotFound => ("not_found", "Origin work or artist not found".to_string()),
                    OriginError::ArtistNotFound => ("artist_not_found", "Origin artist not found".to_string()),
                    OriginError::InvalidInput(m) => ("invalid_input", m),
                    OriginError::InvalidCursor => ("invalid_cursor", "Invalid cursor".to_string()),
                    OriginError::ProviderNotFound => ("provider_not_found", "External origin provider not found".to_string()),
                    OriginError::CannotMergeSelf => ("invalid_merge", "Cannot merge an entry into itself".to_string()),
                    OriginError::AlreadyMerged => ("already_merged", "Source entry has already been merged".to_string()),
                    OriginError::OperationInProgress => ("operation_in_progress", "Operation in progress".to_string()),
                    OriginError::MultipleWorks(m) => ("multiple_works_found", m),
                    OriginError::ExternalIdConflict(ids) => (
                        "external_id_conflict",
                        format!("External IDs conflict across multiple existing entries: {ids:?}"),
                    ),
                    OriginError::ProviderUnavailable(provider) => (
                        "provider_unavailable",
                        format!("External provider {provider} is unavailable, try again later"),
                    ),
                };
                WebError::common(code, &msg)
            }
            ServiceError::Other(e) => WebError::Internal(e),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginArtistBrief {
    pub id: OriginArtistId,
    pub display_name: String,
    pub canonical_name: String,
    pub avatar_url: Option<String>,
    pub status: i16,
    pub song_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginWorkBrief {
    pub id: OriginWorkId,
    pub display_title: String,
    pub canonical_title: String,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub artists: Vec<OriginArtistBrief>,
    pub status: i16,
    pub song_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginNameItem {
    pub locale: Option<String>,
    pub name: String,
    pub is_primary: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginWorkDetail {
    pub work: OriginWorkBrief,
    pub names: Vec<OriginNameItem>,
    /// Sent back unchanged by an update that does not mean to change it. @since 261204
    pub default_locale: Option<String>,
    /// How the entry was first created: `import`, `manual`, `legacy_fallback` or `backfill`; null for entries
    /// older than this field. @since 261204
    pub created_via: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginArtistDetail {
    pub artist: OriginArtistBrief,
    pub avatar_license: Option<String>,
    pub avatar_attribution: Option<String>,
    pub names: Vec<OriginNameItem>,
    /// Sent back unchanged by an update that does not mean to change it. @since 261204
    pub default_locale: Option<String>,
    /// Same values as `OriginWorkDetail.created_via`. @since 261204
    pub created_via: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalSearchCandidate {
    pub provider: String,
    pub external_id: String,
    pub title: String,
    pub artist_names: Vec<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub local_work_id: Option<OriginWorkId>,
    /// The provider's note telling same-named entries apart, such as "live". @since 261204
    pub disambiguation: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NameInput {
    pub locale: Option<String>,
    pub name: String,
    #[serde(default)]
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub struct CreateArtistInput {
    pub canonical_name: String,
    pub default_locale: Option<String>,
    pub names: Vec<NameInput>,
}

#[derive(Debug, Clone)]
pub struct CreateWorkInput {
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub names: Vec<NameInput>,
    pub artist_ids: Vec<OriginArtistId>,
    pub inline_artist_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateWorkInput {
    pub id: OriginWorkId,
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub names: Option<Vec<NameInput>>,
    pub artist_ids: Option<Vec<OriginArtistId>>,
}

#[derive(Debug, Clone)]
pub struct UpdateArtistInput {
    pub id: OriginArtistId,
    pub canonical_name: String,
    pub default_locale: Option<String>,
    pub names: Option<Vec<NameInput>>,
    pub clear_avatar: bool,
}

/// Normalizes an origin name/title for deterministic matching (full-width ASCII to ASCII,
/// collapsed whitespace, lowercased).
pub fn normalize_origin_key(raw: &str) -> String {
    let folded: String = raw
        .chars()
        .map(|c| match c {
            '\u{3000}' => ' ',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect();
    folded
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Typed origin text that only says there is no name, compared after [`normalize_origin_key`].
const PLACEHOLDER_NAMES: &[&str] = &["n/a", "na", "none", "null", "unknown", "无", "未知", "不详", "暂无", "提供"];

/// Pairs that users wrap a whole title in, as in 《千本桜》 or "Routine".
const TITLE_WRAPPERS: &[(char, char)] = &[
    ('《', '》'),
    ('〈', '〉'),
    ('「', '」'),
    ('『', '』'),
    ('【', '】'),
    ('“', '”'),
    ('‘', '’'),
    ('"', '"'),
    ('\'', '\''),
];

fn is_placeholder_name(text: &str) -> bool {
    !text.chars().any(char::is_alphanumeric) || PLACEHOLDER_NAMES.contains(&normalize_origin_key(text).as_str())
}

/// A typed origin title as an entry title: trimmed, with wrapping marks removed while they wrap the
/// whole of it (《千本桜》 → 千本桜, but not 《A》与《B》). `None` when nothing or only a placeholder is left.
pub fn clean_free_text_title(raw: Option<&str>) -> Option<String> {
    let mut title = raw?.trim();
    'strip: loop {
        for &(open, close) in TITLE_WRAPPERS {
            if let Some(inner) = title.strip_prefix(open).and_then(|t| t.strip_suffix(close)) {
                let inner = inner.trim();
                if !inner.is_empty() && !inner.contains(close) && (open == close || !inner.contains(open)) {
                    title = inner;
                    continue 'strip;
                }
            }
        }
        break;
    }
    (!is_placeholder_name(title)).then(|| title.to_string())
}

/// A typed origin artist as an artist name: trimmed, and `None` when it only says there is none
/// ("N/A", "未知", "-"), so the text is treated as having no artist instead of creating one by that name.
pub fn clean_free_text_artist(raw: Option<&str>) -> Option<String> {
    let artist = raw?.trim();
    (!is_placeholder_name(artist)).then(|| artist.to_string())
}

pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_string()
    } else {
        raw.chars().take(max_chars).collect()
    }
}

fn validate_reference_url(raw: Option<String>) -> ServiceResult<Option<String>, OriginError> {
    let Some(trimmed) = raw.map(|u| u.trim().to_string()).filter(|u| !u.is_empty()) else {
        return Ok(None);
    };
    if !trimmed.starts_with("https://") {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "reference_url must start with https://".to_string(),
        )));
    }
    if trimmed.chars().count() > 500 {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "reference_url must be at most 500 characters".to_string(),
        )));
    }
    Ok(Some(trimmed))
}

fn validate_name_inputs(names: &[NameInput]) -> ServiceResult<(), OriginError> {
    for n in names {
        let trimmed = n.name.trim();
        if !trimmed.is_empty() && trimmed.chars().count() > 255 {
            return Err(ServiceError::BusinessError(OriginError::InvalidInput(
                "name must be at most 255 characters".to_string(),
            )));
        }
    }
    Ok(())
}

fn pick_unique_artist_id(candidates: &[OriginArtist]) -> Option<OriginArtistId> {
    if candidates.len() == 1 {
        return Some(candidates[0].id);
    }
    let mut verified = candidates.iter().filter(|a| a.status == STATUS_VERIFIED);
    match (verified.next(), verified.next()) {
        (Some(only), None) => Some(only.id),
        _ => None,
    }
}

fn pick_unique_work_id(candidates: &[OriginWork]) -> Option<OriginWorkId> {
    if candidates.len() == 1 {
        return Some(candidates[0].id);
    }
    let mut verified = candidates.iter().filter(|w| w.status == STATUS_VERIFIED);
    match (verified.next(), verified.next()) {
        (Some(only), None) => Some(only.id),
        _ => None,
    }
}

/// Resolves default display text (`zh-CN` first, falling back to `zh-Hans`, `zh`, then `canonical`).
pub fn resolve_display_name(canonical: &str, names: &[LocalizedName<'_>]) -> String {
    const LOCALE_ORDER: &[&str] = &["zh-cn", "zh-hans", "zh"];
    let matches_target = |n: &LocalizedName<'_>, target: &str| -> bool {
        n.locale
            .is_some_and(|l| l.trim().replace('_', "-").eq_ignore_ascii_case(target))
    };

    for target in LOCALE_ORDER {
        if let Some(n) = names.iter().find(|n| n.is_primary && matches_target(n, target)) {
            return n.name.to_string();
        }
    }
    for target in LOCALE_ORDER {
        if let Some(n) = names.iter().find(|n| matches_target(n, target)) {
            return n.name.to_string();
        }
    }
    canonical.to_string()
}

/// A borrowed view of a work or artist name row, for [`resolve_display_name`].
pub struct LocalizedName<'a> {
    pub locale: Option<&'a str>,
    pub name: &'a str,
    pub is_primary: bool,
}

impl<'a> From<&'a OriginWorkName> for LocalizedName<'a> {
    fn from(n: &'a OriginWorkName) -> Self {
        Self {
            locale: n.locale.as_deref(),
            name: &n.name,
            is_primary: n.is_primary,
        }
    }
}

impl<'a> From<&'a OriginArtistName> for LocalizedName<'a> {
    fn from(n: &'a OriginArtistName) -> Self {
        Self {
            locale: n.locale.as_deref(),
            name: &n.name,
            is_primary: n.is_primary,
        }
    }
}

pub async fn resolve_canonical_work_id_conn(
    conn: &mut PgConnection,
    id: OriginWorkId,
) -> anyhow::Result<Option<OriginWorkId>> {
    let mut current = id;
    for _ in 0..10 {
        let Some(work) = OriginWorkDao::get_by_id(&mut *conn, current).await? else {
            return Ok(None);
        };
        if work.status == STATUS_MERGED {
            let Some(next) = work.merged_into_id else {
                return Ok(None);
            };
            if next == current {
                return Ok(None);
            }
            current = next;
        } else {
            return Ok(Some(work.id));
        }
    }
    Ok(None)
}

pub async fn resolve_canonical_work_id(
    pool: &PgPool,
    id: OriginWorkId,
) -> anyhow::Result<Option<OriginWorkId>> {
    let mut conn = pool.acquire().await?;
    resolve_canonical_work_id_conn(&mut conn, id).await
}

pub async fn resolve_canonical_artist_id_conn(
    conn: &mut PgConnection,
    id: OriginArtistId,
) -> anyhow::Result<Option<OriginArtistId>> {
    let mut current = id;
    for _ in 0..10 {
        let Some(artist) = OriginArtistDao::get_by_id(&mut *conn, current).await? else {
            return Ok(None);
        };
        if artist.status == STATUS_MERGED {
            let Some(next) = artist.merged_into_id else {
                return Ok(None);
            };
            if next == current {
                return Ok(None);
            }
            current = next;
        } else {
            return Ok(Some(artist.id));
        }
    }
    Ok(None)
}

pub async fn resolve_canonical_artist_id(
    pool: &PgPool,
    id: OriginArtistId,
) -> anyhow::Result<Option<OriginArtistId>> {
    let mut conn = pool.acquire().await?;
    resolve_canonical_artist_id_conn(&mut conn, id).await
}

pub async fn build_artist_briefs(
    pool: &PgPool,
    artist_ids: &[OriginArtistId],
) -> anyhow::Result<HashMap<OriginArtistId, OriginArtistBrief>> {
    if artist_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let unique_ids: Vec<OriginArtistId> = artist_ids.iter().copied().unique().collect();
    let artists = OriginArtistDao::list_by_ids(pool, &unique_ids).await?;
    let names_map = OriginArtistDao::list_names_by_artist_ids(pool, &unique_ids)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.artist_id);

    let mut result = HashMap::with_capacity(artists.len());
    for artist in artists {
        let names = names_map.get(&artist.id).map(Vec::as_slice).unwrap_or(&[]);
        let name_refs: Vec<LocalizedName<'_>> = names.iter().map(LocalizedName::from).collect();
        let display_name = resolve_display_name(&artist.canonical_name, &name_refs);
        result.insert(
            artist.id,
            OriginArtistBrief {
                id: artist.id,
                display_name,
                canonical_name: artist.canonical_name,
                avatar_url: artist.avatar_url,
                status: artist.status,
                song_count: artist.song_count,
            },
        );
    }
    Ok(result)
}

pub async fn build_work_briefs(
    pool: &PgPool,
    work_ids: &[OriginWorkId],
) -> anyhow::Result<HashMap<OriginWorkId, OriginWorkBrief>> {
    if work_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let unique_ids: Vec<OriginWorkId> = work_ids.iter().copied().unique().collect();
    let works = OriginWorkDao::list_by_ids(pool, &unique_ids).await?;
    let names_map = OriginWorkDao::list_names_by_work_ids(pool, &unique_ids)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.work_id);
    let links_map = OriginWorkDao::list_artists_by_work_ids(pool, &unique_ids)
        .await?
        .into_iter()
        .into_group_map_by(|l| l.work_id);

    let all_artist_ids: Vec<OriginArtistId> = links_map
        .values()
        .flatten()
        .map(|l| l.artist_id)
        .unique()
        .collect();
    let artist_briefs = build_artist_briefs(pool, &all_artist_ids).await?;

    let mut result = HashMap::with_capacity(works.len());
    for work in works {
        let names = names_map.get(&work.id).map(Vec::as_slice).unwrap_or(&[]);
        let name_refs: Vec<LocalizedName<'_>> = names.iter().map(LocalizedName::from).collect();
        let display_title = resolve_display_name(&work.canonical_title, &name_refs);
        let artists = links_map
            .get(&work.id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
            .iter()
            .filter_map(|l| artist_briefs.get(&l.artist_id).cloned())
            .collect();
        result.insert(
            work.id,
            OriginWorkBrief {
                id: work.id,
                display_title,
                canonical_title: work.canonical_title,
                release_year: work.release_year,
                reference_url: work.reference_url,
                artists,
                status: work.status,
                song_count: work.song_count,
            },
        );
    }
    Ok(result)
}

pub async fn get_work_detail(
    pool: &PgPool,
    id: OriginWorkId,
) -> ServiceResult<OriginWorkDetail, OriginError> {
    let canonical_id = resolve_canonical_work_id(pool, id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let work_row = OriginWorkDao::get_by_id(pool, canonical_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let mut briefs = build_work_briefs(pool, &[canonical_id]).await?;
    let work = briefs
        .remove(&canonical_id)
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let names = OriginWorkDao::list_names_by_work_ids(pool, &[canonical_id])
        .await?
        .into_iter()
        .map(|n| OriginNameItem {
            locale: n.locale,
            name: n.name,
            is_primary: n.is_primary,
            source: n.source,
        })
        .collect();
    Ok(OriginWorkDetail {
        work,
        names,
        default_locale: work_row.default_locale,
        created_via: work_row.created_via,
    })
}

pub async fn get_artist_detail(
    pool: &PgPool,
    id: OriginArtistId,
) -> ServiceResult<OriginArtistDetail, OriginError> {
    let canonical_id = resolve_canonical_artist_id(pool, id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let artist_row = OriginArtistDao::get_by_id(pool, canonical_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let mut briefs = build_artist_briefs(pool, &[canonical_id]).await?;
    let artist = briefs
        .remove(&canonical_id)
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let names = OriginArtistDao::list_names_by_artist_ids(pool, &[canonical_id])
        .await?
        .into_iter()
        .map(|n| OriginNameItem {
            locale: n.locale,
            name: n.name,
            is_primary: n.is_primary,
            source: n.source,
        })
        .collect();
    Ok(OriginArtistDetail {
        artist,
        avatar_license: artist_row.avatar_license,
        avatar_attribution: artist_row.avatar_attribution,
        names,
        default_locale: artist_row.default_locale,
        created_via: artist_row.created_via,
    })
}

/// Search shows verified entries, and unverified ones only while some public song uses them: an unverified
/// entry left with no songs (its songs hidden, or merged away) is noise.
fn search_visible_filter() -> String {
    format!("status = {STATUS_VERIFIED} OR song_count > 0")
}

pub async fn search_works(
    state: &AppState,
    q: &str,
    limit: usize,
    offset: usize,
) -> ServiceResult<(Vec<OriginWorkBrief>, Option<usize>, u64), OriginError> {
    if q.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "Query must not be blank".to_string(),
        )));
    }
    let res = search::origin_work::search_origin_works(
        &state.meilisearch,
        &OriginWorkSearchQuery {
            q: q.to_string(),
            limit: Some(limit.clamp(1, 50)),
            offset: Some(offset),
            filter: Some(search_visible_filter()),
        },
    )
    .await
    .map_err(anyhow::Error::from)?;
    let ids: Vec<OriginWorkId> = res.hits.iter().map(|h| h.id).collect();
    let mut briefs = build_work_briefs(&state.sql_pool, &ids).await?;
    let items = ids
        .into_iter()
        .filter_map(|id| briefs.remove(&id))
        .collect();
    Ok((items, res.hits_info.total_hits, res.processing_time_ms))
}

pub async fn search_artists(
    state: &AppState,
    q: &str,
    limit: usize,
    offset: usize,
) -> ServiceResult<(Vec<OriginArtistBrief>, Option<usize>, u64), OriginError> {
    if q.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "Query must not be blank".to_string(),
        )));
    }
    let res = search::origin_artist::search_origin_artists(
        &state.meilisearch,
        &OriginArtistSearchQuery {
            q: q.to_string(),
            limit: Some(limit.clamp(1, 50)),
            offset: Some(offset),
            filter: Some(search_visible_filter()),
        },
    )
    .await
    .map_err(anyhow::Error::from)?;
    let ids: Vec<OriginArtistId> = res.hits.iter().map(|h| h.id).collect();
    let mut briefs = build_artist_briefs(&state.sql_pool, &ids).await?;
    let items = ids
        .into_iter()
        .filter_map(|id| briefs.remove(&id))
        .collect();
    Ok((items, res.hits_info.total_hits, res.processing_time_ms))
}

pub async fn search_external(
    state: &AppState,
    provider_id: &str,
    q: &str,
    limit: usize,
) -> ServiceResult<Vec<ExternalSearchCandidate>, OriginError> {
    if q.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "Query must not be blank".to_string(),
        )));
    }
    let provider = state
        .origin_external
        .get_provider(provider_id)
        .ok_or(ServiceError::BusinessError(OriginError::ProviderNotFound))?;

    let raw_items = provider
        .search(q, limit.clamp(1, 25))
        .await
        .map_err(|e| provider_unavailable(provider_id, e))?;
    let mut all_pairs: Vec<(String, String)> = Vec::new();
    for item in &raw_items {
        all_pairs.extend(item.candidate_external_ids.iter().cloned());
    }
    let providers: Vec<String> = all_pairs.iter().map(|(p, _)| p.clone()).collect();
    let ext_ids: Vec<String> = all_pairs.iter().map(|(_, e)| e.clone()).collect();
    let existing = OriginWorkDao::find_external_ids_by_pairs(&state.sql_pool, &providers, &ext_ids).await?;

    let mut pair_to_work: HashMap<(String, String), OriginWorkId> = HashMap::new();
    for row in existing {
        if let Some(canonical_id) = resolve_canonical_work_id(&state.sql_pool, row.work_id).await? {
            pair_to_work.insert((row.provider, row.external_id), canonical_id);
        }
    }

    let candidates = raw_items
        .into_iter()
        .map(|item| {
            let local_work_id = item
                .candidate_external_ids
                .iter()
                .find_map(|pair| pair_to_work.get(pair).copied());
            ExternalSearchCandidate {
                provider: item.provider,
                external_id: item.external_id,
                title: item.title,
                artist_names: item.artist_names,
                release_year: item.release_year,
                reference_url: item.reference_url,
                local_work_id,
                disambiguation: item.disambiguation,
            }
        })
        .collect();
    Ok(candidates)
}

async fn find_all_existing_works_by_external_ids_conn(
    conn: &mut PgConnection,
    pairs: &[(String, String)],
) -> anyhow::Result<Vec<OriginWorkId>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let providers: Vec<String> = pairs.iter().map(|(p, _)| p.clone()).collect();
    let ext_ids: Vec<String> = pairs.iter().map(|(_, e)| e.clone()).collect();
    let matched = OriginWorkDao::find_external_ids_by_pairs(&mut *conn, &providers, &ext_ids).await?;
    if matched.is_empty() {
        return Ok(Vec::new());
    }
    let map: HashMap<(String, String), OriginWorkId> = matched
        .into_iter()
        .map(|m| ((m.provider, m.external_id), m.work_id))
        .collect();

    let mut ordered = Vec::new();
    for priority in PRIORITY_WORK_PROVIDERS {
        for pair in pairs.iter().filter(|(p, _)| p == priority) {
            if let Some(&id) = map.get(pair)
                && let Some(canonical) = resolve_canonical_work_id_conn(&mut *conn, id).await?
                && !ordered.contains(&canonical)
            {
                ordered.push(canonical);
            }
        }
    }
    for pair in pairs {
        if let Some(&id) = map.get(pair)
            && let Some(canonical) = resolve_canonical_work_id_conn(&mut *conn, id).await?
            && !ordered.contains(&canonical)
        {
            ordered.push(canonical);
        }
    }
    Ok(ordered)
}

async fn find_all_existing_artists_by_external_ids_conn(
    conn: &mut PgConnection,
    pairs: &[(String, String)],
) -> anyhow::Result<Vec<OriginArtistId>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let providers: Vec<String> = pairs.iter().map(|(p, _)| p.clone()).collect();
    let ext_ids: Vec<String> = pairs.iter().map(|(_, e)| e.clone()).collect();
    let matched = OriginArtistDao::find_external_ids_by_pairs(&mut *conn, &providers, &ext_ids).await?;
    if matched.is_empty() {
        return Ok(Vec::new());
    }
    let map: HashMap<(String, String), OriginArtistId> = matched
        .into_iter()
        .map(|m| ((m.provider, m.external_id), m.artist_id))
        .collect();

    let mut ordered = Vec::new();
    for priority in PRIORITY_ARTIST_PROVIDERS {
        for pair in pairs.iter().filter(|(p, _)| p == priority) {
            if let Some(&id) = map.get(pair)
                && let Some(canonical) = resolve_canonical_artist_id_conn(&mut *conn, id).await?
                && !ordered.contains(&canonical)
            {
                ordered.push(canonical);
            }
        }
    }
    for pair in pairs {
        if let Some(&id) = map.get(pair)
            && let Some(canonical) = resolve_canonical_artist_id_conn(&mut *conn, id).await?
            && !ordered.contains(&canonical)
        {
            ordered.push(canonical);
        }
    }
    Ok(ordered)
}

async fn merge_bundle_into_existing_work_tx(
    tx: &mut PgTransaction<'_>,
    work_id: OriginWorkId,
    bundle: &ExternalImportBundle,
    artist_ids: &[OriginArtistId],
    source_label: &str,
    adopt_external: bool,
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<()> {
    let ext_rows: Vec<OriginWorkExternalId> = bundle
        .external_ids
        .iter()
        .map(|(provider, external_id)| OriginWorkExternalId {
            work_id,
            provider: provider.clone(),
            external_id: external_id.clone(),
        })
        .collect();
    OriginWorkDao::insert_external_ids_ignore(tx, &ext_rows).await?;

    let name_rows: Vec<OriginWorkName> = bundle
        .names
        .iter()
        .map(|n| OriginWorkName {
            id: 0,
            work_id,
            locale: n.locale.clone(),
            name: n.name.clone(),
            normalized_name: normalize_origin_key(&n.name),
            is_primary: n.is_primary,
            source: source_label.to_string(),
        })
        .collect();
    OriginWorkDao::insert_names_ignore(tx, &name_rows).await?;

    if !artist_ids.is_empty() {
        let work_artist_rows: Vec<OriginWorkArtist> = artist_ids
            .iter()
            .copied()
            .unique()
            .enumerate()
            .map(|(idx, artist_id)| OriginWorkArtist {
                work_id,
                artist_id,
                sort_order: idx as i32,
            })
            .collect();
        if adopt_external {
            // The typed artists the external ones didn't match leave the work; the artists themselves stay.
            OriginWorkDao::replace_artists(tx, work_id, &work_artist_rows).await?;
        } else {
            OriginWorkDao::insert_artists_ignore(tx, &work_artist_rows).await?;
        }
    }

    if adopt_external && let Some(work) = OriginWorkDao::get_by_id(&mut **tx, work_id).await? {
        // The typed title stays findable as an alias.
        OriginWorkDao::insert_names_ignore(
            tx,
            &[OriginWorkName {
                id: 0,
                work_id,
                locale: None,
                name: work.canonical_title.clone(),
                normalized_name: work.normalized_title.clone(),
                is_primary: false,
                source: NAME_SOURCE_TYPED.to_string(),
            }],
        )
        .await?;
        OriginWorkDao::update_metadata_by_id(
            &mut **tx,
            work_id,
            &bundle.canonical_title,
            &normalize_origin_key(&bundle.canonical_title),
            bundle.default_locale.as_deref().or(work.default_locale.as_deref()),
            bundle.release_year.or(work.release_year),
            bundle.reference_url.as_deref().or(work.reference_url.as_deref()),
            now,
        )
        .await?;
        return Ok(());
    }

    if let Some(mut work) = OriginWorkDao::get_by_id(&mut **tx, work_id).await? {
        let mut changed = false;
        if work.reference_url.is_none() && bundle.reference_url.is_some() {
            work.reference_url = bundle.reference_url.clone();
            changed = true;
        }
        if let Some(new_year) = bundle.release_year
            && work.release_year.is_none_or(|existing| new_year < existing)
        {
            work.release_year = Some(new_year);
            changed = true;
        }
        if changed {
            OriginWorkDao::update_metadata_by_id(
                &mut **tx,
                work.id,
                &work.canonical_title,
                &work.normalized_title,
                work.default_locale.as_deref(),
                work.release_year,
                work.reference_url.as_deref(),
                now,
            )
            .await?;
        }
    }

    Ok(())
}

/// Renames an unverified artist to the external artist it was matched with, keeping the typed name as an
/// alias. Verified artists, and names that already agree, are left alone.
async fn adopt_external_artist_name_tx(
    tx: &mut PgTransaction<'_>,
    artist_id: OriginArtistId,
    bundle: &ExternalArtistBundle,
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<()> {
    let Some(artist) = OriginArtistDao::get_by_id(&mut **tx, artist_id).await? else {
        return Ok(());
    };
    if artist.status != STATUS_UNVERIFIED || artist.canonical_name == bundle.canonical_name {
        return Ok(());
    }
    OriginArtistDao::insert_names_ignore(
        tx,
        &[OriginArtistName {
            id: 0,
            artist_id,
            locale: None,
            name: artist.canonical_name.clone(),
            normalized_name: artist.normalized_name.clone(),
            is_primary: false,
            source: NAME_SOURCE_TYPED.to_string(),
        }],
    )
    .await?;
    OriginArtistDao::update_metadata_by_id(
        &mut **tx,
        artist_id,
        &bundle.canonical_name,
        &normalize_origin_key(&bundle.canonical_name),
        bundle.default_locale.as_deref().or(artist.default_locale.as_deref()),
        false,
        now,
    )
    .await?;
    Ok(())
}

pub async fn import_work(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<OriginWorkDetail, OriginError> {
    import_external_work(state, provider_id, external_id, None).await
}

/// Links an external entry to an existing origin work: its external IDs, names, year, link and artists are
/// merged into `work_id` instead of creating a new work. Fails with `ExternalIdConflict` when any of those
/// external IDs already belongs to another work (merge the two first). Status is not changed.
pub async fn link_external_work(
    state: &AppState,
    work_id: OriginWorkId,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<OriginWorkDetail, OriginError> {
    import_external_work(state, provider_id, external_id, Some(work_id)).await
}

/// Builds `normalized name -> artist ids` for the artists currently on `work_id`, from their canonical
/// names and all their names. Used to attach an external artist to an artist the work already has.
async fn work_artist_names_index(
    tx: &mut PgTransaction<'_>,
    work_id: OriginWorkId,
) -> anyhow::Result<HashMap<String, Vec<OriginArtistId>>> {
    let artist_ids: Vec<OriginArtistId> = OriginWorkDao::list_artists_by_work_ids(&mut **tx, &[work_id])
        .await?
        .into_iter()
        .map(|l| l.artist_id)
        .unique()
        .collect();
    let mut index: HashMap<String, Vec<OriginArtistId>> = HashMap::new();
    let mut add = |key: String, id: OriginArtistId| {
        let ids = index.entry(key).or_default();
        if !ids.contains(&id) {
            ids.push(id);
        }
    };
    for artist in OriginArtistDao::list_by_ids(&mut **tx, &artist_ids).await? {
        add(artist.normalized_name.clone(), artist.id);
    }
    for name in OriginArtistDao::list_names_by_artist_ids(&mut **tx, &artist_ids).await? {
        add(name.normalized_name.clone(), name.artist_id);
    }
    Ok(index)
}

async fn import_external_work(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
    target_work_id: Option<OriginWorkId>,
) -> ServiceResult<OriginWorkDetail, OriginError> {
    if external_id.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "external_id must not be blank".to_string(),
        )));
    }
    let provider = state
        .origin_external
        .get_provider(provider_id)
        .ok_or(ServiceError::BusinessError(OriginError::ProviderNotFound))?;

    let bundle = provider
        .fetch_import_bundle(external_id)
        .await
        .map_err(|e| map_fetch_error(provider_id, e))?;

    let mut lock_keys: Vec<i64> = bundle
        .external_ids
        .iter()
        .map(|(p, e)| ext_id_advisory_key("work", p, e))
        .chain(
            bundle
                .artists
                .iter()
                .flat_map(|a| a.external_ids.iter().map(|(p, e)| ext_id_advisory_key("artist", p, e))),
        )
        .collect();
    lock_keys.sort_unstable();
    lock_keys.dedup();

    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    for key in lock_keys {
        SongOriginQueryDao::advisory_xact_lock(&mut tx, key).await?;
    }

    let matched_works =
        find_all_existing_works_by_external_ids_conn(&mut *tx, &bundle.external_ids).await?;
    let existing_work_id = match target_work_id {
        Some(raw_target) => {
            let target = resolve_canonical_work_id_conn(&mut *tx, raw_target)
                .await?
                .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
            let others: Vec<i64> = matched_works.iter().filter(|&&id| id != target).map(|id| id.0).collect();
            if !others.is_empty() {
                return Err(ServiceError::BusinessError(OriginError::ExternalIdConflict(others)));
            }
            Some(target)
        }
        None => {
            if matched_works.len() > 1 {
                return Err(ServiceError::BusinessError(OriginError::ExternalIdConflict(
                    matched_works.into_iter().map(|id| id.0).collect(),
                )));
            }
            matched_works.first().copied()
        }
    };
    // An unverified work holds only what someone typed (a legacy fallback, the backfill or a user's own
    // entry), so the external entry it lands on decides its title and artists; a verified work only gains
    // what it lacks.
    let adopt_external = match existing_work_id {
        Some(wid) => {
            OriginWorkDao::lock_by_ids(&mut tx, &[wid]).await?;
            OriginWorkDao::get_by_id(&mut *tx, wid).await?.is_some_and(|w| w.status == STATUS_UNVERIFIED)
        }
        None => false,
    };
    let previous_artists: Vec<OriginArtistId> = match existing_work_id {
        Some(wid) => OriginWorkDao::list_artists_by_work_ids(&mut *tx, &[wid])
            .await?
            .into_iter()
            .map(|l| l.artist_id)
            .collect(),
        None => Vec::new(),
    };

    // When the bundle lands on an existing work, an external artist without an external-ID match is attached
    // to the work's own artist of the same name (if exactly one) rather than created as a namesake.
    let existing_work_artists = match existing_work_id {
        Some(wid) => work_artist_names_index(&mut tx, wid).await?,
        None => HashMap::new(),
    };

    let mut artist_ids = Vec::new();
    let mut enrich_targets: Vec<(OriginArtistId, String)> = Vec::new();

    for artist_bundle in &bundle.artists {
        let mut matched_artists =
            find_all_existing_artists_by_external_ids_conn(&mut *tx, &artist_bundle.external_ids)
                .await?;
        if matched_artists.len() > 1 {
            return Err(ServiceError::BusinessError(OriginError::ExternalIdConflict(
                matched_artists.into_iter().map(|id| id.0).collect(),
            )));
        }
        if matched_artists.is_empty() {
            let mut by_name: Vec<OriginArtistId> = std::iter::once(artist_bundle.canonical_name.as_str())
                .chain(artist_bundle.names.iter().map(|n| n.name.as_str()))
                .filter_map(|n| existing_work_artists.get(&normalize_origin_key(n)))
                .flatten()
                .copied()
                .unique()
                .collect();
            if by_name.len() == 1 {
                matched_artists.append(&mut by_name);
            }
        }

        let artist_id = if let Some(&existing_aid) = matched_artists.first() {
            let ext_rows: Vec<OriginArtistExternalId> = artist_bundle
                .external_ids
                .iter()
                .map(|(p, e)| OriginArtistExternalId {
                    artist_id: existing_aid,
                    provider: p.clone(),
                    external_id: e.clone(),
                })
                .collect();
            OriginArtistDao::insert_external_ids_ignore(&mut tx, &ext_rows).await?;

            let name_rows: Vec<OriginArtistName> = artist_bundle
                .names
                .iter()
                .map(|n| OriginArtistName {
                    id: 0,
                    artist_id: existing_aid,
                    locale: n.locale.clone(),
                    name: n.name.clone(),
                    normalized_name: normalize_origin_key(&n.name),
                    is_primary: n.is_primary,
                    source: provider_id.to_string(),
                })
                .collect();
            OriginArtistDao::insert_names_ignore(&mut tx, &name_rows).await?;
            if adopt_external {
                adopt_external_artist_name_tx(&mut tx, existing_aid, artist_bundle, now).await?;
            }
            existing_aid
        } else {
            let new_artist = OriginArtist {
                id: OriginArtistId(0),
                canonical_name: artist_bundle.canonical_name.clone(),
                normalized_name: normalize_origin_key(&artist_bundle.canonical_name),
                default_locale: artist_bundle.default_locale.clone(),
                avatar_url: None,
                avatar_license: None,
                avatar_attribution: None,
                status: STATUS_VERIFIED,
                merged_into_id: None,
                song_count: 0,
                created_via: Some(CREATED_VIA_IMPORT.to_string()),
                create_time: now,
                update_time: now,
            };
            let aid = OriginArtistDao::insert(&mut *tx, &new_artist).await?;
            let ext_rows: Vec<OriginArtistExternalId> = artist_bundle
                .external_ids
                .iter()
                .map(|(p, e)| OriginArtistExternalId {
                    artist_id: aid,
                    provider: p.clone(),
                    external_id: e.clone(),
                })
                .collect();
            OriginArtistDao::insert_external_ids_ignore(&mut tx, &ext_rows).await?;

            let name_rows: Vec<OriginArtistName> = artist_bundle
                .names
                .iter()
                .map(|n| OriginArtistName {
                    id: 0,
                    artist_id: aid,
                    locale: n.locale.clone(),
                    name: n.name.clone(),
                    normalized_name: normalize_origin_key(&n.name),
                    is_primary: n.is_primary,
                    source: provider_id.to_string(),
                })
                .collect();
            OriginArtistDao::insert_names_ignore(&mut tx, &name_rows).await?;
            aid
        };
        artist_ids.push(artist_id);
        if let Some(ref qid) = artist_bundle.wikidata_qid {
            enrich_targets.push((artist_id, qid.clone()));
        }
    }

    let (work_id, updated_existing) = if let Some(existing_id) = existing_work_id {
        merge_bundle_into_existing_work_tx(
            &mut tx,
            existing_id,
            &bundle,
            &artist_ids,
            provider_id,
            adopt_external,
            now,
        )
        .await?;
        // Artists the work gained or lost change their derived counts.
        let touched: Vec<OriginArtistId> =
            previous_artists.iter().chain(artist_ids.iter()).copied().unique().collect();
        recount_works_and_artists(&mut tx, &[existing_id], &touched, now).await?;
        let detached: Vec<OriginArtistId> =
            previous_artists.iter().copied().filter(|a| !artist_ids.contains(a)).collect();
        delete_orphan_artists_tx(&mut tx, &detached).await?;
        (existing_id, true)
    } else {
        let new_wid = OriginWorkDao::insert(
            &mut *tx,
            &OriginWork {
                id: OriginWorkId(0),
                canonical_title: bundle.canonical_title.clone(),
                normalized_title: normalize_origin_key(&bundle.canonical_title),
                default_locale: bundle.default_locale.clone(),
                release_year: bundle.release_year,
                reference_url: bundle.reference_url.clone(),
                status: STATUS_VERIFIED,
                merged_into_id: None,
                song_count: 0,
                created_via: Some(CREATED_VIA_IMPORT.to_string()),
                create_time: now,
                update_time: now,
            },
        )
        .await?;

        let work_ext_rows: Vec<OriginWorkExternalId> = bundle
            .external_ids
            .iter()
            .map(|(p, e)| OriginWorkExternalId {
                work_id: new_wid,
                provider: p.clone(),
                external_id: e.clone(),
            })
            .collect();
        OriginWorkDao::insert_external_ids_ignore(&mut tx, &work_ext_rows).await?;

        let work_name_rows: Vec<OriginWorkName> = bundle
            .names
            .iter()
            .map(|n| OriginWorkName {
                id: 0,
                work_id: new_wid,
                locale: n.locale.clone(),
                name: n.name.clone(),
                normalized_name: normalize_origin_key(&n.name),
                is_primary: n.is_primary,
                source: provider_id.to_string(),
            })
            .collect();
        OriginWorkDao::insert_names_ignore(&mut tx, &work_name_rows).await?;

        let work_artist_rows: Vec<OriginWorkArtist> = artist_ids
            .iter()
            .copied()
            .unique()
            .enumerate()
            .map(|(idx, artist_id)| OriginWorkArtist {
                work_id: new_wid,
                artist_id,
                sort_order: idx as i32,
            })
            .collect();
        OriginWorkDao::insert_artists_ignore(&mut tx, &work_artist_rows).await?;
        (new_wid, false)
    };

    tx.commit().await?;

    let unique_artist_ids: Vec<OriginArtistId> =
        artist_ids.into_iter().chain(previous_artists).unique().collect();
    if let Err(e) =
        search::origin_artist::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &unique_artist_ids).await
    {
        warn!(work_id = work_id.0, "Failed to index imported origin artists: {e:?}");
    }
    if let Err(e) =
        search::origin_work::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &[work_id]).await
    {
        warn!(work_id = work_id.0, "Failed to index imported origin work: {e:?}");
    }
    if updated_existing {
        refresh_songs_for_work_ids(state, &[work_id]).await;
    }

    for (aid, qid) in enrich_targets {
        spawn_artist_enrichment(state.clone(), aid, qid);
    }

    info!(work_id = work_id.0, provider = provider_id, external_id, linked = target_work_id.is_some(), "Imported origin work");
    get_work_detail(&state.sql_pool, work_id).await
}

pub async fn create_artist(
    state: &AppState,
    input: CreateArtistInput,
) -> ServiceResult<OriginArtistDetail, OriginError> {
    let canonical = input.canonical_name.trim().to_string();
    if canonical.is_empty() || canonical.chars().count() > 255 {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "canonical_name must be 1..=255 characters".to_string(),
        )));
    }
    validate_name_inputs(&input.names)?;
    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    let artist_id = OriginArtistDao::insert(
        &mut *tx,
        &OriginArtist {
            id: OriginArtistId(0),
            canonical_name: canonical.clone(),
            normalized_name: normalize_origin_key(&canonical),
            default_locale: input.default_locale,
            avatar_url: None,
            avatar_license: None,
            avatar_attribution: None,
            status: STATUS_UNVERIFIED,
            merged_into_id: None,
            song_count: 0,
            created_via: Some(CREATED_VIA_MANUAL.to_string()),
            create_time: now,
            update_time: now,
        },
    )
    .await?;

    let names: Vec<OriginArtistName> = input
        .names
        .into_iter()
        .filter(|n| !n.name.is_blank())
        .map(|n| {
            let trimmed = n.name.trim().to_string();
            OriginArtistName {
                id: 0,
                artist_id,
                locale: n.locale.filter(|l| !l.is_blank()),
                normalized_name: normalize_origin_key(&trimmed),
                name: trimmed,
                is_primary: n.is_primary,
                source: "manual".to_string(),
            }
        })
        .collect();
    OriginArtistDao::insert_names_ignore(&mut tx, &names).await?;
    tx.commit().await?;

    if let Err(e) =
        search::origin_artist::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &[artist_id]).await
    {
        warn!(artist_id = artist_id.0, "Failed to index origin artist: {e:?}");
    }
    get_artist_detail(&state.sql_pool, artist_id).await
}

pub async fn create_work(
    state: &AppState,
    input: CreateWorkInput,
) -> ServiceResult<OriginWorkDetail, OriginError> {
    let canonical = input.canonical_title.trim().to_string();
    if canonical.is_empty() || canonical.chars().count() > 255 {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "canonical_title must be 1..=255 characters".to_string(),
        )));
    }
    let reference_url = validate_reference_url(input.reference_url)?;
    validate_name_inputs(&input.names)?;
    for raw_name in &input.inline_artist_names {
        let trimmed = raw_name.trim();
        if !trimmed.is_empty() && trimmed.chars().count() > 255 {
            return Err(ServiceError::BusinessError(OriginError::InvalidInput(
                "artist_name must be at most 255 characters".to_string(),
            )));
        }
    }

    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let mut resolved_artists = Vec::new();
    for raw_id in input.artist_ids {
        let canonical_aid = resolve_canonical_artist_id_conn(&mut *tx, raw_id)
            .await?
            .ok_or(ServiceError::BusinessError(OriginError::ArtistNotFound))?;
        resolved_artists.push(canonical_aid);
    }

    let mut newly_created_artists = Vec::new();
    for raw_name in input.inline_artist_names {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized_artist = normalize_origin_key(trimmed);
        let existing_candidates = OriginArtistDao::find_active_by_normalized_name(&mut *tx, &normalized_artist).await?;
        if let Some(existing_aid) = pick_unique_artist_id(&existing_candidates) {
            resolved_artists.push(existing_aid);
            continue;
        }
        let aid = OriginArtistDao::insert(
            &mut *tx,
            &OriginArtist {
                id: OriginArtistId(0),
                canonical_name: trimmed.to_string(),
                normalized_name: normalized_artist.clone(),
                default_locale: None,
                avatar_url: None,
                avatar_license: None,
                avatar_attribution: None,
                status: STATUS_UNVERIFIED,
                merged_into_id: None,
                song_count: 0,
                created_via: Some(CREATED_VIA_MANUAL.to_string()),
                create_time: now,
                update_time: now,
            },
        )
        .await?;
        OriginArtistDao::insert_names_ignore(
            &mut tx,
            &[OriginArtistName {
                id: 0,
                artist_id: aid,
                locale: None,
                name: trimmed.to_string(),
                normalized_name: normalized_artist,
                is_primary: true,
                source: "manual".to_string(),
            }],
        )
        .await?;
        resolved_artists.push(aid);
        newly_created_artists.push(aid);
    }

    let work_id = OriginWorkDao::insert(
        &mut *tx,
        &OriginWork {
            id: OriginWorkId(0),
            canonical_title: canonical.clone(),
            normalized_title: normalize_origin_key(&canonical),
            default_locale: input.default_locale,
            release_year: input.release_year,
            reference_url,
            status: STATUS_UNVERIFIED,
            merged_into_id: None,
            song_count: 0,
            created_via: Some(CREATED_VIA_MANUAL.to_string()),
            create_time: now,
            update_time: now,
        },
    )
    .await?;

    let names: Vec<OriginWorkName> = input
        .names
        .into_iter()
        .filter(|n| !n.name.is_blank())
        .map(|n| {
            let trimmed = n.name.trim().to_string();
            OriginWorkName {
                id: 0,
                work_id,
                locale: n.locale.filter(|l| !l.is_blank()),
                normalized_name: normalize_origin_key(&trimmed),
                name: trimmed,
                is_primary: n.is_primary,
                source: "manual".to_string(),
            }
        })
        .collect();
    OriginWorkDao::insert_names_ignore(&mut tx, &names).await?;

    let links: Vec<OriginWorkArtist> = resolved_artists
        .into_iter()
        .unique()
        .enumerate()
        .map(|(idx, artist_id)| OriginWorkArtist {
            work_id,
            artist_id,
            sort_order: idx as i32,
        })
        .collect();
    OriginWorkDao::insert_artists_ignore(&mut tx, &links).await?;

    tx.commit().await?;

    if !newly_created_artists.is_empty()
        && let Err(e) = search::origin_artist::add_or_replace_documents(
            &state.meilisearch,
            &state.sql_pool,
            &newly_created_artists,
        )
        .await
    {
        warn!(work_id = work_id.0, "Failed to index inline origin artists: {e:?}");
    }
    if let Err(e) =
        search::origin_work::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &[work_id]).await
    {
        warn!(work_id = work_id.0, "Failed to index origin work: {e:?}");
    }

    get_work_detail(&state.sql_pool, work_id).await
}

pub async fn list_songs_by_work(
    state: &AppState,
    work_id: OriginWorkId,
    cursor: Option<&str>,
    limit: i64,
) -> ServiceResult<(Vec<PublicSongDetail>, Option<String>), OriginError> {
    let canonical_id = resolve_canonical_work_id(&state.sql_pool, work_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let before_id = parse_cursor_id(cursor)?.map(SongId);
    let limit = limit.clamp(1, 50);
    let mut song_ids = SongOriginQueryDao::list_public_song_ids_by_work_cursor(
        &state.sql_pool,
        canonical_id,
        before_id,
        limit + 1,
    )
    .await?;
    let has_more = song_ids.len() as i64 > limit;
    if has_more {
        song_ids.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        song_ids.last().map(|id| id.0.to_string())
    } else {
        None
    };

    let mut details = song_service::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &song_ids,
    )
    .await?;
    let items = song_ids
        .into_iter()
        .filter_map(|id| details.remove(&id))
        .collect();
    Ok((items, next_cursor))
}

pub async fn list_works_by_artist(
    pool: &PgPool,
    artist_id: OriginArtistId,
    cursor: Option<&str>,
    limit: i64,
) -> ServiceResult<(Vec<OriginWorkBrief>, Option<String>), OriginError> {
    let canonical_id = resolve_canonical_artist_id(pool, artist_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let before_id = parse_cursor_id(cursor)?.map(OriginWorkId);
    let limit = limit.clamp(1, 50);
    let mut works = OriginWorkDao::list_by_artist_cursor(pool, canonical_id, before_id, limit + 1).await?;
    let has_more = works.len() as i64 > limit;
    if has_more {
        works.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        works.last().map(|w| w.id.0.to_string())
    } else {
        None
    };

    let ids: Vec<OriginWorkId> = works.iter().map(|w| w.id).collect();
    let mut briefs = build_work_briefs(pool, &ids).await?;
    let items = ids.into_iter().filter_map(|id| briefs.remove(&id)).collect();
    Ok((items, next_cursor))
}

pub async fn list_songs_by_artist(
    state: &AppState,
    artist_id: OriginArtistId,
    cursor: Option<&str>,
    limit: i64,
) -> ServiceResult<(Vec<PublicSongDetail>, Option<String>), OriginError> {
    let canonical_id = resolve_canonical_artist_id(&state.sql_pool, artist_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let before_id = parse_cursor_id(cursor)?.map(SongId);
    let limit = limit.clamp(1, 50);
    let mut song_ids = SongOriginQueryDao::list_public_song_ids_by_artist_cursor(
        &state.sql_pool,
        canonical_id,
        before_id,
        limit + 1,
    )
    .await?;
    let has_more = song_ids.len() as i64 > limit;
    if has_more {
        song_ids.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        song_ids.last().map(|id| id.0.to_string())
    } else {
        None
    };

    let mut details = song_service::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &song_ids,
    )
    .await?;
    let items = song_ids
        .into_iter()
        .filter_map(|id| details.remove(&id))
        .collect();
    Ok((items, next_cursor))
}

pub async fn verify_work(state: &AppState, work_id: OriginWorkId) -> ServiceResult<OriginWorkDetail, OriginError> {
    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let canonical_id = resolve_canonical_work_id_conn(&mut *tx, work_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    OriginWorkDao::update_status_batch(&mut *tx, &[canonical_id], STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
    let links = OriginWorkDao::list_artists_by_work_ids(&mut *tx, &[canonical_id]).await?;
    let artist_ids: Vec<OriginArtistId> = links.into_iter().map(|l| l.artist_id).unique().collect();
    OriginArtistDao::update_status_batch(&mut *tx, &artist_ids, STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
    tx.commit().await?;

    refresh_origin_search(state, &[canonical_id], &artist_ids).await;
    refresh_songs_for_work_ids(state, &[canonical_id]).await;
    get_work_detail(&state.sql_pool, canonical_id).await
}

pub async fn verify_artist(
    state: &AppState,
    artist_id: OriginArtistId,
) -> ServiceResult<OriginArtistDetail, OriginError> {
    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let canonical_id = resolve_canonical_artist_id_conn(&mut *tx, artist_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    OriginArtistDao::update_status_batch(
        &mut *tx,
        &[canonical_id],
        STATUS_UNVERIFIED,
        STATUS_VERIFIED,
        now,
    )
    .await?;
    let work_ids = OriginWorkDao::list_work_ids_by_artist_id(&mut *tx, canonical_id).await?;
    tx.commit().await?;

    refresh_origin_search(state, &work_ids, &[canonical_id]).await;
    refresh_songs_for_artist_id(state, canonical_id).await;
    get_artist_detail(&state.sql_pool, canonical_id).await
}

pub async fn update_work(state: &AppState, input: UpdateWorkInput) -> ServiceResult<OriginWorkDetail, OriginError> {
    let canonical_title = input.canonical_title.trim().to_string();
    if canonical_title.is_empty() || canonical_title.chars().count() > 255 {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "canonical_title must be 1..=255 characters".to_string(),
        )));
    }
    let reference_url = validate_reference_url(input.reference_url)?;
    if let Some(ref names) = input.names {
        validate_name_inputs(names)?;
    }

    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let canonical_id = resolve_canonical_work_id_conn(&mut *tx, input.id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    OriginWorkDao::lock_by_ids(&mut tx, &[canonical_id]).await?;
    let work = OriginWorkDao::get_by_id(&mut *tx, canonical_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    if work.status == STATUS_MERGED {
        return Err(ServiceError::BusinessError(OriginError::AlreadyMerged));
    }

    let normalized_title = normalize_origin_key(&canonical_title);
    OriginWorkDao::update_metadata_by_id(
        &mut *tx,
        canonical_id,
        &canonical_title,
        &normalized_title,
        input.default_locale.as_deref(),
        input.release_year,
        reference_url.as_deref(),
        now,
    )
    .await?;

    if let Some(raw_names) = input.names {
        let names: Vec<OriginWorkName> = raw_names
            .into_iter()
            .filter(|n| !n.name.is_blank())
            .map(|n| {
                let trimmed = n.name.trim().to_string();
                OriginWorkName {
                    id: 0,
                    work_id: canonical_id,
                    locale: n.locale.filter(|l| !l.is_blank()),
                    normalized_name: normalize_origin_key(&trimmed),
                    name: trimmed,
                    is_primary: n.is_primary,
                    source: "contributor".to_string(),
                }
            })
            .collect();
        OriginWorkDao::replace_names(&mut tx, canonical_id, &names).await?;
    }

    let old_links = OriginWorkDao::list_artists_by_work_ids(&mut *tx, &[canonical_id]).await?;
    let mut affected_artists: Vec<OriginArtistId> = old_links.into_iter().map(|l| l.artist_id).collect();
    if let Some(raw_artist_ids) = input.artist_ids {
        let mut new_artist_ids = Vec::new();
        for aid in raw_artist_ids {
            let resolved = resolve_canonical_artist_id_conn(&mut *tx, aid)
                .await?
                .ok_or(ServiceError::BusinessError(OriginError::ArtistNotFound))?;
            new_artist_ids.push(resolved);
            affected_artists.push(resolved);
        }
        let links: Vec<OriginWorkArtist> = new_artist_ids
            .into_iter()
            .unique()
            .enumerate()
            .map(|(idx, artist_id)| OriginWorkArtist {
                work_id: canonical_id,
                artist_id,
                sort_order: idx as i32,
            })
            .collect();
        OriginWorkDao::replace_artists(&mut tx, canonical_id, &links).await?;
    }

    let affected_artists: Vec<OriginArtistId> = affected_artists.into_iter().unique().collect();
    recount_works_and_artists(&mut tx, &[canonical_id], &affected_artists, now).await?;
    delete_orphan_artists_tx(&mut tx, &affected_artists).await?;
    let song_ids = SongOriginQueryDao::list_song_ids_by_work_id(&mut *tx, canonical_id).await?;
    tx.commit().await?;

    refresh_origin_search(state, &[canonical_id], &affected_artists).await;
    refresh_affected_songs(state, &song_ids).await;
    get_work_detail(&state.sql_pool, canonical_id).await
}

pub async fn update_artist(
    state: &AppState,
    input: UpdateArtistInput,
) -> ServiceResult<OriginArtistDetail, OriginError> {
    let canonical_name = input.canonical_name.trim().to_string();
    if canonical_name.is_empty() || canonical_name.chars().count() > 255 {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "canonical_name must be 1..=255 characters".to_string(),
        )));
    }
    if let Some(ref names) = input.names {
        validate_name_inputs(names)?;
    }

    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let canonical_id = resolve_canonical_artist_id_conn(&mut *tx, input.id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    OriginArtistDao::lock_by_ids(&mut tx, &[canonical_id]).await?;
    let artist = OriginArtistDao::get_by_id(&mut *tx, canonical_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    if artist.status == STATUS_MERGED {
        return Err(ServiceError::BusinessError(OriginError::AlreadyMerged));
    }

    let normalized_name = normalize_origin_key(&canonical_name);
    OriginArtistDao::update_metadata_by_id(
        &mut *tx,
        canonical_id,
        &canonical_name,
        &normalized_name,
        input.default_locale.as_deref(),
        input.clear_avatar,
        now,
    )
    .await?;

    if let Some(raw_names) = input.names {
        let names: Vec<OriginArtistName> = raw_names
            .into_iter()
            .filter(|n| !n.name.is_blank())
            .map(|n| {
                let trimmed = n.name.trim().to_string();
                OriginArtistName {
                    id: 0,
                    artist_id: canonical_id,
                    locale: n.locale.filter(|l| !l.is_blank()),
                    normalized_name: normalize_origin_key(&trimmed),
                    name: trimmed,
                    is_primary: n.is_primary,
                    source: "contributor".to_string(),
                }
            })
            .collect();
        OriginArtistDao::replace_names(&mut tx, canonical_id, &names).await?;
    }

    let work_ids = OriginWorkDao::list_work_ids_by_artist_id(&mut *tx, canonical_id).await?;
    let song_ids = SongOriginQueryDao::list_song_ids_by_artist_id(&mut *tx, canonical_id).await?;
    tx.commit().await?;

    refresh_origin_search(state, &work_ids, &[canonical_id]).await;
    refresh_affected_songs(state, &song_ids).await;
    get_artist_detail(&state.sql_pool, canonical_id).await
}

pub async fn merge_works(
    state: &AppState,
    source_id: OriginWorkId,
    target_id: OriginWorkId,
) -> ServiceResult<OriginWorkDetail, OriginError> {
    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;

    let source = OriginWorkDao::get_by_id(&mut *tx, source_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    if source.status == STATUS_MERGED {
        return Err(ServiceError::BusinessError(OriginError::AlreadyMerged));
    }
    let canonical_target = resolve_canonical_work_id_conn(&mut *tx, target_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    if source_id == canonical_target {
        return Err(ServiceError::BusinessError(OriginError::CannotMergeSelf));
    }

    let source_links = OriginWorkDao::list_artists_by_work_ids(&mut *tx, &[source_id, canonical_target]).await?;
    let affected_artists: Vec<OriginArtistId> = source_links.into_iter().map(|l| l.artist_id).unique().collect();

    SongOriginQueryDao::repoint_song_origin_work(&mut tx, source_id, canonical_target).await?;
    OriginWorkDao::migrate_artists(&mut tx, source_id, canonical_target).await?;
    OriginWorkDao::migrate_external_ids(&mut tx, source_id, canonical_target).await?;
    OriginWorkDao::migrate_names_as_aliases(&mut tx, source_id, canonical_target).await?;
    OriginWorkDao::insert_names_ignore(
        &mut tx,
        &[OriginWorkName {
            id: 0,
            work_id: canonical_target,
            locale: source.default_locale.clone(),
            name: source.canonical_title.clone(),
            normalized_name: source.normalized_title.clone(),
            is_primary: false,
            source: "merge".to_string(),
        }],
    )
    .await?;
    OriginWorkDao::mark_merged(&mut *tx, source_id, canonical_target, now).await?;

    recount_works_and_artists(&mut tx, &[canonical_target], &affected_artists, now).await?;
    let affected_songs = SongOriginQueryDao::list_song_ids_by_work_id(&mut *tx, canonical_target).await?;
    tx.commit().await?;

    if let Err(e) = search::origin_work::delete_documents(&state.meilisearch, &[source_id]).await {
        warn!(source_id = source_id.0, "Failed to delete merged work from index: {e:?}");
    }
    refresh_origin_search(state, &[canonical_target], &affected_artists).await;
    refresh_affected_songs(state, &affected_songs).await;

    get_work_detail(&state.sql_pool, canonical_target).await
}

pub async fn merge_artists(
    state: &AppState,
    source_id: OriginArtistId,
    target_id: OriginArtistId,
) -> ServiceResult<OriginArtistDetail, OriginError> {
    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;

    let source = OriginArtistDao::get_by_id(&mut *tx, source_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    if source.status == STATUS_MERGED {
        return Err(ServiceError::BusinessError(OriginError::AlreadyMerged));
    }
    let canonical_target = resolve_canonical_artist_id_conn(&mut *tx, target_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    if source_id == canonical_target {
        return Err(ServiceError::BusinessError(OriginError::CannotMergeSelf));
    }

    OriginWorkDao::repoint_artist(&mut tx, source_id, canonical_target).await?;
    OriginArtistDao::migrate_external_ids(&mut tx, source_id, canonical_target).await?;
    OriginArtistDao::migrate_names_as_aliases(&mut tx, source_id, canonical_target).await?;
    OriginArtistDao::insert_names_ignore(
        &mut tx,
        &[OriginArtistName {
            id: 0,
            artist_id: canonical_target,
            locale: source.default_locale.clone(),
            name: source.canonical_name.clone(),
            normalized_name: source.normalized_name.clone(),
            is_primary: false,
            source: "merge".to_string(),
        }],
    )
    .await?;
    OriginArtistDao::mark_merged(&mut *tx, source_id, canonical_target, now).await?;

    recount_works_and_artists(&mut tx, &[], &[canonical_target], now).await?;
    let affected_works = OriginWorkDao::list_work_ids_by_artist_id(&mut *tx, canonical_target).await?;
    let affected_songs = SongOriginQueryDao::list_song_ids_by_artist_id(&mut *tx, canonical_target).await?;
    tx.commit().await?;

    if let Err(e) = search::origin_artist::delete_documents(&state.meilisearch, &[source_id]).await {
        warn!(source_id = source_id.0, "Failed to delete merged artist from index: {e:?}");
    }
    refresh_origin_search(state, &affected_works, &[canonical_target]).await;
    refresh_affected_songs(state, &affected_songs).await;

    get_artist_detail(&state.sql_pool, canonical_target).await
}

/// Resolves merged origin work IDs inside the caller's transaction (coordinated via shared merge lock)
/// and deduplicates entries sharing the same `(origin_type, origin_work_id)`.
pub async fn canonicalize_song_origin_infos_tx(
    tx: &mut PgTransaction<'_>,
    origins: &mut Vec<SongOriginInfo>,
) -> anyhow::Result<()> {
    SongOriginQueryDao::advisory_xact_lock_shared(tx, ORIGIN_MERGE_LOCK_KEY).await?;
    for origin in origins.iter_mut() {
        if let Some(wid) = origin.origin_work_id {
            origin.origin_work_id = resolve_canonical_work_id_conn(&mut **tx, wid).await?;
        }
    }
    let mut seen_work_pairs = std::collections::HashSet::new();
    origins.retain(|o| match o.origin_work_id {
        Some(wid) => seen_work_pairs.insert((o.origin_type, wid)),
        None => true,
    });
    Ok(())
}

/// Whether a song approval may verify an origin entry on its own. Entries created by the legacy fallback or
/// the backfill were never seen as entries by anyone (only as free text), so only a contributor verifies them.
fn approval_may_verify(created_via: Option<&str>) -> bool {
    !matches!(created_via, Some(CREATED_VIA_LEGACY_FALLBACK | CREATED_VIA_BACKFILL))
}

/// Auto-verifies referenced unverified origin works and their artists when a song passes review,
/// and recalculates derived `song_count` values inside the caller's transaction.
/// Entries created from free text (legacy fallback, backfill) stay unverified (see [`approval_may_verify`]).
pub async fn on_song_origins_changed_tx(
    tx: &mut PgTransaction<'_>,
    affected_work_ids: &[OriginWorkId],
    verify_work_ids: &[OriginWorkId],
) -> anyhow::Result<(Vec<OriginWorkId>, Vec<OriginArtistId>)> {
    let now = Utc::now();
    let verify_candidates: Vec<OriginWorkId> = verify_work_ids.iter().copied().unique().collect();
    let verify_ids: Vec<OriginWorkId> = OriginWorkDao::list_by_ids(&mut **tx, &verify_candidates)
        .await?
        .into_iter()
        .filter(|w| approval_may_verify(w.created_via.as_deref()))
        .map(|w| w.id)
        .collect();
    if !verify_ids.is_empty() {
        OriginWorkDao::update_status_batch(&mut **tx, &verify_ids, STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
        let verify_links = OriginWorkDao::list_artists_by_work_ids(&mut **tx, &verify_ids).await?;
        let artist_candidates: Vec<OriginArtistId> = verify_links.into_iter().map(|l| l.artist_id).unique().collect();
        let verify_artist_ids: Vec<OriginArtistId> = OriginArtistDao::list_by_ids(&mut **tx, &artist_candidates)
            .await?
            .into_iter()
            .filter(|a| approval_may_verify(a.created_via.as_deref()))
            .map(|a| a.id)
            .collect();
        OriginArtistDao::update_status_batch(&mut **tx, &verify_artist_ids, STATUS_UNVERIFIED, STATUS_VERIFIED, now)
            .await?;
    }

    let all_works: Vec<OriginWorkId> = affected_work_ids.iter().copied().unique().collect();
    let all_links = OriginWorkDao::list_artists_by_work_ids(&mut **tx, &all_works).await?;
    let all_artists: Vec<OriginArtistId> = all_links.into_iter().map(|l| l.artist_id).unique().collect();
    recount_works_and_artists(tx, &all_works, &all_artists, now).await?;
    Ok((all_works, all_artists))
}

pub async fn recount_works_and_artists(
    tx: &mut PgTransaction<'_>,
    work_ids: &[OriginWorkId],
    artist_ids: &[OriginArtistId],
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<()> {
    let mut sorted_works: Vec<OriginWorkId> = work_ids.iter().copied().collect();
    sorted_works.sort_by_key(|id| id.0);
    sorted_works.dedup();
    OriginWorkDao::lock_by_ids(tx, &sorted_works).await?;

    let mut sorted_artists: Vec<OriginArtistId> = artist_ids.iter().copied().collect();
    sorted_artists.sort_by_key(|id| id.0);
    sorted_artists.dedup();
    OriginArtistDao::lock_by_ids(tx, &sorted_artists).await?;

    for work_id in sorted_works {
        let count = SongOriginQueryDao::count_public_songs_by_work_id(&mut **tx, work_id).await?;
        OriginWorkDao::update_song_count(&mut **tx, work_id, count, now).await?;
    }
    for artist_id in sorted_artists {
        let count = SongOriginQueryDao::count_public_songs_by_artist_id(&mut **tx, artist_id).await?;
        OriginArtistDao::update_song_count(&mut **tx, artist_id, count, now).await?;
    }
    Ok(())
}

/// Deletes the unverified artists among `detached` that no work, external ID or merged
/// artist refers to any more. Called after a change takes artists off a work, so a typed
/// name that an external entry replaced does not linger as an empty entry.
/// Returns the deleted IDs; the caller refreshes the search index for them.
async fn delete_orphan_artists_tx(
    tx: &mut PgTransaction<'_>,
    detached: &[OriginArtistId],
) -> anyhow::Result<Vec<OriginArtistId>> {
    let mut ids: Vec<OriginArtistId> = detached.iter().copied().unique().collect();
    if ids.is_empty() {
        return Ok(vec![]);
    }
    ids.sort_by_key(|id| id.0);
    OriginArtistDao::lock_by_ids(tx, &ids).await?;

    let linked: HashSet<OriginArtistId> = OriginWorkDao::list_artist_links_by_artist_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .map(|l| l.artist_id)
        .collect();
    let with_external: HashSet<OriginArtistId> = OriginArtistDao::list_external_ids_by_artist_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .map(|e| e.artist_id)
        .collect();
    let merge_targets: HashSet<OriginArtistId> = OriginArtistDao::list_by_merged_into_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .filter_map(|a| a.merged_into_id)
        .collect();
    let orphans: Vec<OriginArtistId> = OriginArtistDao::list_by_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .filter(|a| a.status == STATUS_UNVERIFIED)
        .map(|a| a.id)
        .filter(|id| !linked.contains(id) && !with_external.contains(id) && !merge_targets.contains(id))
        .collect();
    Ok(OriginArtistDao::delete_unlinked_by_ids(tx, &orphans).await?)
}

pub async fn refresh_origin_search(
    state: &AppState,
    work_ids: &[OriginWorkId],
    artist_ids: &[OriginArtistId],
) {
    let unique_artists: Vec<OriginArtistId> = artist_ids.iter().copied().unique().collect();
    let unique_works: Vec<OriginWorkId> = work_ids.iter().copied().unique().collect();
    if !unique_artists.is_empty()
        && let Err(e) =
            search::origin_artist::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &unique_artists).await
    {
        warn!("Failed to refresh origin_artists Meilisearch index: {e:?}");
    }
    if !unique_works.is_empty()
        && let Err(e) =
            search::origin_work::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &unique_works).await
    {
        warn!("Failed to refresh origin_works Meilisearch index: {e:?}");
    }
}

async fn refresh_affected_songs(state: &AppState, song_ids: &[SongId]) {
    let unique_songs: Vec<SongId> = song_ids.iter().copied().unique().collect();
    if unique_songs.is_empty() {
        return;
    }
    if let Err(e) =
        search::song::add_or_replace_document(&state.meilisearch, &state.sql_pool, &unique_songs).await
    {
        warn!("Failed to re-index songs after origin change: {e:?}");
    }
    if let Ok(songs) = crate::db::song::SongDao::list_by_ids(&state.sql_pool, &unique_songs).await {
        let mut redis = state.redis_conn.clone();
        let keys: Vec<String> = songs
            .into_iter()
            .flat_map(|s| [format!("song:detail:{}", s.id), format!("song:detail:{}", s.display_id)])
            .collect();
        if !keys.is_empty() {
            let _ = redis.del(&keys).await;
        }
    }
}

pub async fn refresh_songs_for_work_ids(state: &AppState, work_ids: &[OriginWorkId]) {
    let mut song_ids = Vec::new();
    for &wid in work_ids {
        if let Ok(ids) = SongOriginQueryDao::list_song_ids_by_work_id(&state.sql_pool, wid).await {
            song_ids.extend(ids);
        }
    }
    refresh_affected_songs(state, &song_ids).await;
}

pub async fn refresh_songs_for_artist_id(state: &AppState, artist_id: OriginArtistId) {
    if let Ok(song_ids) = SongOriginQueryDao::list_song_ids_by_artist_id(&state.sql_pool, artist_id).await {
        refresh_affected_songs(state, &song_ids).await;
    }
}

pub async fn list_works_for_contributor(
    pool: &PgPool,
    status: Option<i16>,
    cursor: Option<&str>,
    limit: i64,
) -> ServiceResult<(Vec<OriginWorkBrief>, Option<String>), OriginError> {
    if let Some(s) = status
        && !(0..=2).contains(&s)
    {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "status must be 0, 1, or 2".to_string(),
        )));
    }
    let before = parse_song_count_cursor(cursor)?.map(|(count, id)| (count, OriginWorkId(id)));
    let limit = limit.clamp(1, 50);
    let mut works = OriginWorkDao::list_cursor_by_song_count(pool, status, before, limit + 1).await?;
    let has_more = works.len() as i64 > limit;
    if has_more {
        works.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        works.last().map(|w| format!("{}_{}", w.song_count, w.id.0))
    } else {
        None
    };

    let ids: Vec<OriginWorkId> = works.iter().map(|w| w.id).collect();
    let mut briefs = build_work_briefs(pool, &ids).await?;
    let items = ids.into_iter().filter_map(|id| briefs.remove(&id)).collect();
    Ok((items, next_cursor))
}

pub async fn list_artists_for_contributor(
    pool: &PgPool,
    status: Option<i16>,
    cursor: Option<&str>,
    limit: i64,
) -> ServiceResult<(Vec<OriginArtistBrief>, Option<String>), OriginError> {
    if let Some(s) = status
        && !(0..=2).contains(&s)
    {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "status must be 0, 1, or 2".to_string(),
        )));
    }
    let before = parse_song_count_cursor(cursor)?.map(|(count, id)| (count, OriginArtistId(id)));
    let limit = limit.clamp(1, 50);
    let mut artists = OriginArtistDao::list_cursor_by_song_count(pool, status, before, limit + 1).await?;
    let has_more = artists.len() as i64 > limit;
    if has_more {
        artists.truncate(limit as usize);
    }
    let next_cursor = if has_more {
        artists.last().map(|a| format!("{}_{}", a.song_count, a.id.0))
    } else {
        None
    };

    let ids: Vec<OriginArtistId> = artists.iter().map(|a| a.id).collect();
    let mut briefs = build_artist_briefs(pool, &ids).await?;
    let items = ids.into_iter().filter_map(|id| briefs.remove(&id)).collect();
    Ok((items, next_cursor))
}

/// What creating an origin entry from free text (`origin_title` / `origin_artist` / `origin_url`) looks like
/// for one caller. The matching rules are the same for every caller; only creation differs.
#[derive(Debug, Clone, Copy)]
pub struct FreeTextOriginPolicy {
    /// `status` of created works and artists.
    pub new_status: i16,
    /// `created_via` of created works and artists.
    pub created_via: &'static str,
    /// `source` of the names written for created entries.
    pub name_source: &'static str,
    /// `default_locale` of created entries.
    pub default_locale: Option<&'static str>,
    /// Whether a work without artist may be created when the free text has no artist.
    pub create_artistless: bool,
}

/// Legacy clients' free text, resolved when the song is approved. Created entries wait for a contributor.
pub const LEGACY_FALLBACK_POLICY: FreeTextOriginPolicy = FreeTextOriginPolicy {
    new_status: STATUS_UNVERIFIED,
    created_via: CREATED_VIA_LEGACY_FALLBACK,
    name_source: "legacy_fallback",
    default_locale: None,
    create_artistless: true,
};

/// What [`resolve_free_text_origin_tx`] did with one piece of free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeTextResolution {
    /// Bound to an existing work: by an external ID in the URL, or by artist and title.
    Matched(OriginWorkId),
    /// A new work was created; `artist` is set when a new artist was created for it too.
    Created { work: OriginWorkId, artist: Option<OriginArtistId> },
    /// The names match several entries and none of them is the single verified one: left unbound.
    Ambiguous,
    /// Nothing matched and the policy does not create works without artist: left unbound.
    NotCreated,
}

impl FreeTextResolution {
    pub fn work_id(&self) -> Option<OriginWorkId> {
        match *self {
            Self::Matched(id) => Some(id),
            Self::Created { work, .. } => Some(work),
            Self::Ambiguous | Self::NotCreated => None,
        }
    }
}

enum FreeTextMatch {
    Work(OriginWorkId),
    Ambiguous,
    /// No work matched. `artist` is the one artist the artist name matched, if any.
    NoWork { artist: Option<OriginArtistId> },
}

fn trimmed_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Matching shared by the read-only match at submit time and by [`resolve_free_text_origin_tx`]:
/// 1. an external ID in the URL (BV / sm / VocaDB / MusicBrainz) owned by exactly one work;
/// 2. the artist name, then the title among that artist's works (or among works without artist when the
///    free text has no artist), by normalized name.
/// Several candidates resolve only to the single verified one; otherwise the result is `Ambiguous`.
async fn match_free_text_origin(
    conn: &mut PgConnection,
    title: &str,
    artist: Option<&str>,
    url: Option<&str>,
) -> anyhow::Result<FreeTextMatch> {
    if let Some(url) = url {
        let ext_ids = crate::service::origin::external::client::crosslink::extract_work_external_ids_from_urls([url]);
        if !ext_ids.is_empty() {
            let matched = find_all_existing_works_by_external_ids_conn(&mut *conn, &ext_ids).await?;
            if matched.len() == 1 {
                return Ok(FreeTextMatch::Work(matched[0]));
            }
        }
    }

    let normalized_title = normalize_origin_key(title);
    let Some(artist) = artist else {
        let works = OriginWorkDao::find_active_artistless_by_normalized_title(&mut *conn, &normalized_title).await?;
        return Ok(match (works.is_empty(), pick_unique_work_id(&works)) {
            (true, _) => FreeTextMatch::NoWork { artist: None },
            (false, Some(id)) => FreeTextMatch::Work(id),
            (false, None) => FreeTextMatch::Ambiguous,
        });
    };

    let artists = OriginArtistDao::find_active_by_normalized_name(&mut *conn, &normalize_origin_key(artist)).await?;
    if artists.is_empty() {
        return Ok(FreeTextMatch::NoWork { artist: None });
    }
    let Some(artist_id) = pick_unique_artist_id(&artists) else {
        return Ok(FreeTextMatch::Ambiguous);
    };
    let works =
        OriginWorkDao::find_active_by_artist_and_normalized_title(&mut *conn, artist_id, &normalized_title).await?;
    Ok(match (works.is_empty(), pick_unique_work_id(&works)) {
        (true, _) => FreeTextMatch::NoWork { artist: Some(artist_id) },
        (false, Some(id)) => FreeTextMatch::Work(id),
        (false, None) => FreeTextMatch::Ambiguous,
    })
}

/// Read-only match of a legacy client's free text at submit / modify time. Never creates anything.
pub async fn match_legacy_origin_readonly(
    pool: &PgPool,
    title: Option<&str>,
    artist: Option<&str>,
    url: Option<&str>,
) -> anyhow::Result<Option<OriginWorkId>> {
    let Some(title) = clean_free_text_title(title) else {
        return Ok(None);
    };
    let artist = clean_free_text_artist(artist);
    let mut conn = pool.acquire().await?;
    Ok(match match_free_text_origin(&mut conn, &title, artist.as_deref(), trimmed_non_empty(url)).await? {
        FreeTextMatch::Work(id) => Some(id),
        FreeTextMatch::Ambiguous | FreeTextMatch::NoWork { .. } => None,
    })
}

/// Advisory lock keys that serialize creation from the same free text. Lock them in ascending order.
pub fn free_text_origin_lock_keys(title: &str, artist: Option<&str>) -> Vec<i64> {
    let title_key = clean_free_text_title(Some(title)).map(|t| normalize_origin_key(&t)).unwrap_or_default();
    let artist_key = clean_free_text_artist(artist).map(|a| normalize_origin_key(&a)).unwrap_or_default();
    let mut keys = vec![ext_id_advisory_key("legacy_work", &artist_key, &title_key)];
    if !artist_key.is_empty() {
        keys.push(ext_id_advisory_key("legacy_artist", "name", &artist_key));
    }
    keys
}

/// Binds one piece of free text to an origin work: matches as [`match_free_text_origin`] does, creates a
/// work (and an artist when the artist name matched none) only when nothing matched, and leaves ambiguous
/// names unbound, since another entry would make every later match of that name ambiguous too.
///
/// The caller holds `ORIGIN_MERGE_LOCK_KEY` (shared) and the [`free_text_origin_lock_keys`] of this text, or
/// `ORIGIN_MERGE_LOCK_KEY` exclusively. Recounting `song_count` and indexing are left to the caller.
pub async fn resolve_free_text_origin_tx(
    tx: &mut PgTransaction<'_>,
    title: &str,
    artist: Option<&str>,
    url: Option<&str>,
    policy: &FreeTextOriginPolicy,
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<FreeTextResolution> {
    let Some(title) = clean_free_text_title(Some(title)) else {
        return Ok(FreeTextResolution::NotCreated);
    };
    let title = title.as_str();
    let artist = clean_free_text_artist(artist);
    let artist = artist.as_deref();
    let url = trimmed_non_empty(url);
    let existing_artist = match match_free_text_origin(&mut **tx, title, artist, url).await? {
        FreeTextMatch::Work(id) => return Ok(FreeTextResolution::Matched(id)),
        FreeTextMatch::Ambiguous => return Ok(FreeTextResolution::Ambiguous),
        FreeTextMatch::NoWork { artist } => artist,
    };
    if artist.is_none() && !policy.create_artistless {
        return Ok(FreeTextResolution::NotCreated);
    }

    let mut created_artist = None;
    let artist_id = match (existing_artist, artist) {
        (Some(id), _) => Some(id),
        (None, Some(name)) => {
            let canonical = truncate_chars(name, 255);
            let normalized = normalize_origin_key(&canonical);
            let id = OriginArtistDao::insert(
                &mut **tx,
                &OriginArtist {
                    id: OriginArtistId(0),
                    canonical_name: canonical.clone(),
                    normalized_name: normalized.clone(),
                    default_locale: policy.default_locale.map(str::to_string),
                    avatar_url: None,
                    avatar_license: None,
                    avatar_attribution: None,
                    status: policy.new_status,
                    merged_into_id: None,
                    song_count: 0,
                    created_via: Some(policy.created_via.to_string()),
                    create_time: now,
                    update_time: now,
                },
            )
            .await?;
            OriginArtistDao::insert_names_ignore(
                tx,
                &[OriginArtistName {
                    id: 0,
                    artist_id: id,
                    locale: None,
                    name: canonical,
                    normalized_name: normalized,
                    is_primary: true,
                    source: policy.name_source.to_string(),
                }],
            )
            .await?;
            created_artist = Some(id);
            Some(id)
        }
        (None, None) => None,
    };

    let canonical_title = truncate_chars(title, 255);
    let normalized_title = normalize_origin_key(&canonical_title);
    let reference_url = url
        .filter(|u| u.starts_with("https://") && u.chars().count() <= 500)
        .map(str::to_string);
    let work_id = OriginWorkDao::insert(
        &mut **tx,
        &OriginWork {
            id: OriginWorkId(0),
            canonical_title: canonical_title.clone(),
            normalized_title: normalized_title.clone(),
            default_locale: policy.default_locale.map(str::to_string),
            release_year: None,
            reference_url,
            status: policy.new_status,
            merged_into_id: None,
            song_count: 0,
            created_via: Some(policy.created_via.to_string()),
            create_time: now,
            update_time: now,
        },
    )
    .await?;
    OriginWorkDao::insert_names_ignore(
        tx,
        &[OriginWorkName {
            id: 0,
            work_id,
            locale: None,
            name: canonical_title,
            normalized_name: normalized_title,
            is_primary: true,
            source: policy.name_source.to_string(),
        }],
    )
    .await?;
    if let Some(artist_id) = artist_id {
        OriginWorkDao::insert_artists_ignore(
            tx,
            &[OriginWorkArtist {
                work_id,
                artist_id,
                sort_order: 0,
            }],
        )
        .await?;
    }
    Ok(FreeTextResolution::Created { work: work_id, artist: created_artist })
}

#[derive(Debug, Default)]
pub struct LegacyFallbackOutcome {
    pub fallback_created_work_ids: Vec<OriginWorkId>,
    pub fallback_created_artist_ids: Vec<OriginArtistId>,
    pub matched_existing_work_ids: Vec<OriginWorkId>,
}

/// Approval step for legacy clients: binds each unbound free-text origin with [`LEGACY_FALLBACK_POLICY`].
pub async fn resolve_or_create_legacy_origins_tx(
    tx: &mut PgTransaction<'_>,
    origins: &mut [SongOriginInfo],
) -> anyhow::Result<LegacyFallbackOutcome> {
    let mut outcome = LegacyFallbackOutcome::default();
    let eligible_indices: Vec<usize> = origins
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            o.origin_type == 0
                && o.origin_song_id.is_none()
                && o.origin_work_id.is_none()
                && trimmed_non_empty(o.origin_title.as_deref()).is_some()
        })
        .map(|(i, _)| i)
        .collect();
    if eligible_indices.is_empty() {
        return Ok(outcome);
    }

    SongOriginQueryDao::advisory_xact_lock_shared(tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let mut lock_keys: Vec<i64> = eligible_indices
        .iter()
        .flat_map(|&idx| {
            let o = &origins[idx];
            free_text_origin_lock_keys(
                o.origin_title.as_deref().unwrap_or_default(),
                trimmed_non_empty(o.origin_artist.as_deref()),
            )
        })
        .collect();
    lock_keys.sort_unstable();
    lock_keys.dedup();
    for key in lock_keys {
        SongOriginQueryDao::advisory_xact_lock(tx, key).await?;
    }

    let now = Utc::now();
    for idx in eligible_indices {
        let o = &origins[idx];
        let resolution = resolve_free_text_origin_tx(
            tx,
            o.origin_title.as_deref().unwrap_or_default(),
            o.origin_artist.as_deref(),
            o.origin_url.as_deref(),
            &LEGACY_FALLBACK_POLICY,
            now,
        )
        .await?;
        match resolution {
            FreeTextResolution::Matched(id) => outcome.matched_existing_work_ids.push(id),
            FreeTextResolution::Created { work, artist } => {
                outcome.fallback_created_work_ids.push(work);
                outcome.fallback_created_artist_ids.extend(artist);
            }
            FreeTextResolution::Ambiguous | FreeTextResolution::NotCreated => {}
        }
        origins[idx].origin_work_id = resolution.work_id();
    }

    Ok(outcome)
}

/// Cursor of the contributor lists: `"{song_count}_{id}"` of the last item of the previous page.
fn parse_song_count_cursor(cursor: Option<&str>) -> ServiceResult<Option<(i64, i64)>, OriginError> {
    let Some(raw) = cursor else {
        return Ok(None);
    };
    let invalid = || ServiceError::BusinessError(OriginError::InvalidCursor);
    let (count, id) = raw.split_once('_').ok_or_else(invalid)?;
    let count = count.parse::<i64>().map_err(|_| invalid())?;
    let id = id.parse::<i64>().map_err(|_| invalid())?;
    if count < 0 || id <= 0 {
        return Err(invalid());
    }
    Ok(Some((count, id)))
}

fn parse_cursor_id(cursor: Option<&str>) -> ServiceResult<Option<i64>, OriginError> {
    match cursor {
        None => Ok(None),
        Some(raw) => {
            let id = raw
                .parse::<i64>()
                .map_err(|_| ServiceError::BusinessError(OriginError::InvalidCursor))?;
            if id <= 0 {
                return Err(ServiceError::BusinessError(OriginError::InvalidCursor));
            }
            Ok(Some(id))
        }
    }
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    #[test]
    fn titles_lose_wrappers_around_the_whole_title() {
        let clean = |s: &str| clean_free_text_title(Some(s));
        assert_eq!(clean(" 《千本桜》 ").as_deref(), Some("千本桜"));
        assert_eq!(clean("“《Routine》”").as_deref(), Some("Routine"));
        assert_eq!(clean("\"Cloud 9\"").as_deref(), Some("Cloud 9"));
        assert_eq!(clean("《A》与《B》").as_deref(), Some("《A》与《B》"));
        assert_eq!(clean("【初音ミク】千本桜").as_deref(), Some("【初音ミク】千本桜"));
        assert_eq!(clean("《》"), None);
        assert_eq!(clean("N/A"), None);
        assert_eq!(clean("???"), None);
    }

    #[test]
    fn placeholder_artists_are_none() {
        for raw in ["N/A", " n/a ", "未知", "-", "——", "?", "提供", "Unknown", ""] {
            assert_eq!(clean_free_text_artist(Some(raw)), None, "{raw:?}");
        }
        assert_eq!(clean_free_text_artist(Some(" Alan Walker ")).as_deref(), Some("Alan Walker"));
        assert_eq!(clean_free_text_artist(Some("NA-Project")).as_deref(), Some("NA-Project"));
    }
}

