//! The works a song cites: binding them on approval, verifying picked works, and recounting.

use crate::db::origin::{
    OriginArtistDao, OriginArtistId, OriginWorkDao, OriginWorkId, SongOriginQueryDao, CREATED_VIA_BACKFILL,
    CREATED_VIA_LEGACY_FALLBACK, STATUS_UNVERIFIED, STATUS_VERIFIED,
};
use crate::db::song::{ISongDao, SongDao, SongId, SongOriginInfo};
use super::ORIGIN_MERGE_LOCK_KEY;
use super::derived::recount_works_and_artists;
use super::free_text::resolve_or_create_legacy_origins_tx;
use super::query::resolve_canonical_work_id_conn;
use chrono::Utc;
use itertools::Itertools;
use sqlx::PgTransaction;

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

/// Works and artists whose derived `song_count` changed, for refreshing the search index.
#[derive(Debug, Default)]
pub struct AffectedOrigins {
    pub work_ids: Vec<OriginWorkId>,
    pub artist_ids: Vec<OriginArtistId>,
}

/// Writes a song's origins as review approved them: binds them to canonical works (a legacy client's free
/// text is matched or creates unverified entries), verifies the works the uploader picked, and recounts the
/// works the song cites now or cited before.
pub async fn apply_approved_song_origins_tx(
    tx: &mut PgTransaction<'_>,
    song_id: SongId,
    origins: &mut Vec<SongOriginInfo>,
) -> anyhow::Result<AffectedOrigins> {
    let previous_work_ids: Vec<OriginWorkId> = SongDao::list_origin_info_by_song_id(&mut **tx, song_id)
        .await?
        .into_iter()
        .filter_map(|o| o.origin_work_id)
        .collect();
    canonicalize_song_origin_infos_tx(tx, origins).await?;
    // Bound before the fallback runs, so these are the works the uploader chose as entries.
    let picked_work_ids: Vec<OriginWorkId> = origins.iter().filter_map(|o| o.origin_work_id).collect();
    resolve_or_create_legacy_origins_tx(tx, origins).await?;
    canonicalize_song_origin_infos_tx(tx, origins).await?;
    SongDao::update_song_origin_info(tx, song_id, origins).await?;

    verify_picked_works_tx(tx, &picked_work_ids).await?;
    let cited: Vec<OriginWorkId> = origins
        .iter()
        .filter_map(|o| o.origin_work_id)
        .chain(previous_work_ids)
        .collect();
    recount_cited_works_tx(tx, &cited).await
}

/// Verifies the unverified works among `work_ids`, and their unverified artists, unless they came from
/// free text (legacy fallback, backfill): those only a contributor verifies (see [`approval_may_verify`]).
async fn verify_picked_works_tx(tx: &mut PgTransaction<'_>, work_ids: &[OriginWorkId]) -> anyhow::Result<()> {
    let candidates: Vec<OriginWorkId> = work_ids.iter().copied().unique().collect();
    let verify_ids: Vec<OriginWorkId> = OriginWorkDao::list_by_ids(&mut **tx, &candidates)
        .await?
        .into_iter()
        .filter(|w| approval_may_verify(w.created_via.as_deref()))
        .map(|w| w.id)
        .collect();
    if verify_ids.is_empty() {
        return Ok(());
    }
    let now = Utc::now();
    OriginWorkDao::update_status_batch(&mut **tx, &verify_ids, STATUS_UNVERIFIED, STATUS_VERIFIED, now).await?;
    let artist_candidates: Vec<OriginArtistId> = OriginWorkDao::list_artists_by_work_ids(&mut **tx, &verify_ids)
        .await?
        .into_iter()
        .map(|l| l.artist_id)
        .unique()
        .collect();
    let verify_artist_ids: Vec<OriginArtistId> = OriginArtistDao::list_by_ids(&mut **tx, &artist_candidates)
        .await?
        .into_iter()
        .filter(|a| approval_may_verify(a.created_via.as_deref()))
        .map(|a| a.id)
        .collect();
    OriginArtistDao::update_status_batch(&mut **tx, &verify_artist_ids, STATUS_UNVERIFIED, STATUS_VERIFIED, now)
        .await?;
    Ok(())
}

/// Recounts `song_count` of the works songs cite (or cited) and of their artists, after a song's origins or
/// visibility changed.
pub async fn recount_cited_works_tx(
    tx: &mut PgTransaction<'_>,
    work_ids: &[OriginWorkId],
) -> anyhow::Result<AffectedOrigins> {
    let work_ids: Vec<OriginWorkId> = work_ids.iter().copied().unique().collect();
    if work_ids.is_empty() {
        return Ok(AffectedOrigins::default());
    }
    let artist_ids: Vec<OriginArtistId> = OriginWorkDao::list_artists_by_work_ids(&mut **tx, &work_ids)
        .await?
        .into_iter()
        .map(|l| l.artist_id)
        .unique()
        .collect();
    recount_works_and_artists(tx, &work_ids, &artist_ids, Utc::now()).await?;
    Ok(AffectedOrigins { work_ids, artist_ids })
}
