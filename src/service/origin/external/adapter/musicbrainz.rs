use super::{
    parse_release_year, ExternalArtistBundle, ExternalFetchError, ExternalImportBundle, ExternalName,
    ExternalOriginProvider, ExternalSearchRawItem,
};
use crate::service::origin::external::client::crosslink::{
    extract_artist_external_ids_from_urls, extract_work_external_ids_from_urls,
};
use crate::service::origin::external::client::musicbrainz::{
    extract_wikidata_qid, MbAlias, MbArtistRef, MbRecording, MbRelation, MbWork,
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

fn mb_alias_name(alias: MbAlias) -> ExternalName {
    ExternalName {
        locale: normalize_mb_locale(alias.locale),
        name: alias.name,
        is_primary: alias.primary.unwrap_or(false),
    }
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
                    let aliases = detail.aliases.into_iter().map(mb_alias_name).collect();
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

        let mut names: Vec<ExternalName> = work.aliases.iter().cloned().map(mb_alias_name).collect();
        if let Some(ref rec) = rec_opt
            && rec.title != work.title
        {
            names.push(ExternalName {
                locale: None,
                name: rec.title.clone(),
                is_primary: false,
            });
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
        let Some(lucene) = build_recording_query(query) else {
            return Ok(vec![]);
        };
        let normalized = query.trim().to_lowercase();
        let cache_key = format!("origin:ext:mb:search:v4:{normalized}:{limit}");
        let mut redis = self.redis.clone();
        if let Ok(Some(cached)) = redis.get(&cache_key).await
            && let Ok(items) = serde_json::from_str::<Vec<ExternalSearchRawItem>>(&cached)
        {
            return Ok(items);
        }

        // The same song comes back once per release it is on, so ask for more and fold them.
        let recordings = self.client.search_recordings(&lucene, (limit * 3).min(60)).await?;
        let dated: Vec<(Option<String>, ExternalSearchRawItem)> = recordings
            .into_iter()
            .map(|rec| {
                let artist_names: Vec<String> = rec
                    .artist_credit
                    .iter()
                    .map(|ac| ac.name.clone().unwrap_or_else(|| ac.artist.name.clone()))
                    .collect();
                let mut candidate_external_ids = vec![("mb_recording".to_string(), rec.id.clone())];
                for isrc in &rec.isrcs {
                    candidate_external_ids.push(("isrc".to_string(), isrc.clone()));
                }
                (
                    rec.first_release_date.clone(),
                    ExternalSearchRawItem {
                        provider: "musicbrainz".to_string(),
                        external_id: rec.id,
                        title: rec.title,
                        artist_names,
                        release_year: parse_release_year(rec.first_release_date.as_deref()),
                        reference_url: None,
                        candidate_external_ids,
                        disambiguation: rec.disambiguation.filter(|d| !d.trim().is_empty()),
                    },
                )
            })
            .collect();
        let items = fold_same_recordings(dated, limit);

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

/// Lucene characters that `query` would otherwise read as syntax.
const LUCENE_SPECIAL: &[char] = &[
    '+', '-', '&', '|', '!', '(', ')', '{', '}', '[', ']', '^', '"', '~', '*', '?', ':', '\\', '/',
];

fn escape_lucene(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for c in term.chars() {
        if LUCENE_SPECIAL.contains(&c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Turns free text such as "Routine Alan Walker" into a recording query where every word
/// has to appear in the title or the artist credit, and an exact title ranks first.
///
/// Without fields MusicBrainz searches the title alone and joins words with OR, so the
/// artist part of the input pulled in every recording whose title had "Alan" or "Walker".
fn build_recording_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split_whitespace()
        .filter(|t| t.chars().any(char::is_alphanumeric))
        .take(12)
        .map(escape_lucene)
        .collect();
    if terms.is_empty() {
        return None;
    }
    let required = terms
        .iter()
        .map(|t| format!("+(recording:{t} OR artist:{t})"))
        .collect::<Vec<_>>()
        .join(" ");
    let phrase = input.split_whitespace().collect::<Vec<_>>().join(" ").replace('\\', "\\\\").replace('"', "\\\"");
    Some(format!("{required} recording:\"{phrase}\"^4"))
}

/// Folds recordings of the same title by the same credit into one item, in search order.
/// The kept one is a plain recording if there is one (no "live" or "DJ-mix" note), then the
/// earliest released; the folded ones still count when looking for a local match.
fn fold_same_recordings(
    items: Vec<(Option<String>, ExternalSearchRawItem)>,
    limit: usize,
) -> Vec<ExternalSearchRawItem> {
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, (Option<String>, ExternalSearchRawItem)> = HashMap::new();
    for (date, item) in items {
        let key = format!(
            "{}\u{1f}{}",
            item.title.trim().to_lowercase(),
            item.artist_names.join("\u{1f}").to_lowercase()
        );
        match groups.get_mut(&key) {
            None => {
                order.push(key.clone());
                groups.insert(key, (date, item));
            }
            Some((kept_date, kept)) => {
                let rank = |d: &Option<String>, i: &ExternalSearchRawItem| {
                    (i.disambiguation.is_some(), d.is_none(), d.clone())
                };
                let mut ids = std::mem::take(&mut kept.candidate_external_ids);
                if rank(&date, &item) < rank(kept_date, kept) {
                    let mut folded = item;
                    ids.extend(std::mem::take(&mut folded.candidate_external_ids));
                    *kept = folded;
                    *kept_date = date;
                } else {
                    ids.extend(item.candidate_external_ids);
                }
                let mut seen = HashSet::new();
                ids.retain(|pair| seen.insert(pair.clone()));
                kept.candidate_external_ids = ids;
            }
        }
    }
    order
        .into_iter()
        .take(limit)
        .filter_map(|key| groups.remove(&key).map(|(_, item)| item))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, title: &str, artist: &str, note: Option<&str>) -> ExternalSearchRawItem {
        ExternalSearchRawItem {
            provider: "musicbrainz".to_string(),
            external_id: id.to_string(),
            title: title.to_string(),
            artist_names: vec![artist.to_string()],
            release_year: None,
            reference_url: None,
            candidate_external_ids: vec![("mb_recording".to_string(), id.to_string())],
            disambiguation: note.map(str::to_string),
        }
    }

    #[test]
    fn query_requires_each_word_in_title_or_artist() {
        assert_eq!(
            build_recording_query("Routine  Alan Walker").unwrap(),
            "+(recording:Routine OR artist:Routine) +(recording:Alan OR artist:Alan) \
             +(recording:Walker OR artist:Walker) recording:\"Routine Alan Walker\"^4"
        );
    }

    #[test]
    fn query_escapes_syntax_and_drops_bare_punctuation() {
        assert_eq!(
            build_recording_query("Deco*27 - \"妄想税\"").unwrap(),
            "+(recording:Deco\\*27 OR artist:Deco\\*27) +(recording:\\\"妄想税\\\" OR artist:\\\"妄想税\\\") \
             recording:\"Deco*27 - \\\"妄想税\\\"\"^4"
        );
        assert!(build_recording_query(" - & ").is_none());
    }

    #[test]
    fn fold_keeps_plain_earliest_recording_and_all_ids() {
        let folded = fold_same_recordings(
            vec![
                (Some("2016-12-20".into()), item("a", "Routine", "Alan Walker", None)),
                (None, item("b", "Other", "Someone", None)),
                (Some("2006-04-21".into()), item("c", "Routine", "Alan Walker", Some("live"))),
                (Some("2016-11-30".into()), item("d", "routine", "Alan Walker", None)),
            ],
            10,
        );
        assert_eq!(folded.len(), 2);
        assert_eq!(folded[0].external_id, "d");
        let ids: Vec<&str> = folded[0].candidate_external_ids.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(ids, ["a", "c", "d"]);
        assert_eq!(folded[1].external_id, "b");
    }
}

