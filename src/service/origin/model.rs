//! Data the origin service returns and takes.

use crate::db::origin::{OriginArtistId, OriginWorkId};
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
