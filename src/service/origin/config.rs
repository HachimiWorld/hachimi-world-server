use crate::config::Config;
use anyhow::Context;
use serde::{Deserialize, Serialize};

/// The `origin` config section. `user_agent` is required and has no default: MusicBrainz,
/// VocaDB and Wikimedia identify (and rate-limit or block) clients by it, so every deployment
/// has to name itself instead of borrowing hachimi.world's.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OriginCfg {
    pub user_agent: String,
    #[serde(default = "default_true")]
    pub musicbrainz_enabled: bool,
    #[serde(default = "default_true")]
    pub vocadb_enabled: bool,
    #[serde(default = "default_true")]
    pub wikidata_avatar_enabled: bool,
    #[serde(default = "default_musicbrainz_min_interval_ms")]
    pub musicbrainz_min_interval_ms: u64,
    #[serde(default = "default_vocadb_min_interval_ms")]
    pub vocadb_min_interval_ms: u64,
}

fn default_true() -> bool {
    true
}

fn default_musicbrainz_min_interval_ms() -> u64 {
    1050
}

fn default_vocadb_min_interval_ms() -> u64 {
    250
}

impl OriginCfg {
    pub fn from_config(config: &Config) -> anyhow::Result<Self> {
        let cfg: Self = config.get_and_parse("origin").context(
            "Config [origin] with `user_agent` is required, e.g. `user_agent: \"YourApp/1.0 (https://your.site)\"`; \
             see config-example.yaml",
        )?;
        if cfg.user_agent.trim().is_empty() {
            anyhow::bail!("Config [origin.user_agent] must not be empty");
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(yaml: &str) -> anyhow::Result<OriginCfg> {
        OriginCfg::from_config(&Config::parse_by_str(yaml).unwrap())
    }

    #[test]
    fn user_agent_is_required() {
        assert!(parse("db: {}").is_err());
        assert!(parse("origin:\n  musicbrainz_enabled: false").is_err());
        assert!(parse("origin:\n  user_agent: \" \"").is_err());
    }

    #[test]
    fn other_fields_default() {
        let cfg = parse("origin:\n  user_agent: \"Test/1.0\"\n  vocadb_enabled: false").unwrap();
        assert_eq!(cfg.user_agent, "Test/1.0");
        assert!(cfg.musicbrainz_enabled && !cfg.vocadb_enabled && cfg.wikidata_avatar_enabled);
        assert_eq!((cfg.musicbrainz_min_interval_ms, cfg.vocadb_min_interval_ms), (1050, 250));
    }
}
