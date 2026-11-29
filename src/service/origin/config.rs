use crate::config::Config;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct OriginCfg {
    pub user_agent: String,
    pub musicbrainz_enabled: bool,
    pub vocadb_enabled: bool,
    pub wikidata_avatar_enabled: bool,
    pub musicbrainz_min_interval_ms: u64,
    pub vocadb_min_interval_ms: u64,
}

impl Default for OriginCfg {
    fn default() -> Self {
        Self {
            user_agent: "HachimiWorld/1.0 (https://hachimi.world)".to_string(),
            musicbrainz_enabled: true,
            vocadb_enabled: true,
            wikidata_avatar_enabled: true,
            musicbrainz_min_interval_ms: 1050,
            vocadb_min_interval_ms: 250,
        }
    }
}

impl OriginCfg {
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        if config.get("origin")?.is_some() {
            config.get_and_parse("origin")
        } else {
            Ok(Self::default())
        }
    }
}
