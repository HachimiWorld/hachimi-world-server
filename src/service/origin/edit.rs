//! Contributor operations on entries: create, verify, update and merge.

use crate::search;
use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistId, OriginArtistName, OriginWork, OriginWorkDao, OriginWorkId,
    OriginWorkName, SongOriginQueryDao, CREATED_VIA_MANUAL, STATUS_MERGED, STATUS_UNVERIFIED, STATUS_VERIFIED,
};
use crate::service::errors::{ServiceError, ServiceResult};
use crate::util::IsBlank;
use crate::web::state::AppState;
use super::{
    NAME_SOURCE_CONTRIBUTOR, NAME_SOURCE_MANUAL, NAME_SOURCE_MERGE, ORIGIN_MERGE_LOCK_KEY, delete_orphan_artists_tx,
    normalize_origin_key, pick_unique_artist_id, work_artist_links,
};
use super::derived::{
    recount_works_and_artists, refresh_affected_songs, refresh_origin_search, refresh_songs_for_artist_id,
    refresh_songs_for_work_ids,
};
use super::error::OriginError;
use super::free_text::{INLINE_ARTIST_POLICY, insert_artist_tx};
use super::model::{
    CreateArtistInput, CreateWorkInput, NameInput, OriginArtistDetail, OriginWorkDetail, UpdateArtistInput,
    UpdateWorkInput,
};
use super::query::{
    get_artist_detail, get_work_detail, resolve_canonical_artist_id_conn, resolve_canonical_work_id_conn,
};
use chrono::Utc;
use itertools::Itertools;
use std::collections::{HashMap, HashSet};
use tracing::warn;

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
    let mut primary_locales = HashSet::new();
    for n in names {
        let trimmed = n.name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.chars().count() > 255 {
            return Err(ServiceError::BusinessError(OriginError::InvalidInput(
                "name must be at most 255 characters".to_string(),
            )));
        }
        // One primary name per locale; `zh-CN`, `zh-cn` and `zh_CN` count as the same locale.
        let locale = n.locale.as_deref().map(str::trim).filter(|l| !l.is_empty());
        if n.is_primary && let Some(locale) = locale {
            if !primary_locales.insert(locale.replace('_', "-").to_ascii_lowercase()) {
                return Err(ServiceError::BusinessError(OriginError::InvalidInput(format!(
                    "only one primary name is allowed for locale {locale}"
                ))));
            }
        }
    }
    Ok(())
}

/// Where an entry's current names came from, so an edit that sends a name back unchanged keeps its
/// `source` (an import's provider, `wikidata`, `merge`, `typed`) instead of turning it into `contributor`.
/// Keyed like the names' unique index: locale and the name as written.
struct NameSources(HashMap<(Option<String>, String), String>);

impl NameSources {
    fn new(existing: impl IntoIterator<Item = (Option<String>, String, String)>) -> Self {
        Self(existing.into_iter().map(|(locale, name, source)| ((locale, name), source)).collect())
    }

    /// The source of a name the contributor submitted: the existing one, or `contributor` for a new name.
    fn source_of(&self, locale: &Option<String>, name: &str) -> String {
        self.0
            .get(&(locale.clone(), name.to_string()))
            .cloned()
            .unwrap_or_else(|| NAME_SOURCE_CONTRIBUTOR.to_string())
    }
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
            status: STATUS_VERIFIED,
            merged_into_id: None,
            song_count: 0,
            created_via: CREATED_VIA_MANUAL.to_string(),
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
                source: NAME_SOURCE_MANUAL.to_string(),
            }
        })
        .collect();
    OriginArtistDao::insert_names_ignore(&mut tx, &names).await?;
    tx.commit().await?;

    refresh_origin_search(state, &[], &[artist_id]).await;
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
        let existing_candidates = OriginArtistDao::list_unmerged_by_name_or_alias(&mut *tx, &normalized_artist).await?;
        if let Some(existing_aid) = pick_unique_artist_id(&existing_candidates) {
            resolved_artists.push(existing_aid);
            continue;
        }
        let aid = insert_artist_tx(&mut tx, trimmed, &INLINE_ARTIST_POLICY, now).await?;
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
            status: STATUS_VERIFIED,
            merged_into_id: None,
            song_count: 0,
            created_via: CREATED_VIA_MANUAL.to_string(),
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
                source: NAME_SOURCE_MANUAL.to_string(),
            }
        })
        .collect();
    OriginWorkDao::insert_names_ignore(&mut tx, &names).await?;

    OriginWorkDao::insert_artists_ignore(&mut tx, &work_artist_links(work_id, &resolved_artists)).await?;

    tx.commit().await?;

    refresh_origin_search(state, &[work_id], &newly_created_artists).await;

    get_work_detail(&state.sql_pool, work_id).await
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
        let kept_sources = NameSources::new(
            OriginWorkDao::list_names_by_work_ids(&mut *tx, &[canonical_id])
                .await?
                .into_iter()
                .map(|n| (n.locale, n.name, n.source)),
        );
        let names: Vec<OriginWorkName> = raw_names
            .into_iter()
            .filter(|n| !n.name.is_blank())
            .map(|n| {
                let trimmed = n.name.trim().to_string();
                let locale = n.locale.filter(|l| !l.is_blank());
                OriginWorkName {
                    id: 0,
                    work_id: canonical_id,
                    source: kept_sources.source_of(&locale, &trimmed),
                    locale,
                    normalized_name: normalize_origin_key(&trimmed),
                    name: trimmed,
                    is_primary: n.is_primary,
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
        OriginWorkDao::replace_artists(&mut tx, canonical_id, &work_artist_links(canonical_id, &new_artist_ids))
            .await?;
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
        let kept_sources = NameSources::new(
            OriginArtistDao::list_names_by_artist_ids(&mut *tx, &[canonical_id])
                .await?
                .into_iter()
                .map(|n| (n.locale, n.name, n.source)),
        );
        let names: Vec<OriginArtistName> = raw_names
            .into_iter()
            .filter(|n| !n.name.is_blank())
            .map(|n| {
                let trimmed = n.name.trim().to_string();
                let locale = n.locale.filter(|l| !l.is_blank());
                OriginArtistName {
                    id: 0,
                    artist_id: canonical_id,
                    source: kept_sources.source_of(&locale, &trimmed),
                    locale,
                    normalized_name: normalize_origin_key(&trimmed),
                    name: trimmed,
                    is_primary: n.is_primary,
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
    let target = OriginWorkDao::get_by_id(&mut *tx, canonical_target)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;

    let source_links = OriginWorkDao::list_artists_by_work_ids(&mut *tx, &[source_id, canonical_target]).await?;
    let affected_artists: Vec<OriginArtistId> = source_links.into_iter().map(|l| l.artist_id).unique().collect();

    SongOriginQueryDao::repoint_song_origin_work(&mut tx, source_id, canonical_target).await?;
    OriginWorkDao::migrate_artists(&mut tx, source_id, canonical_target).await?;
    OriginWorkDao::migrate_external_ids(&mut tx, source_id, canonical_target).await?;

    // The source's names and canonical title become aliases of the target, except those that only
    // repeat the target's own canonical title (merging two same-named entries is the usual case).
    let mut aliases: Vec<OriginWorkName> = OriginWorkDao::list_names_by_work_ids(&mut *tx, &[source_id])
        .await?
        .into_iter()
        .map(|n| OriginWorkName {
            id: 0,
            work_id: canonical_target,
            is_primary: false,
            ..n
        })
        .collect();
    aliases.push(OriginWorkName {
        id: 0,
        work_id: canonical_target,
        locale: source.default_locale.clone(),
        name: source.canonical_title.clone(),
        normalized_name: source.normalized_title.clone(),
        is_primary: false,
        source: NAME_SOURCE_MERGE.to_string(),
    });
    aliases.retain(|n| n.normalized_name != target.normalized_title);
    OriginWorkDao::insert_names_ignore(&mut tx, &aliases).await?;
    OriginWorkDao::mark_merged(&mut *tx, source_id, canonical_target, now).await?;

    // A verified source was vouched for by an import or a contributor; that carries over to the
    // entry it becomes part of, the same way `verify_work` does.
    if source.status == STATUS_VERIFIED && target.status == STATUS_UNVERIFIED {
        OriginWorkDao::update_status_batch(&mut *tx, &[canonical_target], STATUS_UNVERIFIED, STATUS_VERIFIED, now)
            .await?;
        OriginArtistDao::update_status_batch(&mut *tx, &affected_artists, STATUS_UNVERIFIED, STATUS_VERIFIED, now)
            .await?;
    }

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
    let target = OriginArtistDao::get_by_id(&mut *tx, canonical_target)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;

    OriginWorkDao::repoint_artist(&mut tx, source_id, canonical_target).await?;
    OriginArtistDao::migrate_external_ids(&mut tx, source_id, canonical_target).await?;

    // Same as `merge_works`: aliases that only repeat the target's canonical name are left out.
    let mut aliases: Vec<OriginArtistName> = OriginArtistDao::list_names_by_artist_ids(&mut *tx, &[source_id])
        .await?
        .into_iter()
        .map(|n| OriginArtistName {
            id: 0,
            artist_id: canonical_target,
            is_primary: false,
            ..n
        })
        .collect();
    aliases.push(OriginArtistName {
        id: 0,
        artist_id: canonical_target,
        locale: source.default_locale.clone(),
        name: source.canonical_name.clone(),
        normalized_name: source.normalized_name.clone(),
        is_primary: false,
        source: NAME_SOURCE_MERGE.to_string(),
    });
    aliases.retain(|n| n.normalized_name != target.normalized_name);
    OriginArtistDao::insert_names_ignore(&mut tx, &aliases).await?;
    OriginArtistDao::mark_merged(&mut *tx, source_id, canonical_target, now).await?;

    if source.status == STATUS_VERIFIED && target.status == STATUS_UNVERIFIED {
        OriginArtistDao::update_status_batch(&mut *tx, &[canonical_target], STATUS_UNVERIFIED, STATUS_VERIFIED, now)
            .await?;
    }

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

#[cfg(test)]
mod tests {
    use super::validate_name_inputs;
    use crate::service::origin::NameInput;

    fn name(locale: Option<&str>, name: &str, is_primary: bool) -> NameInput {
        NameInput { locale: locale.map(str::to_string), name: name.to_string(), is_primary }
    }

    #[test]
    fn one_primary_name_per_locale() {
        assert!(validate_name_inputs(&[name(Some("zh-CN"), "千本樱", true), name(Some("ja"), "千本桜", true)]).is_ok());
        // Non-primary names, primary names without a locale and blank names don't count.
        assert!(validate_name_inputs(&[
            name(Some("zh-CN"), "千本樱", true),
            name(Some("zh-CN"), "千本樱花", false),
            name(None, "a", true),
            name(None, "b", true),
            name(Some("zh-CN"), "  ", true),
        ])
        .is_ok());
        assert!(validate_name_inputs(&[name(Some("zh-CN"), "千本樱", true), name(Some("zh_cn "), "千本樱花", true)]).is_err());
    }
}
