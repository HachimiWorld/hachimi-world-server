use super::{
    parse_release_year, ExternalArtistBundle, ExternalFetchError, ExternalFetchOutcome, ExternalImportBundle, ExternalName,
    ExternalOriginProvider, ExternalSearchRawItem, ExternalArtistSearchRawItem,
};
use crate::service::origin::external::client::crosslink::{
    extract_artist_external_ids_from_urls, extract_work_external_ids_from_urls,
};
use crate::service::origin::external::client::vocadb::{
    extract_pv_metadata, VocaDbArtist, VocaDbClient, VocaDbName, VocaDbSongArtist,
};
use async_trait::async_trait;
use redis::aio::ConnectionManager;
use redis::AsyncTypedCommands;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::warn;

pub struct VocaDbProvider {
    client: Arc<VocaDbClient>,
    redis: ConnectionManager,
}

impl VocaDbProvider {
    pub fn new(client: Arc<VocaDbClient>, redis: ConnectionManager) -> Self {
        Self { client, redis }
    }
}

fn split_vocadb_flags(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

pub fn should_keep_vocadb_artist(song_type: Option<&str>, sa: &VocaDbSongArtist) -> bool {
    if sa.is_support.unwrap_or(false) {
        return false;
    }

    let roles = split_vocadb_flags(sa.roles.as_deref());
    let categories = split_vocadb_flags(sa.categories.as_deref());
    let is_original = matches!(
        song_type.map(str::trim).unwrap_or(""),
        "" | "Original" | "Unspecified"
    );

    if !is_original {
        return roles.iter().any(|r| matches!(r.as_str(), "composer" | "lyricist"));
    }

    if roles
        .iter()
        .any(|r| matches!(r.as_str(), "composer" | "lyricist" | "arranger" | "vocalist"))
    {
        return true;
    }

    let has_only_default_roles = roles.is_empty() || roles.iter().all(|r| r == "default");
    if has_only_default_roles {
        return categories
            .iter()
            .any(|c| matches!(c.as_str(), "producer" | "vocalist" | "band" | "circle"));
    }

    false
}

fn sanitize_https_url(url: Option<String>) -> Option<String> {
    url.map(|u| u.trim().to_string())
        .filter(|u| u.starts_with("https://") && u.chars().count() <= 500)
}

fn map_vocadb_names(names: Vec<VocaDbName>) -> Vec<ExternalName> {
    names
        .into_iter()
        .map(|n| {
            let (locale, is_primary) = match n.language.as_str() {
                "Japanese" => (Some("ja".to_string()), true),
                "English" => (Some("en".to_string()), true),
                "Chinese" => (Some("zh-CN".to_string()), true),
                "Romaji" | "Unspecified" => (None, false),
                _ => (None, false),
            };
            ExternalName {
                locale,
                name: n.value,
                is_primary,
            }
        })
        .collect()
}

/// An artist's bundle: its VocaDB ID, and the names, linked IDs and Wikidata QID of its `detail` when that
/// could be fetched. Without it the artist is named `fallback_name`.
fn vocadb_artist_bundle(id: i64, fallback_name: &str, detail: Option<VocaDbArtist>) -> ExternalArtistBundle {
    let mut external_ids = vec![("vocadb_artist".to_string(), id.to_string())];
    let (canonical_name, names, wikidata_qid) = match detail {
        Some(detail) => {
            let (url_ext, qid) = extract_artist_external_ids_from_urls(detail.web_links.iter().map(|w| w.url.as_str()));
            for pair in url_ext {
                if !external_ids.contains(&pair) {
                    external_ids.push(pair);
                }
            }
            (detail.default_name.unwrap_or(detail.name), map_vocadb_names(detail.names), qid)
        }
        None => (fallback_name.to_string(), vec![], None),
    };
    ExternalArtistBundle {
        canonical_name,
        default_locale: None,
        names,
        external_ids,
        wikidata_qid,
    }
}

#[async_trait]
impl ExternalOriginProvider for VocaDbProvider {
    fn provider_id(&self) -> &'static str {
        "vocadb"
    }

    async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalSearchRawItem>> {
        let normalized = query.trim().to_lowercase();
        let cache_key = format!("origin:ext:vocadb:search:{normalized}:{limit}");
        let mut redis = self.redis.clone();
        if let Ok(Some(cached)) = redis.get(&cache_key).await
            && let Ok(items) = serde_json::from_str::<Vec<ExternalSearchRawItem>>(&cached)
        {
            return Ok(items);
        }

        let songs = self.client.search_songs(query, limit).await?;
        let items: Vec<ExternalSearchRawItem> = songs
            .into_iter()
            .map(|song| {
                let (reference_url, mut candidate_external_ids) = extract_pv_metadata(&song.pvs);
                candidate_external_ids.insert(0, ("vocadb_song".to_string(), song.id.to_string()));
                let crosslinks = extract_work_external_ids_from_urls(
                    song.web_links.iter().map(|w| w.url.as_str()),
                );
                for pair in crosslinks {
                    if !candidate_external_ids.contains(&pair) {
                        candidate_external_ids.push(pair);
                    }
                }
                let artist_names = if let Some(ref s) = song.artist_string && !s.is_empty() {
                    vec![s.clone()]
                } else {
                    song.artists
                        .iter()
                        .filter(|a| should_keep_vocadb_artist(song.song_type.as_deref(), a))
                        .map(|a| a.name.clone())
                        .collect()
                };
                ExternalSearchRawItem {
                    provider: "vocadb".to_string(),
                    external_id: song.id.to_string(),
                    title: song.default_name.unwrap_or(song.name),
                    artist_names,
                    release_year: parse_release_year(song.publish_date.as_deref()),
                    reference_url: sanitize_https_url(reference_url),
                    candidate_external_ids,
                    disambiguation: None,
                }
            })
            .collect();

        if let Ok(json) = serde_json::to_string(&items) {
            let _ = redis.set_ex::<_, _>(&cache_key, json, 24 * 3600).await;
        }
        Ok(items)
    }

    async fn fetch_import_bundle(&self, external_id: &str) -> Result<ExternalFetchOutcome, ExternalFetchError> {
        let song_id: i64 = external_id
            .trim()
            .parse()
            .map_err(|_| ExternalFetchError::InvalidInput(format!("Invalid VocaDB song id: {external_id}")))?;
        let song = self
            .client
            .get_song(song_id)
            .await
            .map_err(ExternalFetchError::Other)?
            .ok_or_else(|| ExternalFetchError::NotFound(format!("VocaDB song {song_id} not found")))?;

        let (reference_url, mut external_ids) = extract_pv_metadata(&song.pvs);
        external_ids.insert(0, ("vocadb_song".to_string(), song.id.to_string()));
        for pair in extract_work_external_ids_from_urls(song.web_links.iter().map(|w| w.url.as_str())) {
            if !external_ids.contains(&pair) {
                external_ids.push(pair);
            }
        }

        let canonical_title = song.default_name.unwrap_or(song.name);
        let names = map_vocadb_names(song.names);

        let mut seen_artist_ids = HashSet::new();
        let mut artists = Vec::new();
        for sa in &song.artists {
            if !should_keep_vocadb_artist(song.song_type.as_deref(), sa) {
                continue;
            }
            if let Some(ref aref) = sa.artist {
                if !seen_artist_ids.insert(aref.id) {
                    continue;
                }
                let detail = match self.client.get_artist(aref.id).await {
                    Ok(detail) => detail,
                    Err(e) => {
                        warn!("Failed to fetch VocaDB artist {}: {e:?}", aref.id);
                        None
                    }
                };
                artists.push(vocadb_artist_bundle(aref.id, &aref.name, detail));
            }
        }

        Ok(ExternalFetchOutcome::Bundle(ExternalImportBundle {
            canonical_title,
            default_locale: None,
            release_year: parse_release_year(song.publish_date.as_deref()),
            reference_url: sanitize_https_url(reference_url),
            names,
            external_ids,
            artists,
        }))
    }

    async fn search_artists(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalArtistSearchRawItem>> {
        if query.trim().is_empty() {
            return Ok(vec![]);
        }
        let artists = self.client.search_artists(query.trim(), limit).await?;
        Ok(artists
            .into_iter()
            .map(|a| ExternalArtistSearchRawItem {
                provider: "vocadb".to_string(),
                external_id: a.id.to_string(),
                candidate_external_ids: vec![("vocadb_artist".to_string(), a.id.to_string())],
                name: a.default_name.unwrap_or(a.name),
                disambiguation: a.additional_names.filter(|n| !n.trim().is_empty()),
                artist_type: a.artist_type,
                country: None,
            })
            .collect())
    }

    async fn fetch_artist_bundle(&self, external_id: &str) -> Result<ExternalArtistBundle, ExternalFetchError> {
        let artist_id: i64 = external_id
            .trim()
            .parse()
            .map_err(|_| ExternalFetchError::InvalidInput(format!("Invalid VocaDB artist id: {external_id}")))?;
        let detail = self
            .client
            .get_artist(artist_id)
            .await
            .map_err(ExternalFetchError::Other)?
            .ok_or_else(|| ExternalFetchError::NotFound(format!("VocaDB artist {artist_id} not found")))?;
        let fallback = detail.name.clone();
        Ok(vocadb_artist_bundle(artist_id, &fallback, Some(detail)))
    }
}

#[cfg(test)]
mod tests {
    use super::should_keep_vocadb_artist;
    use crate::service::origin::external::client::vocadb::VocaDbSongArtist;

    fn mk_artist(categories: Option<&str>, roles: Option<&str>, is_support: Option<bool>) -> VocaDbSongArtist {
        VocaDbSongArtist {
            categories: categories.map(str::to_string),
            roles: roles.map(str::to_string),
            is_support,
            name: "Test".to_string(),
            artist: None,
        }
    }

    #[test]
    fn vocadb_original_keeps_creators_and_vocalists_only() {
        assert!(should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Producer"), Some("Default"), None)));
        assert!(should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Vocalist"), Some("Default"), None)));
        assert!(should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Other"), Some("Composer, Lyricist"), None)));
        assert!(!should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Illustrator"), Some("Default"), None)));
        assert!(!should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Animator"), Some("Default"), None)));
        assert!(!should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Other"), Some("Mixer, Mastering"), None)));
        assert!(!should_keep_vocadb_artist(Some("Original"), &mk_artist(Some("Producer"), Some("Default"), Some(true))));
    }

    #[test]
    fn vocadb_cover_only_keeps_composer_or_lyricist() {
        assert!(should_keep_vocadb_artist(Some("Cover"), &mk_artist(Some("Producer"), Some("Composer"), None)));
        assert!(!should_keep_vocadb_artist(Some("Cover"), &mk_artist(Some("Vocalist"), Some("Default"), None)));
        assert!(!should_keep_vocadb_artist(Some("Cover"), &mk_artist(Some("Producer"), Some("Arranger"), None)));
        assert!(!should_keep_vocadb_artist(Some("Cover"), &mk_artist(Some("Illustrator"), Some("Default"), None)));
    }
}
