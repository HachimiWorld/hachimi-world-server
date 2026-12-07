use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistId, OriginArtistName, OriginWorkDao, SongOriginQueryDao,
};
use crate::file_hosting::FileHost;
use crate::service::origin::external::client::commons::WikimediaCommonsClient;
use crate::service::upload::{scale_down_to_webp, ResizeType};
use crate::web::state::AppState;
use super::ORIGIN_MERGE_LOCK_KEY;
use super::query::resolve_canonical_artist_id_conn;
use chrono::Utc;
use redis::AsyncCommands;
use sqlx::{PgPool, PgTransaction};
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

/// Holds the shared `ORIGIN_MERGE_LOCK_KEY` and a row lock on the entry `artist_id` now is, following merges.
/// `None` when the artist is gone (deleted as an empty entry).
async fn lock_current_artist(
    tx: &mut PgTransaction<'_>,
    artist_id: OriginArtistId,
) -> anyhow::Result<Option<OriginArtist>> {
    SongOriginQueryDao::advisory_xact_lock_shared(tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let Some(current_id) = resolve_canonical_artist_id_conn(&mut **tx, artist_id).await? else {
        return Ok(None);
    };
    OriginArtistDao::lock_by_ids(tx, &[current_id]).await?;
    Ok(OriginArtistDao::get_by_id(&mut **tx, current_id).await?)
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

    // The import that asked for this ran a while ago; write to whatever entry the artist is now.
    let mut tx = state.sql_pool.begin().await?;
    let Some(artist) = lock_current_artist(&mut tx, artist_id).await? else {
        return Ok(());
    };
    // Labels become each locale's primary name, except those that only repeat the canonical name.
    let names: Vec<OriginArtistName> = summary
        .labels
        .iter()
        .map(|(locale, value)| OriginArtistName {
            id: 0,
            artist_id: artist.id,
            locale: Some(locale.clone()),
            name: value.clone(),
            normalized_name: super::normalize_origin_key(value),
            is_primary: true,
            source: super::NAME_SOURCE_WIKIDATA.to_string(),
        })
        .filter(|n| n.normalized_name != artist.normalized_name)
        .collect();
    OriginArtistDao::insert_names_ignore(&mut tx, &names).await?;
    tx.commit().await?;
    let mut artist_id = artist.id;

    if artist.avatar_url.is_none() && let Some(ref filename) = summary.p18_filename {
        let outcome = store_commons_avatar(
            &state.sql_pool,
            state.file_host.as_ref(),
            &state.origin_external.commons_client,
            artist_id,
            filename,
        )
        .await?;
        match outcome {
            AvatarOutcome::Stored(id) => {
                artist_id = id;
                info!(artist_id = artist_id.0, qid, "Uploaded CC artist avatar to R2");
            }
            AvatarOutcome::LicenseNotAllowed(license) => {
                info!(artist_id = artist_id.0, qid, ?license, "Skipped non-allowlisted Wikimedia Commons image");
            }
            AvatarOutcome::ArtistGone => return Ok(()),
            AvatarOutcome::NoImage | AvatarOutcome::AlreadySet => {}
        }
    }

    let work_ids = OriginWorkDao::list_work_ids_by_artist_id(&state.sql_pool, artist_id).await.unwrap_or_default();
    super::refresh_origin_search(state, &work_ids, &[artist_id]).await;
    super::refresh_songs_for_artist_id(state, artist_id).await;

    Ok(())
}

/// What [`store_commons_avatar`] did.
#[derive(Debug)]
pub enum AvatarOutcome {
    /// Stored on the entry the artist is now (it may have been merged meanwhile).
    Stored(OriginArtistId),
    /// The image's license isn't one [`is_allowed_commons_license`] accepts. Holds the license.
    LicenseNotAllowed(Option<String>),
    /// Commons has no such file.
    NoImage,
    /// The artist got an avatar while the image was being fetched; it's kept.
    AlreadySet,
    /// The artist was deleted meanwhile.
    ArtistGone,
}

/// Makes the Commons file `filename` (a Wikidata P18 value) the artist's avatar, when its license allows it:
/// fetches a thumbnail, scales it to WebP, uploads it, and sets it unless the artist has an avatar by then.
/// Holds no lock while it fetches.
pub async fn store_commons_avatar(
    pool: &PgPool,
    file_host: &dyn FileHost,
    commons: &WikimediaCommonsClient,
    artist_id: OriginArtistId,
    filename: &str,
) -> anyhow::Result<AvatarOutcome> {
    let Some(info) = commons.fetch_image_info(filename).await? else {
        return Ok(AvatarOutcome::NoImage);
    };
    if !is_allowed_commons_license(info.license_short_name.as_deref(), info.usage_terms.as_deref()) {
        return Ok(AvatarOutcome::LicenseNotAllowed(info.license_short_name.or(info.usage_terms)));
    }
    let raw_bytes = commons.download_image(&info.url).await?;
    let webp = tokio::task::spawn_blocking(move || {
        scale_down_to_webp(256, 256, raw_bytes, ResizeType::Fit, 88.0)
    })
    .await??;
    let sha1 = openssl::sha::sha1(&webp);
    let key = format!("images/origin_artist/{}.webp", hex::encode(sha1));
    let upload_res = file_host.upload(webp.into(), &key).await?;
    let license = info.license_short_name.or(info.usage_terms);
    let attribution = match (info.artist, info.credit) {
        (Some(a), Some(c)) if a != c => Some(format!("{a} ({c}) via Wikimedia Commons")),
        (Some(a), _) => Some(format!("{a} via Wikimedia Commons")),
        (None, Some(c)) => Some(format!("{c} via Wikimedia Commons")),
        (None, None) => Some("Wikimedia Commons".to_string()),
    };
    // The download took a while: look the artist up again, and keep an avatar set meanwhile.
    let mut tx = pool.begin().await?;
    let Some(artist) = lock_current_artist(&mut tx, artist_id).await? else {
        return Ok(AvatarOutcome::ArtistGone);
    };
    if artist.avatar_url.is_some() {
        return Ok(AvatarOutcome::AlreadySet);
    }
    OriginArtistDao::update_avatar(
        &mut *tx,
        artist.id,
        Some(&upload_res.public_url),
        license.as_deref(),
        attribution.as_deref(),
        Utc::now(),
    )
    .await?;
    tx.commit().await?;
    Ok(AvatarOutcome::Stored(artist.id))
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
