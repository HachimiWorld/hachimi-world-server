//! The works a song cites: binding them on approval and recounting.

use crate::db::origin::{OriginArtistId, OriginWorkDao, OriginWorkId, SongOriginQueryDao};
use crate::db::song::{ISongDao, SongDao, SongId, SongOriginInfo};
use super::ORIGIN_MERGE_LOCK_KEY;
use super::derived::recount_works_and_artists;
use super::free_text::resolve_or_create_free_text_origins_tx;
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

/// Works and artists whose derived `song_count` changed, for refreshing the search index.
#[derive(Debug, Default)]
pub struct AffectedOrigins {
    pub work_ids: Vec<OriginWorkId>,
    pub artist_ids: Vec<OriginArtistId>,
}

/// Writes a song's origins as review approved them: binds them to canonical works (a legacy client's free
/// text is matched or creates unverified entries) and recounts the works the song cites now or cited before.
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
    resolve_or_create_free_text_origins_tx(tx, origins).await?;
    canonicalize_song_origin_infos_tx(tx, origins).await?;
    SongDao::update_song_origin_info(tx, song_id, origins).await?;

    let cited: Vec<OriginWorkId> = origins
        .iter()
        .filter_map(|o| o.origin_work_id)
        .chain(previous_work_ids)
        .collect();
    recount_cited_works_tx(tx, &cited).await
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
