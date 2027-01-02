extern crate hachimi_world_server as app;

use app::config::Config;
use app::service::{analytics, audio_variant, content_review, creator, email_change, email_outbox, notification, song_publish_check, vrc};
use app::service::analytics::DailySeenCache;
use app::service::origin::config::OriginCfg;
use app::service::origin::external::OriginExternalRuntime;
use app::service::vrc::{VrcCfg, VrcRuntime};
use app::service::sitemap::{self, SitemapCfg};
use app::service::content_check::{self, ContentCheckCfg, ContentChecker};
use app::file_hosting::{FileHost, S3FileHost};
use app::util::bilibili::BilibiliClientImpl;
use app::util::gracefully_shutdown;
use app::util::redlock::RedLock;
use app::util::typesafe::TypeSafeClientImpl;
use app::web::state::AppState;
use app::web::ServerCfg;
use app::{search, web};
use async_backtrace::framed;
use aws_sdk_s3 as s3;
use aws_sdk_s3::config::Region;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::Arc;
#[cfg(not(target_env = "msvc"))]
use tikv_jemallocator::Jemalloc;
use tracing::{info, info_span, Instrument};

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

#[framed]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let log_format = std::env::var("LOG_FORMAT").unwrap_or_else(|_| "json".to_string());
    match log_format.as_str() {
        "json" => tracing_subscriber::fmt().with_env_filter(env_filter).json().init(),
        _ => tracing_subscriber::fmt().with_env_filter(env_filter).init(),
    }

    let (cancel_token, cancel_handle) = gracefully_shutdown::gen_cancel_token();
    let config_path = &std::env::var("CONFIG_PATH").unwrap_or_else(|_| String::from("config.yaml"));
    info!("Loading config from {}", config_path);
    let config = Config::parse(config_path)?;
    let server_cfg = config.get_and_parse::<ServerCfg>("server")?;
    config
        .get_and_parse::<app::service::mailer::EmailConfig>("email")?
        .validate()?;
    let sql_pool = get_database_pool(config.clone()).await?;
    let content_checker = get_content_checker(&config, &sql_pool).await?;
    let all = async {
        tokio::join!(
            get_redis_pool(config.clone()),
            get_file_host(config.clone()),
            get_meilisearch_client(config.clone(), &sql_pool)
        )
    };

    let state = tokio::select! {
        (redis_conn, file_host, meilisearch_client) = all => {
            let redis_conn = redis_conn?;
            let origin_cfg = OriginCfg::from_config(&config)?;
            let origin_external = Arc::new(OriginExternalRuntime::from_cfg(origin_cfg, redis_conn.clone())?);
            let vrc_cfg = VrcCfg::from_config(&config)?;
            let vrc = Arc::new(VrcRuntime::new(vrc_cfg));
            AppState {
                redis_conn: redis_conn.clone(),
                config: Arc::new(config),
                sql_pool: sql_pool,
                file_host: Arc::new(file_host?),
                meilisearch: Arc::new(meilisearch_client?),
                red_lock: RedLock::new(redis_conn)?,
                bili_client: Arc::new(BilibiliClientImpl::new()),
                content_checker,
                origin_external,
                daily_seen_cache: Arc::new(DailySeenCache::new()),
                vrc,
            }
        }
        _ = cancel_token.cancelled() => {
            info!("Shutdown");
            return Ok(())
        }
    };

    // Initialize auth service

    // Only instances with `sitemap` configured publish sitemaps
    if state.config.get("sitemap")?.is_some() {
        let sitemap_cfg = state.config.get_and_parse::<SitemapCfg>("sitemap")?;
        sitemap_cfg.validate()?;
        sitemap::start_daily_job(state.clone(), sitemap_cfg, cancel_token.clone()).await?;
    }

    notification::start_cleanup_job(state.clone(), cancel_token.clone()).await?;
    email_outbox::start_relay(state.clone(), cancel_token.clone());
    email_change::start_apply_job(state.clone(), cancel_token.clone()).await?;
    content_review::start_worker(state.clone(), cancel_token.clone());
    song_publish_check::start_worker(state.clone(), cancel_token.clone());
    audio_variant::start_worker(state.clone(), cancel_token.clone());
    analytics::start_metrics_reporter(state.clone(), cancel_token.clone());
    analytics::start_daily_rollup_job(state.clone(), cancel_token.clone()).await?;
    creator::start_stats_reconcile_job(state.clone(), cancel_token.clone());
    vrc::v2::start_refresh_job(state.clone(), cancel_token.clone());

    info!("Starting web server at {}", server_cfg.listen);
    web::run_web_app(server_cfg, state, cancel_token).await?;

    cancel_handle.await?;
    info!("Shutdown successfully");
    Ok(())
}

/// `content_check` is required; checks run only when `content_check.enabled` is true.
async fn get_content_checker(config: &Config, sql_pool: &sqlx::PgPool) -> anyhow::Result<Option<Arc<ContentChecker>>> {
    if !content_check::is_enabled(config)? {
        info!("Content checks are off");
        return Ok(None);
    }
    let cfg = config.get_and_parse::<ContentCheckCfg>("content_check")?;
    let client = Arc::new(TypeSafeClientImpl::new(&cfg.typesafe)?);
    let checker = ContentChecker::new(&cfg, client, sql_pool).await?;
    info!("Content checks are on with policy {}", checker.policy_version());
    Ok(Some(Arc::new(checker)))
}

#[derive(Deserialize, Clone, Debug)]
struct DatabaseConfig {
    pub address: String,
    pub username: String,
    pub password: String,
    pub database: String,
}


async fn get_database_pool(config: Config) -> anyhow::Result<sqlx::PgPool> {
    let span = info_span!("database");
    async {
        // <type>://<username>:<password>@<host>[:<port>][/[<db>][?<params>]]
        let DatabaseConfig {
            address,
            username,
            password,
            database,
        } = config.get_and_parse::<DatabaseConfig>("db")?;

        let url = format!(
            "postgres://{username}:{password}@{address}/{database}",
            password = urlencoding::encode(&password),
        );
        info!("Connecting to postgresql at {address}");
        let sql_pool = sqlx::PgPool::connect(&url).await?;

        // Run migrations
        // TODO: Consider to integrate with CI?
        info!("Running migrations");
        sqlx::migrate!().run(&sql_pool).await?;

        info!("Database connected");
        Ok(sql_pool)
    }.instrument(span).await
}

#[derive(Deserialize, Clone, Debug)]
struct RedisConfig {
    pub address: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub database: Option<u16>,
}

async fn get_redis_pool(config: Config) -> anyhow::Result<redis::aio::ConnectionManager> {
    let span = info_span!("redis");
    async {
        // redis://[<username>][:<password>@]<hostname>[:<port>][/[<db>][?protocol=<protocol>]]
        let config = config.get_and_parse::<RedisConfig>("redis")?;

        let url = format!(
            "redis://{username}{password}{address}{database}",
            username = config.username.map_or(String::new(), |u| u),
            password = config.password.map_or(String::new(), |p| format!(
                ":{p}@",
                p = urlencoding::encode(&p)
            )),
            address = config.address,
            database = config.database.map_or(String::new(), |d| format!("/{d}"))
        );
        info!("Connecting to redis at {}", config.address);
        let redis = redis::Client::open(url)?;
        let redis_conn = redis.get_connection_manager().await?;
        info!("Redis connected");
        Ok(redis_conn)
    }.instrument(span).await
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct S3Config {
    pub bucket_name: String,
    pub endpoint_url: String,
    pub public_domain: String,
    pub access_key_id: String,
    pub access_key_secret: String,
    #[serde(default)]
    pub force_path_style: bool,
}

async fn get_file_host(config: Config) -> anyhow::Result<impl FileHost> {
    let cfg: S3Config = config.get_and_parse("s3")?;

    // Configure the client
    let config = s3::Config::builder()
        .endpoint_url(cfg.endpoint_url)
        .force_path_style(cfg.force_path_style)
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            cfg.access_key_id,
            cfg.access_key_secret,
            None, // session token is not used with R2
            None,
            "R2",
        ))
        .region(Region::new("auto"))
        .behavior_version_latest()
        .build();

    let client = s3::Client::from_conf(config);
    Ok(S3FileHost::new(
        cfg.bucket_name,
        client,
        cfg.public_domain,
    ))
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct MeiliCfg {
    pub host: String,
    pub api_key: String,
}

async fn get_meilisearch_client(config: Config, pool: &PgPool) -> anyhow::Result<search::SearchClient> {
    let cfg: MeiliCfg = config.get_and_parse("meilisearch")?;
    let client = search::SearchClient::new(meilisearch_sdk::client::Client::new(cfg.host, Some(cfg.api_key))?, "");
    let span = info_span!("search");
    async {
        search::setup_meilisearch_indexes(&client, pool, true).await
    }.instrument(span).await?;
    Ok(client)
}