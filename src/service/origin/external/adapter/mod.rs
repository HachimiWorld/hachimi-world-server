pub mod musicbrainz;
pub mod vocadb;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

/// Whether `url` names a host by `domain` or a subdomain of it.
fn host_is(url: &str, domain: &str) -> bool {
    let host = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// Sites with a readable name. Links to them are always worth showing.
const SITES: &[(&str, &str)] = &[
    ("musicbrainz.org", "MusicBrainz"),
    ("vocadb.net", "VocaDB"),
    ("wikidata.org", "Wikidata"),
    ("wikipedia.org", "Wikipedia"),
    ("youtube.com", "YouTube"),
    ("youtu.be", "YouTube"),
    ("nicovideo.jp", "niconico"),
    ("bilibili.com", "bilibili"),
    ("b23.tv", "bilibili"),
    ("twitter.com", "X"),
    ("x.com", "X"),
    ("soundcloud.com", "SoundCloud"),
    ("spotify.com", "Spotify"),
    ("apple.com", "Apple Music"),
    ("discogs.com", "Discogs"),
    ("utaitedb.net", "UtaiteDB"),
    ("piapro.jp", "piapro"),
    ("vgmdb.net", "VGMdb"),
    ("instagram.com", "Instagram"),
    ("facebook.com", "Facebook"),
    ("weibo.com", "Weibo"),
    ("tiktok.com", "TikTok"),
    ("bandcamp.com", "Bandcamp"),
    ("pixiv.net", "pixiv"),
    ("deezer.com", "Deezer"),
    ("music.163.com", "NetEase Cloud Music"),
    ("y.qq.com", "QQ Music"),
    ("genius.com", "Genius"),
    ("last.fm", "Last.fm"),
];

/// The readable name of `url`'s site, if it is one of [`SITES`].
pub fn known_site(url: &str) -> Option<&'static str> {
    SITES.iter().find(|(domain, _)| host_is(url, domain)).map(|(_, label)| *label)
}

/// A readable name for the site `url` is on, for a link the provider lists without a description.
pub fn site_label(url: &str) -> String {
    if let Some(label) = known_site(url) {
        return label.to_string();
    }
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(url)
        .trim_start_matches("www.")
        .to_string()
}

/// Reads the year from a provider's ISO-like date ("2011", "2011-09", "2011-09-17").
pub fn parse_release_year(date: Option<&str>) -> Option<i16> {
    let s = date?.trim();
    let prefix: String = s.chars().take(4).collect();
    if prefix.chars().count() < 4 {
        return None;
    }
    prefix.parse::<i16>().ok()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalSearchRawItem {
    pub provider: String,
    pub external_id: String,
    pub title: String,
    pub artist_names: Vec<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    /// All work external IDs already known at search time (used for local deduplication).
    pub candidate_external_ids: Vec<(String, String)>,
    /// The provider's note telling same-named entries apart, such as "live" on MusicBrainz.
    #[serde(default)]
    pub disambiguation: Option<String>,
}

/// An external artist found by search. @since 261207
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalArtistSearchRawItem {
    pub provider: String,
    /// Sent back to link this artist.
    pub external_id: String,
    pub name: String,
    /// The provider's note telling namesakes apart, such as "BEMANI" on MusicBrainz, or the other names
    /// VocaDB lists.
    pub disambiguation: Option<String>,
    /// The provider's kind of artist, such as "Person" or "Group" (MusicBrainz) or "Producer" (VocaDB).
    pub artist_type: Option<String>,
    /// ISO 3166-1 code. MusicBrainz only.
    pub country: Option<String>,
    /// The artist's `(provider, external_id)`, used to find it locally.
    pub candidate_external_ids: Vec<(String, String)>,
}

/// A name an external entry gives a work or an artist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalName {
    pub locale: Option<String>,
    pub name: String,
    pub is_primary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalArtistBundle {
    pub canonical_name: String,
    pub default_locale: Option<String>,
    pub names: Vec<ExternalName>,
    /// `(provider, external_id)`
    pub external_ids: Vec<(String, String)>,
    pub wikidata_qid: Option<String>,
    /// Shown before linking; not imported. @since 261208
    #[serde(default)]
    pub details: ExternalEntryDetails,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalImportBundle {
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub names: Vec<ExternalName>,
    /// `(provider, external_id)`
    pub external_ids: Vec<(String, String)>,
    pub artists: Vec<ExternalArtistBundle>,
    /// Shown before linking; not imported. @since 261208
    #[serde(default)]
    pub details: ExternalEntryDetails,
}

/// What a provider says about an entry beyond what is imported, so that a contributor can check it is the
/// right one before linking. @since 261208
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExternalEntryDetails {
    /// Pages to check, the entry's own first.
    pub links: Vec<ExternalLink>,
    /// The provider's note telling same-named entries apart.
    pub disambiguation: Option<String>,
    /// The provider's kind of entry as it names it: a MusicBrainz work type ("Song"), a VocaDB song type
    /// ("Original", "Cover", "Remaster"), or an artist type ("Person", "Group", "Producer", "Vocaloid").
    pub entry_type: Option<String>,
    /// Length of the recording or song, in seconds.
    pub length_seconds: Option<i32>,
    /// The date as the provider gives it, possibly partial ("2018", "2018-03-09"): the first release of a
    /// MusicBrainz recording, the publish date of a VocaDB song, the start of a MusicBrainz artist's life span.
    pub date: Option<String>,
    /// Other facts. Keys: `language` (ISO 639-3), `iswc`, `isrc`, `recording` (the MusicBrainz recording the
    /// work was reached from), `country` (ISO 3166-1), `area`, `gender`, `end_date`.
    pub facts: Vec<ExternalFact>,
    /// Everyone the entry credits, including those not imported.
    pub credits: Vec<ExternalCredit>,
    /// A picture of the artist. VocaDB only.
    pub picture_url: Option<String>,
}

/// A page about an entry. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalLink {
    /// `entry` (the entry itself), `work` and `recording` (on MusicBrainz, the two entries an import from a
    /// recording reads), `original` (the original of a VocaDB derivative), or `web` (a link the provider lists).
    pub kind: String,
    /// The site, or the provider's description of the link.
    pub label: String,
    pub url: String,
}

/// A fact about an entry, see [`ExternalEntryDetails::facts`]. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalFact {
    pub key: String,
    pub value: String,
}

/// An artist an entry credits. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalCredit {
    pub name: String,
    /// The provider's roles as it names them, such as "composer" and "lyricist" (MusicBrainz) or
    /// "Producer", "Vocalist" and "Support" (VocaDB).
    pub roles: Vec<String>,
    /// Whether importing the entry brings this artist to the work.
    pub imported: bool,
    /// The artist's `(provider, external_id)`, to find it locally.
    pub external_id: Option<(String, String)>,
    /// The artist's page on the provider.
    pub url: Option<String>,
}

/// One of several works an external entry points at, offered for the user to choose. @since 261206
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalWorkChoice {
    /// Imports exactly this work when sent back, such as `work:<mbid>`.
    pub external_id: String,
    pub title: String,
    /// Composers and lyricists, so that same-titled works can be told apart.
    pub artist_names: Vec<String>,
    pub disambiguation: Option<String>,
    /// `(provider, external_id)` known for the work, used to find it locally.
    pub candidate_external_ids: Vec<(String, String)>,
}

/// What an external ID resolves to. @since 261206
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ExternalFetchOutcome {
    /// One work to import.
    Bundle(ExternalImportBundle),
    /// The entry (a MusicBrainz recording, for example a medley) points at several works; the user picks.
    ChooseWorks(Vec<ExternalWorkChoice>),
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalFetchError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidInput(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[async_trait]
pub trait ExternalOriginProvider: Send + Sync {
    fn provider_id(&self) -> &'static str;
    async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalSearchRawItem>>;
    async fn fetch_import_bundle(&self, external_id: &str) -> Result<ExternalFetchOutcome, ExternalFetchError>;
    /// @since 261207
    async fn search_artists(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalArtistSearchRawItem>>;
    /// The artist with its IDs, names and Wikidata QID, as an import would bring it. @since 261207
    async fn fetch_artist_bundle(&self, external_id: &str) -> Result<ExternalArtistBundle, ExternalFetchError>;
}

#[cfg(test)]
mod tests {
    use super::{parse_release_year, site_label};

    #[test]
    fn labels_known_sites_and_falls_back_to_the_host() {
        assert_eq!(site_label("https://www.youtube.com/watch?v=abc"), "YouTube");
        assert_eq!(site_label("https://youtu.be/abc"), "YouTube");
        assert_eq!(site_label("https://ja.wikipedia.org/wiki/X"), "Wikipedia");
        assert_eq!(site_label("https://itunes.apple.com/jp/artist/id1"), "Apple Music");
        assert_eq!(site_label("https://www.example.com/a?b"), "example.com");
        // Not fooled by a lookalike host
        assert_eq!(site_label("https://notyoutube.com/x"), "notyoutube.com");
    }

    #[test]
    fn parses_release_year_from_date_prefix() {
        assert_eq!(parse_release_year(Some("2011-09-17")), Some(2011));
        assert_eq!(parse_release_year(Some(" 2011")), Some(2011));
        assert_eq!(parse_release_year(Some("２０１１-09")), None);
        assert_eq!(parse_release_year(Some("201")), None);
        assert_eq!(parse_release_year(None), None);
    }
}
