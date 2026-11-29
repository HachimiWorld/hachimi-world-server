pub mod adapter;
pub mod client;

use crate::service::origin::config::OriginCfg;
use crate::service::origin::external::adapter::musicbrainz::MusicBrainzProvider;
use crate::service::origin::external::adapter::vocadb::VocaDbProvider;
use crate::service::origin::external::adapter::ExternalOriginProvider;
use crate::service::origin::external::client::commons::WikimediaCommonsClient;
use crate::service::origin::external::client::musicbrainz::MusicBrainzClient;
use crate::service::origin::external::client::vocadb::VocaDbClient;
use crate::service::origin::external::client::wikidata::WikidataClient;
use redis::aio::ConnectionManager;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct OriginExternalEndpoints {
    pub musicbrainz_base_url: String,
    pub vocadb_base_url: String,
    pub wikidata_base_url: String,
    pub commons_base_url: String,
}

impl Default for OriginExternalEndpoints {
    fn default() -> Self {
        Self {
            musicbrainz_base_url: MusicBrainzClient::DEFAULT_BASE_URL.to_string(),
            vocadb_base_url: VocaDbClient::DEFAULT_BASE_URL.to_string(),
            wikidata_base_url: WikidataClient::DEFAULT_BASE_URL.to_string(),
            commons_base_url: WikimediaCommonsClient::DEFAULT_BASE_URL.to_string(),
        }
    }
}

pub struct OriginExternalRuntime {
    pub cfg: OriginCfg,
    pub providers: Vec<Arc<dyn ExternalOriginProvider>>,
    pub wikidata_client: Arc<WikidataClient>,
    pub commons_client: Arc<WikimediaCommonsClient>,
}

impl OriginExternalRuntime {
    pub fn from_cfg(cfg: OriginCfg, redis: ConnectionManager) -> anyhow::Result<Self> {
        Self::from_cfg_with_endpoints(cfg, OriginExternalEndpoints::default(), redis)
    }

    pub fn from_cfg_with_endpoints(
        cfg: OriginCfg,
        endpoints: OriginExternalEndpoints,
        redis: ConnectionManager,
    ) -> anyhow::Result<Self> {
        let mut providers: Vec<Arc<dyn ExternalOriginProvider>> = Vec::new();
        if cfg.musicbrainz_enabled {
            let client = Arc::new(MusicBrainzClient::with_base_url(
                &endpoints.musicbrainz_base_url,
                &cfg.user_agent,
                Duration::from_millis(cfg.musicbrainz_min_interval_ms),
            )?);
            providers.push(Arc::new(MusicBrainzProvider::new(client, redis.clone())));
        }
        if cfg.vocadb_enabled {
            let client = Arc::new(VocaDbClient::with_base_url(
                &endpoints.vocadb_base_url,
                &cfg.user_agent,
                Duration::from_millis(cfg.vocadb_min_interval_ms),
            )?);
            providers.push(Arc::new(VocaDbProvider::new(client, redis)));
        }

        let wikidata_client = Arc::new(WikidataClient::with_base_url(&endpoints.wikidata_base_url, &cfg.user_agent)?);
        let commons_client = Arc::new(WikimediaCommonsClient::with_base_url(
            &endpoints.commons_base_url,
            &cfg.user_agent,
        )?);

        Ok(Self {
            cfg,
            providers,
            wikidata_client,
            commons_client,
        })
    }

    pub fn enabled_provider_ids(&self) -> Vec<&'static str> {
        self.providers.iter().map(|p| p.provider_id()).collect()
    }

    pub fn get_provider(&self, provider_id: &str) -> Option<&Arc<dyn ExternalOriginProvider>> {
        self.providers.iter().find(|p| p.provider_id() == provider_id)
    }
}
