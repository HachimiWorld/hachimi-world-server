use crate::db::origin::{
    OriginArtistDao, OriginArtistId, OriginWorkDao, OriginWorkId, STATUS_MERGED,
};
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
pub struct OriginWorkDocument {
    pub id: OriginWorkId,
    pub canonical_title: String,
    pub names: Vec<String>,
    pub artist_ids: Vec<OriginArtistId>,
    pub artist_names: Vec<String>,
    pub status: i16,
    pub song_count: i64,
    pub create_time: i64,
}

#[derive(Debug, Clone)]
pub struct OriginWorkSearchQuery {
    pub q: String,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub filter: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginWorkSearchResult {
    pub hits: Vec<OriginWorkDocument>,
    pub query: String,
    pub processing_time_ms: u64,
    pub hits_info: SearchResultHitsInfo,
}

pub async fn add_or_replace_documents(
    client: &SearchClient,
    pool: &PgPool,
    work_ids: &[OriginWorkId],
) -> anyhow::Result<()> {
    if work_ids.is_empty() {
        return Ok(());
    }
    let docs = get_documents_batch(pool, work_ids).await?;
    let active_ids: HashSet<OriginWorkId> = docs.iter().map(|d| d.id).collect();
    let inactive_ids: Vec<OriginWorkId> = work_ids
        .iter()
        .copied()
        .filter(|id| !active_ids.contains(id))
        .collect();

    if !docs.is_empty() {
        client
            .index("origin_works")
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
    work_ids: &[OriginWorkId],
) -> Result<(), Error> {
    if work_ids.is_empty() {
        return Ok(());
    }
    client
        .index("origin_works")
        .delete_documents(work_ids)
        .await?;
    Ok(())
}

pub async fn search_origin_works(
    client: &SearchClient,
    query: &OriginWorkSearchQuery,
) -> Result<OriginWorkSearchResult, Error> {
    let index = client.index("origin_works");
    let mut req = index.search();
    req.with_query(&query.q)
        .with_limit(query.limit.unwrap_or(20))
        .with_offset(query.offset.unwrap_or(0));
    if let Some(ref filter) = query.filter {
        req.with_filter(filter);
    }
    let res = req.execute::<OriginWorkDocument>().await?;
    Ok(OriginWorkSearchResult {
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
        .get_index(client.index_name("origin_works"))
        .await
    {
        Ok(_) => true,
        Err(Error::Meilisearch(err)) if err.error_code == ErrorCode::IndexNotFound => false,
        Err(err) => return Err(err),
    };

    if !exists {
        info!("Setting up origin_works index");
        setup_search_index_with_name(client, &client.index_name("origin_works")).await?;
        if fill {
            tokio::spawn({
                let client = client.clone();
                let pool = pg_pool.clone();
                async move {
                    if let Err(err) = fully_index_origin_works(&client, &pool).await {
                        error!("Failed to index origin_works: {:?}", err);
                    }
                }
                .instrument(info_span!("full_index_origin_works"))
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
        .set_searchable_attributes(["canonical_title", "names", "artist_names"])
        .await?;
    index
        .set_filterable_attributes(["status", "song_count", "artist_ids"])
        .await?;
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

pub async fn fully_index_origin_works(
    client: &SearchClient,
    pool: &PgPool,
) -> anyhow::Result<()> {
    let time = chrono::Utc::now();
    let new_index_name = client.index_name(&format!("origin_works_{}", time.format("%Y%m%d%H%M%S")));
    let works = OriginWorkDao::list_active(pool).await?;
    let new_index = setup_search_index_with_name(client, &new_index_name).await?;

    for chunk in works.chunks(1024) {
        let ids: Vec<_> = chunk.iter().map(|w| w.id).collect();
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
            indexes: (client.index_name("origin_works"), new_index_name),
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
    work_ids: &[OriginWorkId],
) -> anyhow::Result<Vec<OriginWorkDocument>> {
    if work_ids.is_empty() {
        return Ok(vec![]);
    }
    let works: HashMap<OriginWorkId, _> = OriginWorkDao::list_by_ids(pool, work_ids)
        .await?
        .into_iter()
        .filter(|w| w.status != STATUS_MERGED)
        .map(|w| (w.id, w))
        .collect();
    if works.is_empty() {
        return Ok(vec![]);
    }

    let active_ids: Vec<OriginWorkId> = works.keys().copied().collect();
    let work_names_map = OriginWorkDao::list_names_by_work_ids(pool, &active_ids)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.work_id);
    let work_artists_map = OriginWorkDao::list_artists_by_work_ids(pool, &active_ids)
        .await?
        .into_iter()
        .into_group_map_by(|a| a.work_id);

    let all_artist_ids: Vec<OriginArtistId> = work_artists_map
        .values()
        .flatten()
        .map(|a| a.artist_id)
        .unique()
        .collect();

    let artists_map: HashMap<OriginArtistId, _> = OriginArtistDao::list_by_ids(pool, &all_artist_ids)
        .await?
        .into_iter()
        .filter(|a| a.status != STATUS_MERGED)
        .map(|a| (a.id, a))
        .collect();
    let artist_names_map = OriginArtistDao::list_names_by_artist_ids(pool, &all_artist_ids)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.artist_id);

    let mut docs = Vec::with_capacity(works.len());
    for work_id in work_ids {
        let Some(work) = works.get(work_id) else {
            continue;
        };

        let names: Vec<String> = work_names_map
            .get(work_id)
            .into_iter()
            .flatten()
            .map(|n| n.name.clone())
            .chain(std::iter::once(work.canonical_title.clone()))
            .unique()
            .collect();

        let links = work_artists_map.get(work_id).map(Vec::as_slice).unwrap_or(&[]);
        let artist_ids: Vec<OriginArtistId> = links
            .iter()
            .filter_map(|l| artists_map.get(&l.artist_id).map(|a| a.id))
            .unique()
            .collect();
        let mut artist_names = Vec::new();
        for aid in &artist_ids {
            if let Some(artist) = artists_map.get(aid) {
                artist_names.push(artist.canonical_name.clone());
                if let Some(anames) = artist_names_map.get(aid) {
                    for n in anames {
                        artist_names.push(n.name.clone());
                    }
                }
            }
        }
        let artist_names = artist_names.into_iter().unique().collect();

        docs.push(OriginWorkDocument {
            id: work.id,
            canonical_title: work.canonical_title.clone(),
            names,
            artist_ids,
            artist_names,
            status: work.status,
            song_count: work.song_count,
            create_time: work.create_time.timestamp(),
        });
    }
    Ok(docs)
}
