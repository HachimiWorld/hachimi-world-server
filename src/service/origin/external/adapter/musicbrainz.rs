use super::{
    parse_release_year, ExternalArtistBundle, ExternalFetchError, ExternalFetchOutcome, ExternalImportBundle, ExternalWorkChoice, ExternalName,
    ExternalOriginProvider, ExternalSearchRawItem, ExternalArtistSearchRawItem,
};
use crate::service::origin::external::client::crosslink::{
    extract_artist_external_ids_from_urls, extract_work_external_ids_from_urls,
};
use crate::service::origin::external::client::musicbrainz::{
    extract_wikidata_qid, MbAlias, MbArtist, MbArtistRef, MbArtistSearchItem, MbRecording, MbRelation, MbWork,
    MusicBrainzClient,
};
use async_trait::async_trait;
use itertools::Itertools;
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

/// The work's artists: its composers and lyricists, then the performers of the picked recording when that
/// recording is an original performance. A cover's performers are never attributed to the work.
fn canonical_artist_refs(work: &MbWork, rec: Option<&MbRecording>, is_cover_recording: bool) -> Vec<MbArtistRef> {
    let mut refs = extract_canonical_work_creators(work);
    if !is_cover_recording && let Some(rec) = rec {
        for credit in &rec.artist_credit {
            if !refs.iter().any(|a| a.id == credit.artist.id) {
                refs.push(credit.artist.clone());
            }
        }
    }
    refs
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

/// An artist's bundle: its MusicBrainz ID, and the aliases, linked IDs and Wikidata QID of its `detail` when
/// that could be fetched.
fn mb_artist_bundle(canonical_name: String, mbid: &str, detail: Option<MbArtist>) -> ExternalArtistBundle {
    let mut external_ids = vec![("mb_artist".to_string(), mbid.to_string())];
    let (names, wikidata_qid) = match detail {
        Some(detail) => {
            let (url_ext, mut qid) = extract_artist_external_ids_from_urls(url_strs_from_relations(&detail.relations));
            if qid.is_none() {
                qid = extract_wikidata_qid(&detail.relations);
            }
            for pair in url_ext {
                if !external_ids.contains(&pair) {
                    external_ids.push(pair);
                }
            }
            if let Some(ref q) = qid {
                let pair = ("wikidata".to_string(), q.clone());
                if !external_ids.contains(&pair) {
                    external_ids.push(pair);
                }
            }
            (detail.aliases.into_iter().map(mb_alias_name).collect(), qid)
        }
        None => (vec![], None),
    };
    ExternalArtistBundle {
        canonical_name,
        default_locale: None,
        names,
        external_ids,
        wikidata_qid,
    }
}

impl MusicBrainzProvider {
    async fn enrich_artists(&self, artist_refs: Vec<MbArtistRef>) -> Vec<ExternalArtistBundle> {
        let mut seen = HashSet::new();
        let mut artists = Vec::new();
        for aref in artist_refs {
            if !seen.insert(aref.id.clone()) {
                continue;
            }
            let detail = match self.client.get_artist(&aref.id).await {
                Ok(detail) => detail,
                Err(e) => {
                    warn!("Failed to fetch MusicBrainz artist {}: {e:?}", aref.id);
                    None
                }
            };
            artists.push(mb_artist_bundle(aref.name, &aref.id, detail));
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

        let artists = self
            .enrich_artists(canonical_artist_refs(&work, rec_opt.as_ref(), is_cover_recording))
            .await;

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
        let items = fold_same_recordings(recordings, limit);

        if let Ok(json) = serde_json::to_string(&items) {
            let _ = redis.set_ex::<_, _>(&cache_key, json, 24 * 3600).await;
        }
        Ok(items)
    }

    async fn fetch_import_bundle(&self, external_id: &str) -> Result<ExternalFetchOutcome, ExternalFetchError> {
        let trimmed = external_id.trim();
        if let Some(work_mbid) = trimmed.strip_prefix("work:") {
            let work = self
                .client
                .get_work(work_mbid)
                .await
                .map_err(ExternalFetchError::Other)?
                .ok_or_else(|| ExternalFetchError::NotFound(format!("MusicBrainz work {work_mbid} not found")))?;
            return Ok(ExternalFetchOutcome::Bundle(self.build_bundle_from_work(work, None, false).await));
        }

        let rec_mbid = trimmed.strip_prefix("recording:").unwrap_or(trimmed);
        let rec = self
            .client
            .get_recording(rec_mbid)
            .await
            .map_err(ExternalFetchError::Other)?
            .ok_or_else(|| ExternalFetchError::NotFound(format!("MusicBrainz recording {rec_mbid} not found")))?;

        // Works in relation order, deduplicated; a work is a cover only if every relation to it says so.
        let mut work_rels: Vec<(&MbWork, bool)> = Vec::new();
        for rel in &rec.relations {
            if let Some(ref w) = rel.work {
                let rel_is_cover = is_cover_relation(rel);
                match work_rels.iter_mut().find(|(existing, _)| existing.id == w.id) {
                    Some((_, existing_cover)) => *existing_cover &= rel_is_cover,
                    None => work_rels.push((w, rel_is_cover)),
                }
            }
        }

        // A medley (or a recording MusicBrainz linked to several works) is not ours to split: the user picks.
        // `work-level-rels` on the recording lookup brings each work's composers and lyricists along.
        if work_rels.len() > 1 {
            let choices = work_rels
                .into_iter()
                .map(|(w, _)| ExternalWorkChoice {
                    external_id: format!("work:{}", w.id),
                    title: w.title.clone(),
                    artist_names: extract_canonical_work_creators(w).into_iter().map(|a| a.name).collect(),
                    disambiguation: w.disambiguation.clone().filter(|d| !d.trim().is_empty()),
                    candidate_external_ids: vec![("mb_work".to_string(), w.id.clone())],
                })
                .collect();
            return Ok(ExternalFetchOutcome::ChooseWorks(choices));
        }

        if let Some((w_id, is_cover)) = work_rels.first().map(|(w, c)| (w.id.clone(), *c)) {
            let work = self
                .client
                .get_work(&w_id)
                .await
                .map_err(ExternalFetchError::Other)?
                .ok_or_else(|| {
                    ExternalFetchError::NotFound(format!("MusicBrainz work {w_id} not found"))
                })?;
            return Ok(ExternalFetchOutcome::Bundle(self.build_bundle_from_work(work, Some(rec), is_cover).await));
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

        Ok(ExternalFetchOutcome::Bundle(ExternalImportBundle {
            canonical_title: rec.title,
            default_locale: None,
            release_year: parse_release_year(rec.first_release_date.as_deref()),
            reference_url: None,
            names: Vec::new(),
            external_ids,
            artists,
        }))
    }

    async fn search_artists(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalArtistSearchRawItem>> {
        let Some(lucene) = build_artist_query(query) else {
            return Ok(vec![]);
        };
        let artists = self.client.search_artists(&lucene, limit).await?;
        Ok(artists.into_iter().map(artist_search_item).collect())
    }

    async fn fetch_artist_bundle(&self, external_id: &str) -> Result<ExternalArtistBundle, ExternalFetchError> {
        let mbid = external_id.trim();
        if mbid.is_empty() {
            return Err(ExternalFetchError::InvalidInput("Empty MusicBrainz artist id".to_string()));
        }
        let detail = self
            .client
            .get_artist(mbid)
            .await
            .map_err(ExternalFetchError::Other)?
            .ok_or_else(|| ExternalFetchError::NotFound(format!("MusicBrainz artist {mbid} not found")))?;
        let (name, id) = (detail.name.clone(), detail.id.clone());
        Ok(mb_artist_bundle(name, &id, Some(detail)))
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

/// Turns free text into an artist query where every word has to appear in the name, an alias or the
/// sort name, and an exact name ranks first.
fn build_artist_query(input: &str) -> Option<String> {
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
        .map(|t| format!("+(artist:{t} OR alias:{t} OR sortname:{t})"))
        .collect::<Vec<_>>()
        .join(" ");
    let phrase = input.split_whitespace().collect::<Vec<_>>().join(" ").replace('\\', "\\\\").replace('"', "\\\"");
    Some(format!("{required} artist:\"{phrase}\"^4"))
}

fn artist_search_item(artist: MbArtistSearchItem) -> ExternalArtistSearchRawItem {
    ExternalArtistSearchRawItem {
        provider: "musicbrainz".to_string(),
        candidate_external_ids: vec![("mb_artist".to_string(), artist.id.clone())],
        external_id: artist.id,
        name: artist.name,
        disambiguation: artist.disambiguation.filter(|d| !d.trim().is_empty()),
        artist_type: artist.artist_type,
        country: artist.country,
    }
}

/// Folds recordings of the same title by the same credit into one item, in search order.
/// The kept one is a plain recording if there is one (no "live" or "DJ-mix" note), then the
/// earliest released; the folded ones still count when looking for a local match.
fn fold_same_recordings(recordings: Vec<MbRecording>, limit: usize) -> Vec<ExternalSearchRawItem> {
    let mut groups: Vec<Vec<MbRecording>> = Vec::new();
    let mut group_of: HashMap<String, usize> = HashMap::new();
    for rec in recordings {
        let key = format!(
            "{}\u{1f}{}",
            rec.title.trim().to_lowercase(),
            credit_names(&rec).join("\u{1f}").to_lowercase()
        );
        let at = *group_of.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[at].push(rec);
    }
    groups.into_iter().take(limit).filter_map(search_item_for_group).collect()
}

fn search_item_for_group(group: Vec<MbRecording>) -> Option<ExternalSearchRawItem> {
    let candidate_external_ids = group.iter().flat_map(recording_external_ids).unique().collect();
    let kept = group.into_iter().min_by_key(|r| {
        let date = r.first_release_date.clone().filter(|d| !d.trim().is_empty());
        (note_of(r).is_some(), date.is_none(), date)
    })?;
    Some(ExternalSearchRawItem {
        provider: "musicbrainz".to_string(),
        artist_names: credit_names(&kept),
        release_year: parse_release_year(kept.first_release_date.as_deref()),
        reference_url: None,
        candidate_external_ids,
        disambiguation: note_of(&kept),
        external_id: kept.id,
        title: kept.title,
    })
}

fn credit_names(rec: &MbRecording) -> Vec<String> {
    rec.artist_credit
        .iter()
        .map(|ac| ac.name.clone().unwrap_or_else(|| ac.artist.name.clone()))
        .collect()
}

fn recording_external_ids(rec: &MbRecording) -> Vec<(String, String)> {
    std::iter::once(("mb_recording".to_string(), rec.id.clone()))
        .chain(rec.isrcs.iter().map(|isrc| ("isrc".to_string(), isrc.clone())))
        .collect()
}

/// The recording's note telling it apart from same-named ones, such as "live".
fn note_of(rec: &MbRecording) -> Option<String> {
    rec.disambiguation.clone().filter(|d| !d.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(id: &str, title: &str, artist: &str, date: Option<&str>, note: Option<&str>) -> MbRecording {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": title,
            "first-release-date": date,
            "artist-credit": [{"name": artist, "artist": {"id": "art", "name": artist}}],
            "disambiguation": note,
        }))
        .unwrap()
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
                recording("a", "Routine", "Alan Walker", Some("2016-12-20"), None),
                recording("b", "Other", "Someone", None, None),
                recording("c", "Routine", "Alan Walker", Some("2006-04-21"), Some("live")),
                recording("d", "routine", "Alan Walker", Some("2016-11-30"), None),
            ],
            10,
        );
        assert_eq!(folded.len(), 2);
        assert_eq!(folded[0].external_id, "d");
        let ids: Vec<&str> = folded[0].candidate_external_ids.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(ids, ["a", "c", "d"]);
        assert_eq!(folded[1].external_id, "b");
    }

    fn work_by(creators: &[(&str, &str, &str)]) -> MbWork {
        let relations: Vec<_> = creators
            .iter()
            .map(|(role, id, name)| serde_json::json!({"type": role, "artist": {"id": id, "name": name}}))
            .collect();
        serde_json::from_value(serde_json::json!({"id": "w", "title": "華爛漫 -Flowers-", "relations": relations}))
            .unwrap()
    }

    fn artist_ids(refs: Vec<MbArtistRef>) -> Vec<String> {
        refs.into_iter().map(|a| a.id).collect()
    }

    #[test]
    fn original_performer_follows_the_work_creators() {
        let work = work_by(&[("composer", "jun", "jun"), ("lyricist", "jun", "jun")]);
        let rec = recording("r", "華爛漫 -Flowers-", "TЁЯRA", Some("2007-01-25"), None);
        assert_eq!(artist_ids(canonical_artist_refs(&work, Some(&rec), false)), ["jun", "art"]);
    }

    #[test]
    fn cover_performer_is_never_attributed() {
        let work = work_by(&[("composer", "luo", "羅大佑")]);
        let rec = recording("r", "野百合也有春天", "孟庭葦", Some("2005"), None);
        assert_eq!(artist_ids(canonical_artist_refs(&work, Some(&rec), true)), ["luo"]);
        assert!(canonical_artist_refs(&work_by(&[]), Some(&rec), true).is_empty());
    }

    #[test]
    fn performer_who_is_also_a_creator_is_listed_once() {
        let work = work_by(&[("composer", "art", "Alan Walker")]);
        let rec = recording("r", "Routine", "Alan Walker", None, None);
        assert_eq!(artist_ids(canonical_artist_refs(&work, Some(&rec), false)), ["art"]);
        assert_eq!(artist_ids(canonical_artist_refs(&work_by(&[]), Some(&rec), false)), ["art"]);
    }
}

