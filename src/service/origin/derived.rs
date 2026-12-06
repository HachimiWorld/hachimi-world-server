//! Upkeep of derived data: `song_count` and the search documents of entries and the songs citing them.

use crate::search;
use crate::db::origin::{OriginArtistDao, OriginArtistId, OriginWorkDao, OriginWorkId, SongOriginQueryDao};
use crate::db::song::{ISongDao, SongId};
use crate::web::state::AppState;
use chrono::Utc;
use itertools::Itertools;
use redis::AsyncTypedCommands;
use sqlx::PgTransaction;
use tracing::warn;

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

pub(super) async fn refresh_affected_songs(state: &AppState, song_ids: &[SongId]) {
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
