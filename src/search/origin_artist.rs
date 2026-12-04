use crate::db::origin::{OriginArtistDao, OriginArtistId, STATUS_MERGED};
use crate::search::song::SearchResultHitsInfo;
use crate::search::SearchClient;
use itertools::Itertools;
use meilisearch_sdk::client::SwapIndexes;
use meilisearch_sdk::errors::{Error, ErrorCode};
use meilisearch_sdk::indexes::Index;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use tracing::{error, info, info_span, Instrument};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginArtistDocument {
    pub id: OriginArtistId,
    pub canonical_name: String,
    pub names: Vec<String>,
    pub status: i16,
    pub song_count: i64,
    pub create_time: i64,
}

#[derive(Debug, Clone)]
pub struct OriginArtistSearchQuery {
    pub q: String,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginArtistSearchResult {
    pub hits: Vec<OriginArtistDocument>,
    pub query: String,
    pub processing_time_ms: u64,
    pub hits_info: SearchResultHitsInfo,
}

pub async fn add_or_replace_documents(
    client: &SearchClient,
    pool: &PgPool,
    artist_ids: &[OriginArtistId],
) -> anyhow::Result<()> {
    if artist_ids.is_empty() {
        return Ok(());
    }
    let docs = get_documents_batch(pool, artist_ids).await?;
    let active_ids: HashSet<OriginArtistId> = docs.iter().map(|d| d.id).collect();
    let inactive_ids: Vec<OriginArtistId> = artist_ids
        .iter()
        .copied()
        .filter(|id| !active_ids.contains(id))
        .collect();

    if !docs.is_empty() {
        client
            .index("origin_artists")
            .add_or_replace(&docs, Some("id"))
            .await?;
    }
    if !inactive_ids.is_empty() {
        delete_documents(client, &inactive_ids).await?;
    }
    Ok(())
}

pub async fn delete_documents(
    client: &SearchClient,
    artist_ids: &[OriginArtistId],
) -> Result<(), Error> {
    if artist_ids.is_empty() {
        return Ok(());
    }
    client
        .index("origin_artists")
        .delete_documents(artist_ids)
        .await?;
    Ok(())
}

pub async fn search_origin_artists(
    client: &SearchClient,
    query: &OriginArtistSearchQuery,
) -> Result<OriginArtistSearchResult, Error> {
    let index = client.index("origin_artists");
    let mut req = index.search();
    req.with_query(&query.q)
        .with_limit(query.limit.unwrap_or(20))
        .with_offset(query.offset.unwrap_or(0));
    if let Some(ref filter) = query.filter {
        req.with_filter(filter);
    }
    let res = req.execute::<OriginArtistDocument>().await?;
    Ok(OriginArtistSearchResult {
        hits: res.hits.into_iter().map(|h| h.result).collect(),
        query: query.q.clone(),
        processing_time_ms: res.processing_time_ms as u64,
        hits_info: SearchResultHitsInfo {
            total_hits: res.total_hits,
            limit: res.limit.unwrap_or(20),
            offset: res.offset.unwrap_or(0),
        },
    })
}

pub async fn setup_search_index(
    client: &SearchClient,
    pg_pool: &PgPool,
    fill: bool,
) -> Result<(), Error> {
    let exists = match client
        .client()
        .get_index(client.index_name("origin_artists"))
        .await
    {
        Ok(_) => true,
        Err(Error::Meilisearch(err)) if err.error_code == ErrorCode::IndexNotFound => false,
        Err(err) => return Err(err),
    };

    if !exists {
        info!("Setting up origin_artists index");
        setup_search_index_with_name(client, &client.index_name("origin_artists")).await?;
        if fill {
            tokio::spawn({
                let client = client.clone();
                let pool = pg_pool.clone();
                async move {
                    if let Err(err) = fully_index_origin_artists(&client, &pool).await {
                        error!("Failed to index origin_artists: {:?}", err);
                    }
                }
                .instrument(info_span!("full_index_origin_artists"))
            });
        }
    }
    Ok(())
}

async fn setup_search_index_with_name(
    client: &SearchClient,
    index_name: &str,
) -> Result<Index, Error> {
    let index = client.client().index(index_name);
    index
        .set_searchable_attributes(["canonical_name", "names"])
        .await?;
    index.set_filterable_attributes(["status", "song_count"]).await?;
    index
        .set_sortable_attributes(["song_count", "create_time"])
        .await?;
    // Verified entries first among equally relevant hits, then the ones with more songs.
    index
        .set_ranking_rules([
            "words",
            "typo",
            "proximity",
            "attribute",
            "sort",
            "exactness",
            "status:desc",
            "song_count:desc",
        ])
        .await?;
    Ok(index)
}

pub async fn fully_index_origin_artists(
    client: &SearchClient,
    pool: &PgPool,
) -> anyhow::Result<()> {
    let time = chrono::Utc::now();
    let new_index_name = client.index_name(&format!("origin_artists_{}", time.format("%Y%m%d%H%M%S")));
    let artists = OriginArtistDao::list_active(pool).await?;
    let new_index = setup_search_index_with_name(client, &new_index_name).await?;

    for chunk in artists.chunks(1024) {
        let ids: Vec<_> = chunk.iter().map(|a| a.id).collect();
        let docs = get_documents_batch(pool, &ids).await?;
        if !docs.is_empty() {
            new_index
                .add_documents(&docs, Some("id"))
                .await?
                .wait_for_completion(client.client(), None, None)
                .await?;
        }
    }

    client
        .client()
        .swap_indexes([&SwapIndexes {
            indexes: (client.index_name("origin_artists"), new_index_name),
            rename: None,
        }])
        .await?
        .wait_for_completion(client.client(), None, None)
        .await?;
    new_index.delete().await?;
    Ok(())
}

pub async fn get_documents_batch(
    pool: &PgPool,
    artist_ids: &[OriginArtistId],
) -> anyhow::Result<Vec<OriginArtistDocument>> {
    if artist_ids.is_empty() {
        return Ok(vec![]);
    }
    let artists: HashMap<OriginArtistId, _> = OriginArtistDao::list_by_ids(pool, artist_ids)
        .await?
        .into_iter()
        .filter(|a| a.status != STATUS_MERGED)
        .map(|a| (a.id, a))
        .collect();
    if artists.is_empty() {
        return Ok(vec![]);
    }

    let active_ids: Vec<OriginArtistId> = artists.keys().copied().collect();
    let names_map = OriginArtistDao::list_names_by_artist_ids(pool, &active_ids)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.artist_id);

    let mut docs = Vec::with_capacity(artists.len());
    for artist_id in artist_ids {
        let Some(artist) = artists.get(artist_id) else {
            continue;
        };
        let names: Vec<String> = names_map
            .get(artist_id)
            .into_iter()
            .flatten()
            .map(|n| n.name.clone())
            .chain(std::iter::once(artist.canonical_name.clone()))
            .unique()
            .collect();
        docs.push(OriginArtistDocument {
            id: artist.id,
            canonical_name: artist.canonical_name.clone(),
            names,
            status: artist.status,
            song_count: artist.song_count,
            create_time: artist.create_time.timestamp(),
        });
    }
    Ok(docs)
}
