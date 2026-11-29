use crate::db::origin::{OriginArtistDao, OriginArtistId, OriginWorkDao, OriginWorkId, STATUS_MERGED};
use crate::db::song::{ISongDao, SongDao, SongId};
use crate::db::CrudDao;
use crate::db::user::UserId;
use itertools::Itertools;
use crate::search::SearchClient;
use meilisearch_sdk::client::SwapIndexes;
use meilisearch_sdk::errors::{Error, ErrorCode};
use meilisearch_sdk::indexes::Index;
use metrics::counter;
use serde::{Deserialize, Serialize};
use sqlx::{query, PgPool};
use std::collections::HashMap;
use tracing::{error, info, info_span, warn, Instrument};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SongDocument {
    pub id: SongId,
    pub display_id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub cover_url: String,
    pub artist: String,
    // pub lyrics: String, -- No, lyrics should not be store because the hachimi lyrics are too much similar
    pub duration_seconds: i32,
    pub uploader_uid: UserId,
    pub creation_type: i32,
    pub play_count: i64,
    pub like_count: i64,
    pub tags: Vec<String>,
    pub origins: Vec<String>,
    pub origin_artists: Vec<String>,
    #[serde(default)]
    pub origin_work_ids: Vec<OriginWorkId>,
    #[serde(default)]
    pub origin_artist_ids: Vec<OriginArtistId>,
    pub crew: Vec<String>,
    pub release_time: i64,
}

pub async fn add_or_replace_document(
    client: &SearchClient,
    pool: &PgPool,
    song_ids: &[SongId]
) -> anyhow::Result<()> {
    let documents = get_documents_batch(pool, song_ids).await?;
    client.index("songs")
        .add_or_replace(&documents, Some("id"))
        .await?;
    Ok(())
}

pub async fn delete_song_document(
    client: &SearchClient,
    song_ids: &[SongId],
) -> Result<(), meilisearch_sdk::errors::Error> {
    client.index("songs")
        .delete_documents(song_ids)
        .await?;
    Ok(())
}


#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub q: String,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub filter: Option<String>,
    pub sort_method: Option<SearchSortMethod>
}

#[derive(Debug, Clone)]
pub enum SearchSortMethod {
    ReleaseTimeDesc,
    ReleaseTimeAsc,
    PlayCountDesc,
    PlayCountAsc,
}

impl SearchSortMethod {
    fn to_meilisearch_sort(&self) -> &'static str {
        match self {
            SearchSortMethod::ReleaseTimeDesc => "release_time:desc",
            SearchSortMethod::ReleaseTimeAsc => "release_time:asc",
            SearchSortMethod::PlayCountDesc => "play_count:desc",
            SearchSortMethod::PlayCountAsc => "play_count:asc",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    pub hits: Vec<SongDocument>,
    pub query: String,
    pub processing_time_ms: u64,
    pub hits_info: SearchResultHitsInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResultHitsInfo {
    pub total_hits: Option<usize>,
    pub limit: usize,
    pub offset: usize,
}

pub async fn search_songs(
    client: &SearchClient,
    query: &SearchQuery,
) -> Result<SearchResult, meilisearch_sdk::errors::Error> {
    let index = client.index("songs");
    let mut search_request = index.search();
    search_request
        .with_query(&query.q)
        .with_limit(query.limit.unwrap_or(20))
        .with_offset(query.offset.unwrap_or(0));

    let mut sort = vec![];
    if let Some(ref s) = query.sort_method {
        sort.push(s.to_meilisearch_sort())
    }

    search_request.with_sort(&sort);

    if let Some(ref filter) = query.filter {
        search_request.with_filter(filter);
    }

    let search_results = search_request.execute::<SongDocument>().await?;

    Ok(SearchResult {
        hits: search_results.hits.into_iter().map(|x| x.result).collect(),
        query: query.q.clone(),
        processing_time_ms: search_results.processing_time_ms as u64,
        hits_info: SearchResultHitsInfo {
            total_hits: search_results.total_hits,
            limit: search_results.limit.unwrap_or(20),
            offset: search_results.offset.unwrap_or(0),
        },
    })
}

/// Creates the index if it is missing. With `fill`, also fills it from the database in the background.
pub async fn setup_search_index(client: &SearchClient, pg_pool: &PgPool, fill: bool) -> Result<(), meilisearch_sdk::errors::Error> {
    let exists = match client.client().get_index(client.index_name("songs")).await {
        Ok(_) => { true }
        Err(Error::Meilisearch(err)) => {
            if err.error_code == ErrorCode::IndexNotFound {
                false
            } else {
                Err(err)?
            }
        }
        Err(err) => Err(err)?
    };

    if !exists {
        info!("Setting up songs index");
        setup_search_index_with_name(client, &client.index_name("songs")).await?;

        // Startup indexing
        if fill {
            tokio::spawn({
                let client = client.clone();
                let pool = pg_pool.clone();
                async move {
                    match fully_index_songs(&client, &pool).await {
                        Ok(_) => {}
                        Err(err) => {
                            error!("Failed to index songs: {:?}", err);
                        }
                    };
                }.instrument(info_span!("full_index_songs"))
            });
        }
    } else {
        setup_search_index_with_name(client, &client.index_name("songs")).await?;
    }

    Ok(())
}

async fn setup_search_index_with_name(client: &SearchClient, index_name: &str) -> Result<Index, meilisearch_sdk::errors::Error> {
    let index = client.client().index(index_name);

    // Set searchable attributes
    index.set_searchable_attributes([
        "title",
        "subtitle",
        "artist",
        "origins",
        "origin_artists",
        "tags",
        "crew",
    ]).await?;

    // Set filterable attributes
    index.set_filterable_attributes([
        "tags",
        "creation_type",
        "uploader_uid",
        "release_time",
        "origin_work_ids",
        "origin_artist_ids",
    ]).await?;

    // Set sortable attributes
    index.set_sortable_attributes([
        "play_count",
        "like_count",
        "release_time"
    ]).await?;

    Ok(index)
}

// Schedule to execute fully indexing task
async fn fully_index_songs(
    client: &SearchClient,
    pool: &PgPool,
) -> anyhow::Result<()> {
    counter!("full_index_song_count").increment(1);

    // 1. Take all songs from the database (it's best to get a snapshot)
    // 2. Catch-up new changes
    // 3. Indexing
    // 4. Replace it with the new index
    let time = chrono::Utc::now();
    let new_index_name = client.index_name(&format!("songs_{}", time.format("%Y%m%d%H%M%S")));

    // How much RAM is it required to do this job?
    let songs = SongDao::list(pool).await?;

    let new_index = setup_search_index_with_name(client, &new_index_name).await?;

    let chunks = songs.chunks(1024).collect::<Vec<_>>();

    for (index, chunk) in chunks.iter().enumerate() {
        info!("indexing chunk {} of {}", index, chunks.len());

        let ids: Vec<_> = chunk.iter().map(|x| x.id).collect();
        let documents = get_documents_batch(pool, &ids).await?;
        info!("sync chunk {} to MeiliSearch: {:?}", index, documents.len());
        let _ = new_index.add_documents(&documents, Some("id")).await?
            .wait_for_completion(client.client(), None, None)
            .await?;
        info!("sync chunk {index} successfully");
    }

    info!("sync all chunk successfully, swapping indexes");
    let _ = client.client().swap_indexes([&SwapIndexes {
        indexes: (client.index_name("songs"), new_index_name),
        rename: None,
    }]).await?
        .wait_for_completion(client.client(), None, None)
        .await?;
    info!("swapping indexes successfully");
    new_index.delete().await?;
    counter!("full_index_song_success_count").increment(1);

    Ok(())
}

pub async fn get_documents_batch(
    pool: &PgPool,
    song_ids: &[SongId]
) -> anyhow::Result<Vec<SongDocument>> {
    let mut documents: Vec<SongDocument> = vec![];
    // Hidden songs stay out of the index
    let songs: HashMap<SongId, _> = SongDao::list_by_ids(pool, &song_ids).await?.into_iter()
        .filter(|x| !x.is_hidden)
        .map(|x| (x.id, x))
        .collect();
    let mut crews: HashMap<SongId, _> = query!(
            r#"SELECT song_id AS "song_id!: SongId", u.username AS "internal_username?", c.uid, c.person_name external_username, c.role FROM song_production_crew c
               LEFT JOIN users u ON u.id = c.uid
               WHERE song_id = ANY($1)"#, song_ids as &[SongId])
        .fetch_all(pool).await?
        .into_iter().into_group_map_by(|x| x.song_id);

    let mut origin_infos: HashMap<SongId, _> = query!(
            // FIXME: The `AS song_id!` is a workaround for the bug of nullable inference in sqlx.
            r#"SELECT o.song_id AS "song_id!: SongId",
                s.title AS "internal_title?",
                s.artist AS "internal_artist?",
                o.origin_type,
                o.origin_song_id,
                o.origin_title,
                o.origin_artist,
                o.origin_url,
                o.origin_work_id
            FROM song_origin_info o
                 LEFT JOIN songs s ON s.id = o.origin_song_id
            WHERE o.song_id = ANY($1)"#, song_ids as &[SongId])
        .fetch_all(pool).await?
        .into_iter().into_group_map_by(|x| x.song_id);

    let origin_work_ids: Vec<OriginWorkId> = origin_infos
        .values()
        .flatten()
        .filter_map(|x| x.origin_work_id.map(OriginWorkId))
        .unique()
        .collect();
    let origin_works_map: HashMap<OriginWorkId, _> = OriginWorkDao::list_by_ids(pool, &origin_work_ids)
        .await?
        .into_iter()
        .filter(|w| w.status != STATUS_MERGED)
        .map(|w| (w.id, w))
        .collect();
    let active_work_ids: Vec<OriginWorkId> = origin_works_map.keys().copied().collect();
    let origin_work_names_map = OriginWorkDao::list_names_by_work_ids(pool, &active_work_ids)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.work_id);
    let origin_work_artists_map = OriginWorkDao::list_artists_by_work_ids(pool, &active_work_ids)
        .await?
        .into_iter()
        .into_group_map_by(|a| a.work_id);
    let origin_artist_ids_all: Vec<OriginArtistId> = origin_work_artists_map
        .values()
        .flatten()
        .map(|a| a.artist_id)
        .unique()
        .collect();
    let origin_artists_map: HashMap<OriginArtistId, _> = OriginArtistDao::list_by_ids(pool, &origin_artist_ids_all)
        .await?
        .into_iter()
        .filter(|a| a.status != STATUS_MERGED)
        .map(|a| (a.id, a))
        .collect();
    let origin_artist_names_map = OriginArtistDao::list_names_by_artist_ids(pool, &origin_artist_ids_all)
        .await?
        .into_iter()
        .into_group_map_by(|n| n.artist_id);

    let mut tags: HashMap<SongId, _> = query!(
            // FIXME: Nullability inference bug workaround for sqlx
            r#"SELECT r.song_id AS "song_id!: SongId", t.name AS "name?"
            FROM song_tag_refs r
                LEFT JOIN song_tags t ON t.id = r.tag_id
            WHERE r.song_id = ANY($1)"#, song_ids as &[SongId])
        .fetch_all(pool).await?
        .into_iter().into_group_map_by(|x| x.song_id);

    for id in song_ids {
        let song_info = if let Some(x) = songs.get(&id) {
            x
        } else {
            warn!("Song not found for id: {}", id);
            continue;
        };

        let mut origin_titles = Vec::new();
        let mut origin_artists = Vec::new();
        let mut song_origin_work_ids = Vec::new();
        let mut song_origin_artist_ids = Vec::new();

        if let Some(infos) = origin_infos.get_mut(&id) {
            for x in infos.iter_mut() {
                let mut added_title = false;
                if let Some(t) = x.internal_title.take().or(x.origin_title.take()) {
                    origin_titles.push(t);
                    added_title = true;
                }
                let mut added_artist = false;
                if let Some(a) = x.internal_artist.take().or(x.origin_artist.take()) {
                    origin_artists.push(a);
                    added_artist = true;
                }
                if let Some(work_id) = x.origin_work_id.map(OriginWorkId) {
                    if let Some(work) = origin_works_map.get(&work_id) {
                        song_origin_work_ids.push(work.id);
                        origin_titles.push(work.canonical_title.clone());
                        added_title = true;
                        if let Some(names) = origin_work_names_map.get(&work.id) {
                            for n in names {
                                origin_titles.push(n.name.clone());
                            }
                        }
                        if let Some(links) = origin_work_artists_map.get(&work.id) {
                            for link in links {
                                if let Some(artist) = origin_artists_map.get(&link.artist_id) {
                                    song_origin_artist_ids.push(artist.id);
                                    origin_artists.push(artist.canonical_name.clone());
                                    added_artist = true;
                                    if let Some(anames) = origin_artist_names_map.get(&artist.id) {
                                        for n in anames {
                                            origin_artists.push(n.name.clone());
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if !added_title {
                    origin_titles.push("Unknown".to_string());
                }
                if !added_artist {
                    origin_artists.push("Unknown".to_string());
                }
            }
        }

        let origin_titles = origin_titles.into_iter().unique().collect();
        let origin_artists = origin_artists.into_iter().unique().collect();
        let song_origin_work_ids = song_origin_work_ids.into_iter().unique().collect();
        let song_origin_artist_ids = song_origin_artist_ids.into_iter().unique().collect();

        let crew_names = crews.get_mut(&id).unwrap_or(&mut vec![])
            .into_iter()
            .map(|x| x.internal_username.take()
                .or(x.external_username.take())
                .unwrap_or("Unknown".to_string())
                .to_string()
            ).collect::<Vec<_>>();

        let tag_names = tags.get_mut(&id).unwrap_or(&mut vec![])
            .into_iter().map(|x| x.name.take().unwrap_or("Unknown".to_string()))
            .collect();

        let doc = SongDocument {
            id: *id,
            display_id: song_info.display_id.clone(),
            title: song_info.title.clone(),
            subtitle: song_info.subtitle.clone(),
            description: song_info.description.clone(),
            cover_url: song_info.cover_art_url.clone(),
            artist: song_info.artist.clone(),
            // lyrics: song_info.lyrics.clone(),
            duration_seconds: song_info.duration_seconds,
            uploader_uid: song_info.uploader_uid,
            creation_type: song_info.creation_type,
            play_count: song_info.play_count,
            like_count: song_info.like_count,
            tags: tag_names,
            origins: origin_titles, // Will be populated from origin_info if needed
            origin_artists: origin_artists,
            origin_work_ids: song_origin_work_ids,
            origin_artist_ids: song_origin_artist_ids,
            crew: crew_names,
            release_time: song_info.release_time.timestamp(),
        };
        documents.push(doc)
    }
    Ok(documents)
}