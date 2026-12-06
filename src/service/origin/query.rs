//! Reading entries: canonical IDs after merges, briefs and details, search and lists.

use crate::search;
use crate::db::origin::{
    OriginArtistDao, OriginArtistId, OriginArtistName, OriginWorkDao, OriginWorkId, OriginWorkName,
    SongOriginQueryDao, STATUS_MERGED, STATUS_VERIFIED,
};
use crate::db::song::SongId;
use crate::search::origin_artist::OriginArtistSearchQuery;
use crate::search::origin_work::OriginWorkSearchQuery;
use crate::service::song as song_service;
use crate::service::errors::{ServiceError, ServiceResult};
use crate::service::song::PublicSongDetail;
use crate::util::IsBlank;
use crate::web::state::AppState;
use super::error::OriginError;
use super::model::{OriginArtistBrief, OriginArtistDetail, OriginNameItem, OriginWorkBrief, OriginWorkDetail};
use itertools::Itertools;
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;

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

/// Briefs of the works `work_ids` point to, keyed by the given IDs. A merged work's ID gets the brief of
/// the work it was merged into; IDs of missing works are left out.
pub async fn build_work_briefs_following_merges(
    pool: &PgPool,
    work_ids: &[OriginWorkId],
) -> anyhow::Result<HashMap<OriginWorkId, OriginWorkBrief>> {
    let mut canonical_of = HashMap::new();
    for &id in work_ids.iter().unique() {
        if let Some(canonical) = resolve_canonical_work_id(pool, id).await? {
            canonical_of.insert(id, canonical);
        }
    }
    let canonical_ids: Vec<OriginWorkId> = canonical_of.values().copied().collect();
    let briefs = build_work_briefs(pool, &canonical_ids).await?;
    Ok(canonical_of
        .into_iter()
        .filter_map(|(id, canonical)| briefs.get(&canonical).map(|b| (id, b.clone())))
        .collect())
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

pub(super) async fn find_all_existing_works_by_external_ids_conn(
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

pub(super) async fn find_all_existing_artists_by_external_ids_conn(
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
