use crate::db::origin::{OriginArtistDao, OriginArtistId, OriginArtistName, OriginWorkDao};
use crate::search;
use crate::service::upload::{scale_down_to_webp, ResizeType};
use crate::web::state::AppState;
use chrono::Utc;
use redis::AsyncCommands;
use tracing::{info, warn};

/// Strictly allows CC0, Public Domain, CC BY, and CC BY-SA licenses.
/// Rejects non-commercial (NC), no-derivatives (ND), Fair Use, and unknown/proprietary licenses.
pub fn is_allowed_commons_license(short_name: Option<&str>, usage_terms: Option<&str>) -> bool {
    let candidates = [short_name, usage_terms];
    for candidate in candidates.into_iter().flatten() {
        let upper = candidate.trim().to_ascii_uppercase();
        if upper.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = upper
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let has_rejected_token = tokens.iter().any(|&t| {
            matches!(
                t,
                "NC" | "ND" | "NODERIVS" | "NONCOMMERCIAL" | "COPYRIGHTED"
            )
        });
        let has_rejected_pair = tokens.windows(2).any(|w| {
            matches!(
                (w[0], w[1]),
                ("NO", "DERIVS")
                    | ("NO", "DERIVATIVES")
                    | ("NON", "COMMERCIAL")
                    | ("FAIR", "USE")
                    | ("ALL", "RIGHTS")
            )
        });
        if has_rejected_token || has_rejected_pair {
            return false;
        }

        let is_cc0 = tokens.contains(&"CC0")
            || tokens.windows(2).any(|w| w == ["CC", "ZERO"])
            || tokens.windows(3).any(|w| w == ["CREATIVE", "COMMONS", "ZERO"]);
        let is_pd = tokens.first().copied() == Some("PD")
            || tokens.windows(2).any(|w| w == ["PUBLIC", "DOMAIN"]);
        let is_cc_by = tokens.windows(2).any(|w| w == ["CC", "BY"])
            || tokens
                .windows(3)
                .any(|w| w == ["CREATIVE", "COMMONS", "ATTRIBUTION"]);

        if is_cc0 || is_pd || is_cc_by {
            return true;
        }
    }
    false
}

pub fn spawn_artist_enrichment(state: AppState, artist_id: OriginArtistId, qid: String) {
    if !state.origin_external.cfg.wikidata_avatar_enabled {
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = enrich_artist_from_wikidata(&state, artist_id, &qid).await {
            warn!(artist_id = artist_id.0, qid, "Wikidata enrichment failed: {e:?}");
        }
    });
}

pub async fn enrich_artist_from_wikidata(
    state: &AppState,
    artist_id: OriginArtistId,
    qid: &str,
) -> anyhow::Result<()> {
    let mut redis = state.redis_conn.clone();
    let dedup_key = format!("origin:wikidata:enrich:{qid}");
    let acquired: bool = redis
        .set_options::<_, _, Option<String>>(
            &dedup_key,
            "1",
            redis::SetOptions::default()
                .conditional_set(redis::ExistenceCheck::NX)
                .with_expiration(redis::SetExpiry::EX(24 * 3600)),
        )
        .await
        .map(|v| v.is_some())
        .unwrap_or(true);
    if !acquired {
        return Ok(());
    }

    let Some(summary) = state.origin_external.wikidata_client.fetch_entity(qid).await? else {
        return Ok(());
    };

    if !summary.labels.is_empty() {
        let mut tx = state.sql_pool.begin().await?;
        let names: Vec<OriginArtistName> = summary
            .labels
            .iter()
            .map(|(locale, value)| OriginArtistName {
                id: 0,
                artist_id,
                locale: Some(locale.clone()),
                name: value.clone(),
                normalized_name: super::normalize_origin_key(value),
                is_primary: true,
                source: "wikidata".to_string(),
            })
            .collect();
        OriginArtistDao::insert_names_ignore(&mut tx, &names).await?;
        tx.commit().await?;
    }

    let artist = OriginArtistDao::get_by_id(&state.sql_pool, artist_id).await?;
    let needs_avatar = artist.as_ref().is_some_and(|a| a.avatar_url.is_none());
    if needs_avatar && let Some(ref filename) = summary.p18_filename {
        if let Some(info) = state
            .origin_external
            .commons_client
            .fetch_image_info(filename)
            .await?
        {
            if is_allowed_commons_license(
                info.license_short_name.as_deref(),
                info.usage_terms.as_deref(),
            ) {
                let raw_bytes = state
                    .origin_external
                    .commons_client
                    .download_image(&info.url)
                    .await?;
                let webp = tokio::task::spawn_blocking(move || {
                    scale_down_to_webp(256, 256, raw_bytes, ResizeType::Fit, 88.0)
                })
                .await??;
                let sha1 = openssl::sha::sha1(&webp);
                let key = format!("images/origin_artist/{}.webp", hex::encode(sha1));
                let upload_res = state.file_host.upload(webp.into(), &key).await?;
                let license = info.license_short_name.or(info.usage_terms);
                let attribution = match (info.artist, info.credit) {
                    (Some(a), Some(c)) if a != c => Some(format!("{a} ({c}) via Wikimedia Commons")),
                    (Some(a), _) => Some(format!("{a} via Wikimedia Commons")),
                    (None, Some(c)) => Some(format!("{c} via Wikimedia Commons")),
                    (None, None) => Some("Wikimedia Commons".to_string()),
                };
                OriginArtistDao::update_avatar(
                    &state.sql_pool,
                    artist_id,
                    Some(&upload_res.public_url),
                    license.as_deref(),
                    attribution.as_deref(),
                    Utc::now(),
                )
                .await?;
                info!(artist_id = artist_id.0, qid, "Uploaded CC artist avatar to R2");
            } else {
                info!(
                    artist_id = artist_id.0,
                    qid,
                    license = ?info.license_short_name,
                    "Skipped non-allowlisted Wikimedia Commons image"
                );
            }
        }
    }

    if let Ok(work_ids) = OriginWorkDao::list_work_ids_by_artist_id(&state.sql_pool, artist_id).await {
        super::refresh_origin_search(state, &work_ids, &[artist_id]).await;
    } else if let Err(e) =
        search::origin_artist::add_or_replace_documents(&state.meilisearch, &state.sql_pool, &[artist_id]).await
    {
        warn!(artist_id = artist_id.0, "Failed to refresh origin_artist index after enrichment: {e:?}");
    }
    super::refresh_songs_for_artist_id(state, artist_id).await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_allowed_commons_license;

    #[test]
    fn license_allowlist_accepts_cc0_pd_cc_by_and_sa() {
        assert!(is_allowed_commons_license(Some("CC0"), None));
        assert!(is_allowed_commons_license(Some("Public domain"), None));
        assert!(is_allowed_commons_license(Some("CC BY 4.0"), None));
        assert!(is_allowed_commons_license(Some("CC BY-SA 3.0"), None));
        assert!(is_allowed_commons_license(Some("CC BY-SA 3.0 England & Wales"), None));
        assert!(is_allowed_commons_license(None, Some("Creative Commons Attribution-Share Alike 4.0")));
    }

    #[test]
    fn license_allowlist_rejects_fair_use_nc_nd_and_unknown() {
        assert!(!is_allowed_commons_license(Some("Fair use"), None));
        assert!(!is_allowed_commons_license(Some("CC BY-NC 4.0"), None));
        assert!(!is_allowed_commons_license(Some("CC BY-ND 4.0"), None));
        assert!(!is_allowed_commons_license(
            None,
            Some("Creative Commons Attribution-NoDerivs 4.0 International")
        ));
        assert!(!is_allowed_commons_license(Some("All rights reserved"), None));
        assert!(!is_allowed_commons_license(None, None));
    }
}
