pub mod musicbrainz;
pub mod vocadb;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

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
#[derive(Debug, Clone)]
pub struct ExternalName {
    pub locale: Option<String>,
    pub name: String,
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub struct ExternalArtistBundle {
    pub canonical_name: String,
    pub default_locale: Option<String>,
    pub names: Vec<ExternalName>,
    /// `(provider, external_id)`
    pub external_ids: Vec<(String, String)>,
    pub wikidata_qid: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExternalImportBundle {
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub names: Vec<ExternalName>,
    /// `(provider, external_id)`
    pub external_ids: Vec<(String, String)>,
    pub artists: Vec<ExternalArtistBundle>,
}

/// One of several works an external entry points at, offered for the user to choose. @since 261206
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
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
    use super::parse_release_year;

    #[test]
    fn parses_release_year_from_date_prefix() {
        assert_eq!(parse_release_year(Some("2011-09-17")), Some(2011));
        assert_eq!(parse_release_year(Some(" 2011")), Some(2011));
        assert_eq!(parse_release_year(Some("２０１１-09")), None);
        assert_eq!(parse_release_year(Some("201")), None);
        assert_eq!(parse_release_year(None), None);
    }
}
