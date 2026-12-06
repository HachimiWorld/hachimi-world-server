use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

static MB_WORK_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)musicbrainz\.org/work/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})").unwrap());
static MB_RECORDING_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)musicbrainz\.org/recording/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})").unwrap());
static MB_ARTIST_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)musicbrainz\.org/artist/([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})").unwrap());
static VOCADB_SONG_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)vocadb\.net/S/(\d+)").unwrap());
static VOCADB_ARTIST_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)vocadb\.net/Ar/(\d+)").unwrap());
static WIKIDATA_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)wikidata\.org/(?:wiki|entity)/(Q\d+)").unwrap());
static NICONICO_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"nicovideo\.jp/watch/((?:sm|nm|so)\d+)").unwrap());
static BILIBILI_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"bilibili\.com/video/(BV[1-9A-HJ-NP-Za-km-z]{10})").unwrap());

/// Extracts canonical work external `(provider, external_id)` pairs from explicit upstream web links.
pub fn extract_work_external_ids_from_urls<'a>(urls: impl IntoIterator<Item = &'a str>) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |provider: &str, id: String| {
        let key = (provider.to_string(), id);
        if seen.insert(key.clone()) {
            out.push(key);
        }
    };

    for url in urls {
        if let Some(c) = MB_WORK_REGEX.captures(url) {
            push("mb_work", c[1].to_ascii_lowercase());
        }
        if let Some(c) = MB_RECORDING_REGEX.captures(url) {
            push("mb_recording", c[1].to_ascii_lowercase());
        }
        if let Some(c) = VOCADB_SONG_REGEX.captures(url) {
            push("vocadb_song", c[1].to_string());
        }
        if let Some(c) = WIKIDATA_REGEX.captures(url) {
            push("wikidata", c[1].to_ascii_uppercase());
        }
        if let Some(c) = NICONICO_REGEX.captures(url) {
            push("niconico_smid", c[1].to_string());
        }
        if let Some(c) = BILIBILI_REGEX.captures(url) {
            push("bilibili_bvid", c[1].to_string());
        }
    }
    out
}

/// Extracts canonical artist external `(provider, external_id)` pairs and Wikidata QID from web links.
pub fn extract_artist_external_ids_from_urls<'a>(
    urls: impl IntoIterator<Item = &'a str>,
) -> (Vec<(String, String)>, Option<String>) {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut wikidata_qid = None;
    let mut push = |provider: &str, id: String| {
        let key = (provider.to_string(), id);
        if seen.insert(key.clone()) {
            out.push(key);
        }
    };

    for url in urls {
        if let Some(c) = MB_ARTIST_REGEX.captures(url) {
            push("mb_artist", c[1].to_ascii_lowercase());
        }
        if let Some(c) = VOCADB_ARTIST_REGEX.captures(url) {
            push("vocadb_artist", c[1].to_string());
        }
        if let Some(c) = WIKIDATA_REGEX.captures(url) {
            let qid = c[1].to_ascii_uppercase();
            if wikidata_qid.is_none() {
                wikidata_qid = Some(qid.clone());
            }
            push("wikidata", qid);
        }
    }
    (out, wikidata_qid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_work_and_artist_crosslinks() {
        let work_ids = extract_work_external_ids_from_urls([
            "https://musicbrainz.org/work/11111111-2222-3333-4444-555555555555",
            "https://vocadb.net/S/12345",
            "https://www.wikidata.org/wiki/Q11404954",
            "https://www.nicovideo.jp/watch/sm15630734",
            "https://www.bilibili.com/video/BV1xx411c7mD/",
        ]);
        assert!(work_ids.contains(&("mb_work".to_string(), "11111111-2222-3333-4444-555555555555".to_string())));
        assert!(work_ids.contains(&("vocadb_song".to_string(), "12345".to_string())));
        assert!(work_ids.contains(&("wikidata".to_string(), "Q11404954".to_string())));
        assert!(work_ids.contains(&("niconico_smid".to_string(), "sm15630734".to_string())));
        assert!(work_ids.contains(&("bilibili_bvid".to_string(), "BV1xx411c7mD".to_string())));

        let (artist_ids, qid) = extract_artist_external_ids_from_urls([
            "https://musicbrainz.org/artist/AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE",
            "https://vocadb.net/Ar/6789",
            "https://www.wikidata.org/entity/Q42001",
        ]);
        assert_eq!(qid.as_deref(), Some("Q42001"));
        assert!(artist_ids.contains(&("mb_artist".to_string(), "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".to_string())));
        assert!(artist_ids.contains(&("vocadb_artist".to_string(), "6789".to_string())));
        assert!(artist_ids.contains(&("wikidata".to_string(), "Q42001".to_string())));
    }
}
