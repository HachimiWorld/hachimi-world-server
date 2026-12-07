//! Reading an external entry for a contributor to check before linking or importing it, and the short-lived
//! cache that lets the link right after a preview reuse what the preview fetched.

use crate::db::origin::{OriginArtistDao, OriginArtistId};
use crate::service::errors::{ServiceError, ServiceResult};
use crate::service::origin::external::adapter::{
    ExternalArtistBundle, ExternalEntryDetails, ExternalFetchOutcome, ExternalName,
};
use crate::util::IsBlank;
use crate::web::state::AppState;
use super::error::{OriginError, map_fetch_error};
use super::import::{local_works_by_external_ids, to_work_choices};
use super::model::{
    ExternalArtistPreview, ExternalCreditPreview, ExternalEntryPreview, ExternalIdPreview, ExternalNamePreview,
    ExternalWorkPreview, ExternalWorkPreviewResult,
};
use super::query::resolve_canonical_artist_id;
use redis::AsyncTypedCommands;
use std::collections::HashMap;
use tracing::warn;

/// How long a fetched entry is reused. Long enough to preview and then link; short enough that an edit on
/// the provider shows up soon.
const FETCH_CACHE_SECS: u64 = 600;

fn cache_key(kind: &str, provider_id: &str, external_id: &str) -> String {
    format!("origin:ext:fetch:v1:{provider_id}:{kind}:{}", external_id.trim())
}

async fn cache_get<T: serde::de::DeserializeOwned>(state: &AppState, key: &str) -> Option<T> {
    let mut redis = state.redis_conn.clone();
    let cached = redis.get(key).await.ok()??;
    serde_json::from_str(&cached).ok()
}

async fn cache_set<T: serde::Serialize>(state: &AppState, key: &str, value: &T) {
    let Ok(json) = serde_json::to_string(value) else {
        return;
    };
    let mut redis = state.redis_conn.clone();
    if let Err(e) = redis.set_ex(key, json, FETCH_CACHE_SECS).await {
        warn!("Failed to cache external origin entry: {e:?}");
    }
}

/// The provider's entry `external_id`, from the cache when it was fetched in the last few minutes.
pub(super) async fn fetch_work_outcome(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<ExternalFetchOutcome, OriginError> {
    if external_id.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "external_id must not be blank".to_string(),
        )));
    }
    let provider = state
        .origin_external
        .get_provider(provider_id)
        .ok_or(ServiceError::BusinessError(OriginError::ProviderNotFound))?;
    let key = cache_key("work", provider_id, external_id);
    if let Some(outcome) = cache_get::<ExternalFetchOutcome>(state, &key).await {
        return Ok(outcome);
    }
    let outcome = provider
        .fetch_import_bundle(external_id)
        .await
        .map_err(|e| map_fetch_error(provider_id, e))?;
    cache_set(state, &key, &outcome).await;
    Ok(outcome)
}

/// [`fetch_work_outcome`] for an artist.
pub(super) async fn fetch_artist_bundle(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<ExternalArtistBundle, OriginError> {
    if external_id.is_blank() {
        return Err(ServiceError::BusinessError(OriginError::InvalidInput(
            "external_id must not be blank".to_string(),
        )));
    }
    let provider = state
        .origin_external
        .get_provider(provider_id)
        .ok_or(ServiceError::BusinessError(OriginError::ProviderNotFound))?;
    let key = cache_key("artist", provider_id, external_id);
    if let Some(bundle) = cache_get::<ExternalArtistBundle>(state, &key).await {
        return Ok(bundle);
    }
    let bundle = provider
        .fetch_artist_bundle(external_id)
        .await
        .map_err(|e| map_fetch_error(provider_id, e))?;
    cache_set(state, &key, &bundle).await;
    Ok(bundle)
}

/// Maps each `(provider, external_id)` already on a local artist to that artist (following merges).
pub(super) async fn local_artists_by_external_ids<'a>(
    state: &AppState,
    pairs: impl Iterator<Item = &'a (String, String)>,
) -> anyhow::Result<HashMap<(String, String), OriginArtistId>> {
    let (providers, ext_ids): (Vec<String>, Vec<String>) = pairs.cloned().unzip();
    let existing = OriginArtistDao::find_external_ids_by_pairs(&state.sql_pool, &providers, &ext_ids).await?;
    let mut pair_to_artist = HashMap::new();
    for row in existing {
        if let Some(canonical_id) = resolve_canonical_artist_id(&state.sql_pool, row.artist_id).await? {
            pair_to_artist.insert((row.provider, row.external_id), canonical_id);
        }
    }
    Ok(pair_to_artist)
}

fn name_previews(names: Vec<ExternalName>) -> Vec<ExternalNamePreview> {
    let mut out: Vec<ExternalNamePreview> = Vec::new();
    for n in names {
        if !out.iter().any(|o| o.name == n.name && o.locale == n.locale) {
            out.push(ExternalNamePreview { locale: n.locale, name: n.name });
        }
    }
    out
}

fn id_previews(external_ids: Vec<(String, String)>) -> Vec<ExternalIdPreview> {
    external_ids
        .into_iter()
        .map(|(provider, external_id)| ExternalIdPreview { provider, external_id })
        .collect()
}

async fn entry_preview(state: &AppState, details: ExternalEntryDetails) -> anyhow::Result<ExternalEntryPreview> {
    let pair_to_artist =
        local_artists_by_external_ids(state, details.credits.iter().filter_map(|c| c.external_id.as_ref())).await?;
    Ok(ExternalEntryPreview {
        links: details.links,
        disambiguation: details.disambiguation,
        entry_type: details.entry_type,
        length_seconds: details.length_seconds,
        date: details.date,
        facts: details.facts,
        credits: details
            .credits
            .into_iter()
            .map(|c| ExternalCreditPreview {
                local_artist_id: c.external_id.as_ref().and_then(|p| pair_to_artist.get(p).copied()),
                name: c.name,
                roles: c.roles,
                imported: c.imported,
                url: c.url,
            })
            .collect(),
        picture_url: details.picture_url,
    })
}

/// What importing or linking the provider's entry `external_id` would bring, without writing anything.
pub async fn preview_external_work(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<ExternalWorkPreviewResult, OriginError> {
    let bundle = match fetch_work_outcome(state, provider_id, external_id).await? {
        ExternalFetchOutcome::Bundle(bundle) => bundle,
        ExternalFetchOutcome::ChooseWorks(raw) => {
            let choices = to_work_choices(state, provider_id, raw).await?;
            return Ok(ExternalWorkPreviewResult::ChooseWorks { choices });
        }
    };
    let pair_to_work = local_works_by_external_ids(state, bundle.external_ids.iter()).await?;
    let local_work_id = bundle.external_ids.iter().find_map(|p| pair_to_work.get(p).copied());
    let details = entry_preview(state, bundle.details).await?;
    Ok(ExternalWorkPreviewResult::Preview {
        preview: ExternalWorkPreview {
            provider: provider_id.to_string(),
            external_id: external_id.trim().to_string(),
            title: bundle.canonical_title,
            names: name_previews(bundle.names),
            release_year: bundle.release_year,
            reference_url: bundle.reference_url,
            external_ids: id_previews(bundle.external_ids),
            local_work_id,
            details,
        },
    })
}

/// What linking the provider's artist `external_id` would bring, without writing anything.
pub async fn preview_external_artist(
    state: &AppState,
    provider_id: &str,
    external_id: &str,
) -> ServiceResult<ExternalArtistPreview, OriginError> {
    let bundle = fetch_artist_bundle(state, provider_id, external_id).await?;
    let pair_to_artist = local_artists_by_external_ids(state, bundle.external_ids.iter()).await?;
    let local_artist_id = bundle.external_ids.iter().find_map(|p| pair_to_artist.get(p).copied());
    let details = entry_preview(state, bundle.details).await?;
    Ok(ExternalArtistPreview {
        provider: provider_id.to_string(),
        external_id: external_id.trim().to_string(),
        name: bundle.canonical_name,
        names: name_previews(bundle.names),
        external_ids: id_previews(bundle.external_ids),
        local_artist_id,
        details,
    })
}
