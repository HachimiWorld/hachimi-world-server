pub mod musicbrainz;
pub mod vocadb;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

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

#[derive(Debug, Clone)]
pub struct ExternalArtistBundle {
    pub canonical_name: String,
    pub default_locale: Option<String>,
    /// `(locale, name, is_primary)`
    pub names: Vec<(Option<String>, String, bool)>,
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
    /// `(locale, name, is_primary)`
    pub names: Vec<(Option<String>, String, bool)>,
    /// `(provider, external_id)`
    pub external_ids: Vec<(String, String)>,
    pub artists: Vec<ExternalArtistBundle>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExternalFetchError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    MultipleWorks(String),
    #[error("{0}")]
    InvalidInput(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

#[async_trait]
pub trait ExternalOriginProvider: Send + Sync {
    fn provider_id(&self) -> &'static str;
    async fn search(&self, query: &str, limit: usize) -> anyhow::Result<Vec<ExternalSearchRawItem>>;
    async fn fetch_import_bundle(&self, external_id: &str) -> Result<ExternalImportBundle, ExternalFetchError>;
}
