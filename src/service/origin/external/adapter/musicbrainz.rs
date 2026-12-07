use super::{
    known_site, parse_release_year, site_label, ExternalArtistBundle, ExternalCredit, ExternalEntryDetails, ExternalFact,
    ExternalFetchError, ExternalFetchOutcome, ExternalImportBundle, ExternalLink, ExternalWorkChoice, ExternalName,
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

const MB_SITE: &str = "https://musicbrainz.org";

fn mb_link(kind: &str, entity: &str, mbid: &str) -> ExternalLink {
    ExternalLink {
        kind: kind.to_string(),
        label: "MusicBrainz".to_string(),
        url: format!("{MB_SITE}/{entity}/{mbid}"),
    }
}

/// URL relation types worth showing whatever the site. Library catalogues ("other databases", "VIAF"), stores,
/// streaming services and the like are shown only when they are on a [`known_site`], such as VocaDB or Spotify.
const SHOWN_URL_RELATIONS: &[&str] = &[
    "official homepage",
    "social network",
    "video channel",
    "youtube",
    "wikidata",
    "wikipedia",
    "lyrics",
    "blog",
    "bandcamp",
    "soundcloud",
];

/// Appends the URL relations of `relations` worth showing as `web` links: see [`SHOWN_URL_RELATIONS`]. One link
/// per known site is kept, so a store's pages for each country don't crowd the list.
fn push_url_links(links: &mut Vec<ExternalLink>, relations: &[MbRelation]) {
    for rel in relations {
        let Some(url) = rel.url.as_ref().map(|u| u.resource.as_str()) else {
            continue;
        };
        let rel_type = rel.rel_type.as_deref().unwrap_or("").to_ascii_lowercase();
        let known = known_site(url);
        if known.is_none() && !SHOWN_URL_RELATIONS.contains(&rel_type.as_str()) {
            continue;
        }
        let label = site_label(url);
        let duplicate = links.iter().any(|l| l.url == url || (known.is_some() && l.kind == "web" && l.label == label));
        if !duplicate {
            links.push(ExternalLink {
                kind: "web".to_string(),
                label,
                url: url.to_string(),
            });
        }
    }
}

fn fact(key: &str, value: impl Into<String>) -> ExternalFact {
    ExternalFact {
        key: key.to_string(),
        value: value.into(),
    }
}

fn non_blank(value: Option<&String>) -> Option<String> {
    value.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// Credits in first-seen order, one per artist, with each artist's roles merged.
#[derive(Default)]
struct MbCredits(Vec<ExternalCredit>);

impl MbCredits {
    fn add(&mut self, artist: &MbArtistRef, role: String, imported: bool) {
        let key = ("mb_artist".to_string(), artist.id.clone());
        match self.0.iter_mut().find(|c| c.external_id.as_ref() == Some(&key)) {
            Some(credit) => {
                if !credit.roles.contains(&role) {
                    credit.roles.push(role);
                }
                credit.imported |= imported;
            }
            None => self.0.push(ExternalCredit {
                name: artist.name.clone(),
                roles: vec![role],
                imported,
                external_id: Some(key),
                url: Some(format!("{MB_SITE}/artist/{}", artist.id)),
            }),
        }
    }

    /// The artist relations of a work or a recording: "composer", "lyricist", "vocal (lead vocals)" and so on.
    fn add_relations(&mut self, relations: &[MbRelation], imported: &HashSet<&str>) {
        for rel in relations {
            let Some(ref artist) = rel.artist else {
                continue;
            };
            let kind = rel.rel_type.clone().unwrap_or_else(|| "related".to_string());
            let role = if rel.attributes.is_empty() {
                kind
            } else {
                format!("{kind} ({})", rel.attributes.join(", "))
            };
            self.add(artist, role, imported.contains(artist.id.as_str()));
        }
    }
}

/// Facts and links of the recording an import was reached from.
fn recording_details(rec: &MbRecording, details: &mut ExternalEntryDetails) {
    details.length_seconds = rec.length.and_then(|ms| i32::try_from(ms / 1000).ok());
    details.date = non_blank(rec.first_release_date.as_ref());
    if !rec.isrcs.is_empty() {
        details.facts.push(fact("isrc", rec.isrcs.join(", ")));
    }
}

/// An artist's bundle: its MusicBrainz ID, and the aliases, linked IDs and Wikidata QID of its `detail` when
/// that could be fetched.
fn mb_artist_bundle(canonical_name: String, mbid: &str, detail: Option<MbArtist>) -> ExternalArtistBundle {
    let mut external_ids = vec![("mb_artist".to_string(), mbid.to_string())];
    let mut details = ExternalEntryDetails {
        links: vec![mb_link("entry", "artist", mbid)],
        ..Default::default()
    };
    let (names, wikidata_qid) = match detail {
        Some(detail) => {
            push_url_links(&mut details.links, &detail.relations);
            details.disambiguation = non_blank(detail.disambiguation.as_ref());
            details.entry_type = non_blank(detail.artist_type.as_ref());
            if let Some(ref span) = detail.life_span {
                details.date = non_blank(span.begin.as_ref());
                if let Some(end) = non_blank(span.end.as_ref()) {
                    details.facts.push(fact("end_date", end));
                }
            }
            if let Some(country) = non_blank(detail.country.as_ref()) {
                details.facts.push(fact("country", country));
            }
            if let Some(ref area) = detail.area {
                details.facts.push(fact("area", area.name.clone()));
            }
            if let Some(gender) = non_blank(detail.gender.as_ref()) {
                details.facts.push(fact("gender", gender));
            }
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
        details,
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

        let artist_refs = canonical_artist_refs(&work, rec_opt.as_ref(), is_cover_recording);
        let details = work_details(&work, rec_opt.as_ref(), is_cover_recording, &artist_refs);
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
            details,
        }
    }
}

/// The details of a work import: the recording it was reached from (if any) first, then the work.
fn work_details(
    work: &MbWork,
    rec: Option<&MbRecording>,
    is_cover_recording: bool,
    imported: &[MbArtistRef],
) -> ExternalEntryDetails {
    let imported: HashSet<&str> = imported.iter().map(|a| a.id.as_str()).collect();
    let mut details = ExternalEntryDetails {
        disambiguation: non_blank(work.disambiguation.as_ref()),
        entry_type: non_blank(work.work_type.as_ref()),
        ..Default::default()
    };
    let mut credits = MbCredits::default();
    credits.add_relations(&work.relations, &imported);
    if let Some(rec) = rec {
        details.links.push(mb_link("recording", "recording", &rec.id));
        recording_details(rec, &mut details);
        let label = match non_blank(rec.disambiguation.as_ref()) {
            Some(d) => format!("{} ({d})", rec.title),
            None => rec.title.clone(),
        };
        details.facts.insert(0, fact("recording", label));
        if is_cover_recording {
            details.facts.push(fact("cover_recording", "true"));
        }
        for credit in &rec.artist_credit {
            credits.add(&credit.artist, "performer".to_string(), imported.contains(credit.artist.id.as_str()));
        }
        credits.add_relations(&rec.relations, &imported);
    }
    details.links.push(mb_link("work", "work", &work.id));
    if let Some(language) = non_blank(work.language.as_ref()) {
        details.facts.push(fact("language", language));
    }
    if !work.iswcs.is_empty() {
        details.facts.push(fact("iswc", work.iswcs.join(", ")));
    }
    push_url_links(&mut details.links, &work.relations);
    if let Some(rec) = rec {
        push_url_links(&mut details.links, &rec.relations);
    }
    details.credits = credits.0;
    details
}

#[async_trait]
impl ExternalOriginProvider for MusicBrainzProvider {
    fn provider_id(&self) -> &'static str {
        "musicbrainz"
    }

    async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalSearchRawItem>> {
        let Some(text) = recording_search_text(query) else {
            return Ok(vec![]);
        };
        let normalized = text.to_lowercase();
        let cache_key = format!("origin:ext:mb:search:v5:{normalized}:{limit}");
        let mut redis = self.redis.clone();
        if let Ok(Some(cached)) = redis.get(&cache_key).await
            && let Ok(items) = serde_json::from_str::<Vec<ExternalSearchRawItem>>(&cached)
        {
            return Ok(items);
        }

        // The same song comes back once per release it is on, so ask for more and fold them.
        let recordings = self.client.search_recordings(&text, (limit * 3).min(60)).await?;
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
        let mut details = ExternalEntryDetails {
            disambiguation: non_blank(rec.disambiguation.as_ref()),
            links: vec![mb_link("recording", "recording", &rec.id)],
            ..Default::default()
        };
        recording_details(&rec, &mut details);
        push_url_links(&mut details.links, &rec.relations);
        let imported: HashSet<&str> = artist_refs.iter().map(|a| a.id.as_str()).collect();
        let mut credits = MbCredits::default();
        for credit in &rec.artist_credit {
            credits.add(&credit.artist, "performer".to_string(), true);
        }
        credits.add_relations(&rec.relations, &imported);
        details.credits = credits.0;
        let artists = self.enrich_artists(artist_refs).await;

        Ok(ExternalFetchOutcome::Bundle(ExternalImportBundle {
            canonical_title: rec.title,
            default_locale: None,
            release_year: parse_release_year(rec.first_release_date.as_deref()),
            reference_url: None,
            names: Vec::new(),
            external_ids,
            artists,
            details,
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

/// Prepares free text such as "明日方舟 Little Wish 塞壬唱片" for the recording search, or
/// returns `None` when it has no word to search for.
///
/// The text goes to MusicBrainz in its website mode. Requiring every word in the title or
/// credit missed songs searched together with their game or label: "塞壬" is the artist's name but
/// not how the recording credits it, and "明日方舟" is on none of the song's fields.
///
/// That mode still reads a leading `+`, `-` or `!` and a bare AND / OR / NOT, so "華爛漫 -Flowers-"
/// would leave out the very song and "Love OR" fails to parse; those are escaped. Other syntax is
/// left alone: the mode copes with it, and escaping quotes or `*` worsens the ranking.
/// Words without a letter or digit are dropped.
fn recording_search_text(input: &str) -> Option<String> {
    let words: Vec<String> = input
        .split_whitespace()
        .filter(|w| w.chars().any(char::is_alphanumeric))
        .take(12)
        .map(|w| match w {
            "AND" | "OR" | "NOT" => w.to_lowercase(),
            _ if w.starts_with(['+', '-', '!']) => format!("\\{w}"),
            _ => w.to_string(),
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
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
    fn search_text_collapses_whitespace_and_drops_bare_punctuation() {
        assert_eq!(
            recording_search_text("  明日方舟  Little Wish\t塞壬唱片 ").as_deref(),
            Some("明日方舟 Little Wish 塞壬唱片")
        );
        assert!(recording_search_text(" - & ").is_none());
    }

    #[test]
    fn search_text_escapes_what_dismax_would_read_as_syntax() {
        assert_eq!(recording_search_text("華爛漫 -Flowers-").as_deref(), Some("華爛漫 \\-Flowers-"));
        assert_eq!(recording_search_text("Love OR").as_deref(), Some("Love or"));
        assert_eq!(recording_search_text("Deco*27 - \"妄想税\"").as_deref(), Some("Deco*27 \"妄想税\""));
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

