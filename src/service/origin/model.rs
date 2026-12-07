//! Data the origin service returns and takes.

use crate::db::origin::{OriginArtistId, OriginWorkId};
use crate::service::origin::external::adapter::{ExternalFact, ExternalLink};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginArtistBrief {
    pub id: OriginArtistId,
    pub display_name: String,
    pub canonical_name: String,
    pub avatar_url: Option<String>,
    pub status: i16,
    pub song_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginWorkBrief {
    pub id: OriginWorkId,
    pub display_title: String,
    pub canonical_title: String,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub artists: Vec<OriginArtistBrief>,
    pub status: i16,
    pub song_count: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginNameItem {
    pub locale: Option<String>,
    pub name: String,
    pub is_primary: bool,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginWorkDetail {
    pub work: OriginWorkBrief,
    pub names: Vec<OriginNameItem>,
    /// Sent back unchanged by an update that does not mean to change it. @since 261204
    pub default_locale: Option<String>,
    /// How the entry was first created: `import`, `manual`, `free_text` or `backfill`. @since 261204
    pub created_via: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OriginArtistDetail {
    pub artist: OriginArtistBrief,
    pub avatar_license: Option<String>,
    pub avatar_attribution: Option<String>,
    pub names: Vec<OriginNameItem>,
    /// Sent back unchanged by an update that does not mean to change it. @since 261204
    pub default_locale: Option<String>,
    /// Same values as `OriginWorkDetail.created_via`. @since 261204
    pub created_via: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalSearchCandidate {
    pub provider: String,
    pub external_id: String,
    pub title: String,
    pub artist_names: Vec<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub local_work_id: Option<OriginWorkId>,
    /// The provider's note telling same-named entries apart, such as "live". @since 261204
    pub disambiguation: Option<String>,
}

/// An external artist found by `/external/search_artists`. @since 261207
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalArtistCandidate {
    pub provider: String,
    /// Sent back to `/artist/link_external`.
    pub external_id: String,
    pub name: String,
    /// The provider's note telling namesakes apart, such as "BEMANI" (MusicBrainz), or the artist's other
    /// names (VocaDB).
    pub disambiguation: Option<String>,
    /// The provider's kind of artist as it names it, such as "Person" or "Group" (MusicBrainz) or "Producer"
    /// (VocaDB).
    pub artist_type: Option<String>,
    /// ISO 3166-1 code, such as "JP". MusicBrainz only.
    pub country: Option<String>,
    /// The local artist that already has this external artist, if any.
    pub local_artist_id: Option<OriginArtistId>,
}

/// One of several works an external entry points at. Import it by sending `external_id` back. @since 261206
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalWorkChoice {
    pub provider: String,
    /// Names exactly this work, such as `work:<mbid>`.
    pub external_id: String,
    pub title: String,
    /// Composers and lyricists.
    pub artist_names: Vec<String>,
    /// The provider's note telling same-named works apart.
    pub disambiguation: Option<String>,
    /// Set when the work is already imported.
    pub local_work_id: Option<OriginWorkId>,
}

/// Result of importing or linking an external entry. @since 261206
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkImportResult {
    /// The entry was imported into (or linked to) this work.
    Imported { work: OriginWorkDetail },
    /// The entry points at several works, as a medley recording does. Nothing was written; import (or link)
    /// the chosen ones by their `external_id`.
    ChooseWorks { choices: Vec<ExternalWorkChoice> },
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct NameInput {
    pub locale: Option<String>,
    pub name: String,
    #[serde(default)]
    pub is_primary: bool,
}

#[derive(Debug, Clone)]
pub struct CreateArtistInput {
    pub canonical_name: String,
    pub default_locale: Option<String>,
    pub names: Vec<NameInput>,
}

#[derive(Debug, Clone)]
pub struct CreateWorkInput {
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub names: Vec<NameInput>,
    pub artist_ids: Vec<OriginArtistId>,
    pub inline_artist_names: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct UpdateWorkInput {
    pub id: OriginWorkId,
    pub canonical_title: String,
    pub default_locale: Option<String>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub names: Option<Vec<NameInput>>,
    pub artist_ids: Option<Vec<OriginArtistId>>,
}

#[derive(Debug, Clone)]
pub struct UpdateArtistInput {
    pub id: OriginArtistId,
    pub canonical_name: String,
    pub default_locale: Option<String>,
    pub names: Option<Vec<NameInput>>,
    pub clear_avatar: bool,
}

/// A name an external entry gives. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalNamePreview {
    pub locale: Option<String>,
    pub name: String,
}

/// An external ID an import would add, such as `mb_work`, `vocadb_song` or `niconico_smid`. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalIdPreview {
    pub provider: String,
    pub external_id: String,
}

/// An artist an external entry credits. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalCreditPreview {
    pub name: String,
    /// The provider's roles as it names them, such as "composer" or "performer" (MusicBrainz), or
    /// "Producer", "Vocalist" and "Support" (VocaDB).
    pub roles: Vec<String>,
    /// Whether linking or importing brings this artist to the work.
    pub imported: bool,
    /// The artist's page on the provider.
    pub url: Option<String>,
    /// The local artist that already has this external artist.
    pub local_artist_id: Option<OriginArtistId>,
}

/// What a provider says about an entry beyond what is imported. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalEntryPreview {
    /// Pages to check, the entry's own first.
    pub links: Vec<ExternalLink>,
    /// The provider's note telling same-named entries apart.
    pub disambiguation: Option<String>,
    /// The provider's kind of entry as it names it: a MusicBrainz work type ("Song"), a VocaDB song type
    /// ("Original", "Cover", "Remaster"), or an artist type ("Person", "Group", "Producer", "Vocaloid").
    pub entry_type: Option<String>,
    /// Length of the recording or song, in seconds.
    pub length_seconds: Option<i32>,
    /// A date as the provider gives it, possibly partial ("2018", "2018-03-09"): the first release of a
    /// MusicBrainz recording, the publish date of a VocaDB song, or the start of a MusicBrainz artist's life span.
    pub date: Option<String>,
    /// Other facts. Keys: `recording` (the MusicBrainz recording the work was reached from),
    /// `cover_recording` ("true" when that recording is a cover, so its performers aren't imported),
    /// `language` (ISO 639-3), `iswc`, `isrc`, `country` (ISO 3166-1), `area`, `gender`, `end_date`.
    pub facts: Vec<ExternalFact>,
    /// Everyone the entry credits, including those not imported.
    pub credits: Vec<ExternalCreditPreview>,
    /// A picture of the artist. VocaDB only.
    pub picture_url: Option<String>,
}

/// What importing or linking an external entry would bring, read without writing anything. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalWorkPreview {
    pub provider: String,
    pub external_id: String,
    pub title: String,
    pub names: Vec<ExternalNamePreview>,
    pub release_year: Option<i16>,
    pub reference_url: Option<String>,
    pub external_ids: Vec<ExternalIdPreview>,
    /// The local work that already has one of these external IDs.
    pub local_work_id: Option<OriginWorkId>,
    pub details: ExternalEntryPreview,
}

/// Result of previewing an external entry. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExternalWorkPreviewResult {
    Preview { preview: ExternalWorkPreview },
    /// The entry points at several works, as a medley recording does; preview the chosen one by its `external_id`.
    ChooseWorks { choices: Vec<ExternalWorkChoice> },
}

/// What linking an external artist would bring, read without writing anything. @since 261208
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalArtistPreview {
    pub provider: String,
    pub external_id: String,
    pub name: String,
    pub names: Vec<ExternalNamePreview>,
    pub external_ids: Vec<ExternalIdPreview>,
    /// The local artist that already has one of these external IDs.
    pub local_artist_id: Option<OriginArtistId>,
    pub details: ExternalEntryPreview,
}
