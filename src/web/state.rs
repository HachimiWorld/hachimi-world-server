use crate::config::Config;
use crate::file_hosting::FileHost;
use crate::service::analytics::DailySeenCache;
use crate::service::content_check::ContentChecker;
use crate::service::origin::external::OriginExternalRuntime;
use crate::service::vrc::VrcRuntime;
use crate::util::bilibili::BilibiliClient;
use crate::util::redlock::RedLock;
use redis::aio::ConnectionManager;
use sqlx::{Pool, Postgres};
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub redis_conn: ConnectionManager,
    pub config: Arc<Config>,
    pub sql_pool: Pool<Postgres>,
    pub file_host: Arc<dyn FileHost>,
    pub meilisearch: Arc<crate::search::SearchClient>,
    pub red_lock: RedLock,
    pub bili_client: Arc<dyn BilibiliClient>,
    /// `None` when `content_check` isn't configured: content isn't checked.
    /// @since 261016
    pub content_checker: Option<Arc<ContentChecker>>,
    /// External origin database clients and providers (MusicBrainz, VocaDB, Wikidata/Commons).
    /// @since 261128
    pub origin_external: Arc<OriginExternalRuntime>,
    /// Bounded in-process L1 deduplication cache for daily active user tracking.
    /// @since 261216
    pub daily_seen_cache: Arc<DailySeenCache>,
    /// VRChat World gateway runtime configuration and bounded play-recording semaphore.
    /// @since 261217
    pub vrc: Arc<VrcRuntime>,
}
