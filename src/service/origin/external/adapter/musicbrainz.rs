use super::{
    ExternalArtistBundle, ExternalFetchError, ExternalImportBundle, ExternalOriginProvider,
    ExternalSearchRawItem,
};
use crate::service::origin::external::client::crosslink::{
    extract_artist_external_ids_from_urls, extract_work_external_ids_from_urls,
};
use crate::service::origin::external::client::musicbrainz::{
    extract_wikidata_qid, parse_release_year, MbArtistRef, MbRecording, MbRelation, MbWork,
    MusicBrainzClient,
};
use async_trait::async_trait;
use redis::aio::ConnectionManager;
use redis::AsyncTypedCommands;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::warn;

pub struct MusicBrainzProvider {
    client: Arc<MusicBrainzClient>,
    redis: ConnectionManager,
}

impl MusicBrainzProvider {
    pub fn new(client: Arc<MusicBrainzClient>, redis: ConnectionManager) -> Self {
        Self { client, redis }
    }
}

fn normalize_mb_locale(locale: Option<String>) -> Option<String> {
    locale
        .map(|l| l.trim().replace('_', "-"))
        .filter(|l| !l.is_empty())
}

fn url_strs_from_relations(relations: &[MbRelation]) -> Vec<&str> {
    relations
        .iter()
        .filter_map(|r| r.url.as_ref().map(|u| u.resource.as_str()))
        .collect()
}

fn is_cover_relation(rel: &MbRelation) -> bool {
    rel.attributes.iter().any(|a| a.eq_ignore_ascii_case("cover"))
}

fn extract_canonical_work_creators(work: &MbWork) -> Vec<MbArtistRef> {
    let mut composers = Vec::new();
    let mut lyricists = Vec::new();
    let mut seen = HashSet::new();

    for rel in &work.relations {
        let Some(ref artist) = rel.artist else {
            continue;
        };
        let role = rel.rel_type.as_deref().unwrap_or("");
        if role.eq_ignore_ascii_case("composer") || role.eq_ignore_ascii_case("writer") {
            if seen.insert(artist.id.clone()) {
                composers.push(artist.clone());
            }
        } else if role.eq_ignore_ascii_case("lyricist") && seen.insert(artist.id.clone()) {
            lyricists.push(artist.clone());
        }
    }

    composers.extend(lyricists);
    composers
}

fn extract_work_earliest_non_cover_year(work: &MbWork) -> Option<i16> {
    work.relations
        .iter()
        .filter_map(|rel| {
            let rec = rel.recording.as_ref()?;
            if is_cover_relation(rel) {
                return None;
            }
            parse_release_year(rec.first_release_date.as_deref())
                .or_else(|| parse_release_year(rel.begin.as_deref()))
        })
        .min()
}

impl MusicBrainzProvider {
    async fn enrich_artists(&self, artist_refs: Vec<MbArtistRef>) -> Vec<ExternalArtistBundle> {
        let mut seen = HashSet::new();
        let mut artists = Vec::new();
        for aref in artist_refs {
            if !seen.insert(aref.id.clone()) {
                continue;
            }
            let mut ext_seen = HashSet::new();
            let mut artist_ext = Vec::new();
            ext_seen.insert(("mb_artist".to_string(), aref.id.clone()));
            artist_ext.push(("mb_artist".to_string(), aref.id.clone()));

            let (artist_names, wikidata_qid) = match self.client.get_artist(&aref.id).await {
                Ok(Some(detail)) => {
                    let urls = url_strs_from_relations(&detail.relations);
                    let (url_ext, mut qid) = extract_artist_external_ids_from_urls(urls);
                    if qid.is_none() {
                        qid = extract_wikidata_qid(&detail.relations);
                    }
                    for pair in url_ext {
                        if ext_seen.insert(pair.clone()) {
                            artist_ext.push(pair);
                        }
                    }
                    if let Some(ref q) = qid {
                        let pair = ("wikidata".to_string(), q.clone());
                        if ext_seen.insert(pair.clone()) {
                            artist_ext.push(pair);
                        }
                    }
                    let aliases = detail
                        .aliases
                        .into_iter()
                        .map(|a| (normalize_mb_locale(a.locale), a.name, a.primary.unwrap_or(false)))
                        .collect();
                    (aliases, qid)
                }
                Ok(None) => (vec![], None),
                Err(e) => {
                    warn!("Failed to fetch MusicBrainz artist {}: {e:?}", aref.id);
                    (vec![], None)
                }
            };
            artists.push(ExternalArtistBundle {
                canonical_name: aref.name,
                default_locale: None,
                names: artist_names,
                external_ids: artist_ext,
                wikidata_qid,
            });
        }
        artists
    }

    async fn build_bundle_from_work(
        &self,
        work: MbWork,
        rec_opt: Option<MbRecording>,
        is_cover_recording: bool,
    ) -> ExternalImportBundle {
        let mut ext_seen = HashSet::new();
        let mut external_ids = Vec::new();
        let mut push_ext = |provider: String, id: String| {
            let pair = (provider, id);
            if ext_seen.insert(pair.clone()) {
                external_ids.push(pair);
            }
        };

        push_ext("mb_work".to_string(), work.id.clone());
        for iswc in &work.iswcs {
            push_ext("iswc".to_string(), iswc.clone());
        }
        for pair in extract_work_external_ids_from_urls(url_strs_from_relations(&work.relations)) {
            push_ext(pair.0, pair.1);
        }
        if let Some(qid) = extract_wikidata_qid(&work.relations) {
            push_ext("wikidata".to_string(), qid);
        }

        // Recording-level links of the work's non-cover recordings: this is where MusicBrainz usually keeps
        // the VocaDB / niconico / bilibili links, which let a later VocaDB import find this work. Cover
        // recordings are skipped: their links point at the cover's own VocaDB entry or upload.
        let original_recording_ids: HashSet<&str> = work
            .relations
            .iter()
            .filter(|rel| !is_cover_relation(rel))
            .filter_map(|rel| rel.recording.as_ref().map(|r| r.id.as_str()))
            .collect();
        if !original_recording_ids.is_empty() {
            match self.client.browse_recordings_by_work(&work.id).await {
                Ok(recordings) => {
                    for rec in recordings.iter().filter(|r| original_recording_ids.contains(r.id.as_str())) {
                        push_ext("mb_recording".to_string(), rec.id.clone());
                        for pair in extract_work_external_ids_from_urls(url_strs_from_relations(&rec.relations)) {
                            push_ext(pair.0, pair.1);
                        }
                    }
                }
                Err(e) => warn!("Failed to browse MusicBrainz recordings of work {}: {e:?}", work.id),
            }
        }

        if let Some(ref rec) = rec_opt {
            push_ext("mb_recording".to_string(), rec.id.clone());
            for isrc in &rec.isrcs {
                push_ext("isrc".to_string(), isrc.clone());
            }
            for pair in extract_work_external_ids_from_urls(url_strs_from_relations(&rec.relations)) {
                push_ext(pair.0, pair.1);
            }
        }

        let mut names: Vec<(Option<String>, String, bool)> = work
            .aliases
            .iter()
            .cloned()
            .map(|a| (normalize_mb_locale(a.locale), a.name, a.primary.unwrap_or(false)))
            .collect();
        if let Some(ref rec) = rec_opt
            && rec.title != work.title
        {
            names.push((None, rec.title.clone(), false));
        }

        // Canonical artists: Work creators take strict precedence; never attribute a cover performer to the Work.
        let canonical_creators = extract_canonical_work_creators(&work);
        let artist_refs = if !canonical_creators.is_empty() {
            canonical_creators
        } else if !is_cover_recording {
            rec_opt
                .as_ref()
                .map(|r| r.artist_credit.iter().map(|c| c.artist.clone()).collect())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let artists = self.enrich_artists(artist_refs).await;

        // Canonical release_year: earliest non-cover performance on the Work; fallback to rec only if not a cover.
        let release_year = extract_work_earliest_non_cover_year(&work).or_else(|| {
            if !is_cover_recording {
                rec_opt.as_ref().and_then(|r| parse_release_year(r.first_release_date.as_deref()))
            } else {
                None
            }
        });

        let reference_url = external_ids
            .iter()
            .find_map(|(p, id)| match p.as_str() {
                "niconico_smid" => Some(format!("https://www.nicovideo.jp/watch/{id}")),
                "vocadb_song" => Some(format!("https://vocadb.net/S/{id}")),
                _ => None,
            });

        ExternalImportBundle {
            canonical_title: work.title,
            default_locale: work.language,
            release_year,
            reference_url,
            names,
            external_ids,
            artists,
        }
    }
}

#[async_trait]
impl ExternalOriginProvider for MusicBrainzProvider {
    fn provider_id(&self) -> &'static str {
        "musicbrainz"
    }

    async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalSearchRawItem>> {
        let normalized = query.trim().to_lowercase();
        let cache_key = format!("origin:ext:mb:search:v3:{normalized}:{limit}");
        let mut redis = self.redis.clone();
        if let Ok(Some(cached)) = redis.get(&cache_key).await
            && let Ok(items) = serde_json::from_str::<Vec<ExternalSearchRawItem>>(&cached)
        {
            return Ok(items);
        }

        let recordings = self.client.search_recordings(query, limit).await?;
        let mut items = Vec::with_capacity(recordings.len());
        for rec in recordings {
            let artist_names: Vec<String> = rec
                .artist_credit
                .iter()
                .map(|ac| ac.name.clone().unwrap_or_else(|| ac.artist.name.clone()))
                .collect();

            let mut candidate_external_ids = vec![("mb_recording".to_string(), rec.id.clone())];
            for isrc in &rec.isrcs {
                candidate_external_ids.push(("isrc".to_string(), isrc.clone()));
            }
            items.push(ExternalSearchRawItem {
                provider: "musicbrainz".to_string(),
                external_id: rec.id,
                title: rec.title,
                artist_names,
                release_year: parse_release_year(rec.first_release_date.as_deref()),
                reference_url: None,
                candidate_external_ids,
            });
        }

        if let Ok(json) = serde_json::to_string(&items) {
            let _ = redis.set_ex::<_, _>(&cache_key, json, 24 * 3600).await;
        }
        Ok(items)
    }

    async fn fetch_import_bundle(&self, external_id: &str) -> Result<ExternalImportBundle, ExternalFetchError> {
        let trimmed = external_id.trim();
        if let Some(work_mbid) = trimmed.strip_prefix("work:") {
            let work = self
                .client
                .get_work(work_mbid)
                .await
                .map_err(ExternalFetchError::Other)?
                .ok_or_else(|| ExternalFetchError::NotFound(format!("MusicBrainz work {work_mbid} not found")))?;
            return Ok(self.build_bundle_from_work(work, None, false).await);
        }

        let rec_mbid = trimmed.strip_prefix("recording:").unwrap_or(trimmed);
        let rec = self
            .client
            .get_recording(rec_mbid)
            .await
            .map_err(ExternalFetchError::Other)?
            .ok_or_else(|| ExternalFetchError::NotFound(format!("MusicBrainz recording {rec_mbid} not found")))?;

        let mut work_rels: HashMap<String, (&MbWork, bool)> = HashMap::new();
        for rel in &rec.relations {
            if let Some(ref w) = rel.work {
                let rel_is_cover = is_cover_relation(rel);
                work_rels
                    .entry(w.id.clone())
                    .and_modify(|(_, existing_cover)| *existing_cover &= rel_is_cover)
                    .or_insert((w, rel_is_cover));
            }
        }

        if work_rels.len() > 1 {
            let candidates: Vec<String> = work_rels
                .into_iter()
                .map(|(id, (w, _))| format!("work:{id} ({})", w.title))
                .collect();
            return Err(ExternalFetchError::MultipleWorks(format!(
                "MusicBrainz recording {rec_mbid} references multiple works; import one explicitly: {}",
                candidates.join(", ")
            )));
        }

        if let Some((w_id, (_, is_cover))) = work_rels.into_iter().next() {
            let work = self
                .client
                .get_work(&w_id)
                .await
                .map_err(ExternalFetchError::Other)?
                .ok_or_else(|| {
                    ExternalFetchError::NotFound(format!("MusicBrainz work {w_id} not found"))
                })?;
            return Ok(self.build_bundle_from_work(work, Some(rec), is_cover).await);
        }

        // Recording has no associated Work entity: build standalone recording bundle
        let mut ext_seen = HashSet::new();
        let mut external_ids = Vec::new();
        let mut push_ext = |provider: String, id: String| {
            let pair = (provider, id);
            if ext_seen.insert(pair.clone()) {
                external_ids.push(pair);
            }
        };
        push_ext("mb_recording".to_string(), rec.id.clone());
        for isrc in &rec.isrcs {
            push_ext("isrc".to_string(), isrc.clone());
        }
        for pair in extract_work_external_ids_from_urls(url_strs_from_relations(&rec.relations)) {
            push_ext(pair.0, pair.1);
        }

        let artist_refs: Vec<MbArtistRef> = rec.artist_credit.iter().map(|c| c.artist.clone()).collect();
        let artists = self.enrich_artists(artist_refs).await;

        Ok(ExternalImportBundle {
            canonical_title: rec.title,
            default_locale: None,
            release_year: parse_release_year(rec.first_release_date.as_deref()),
            reference_url: None,
            names: Vec::new(),
            external_ids,
            artists,
        })
    }
}
