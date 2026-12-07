//! Importing an external MusicBrainz / VocaDB entry as a work, or linking it to an existing one.

use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistExternalId, OriginArtistId, OriginArtistName, OriginWork,
    OriginWorkDao, OriginWorkExternalId, OriginWorkId, OriginWorkName, SongOriginQueryDao, CREATED_VIA_IMPORT,
    STATUS_UNVERIFIED, STATUS_VERIFIED,
};
use crate::service::errors::{ServiceError, ServiceResult};
use crate::service::origin::avatar::spawn_artist_enrichment;
use crate::service::origin::external::adapter::{
    ExternalArtistBundle, ExternalFetchOutcome, ExternalImportBundle, ExternalWorkChoice as RawWorkChoice,
};
use crate::util::IsBlank;
use crate::web::state::AppState;
use super::{
    NAME_SOURCE_TYPED, ORIGIN_MERGE_LOCK_KEY, delete_orphan_artists_tx, ext_id_advisory_key, normalize_origin_key,
    work_artist_links,
};
use super::derived::{
    recount_works_and_artists, refresh_origin_search, refresh_songs_for_artist_id, refresh_songs_for_work_ids,
};
use super::error::{OriginError, map_fetch_error, provider_unavailable};
use super::model::{ExternalArtistCandidate, ExternalSearchCandidate, ExternalWorkChoice, OriginArtistDetail, WorkImportResult};
use super::query::{
    find_all_existing_artists_by_external_ids_conn, find_all_existing_works_by_external_ids_conn, get_artist_detail,
    get_work_detail, resolve_canonical_artist_id, resolve_canonical_artist_id_conn, resolve_canonical_work_id,
    resolve_canonical_work_id_conn,
};
use chrono::Utc;
use itertools::Itertools;
use sqlx::PgTransaction;
use std::collections::HashMap;
use tracing::info;

/// The external ID provider an artist's Wikidata QID is stored under (see `crosslink`).
const PROVIDER_WIKIDATA: &str = "wikidata";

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
    let pair_to_work =
        local_works_by_external_ids(state, raw_items.iter().flat_map(|i| i.candidate_external_ids.iter())).await?;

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

/// Maps each `(provider, external_id)` already on a local work to that work (following merges).
async fn local_works_by_external_ids<'a>(
    state: &AppState,
    pairs: impl Iterator<Item = &'a (String, String)>,
) -> anyhow::Result<HashMap<(String, String), OriginWorkId>> {
    let (providers, ext_ids): (Vec<String>, Vec<String>) = pairs.cloned().unzip();
    let existing = OriginWorkDao::find_external_ids_by_pairs(&state.sql_pool, &providers, &ext_ids).await?;
    let mut pair_to_work = HashMap::new();
    for row in existing {
        if let Some(canonical_id) = resolve_canonical_work_id(&state.sql_pool, row.work_id).await? {
            pair_to_work.insert((row.provider, row.external_id), canonical_id);
        }
    }
    Ok(pair_to_work)
}

async fn to_work_choices(
    state: &AppState,
    provider_id: &str,
    raw: Vec<RawWorkChoice>,
) -> anyhow::Result<Vec<ExternalWorkChoice>> {
    let pair_to_work = local_works_by_external_ids(state, raw.iter().flat_map(|c| c.candidate_external_ids.iter())).await?;
    Ok(raw
        .into_iter()
        .map(|c| ExternalWorkChoice {
            provider: provider_id.to_string(),
            local_work_id: c.candidate_external_ids.iter().find_map(|p| pair_to_work.get(p).copied()),
            external_id: c.external_id,
            title: c.title,
            artist_names: c.artist_names,
            disambiguation: c.disambiguation,
        })
        .collect())
}

/// Adds an external entry's IDs and names to a work. Rows the work already has are kept.
async fn insert_work_bundle_data_tx(
    tx: &mut PgTransaction<'_>,
    work_id: OriginWorkId,
    bundle: &ExternalImportBundle,
    source: &str,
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
            source: source.to_string(),
        })
        .collect();
    OriginWorkDao::insert_names_ignore(tx, &name_rows).await?;
    Ok(())
}

/// Adds an external artist's IDs and names to an artist. Rows the artist already has are kept.
async fn insert_artist_bundle_data_tx(
    tx: &mut PgTransaction<'_>,
    artist_id: OriginArtistId,
    bundle: &ExternalArtistBundle,
    source: &str,
) -> anyhow::Result<()> {
    let ext_rows: Vec<OriginArtistExternalId> = bundle
        .external_ids
        .iter()
        .map(|(provider, external_id)| OriginArtistExternalId {
            artist_id,
            provider: provider.clone(),
            external_id: external_id.clone(),
        })
        .collect();
    OriginArtistDao::insert_external_ids_ignore(tx, &ext_rows).await?;
    let name_rows: Vec<OriginArtistName> = bundle
        .names
        .iter()
        .map(|n| OriginArtistName {
            id: 0,
            artist_id,
            locale: n.locale.clone(),
            name: n.name.clone(),
            normalized_name: normalize_origin_key(&n.name),
            is_primary: n.is_primary,
            source: source.to_string(),
        })
        .collect();
    OriginArtistDao::insert_names_ignore(tx, &name_rows).await?;
    Ok(())
}

/// Lets the external entry decide an unverified work's title, details and artists. The typed title stays
/// findable as an alias; the typed artists the external ones didn't match leave the work.
async fn adopt_external_work_tx(
    tx: &mut PgTransaction<'_>,
    work: &OriginWork,
    bundle: &ExternalImportBundle,
    artist_ids: &[OriginArtistId],
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<()> {
    if !artist_ids.is_empty() {
        OriginWorkDao::replace_artists(tx, work.id, &work_artist_links(work.id, artist_ids)).await?;
    }
    let normalized_title = normalize_origin_key(&bundle.canonical_title);
    // The typed title stays as an alias unless it only differs from the new one in case or width.
    if work.normalized_title != normalized_title {
        OriginWorkDao::insert_names_ignore(
            tx,
            &[OriginWorkName {
                id: 0,
                work_id: work.id,
                locale: None,
                name: work.canonical_title.clone(),
                normalized_name: work.normalized_title.clone(),
                is_primary: false,
                source: NAME_SOURCE_TYPED.to_string(),
            }],
        )
        .await?;
    }
    OriginWorkDao::update_metadata_by_id(
        &mut **tx,
        work.id,
        &bundle.canonical_title,
        &normalized_title,
        bundle.default_locale.as_deref().or(work.default_locale.as_deref()),
        bundle.release_year.or(work.release_year),
        bundle.reference_url.as_deref().or(work.reference_url.as_deref()),
        now,
    )
    .await?;
    Ok(())
}

/// Gives a verified work only what it lacks: the external artists it doesn't have, a link when it has none,
/// and the earlier release year.
async fn fill_work_from_external_tx(
    tx: &mut PgTransaction<'_>,
    work: &OriginWork,
    bundle: &ExternalImportBundle,
    artist_ids: &[OriginArtistId],
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<()> {
    OriginWorkDao::insert_artists_ignore(tx, &work_artist_links(work.id, artist_ids)).await?;
    let reference_url = work.reference_url.as_deref().or(bundle.reference_url.as_deref());
    let release_year = match (work.release_year, bundle.release_year) {
        (Some(existing), Some(new)) => Some(existing.min(new)),
        (existing, new) => existing.or(new),
    };
    if reference_url != work.reference_url.as_deref() || release_year != work.release_year {
        OriginWorkDao::update_metadata_by_id(
            &mut **tx,
            work.id,
            &work.canonical_title,
            &work.normalized_title,
            work.default_locale.as_deref(),
            release_year,
            reference_url,
            now,
        )
        .await?;
    }
    Ok(())
}

/// Renames an unverified artist to the external artist it was matched with, keeping the typed name as an
/// alias. Verified artists, and names that already agree, are left alone.
/// A typed name that differs only in case or width is replaced without being kept.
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
    let normalized_name = normalize_origin_key(&bundle.canonical_name);
    // As for works: the external spelling wins, and the typed name is kept only if it is a different name.
    if artist.normalized_name != normalized_name {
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
    }
    OriginArtistDao::update_metadata_by_id(
        &mut **tx,
        artist_id,
        &bundle.canonical_name,
        &normalized_name,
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
) -> ServiceResult<WorkImportResult, OriginError> {
    import_external_work(state, provider_id, external_id, None).await
}

/// Links an external entry to an existing origin work: its external IDs, names, year, link and artists are
/// merged into `work_id` instead of creating a new work. Fails with `ExternalIdConflict` when any of those
/// external IDs already belongs to another work (merge the two first). An unverified work becomes verified.
/// An entry that points at several works writes nothing and returns them to choose one from.
pub async fn link_external_work(
    state: &AppState,
    work_id: OriginWorkId,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<WorkImportResult, OriginError> {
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

/// Whether every one of `external_ids` is already stored. False for an empty list.
async fn all_work_external_ids_stored(
    tx: &mut PgTransaction<'_>,
    external_ids: &[(String, String)],
) -> anyhow::Result<bool> {
    let (providers, ids): (Vec<String>, Vec<String>) = external_ids.iter().cloned().unique().unzip();
    if providers.is_empty() {
        return Ok(false);
    }
    let stored = OriginWorkDao::find_external_ids_by_pairs(&mut **tx, &providers, &ids).await?;
    Ok(stored.len() == providers.len())
}

/// [`all_work_external_ids_stored`] for artists.
async fn all_artist_external_ids_stored(
    tx: &mut PgTransaction<'_>,
    external_ids: &[(String, String)],
) -> anyhow::Result<bool> {
    let (providers, ids): (Vec<String>, Vec<String>) = external_ids.iter().cloned().unique().unzip();
    if providers.is_empty() {
        return Ok(false);
    }
    let stored = OriginArtistDao::find_external_ids_by_pairs(&mut **tx, &providers, &ids).await?;
    Ok(stored.len() == providers.len())
}

async fn import_external_work(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
    target_work_id: Option<OriginWorkId>,
) -> ServiceResult<WorkImportResult, OriginError> {
    if external_id.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "external_id must not be blank".to_string(),
        )));
    }
    let provider = state
        .origin_external
        .get_provider(provider_id)
        .ok_or(ServiceError::BusinessError(OriginError::ProviderNotFound))?;

    let bundle = match provider
        .fetch_import_bundle(external_id)
        .await
        .map_err(|e| map_fetch_error(provider_id, e))?
    {
        ExternalFetchOutcome::Bundle(bundle) => bundle,
        ExternalFetchOutcome::ChooseWorks(raw) => {
            let choices = to_work_choices(state, provider_id, raw).await?;
            return Ok(WorkImportResult::ChooseWorks { choices });
        }
    };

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
    let existing_work_id: Option<OriginWorkId> = match target_work_id {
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
    let existing_work: Option<OriginWork> = match existing_work_id {
        Some(wid) => {
            OriginWorkDao::lock_by_ids(&mut tx, &[wid]).await?;
            Some(
                OriginWorkDao::get_by_id(&mut *tx, wid)
                    .await?
                    .ok_or(ServiceError::BusinessError(OriginError::NotFound))?,
            )
        }
        None => None,
    };
    // An unverified work holds only what someone typed (the free-text fallback or the backfill), so the
    // external entry it lands on decides its title and artists, and vouches for it: it becomes verified. A
    // verified work only gains what it lacks.
    let adopt_external = existing_work.as_ref().is_some_and(|w| w.status == STATUS_UNVERIFIED);

    // The external entry was imported before: all its IDs are already this work's. Nothing is written again, so
    // names or artists a contributor took off the work stay off.
    if let Some(work) = &existing_work
        && !adopt_external
        && all_work_external_ids_stored(&mut tx, &bundle.external_ids).await?
    {
        tx.rollback().await?;
        info!(work_id = work.id.0, provider = provider_id, external_id, "Origin work already imported");
        let work = get_work_detail(&state.sql_pool, work.id).await?;
        return Ok(WorkImportResult::Imported { work });
    }
    let (previous_artists, existing_work_artists) = match &existing_work {
        Some(work) => {
            let previous: Vec<OriginArtistId> = OriginWorkDao::list_artists_by_work_ids(&mut *tx, &[work.id])
                .await?
                .into_iter()
                .map(|l| l.artist_id)
                .collect();
            // An external artist without an external-ID match is attached to the work's own artist of the
            // same name (if exactly one) rather than created as a namesake.
            (previous, work_artist_names_index(&mut tx, work.id).await?)
        }
        None => (Vec::new(), HashMap::new()),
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

        // Wikidata labels and the avatar are added once, when the QID first comes to an artist. Later imports
        // of the same artist leave them alone, so names or an avatar a contributor removed don't come back.
        let new_qid = match &artist_bundle.wikidata_qid {
            Some(qid) => OriginArtistDao::find_external_ids_by_pairs(
                &mut *tx,
                &[PROVIDER_WIKIDATA.to_string()],
                std::slice::from_ref(qid),
            )
            .await?
            .is_empty()
            .then(|| qid.clone()),
            None => None,
        };

        let artist_id = if let Some(&existing_aid) = matched_artists.first() {
            // Names come with an external artist the first time it arrives, as for works above.
            if !all_artist_external_ids_stored(&mut tx, &artist_bundle.external_ids).await? {
                insert_artist_bundle_data_tx(&mut tx, existing_aid, artist_bundle, provider_id).await?;
            }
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
                created_via: CREATED_VIA_IMPORT.to_string(),
                create_time: now,
                update_time: now,
            };
            let aid = OriginArtistDao::insert(&mut *tx, &new_artist).await?;
            insert_artist_bundle_data_tx(&mut tx, aid, artist_bundle, provider_id).await?;
            aid
        };
        artist_ids.push(artist_id);
        if let Some(qid) = new_qid {
            enrich_targets.push((artist_id, qid));
        }
    }

    let (work_id, updated_existing) = if let Some(work) = &existing_work {
        insert_work_bundle_data_tx(&mut tx, work.id, &bundle, provider_id).await?;
        if adopt_external {
            adopt_external_work_tx(&mut tx, work, &bundle, &artist_ids, now).await?;
        } else {
            fill_work_from_external_tx(&mut tx, work, &bundle, &artist_ids, now).await?;
        }
        // The external entry vouches for the work and for every artist it brought or matched.
        OriginWorkDao::update_status_batch(&mut *tx, &[work.id], STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
        OriginArtistDao::update_status_batch(&mut *tx, &artist_ids, STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
        // Artists the work gained or lost change their derived counts.
        let touched: Vec<OriginArtistId> =
            previous_artists.iter().chain(artist_ids.iter()).copied().unique().collect();
        recount_works_and_artists(&mut tx, &[work.id], &touched, now).await?;
        let detached: Vec<OriginArtistId> =
            previous_artists.iter().copied().filter(|a| !artist_ids.contains(a)).collect();
        delete_orphan_artists_tx(&mut tx, &detached).await?;
        (work.id, true)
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
                created_via: CREATED_VIA_IMPORT.to_string(),
                create_time: now,
                update_time: now,
            },
        )
        .await?;
        insert_work_bundle_data_tx(&mut tx, new_wid, &bundle, provider_id).await?;
        OriginWorkDao::insert_artists_ignore(&mut tx, &work_artist_links(new_wid, &artist_ids)).await?;
        (new_wid, false)
    };

    tx.commit().await?;

    let touched_artists: Vec<OriginArtistId> = artist_ids.into_iter().chain(previous_artists).collect();
    refresh_origin_search(state, &[work_id], &touched_artists).await;
    if updated_existing {
        refresh_songs_for_work_ids(state, &[work_id]).await;
    }

    for (aid, qid) in enrich_targets {
        spawn_artist_enrichment(state.clone(), aid, qid);
    }

    info!(work_id = work_id.0, provider = provider_id, external_id, linked = target_work_id.is_some(), "Imported origin work");
    let work = get_work_detail(&state.sql_pool, work_id).await?;
    Ok(WorkImportResult::Imported { work })
}

/// Finds artists on an external provider, marking the ones a local artist already has.
pub async fn search_external_artists(
    state: &AppState,
    provider_id: &str,
    q: &str,
    limit: usize,
) -> ServiceResult<Vec<ExternalArtistCandidate>, OriginError> {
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
        .search_artists(q, limit.clamp(1, 25))
        .await
        .map_err(|e| provider_unavailable(provider_id, e))?;

    let (providers, ext_ids): (Vec<String>, Vec<String>) =
        raw_items.iter().flat_map(|i| i.candidate_external_ids.iter().cloned()).unzip();
    let existing = OriginArtistDao::find_external_ids_by_pairs(&state.sql_pool, &providers, &ext_ids).await?;
    let mut pair_to_artist = HashMap::new();
    for row in existing {
        if let Some(canonical_id) = resolve_canonical_artist_id(&state.sql_pool, row.artist_id).await? {
            pair_to_artist.insert((row.provider, row.external_id), canonical_id);
        }
    }

    Ok(raw_items
        .into_iter()
        .map(|item| ExternalArtistCandidate {
            local_artist_id: item.candidate_external_ids.iter().find_map(|p| pair_to_artist.get(p).copied()),
            provider: item.provider,
            external_id: item.external_id,
            name: item.name,
            disambiguation: item.disambiguation,
            artist_type: item.artist_type,
            country: item.country,
        })
        .collect())
}

/// Links an external MusicBrainz / VocaDB artist to an existing origin artist: its external IDs and names are
/// added to `artist_id`. Fails with `ExternalIdConflict` when any of those IDs already belongs to another
/// artist (merge the two first). An unverified artist takes the external name, keeping the typed one as an
/// alias, and becomes verified. Wikidata labels and an avatar follow in the background, as on import.
pub async fn link_external_artist(
    state: &AppState,
    artist_id: OriginArtistId,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<OriginArtistDetail, OriginError> {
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
        .fetch_artist_bundle(external_id)
        .await
        .map_err(|e| map_fetch_error(provider_id, e))?;

    let mut lock_keys: Vec<i64> =
        bundle.external_ids.iter().map(|(p, e)| ext_id_advisory_key("artist", p, e)).collect();
    lock_keys.sort_unstable();
    lock_keys.dedup();

    let now = Utc::now();
    let mut tx = state.sql_pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    for key in lock_keys {
        SongOriginQueryDao::advisory_xact_lock(&mut tx, key).await?;
    }

    let target = resolve_canonical_artist_id_conn(&mut *tx, artist_id)
        .await?
        .ok_or(ServiceError::BusinessError(OriginError::NotFound))?;
    let others: Vec<i64> = find_all_existing_artists_by_external_ids_conn(&mut *tx, &bundle.external_ids)
        .await?
        .into_iter()
        .filter(|&id| id != target)
        .map(|id| id.0)
        .collect();
    if !others.is_empty() {
        return Err(ServiceError::BusinessError(OriginError::ExternalIdConflict(others)));
    }
    OriginArtistDao::lock_by_ids(&mut tx, &[target]).await?;

    // As on import: Wikidata labels and the avatar come once, when the QID first arrives.
    let new_qid = match &bundle.wikidata_qid {
        Some(qid) => OriginArtistDao::find_external_ids_by_pairs(
            &mut *tx,
            &[PROVIDER_WIKIDATA.to_string()],
            std::slice::from_ref(qid),
        )
        .await?
        .is_empty()
        .then(|| qid.clone()),
        None => None,
    };
    if !all_artist_external_ids_stored(&mut tx, &bundle.external_ids).await? {
        insert_artist_bundle_data_tx(&mut tx, target, &bundle, provider_id).await?;
    }
    adopt_external_artist_name_tx(&mut tx, target, &bundle, now).await?;
    // The external entry vouches for the artist.
    OriginArtistDao::update_status_batch(&mut *tx, &[target], STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
    let work_ids = OriginWorkDao::list_work_ids_by_artist_id(&mut *tx, target).await?;
    tx.commit().await?;

    refresh_origin_search(state, &work_ids, &[target]).await;
    refresh_songs_for_artist_id(state, target).await;
    if let Some(qid) = new_qid {
        spawn_artist_enrichment(state.clone(), target, qid);
    }

    info!(artist_id = target.0, provider = provider_id, external_id, "Linked origin artist to an external artist");
    get_artist_detail(&state.sql_pool, target).await
}
