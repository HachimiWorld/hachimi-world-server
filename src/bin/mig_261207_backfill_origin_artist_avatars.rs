//! Gives origin artists the avatar that Wikidata enrichment should have set. Until 261207 every Commons
//! lookup failed to decode, so no artist got one, and enrichment runs only once per QID. Picks artists that
//! aren't merged, have no avatar and have a Wikidata QID; for each, reads the image (P18) from Wikidata and
//! stores it as enrichment does, when its Commons license is allowed. Names are left alone.
//!
//! Dry run by default: looks up each image and its license and prints what would happen, without
//! downloading or uploading. Pass `--apply` to store the avatars. Each artist is handled on its own, so a run
//! that stops halfway is finished by running it again.
//! Reads `db`, `s3` and `origin.user_agent` from the config at `$CONFIG_PATH` (default `config.yaml`).

use aws_sdk_s3::config::Region;
use hachimi_world_server::config::Config;
use hachimi_world_server::db::origin::OriginArtistId;
use hachimi_world_server::file_hosting::S3FileHost;
use hachimi_world_server::service::origin::avatar::{is_allowed_commons_license, store_commons_avatar, AvatarOutcome};
use hachimi_world_server::service::origin::config::OriginCfg;
use hachimi_world_server::service::origin::external::client::commons::WikimediaCommonsClient;
use hachimi_world_server::service::origin::external::client::wikidata::WikidataClient;
use serde::Deserialize;
use std::env;
use std::time::Duration;

/// Pause between artists, to stay polite to Wikidata and Commons.
const PAUSE: Duration = Duration::from_millis(500);

#[derive(Deserialize, Clone, Debug)]
struct DatabaseConfig {
    pub address: String,
    pub username: String,
    pub password: String,
    pub database: String,
}

#[derive(Deserialize, Clone, Debug)]
struct S3Config {
    pub bucket_name: String,
    pub endpoint_url: String,
    pub public_domain: String,
    pub access_key_id: String,
    pub access_key_secret: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let apply = env::args().any(|x| x == "--apply");
    let config = Config::parse(env::var("CONFIG_PATH").unwrap_or_else(|_| String::from("config.yaml")))?;
    let db: DatabaseConfig = config.get_and_parse("db")?;
    let origin = OriginCfg::from_config(&config)?;
    let sql_pool = sqlx::PgPool::connect(&format!(
        "postgres://{}:{}@{}/{}",
        db.username,
        urlencoding::encode(&db.password),
        db.address,
        db.database
    ))
    .await?;
    let file_host = s3_file_host(config.get_and_parse("s3")?);
    let wikidata = WikidataClient::new(&origin.user_agent)?;
    let commons = WikimediaCommonsClient::new(&origin.user_agent)?;

    if !apply {
        println!("Dry run. Pass --apply to store the avatars.");
    }

    let artists: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT a.id, a.canonical_name, e.external_id
         FROM origin_artists a
         JOIN origin_artist_external_ids e ON e.artist_id = a.id AND e.provider = 'wikidata'
         WHERE a.merged_into_id IS NULL AND a.avatar_url IS NULL
         ORDER BY a.id",
    )
    .fetch_all(&sql_pool)
    .await?;
    println!("{} artists without an avatar have a Wikidata QID.", artists.len());

    let (mut stored, mut no_image, mut not_allowed, mut failed) = (0, 0, 0, 0);
    for (id, name, qid) in artists {
        tokio::time::sleep(PAUSE).await;
        let label = format!("#{id} {name:?} ({qid})");
        let filename = match wikidata.fetch_entity(&qid).await {
            Ok(Some(summary)) => summary.p18_filename,
            Ok(None) => None,
            Err(e) => {
                failed += 1;
                println!("  [FAIL] {label}: Wikidata: {e:#}");
                continue;
            }
        };
        let Some(filename) = filename else {
            no_image += 1;
            println!("  [NONE] {label}: no image on Wikidata");
            continue;
        };

        if !apply {
            match commons.fetch_image_info(&filename).await {
                Ok(Some(info)) => {
                    let license = info.license_short_name.clone().or(info.usage_terms.clone());
                    if is_allowed_commons_license(info.license_short_name.as_deref(), info.usage_terms.as_deref()) {
                        stored += 1;
                        println!("  [WOULD STORE] {label}: {filename:?} ({})", license.unwrap_or_default());
                    } else {
                        not_allowed += 1;
                        println!("  [LICENSE] {label}: {filename:?} is {license:?}");
                    }
                }
                Ok(None) => {
                    no_image += 1;
                    println!("  [NONE] {label}: {filename:?} isn't on Commons");
                }
                Err(e) => {
                    failed += 1;
                    println!("  [FAIL] {label}: Commons: {e:#}");
                }
            }
            continue;
        }

        match store_commons_avatar(&sql_pool, &file_host, &commons, OriginArtistId(id), &filename).await {
            Ok(AvatarOutcome::Stored(target)) => {
                stored += 1;
                println!("  [STORED] {label} -> #{}: {filename:?}", target.0);
            }
            Ok(AvatarOutcome::LicenseNotAllowed(license)) => {
                not_allowed += 1;
                println!("  [LICENSE] {label}: {filename:?} is {license:?}");
            }
            Ok(AvatarOutcome::NoImage) => {
                no_image += 1;
                println!("  [NONE] {label}: {filename:?} isn't on Commons");
            }
            Ok(outcome @ (AvatarOutcome::AlreadySet | AvatarOutcome::ArtistGone)) => {
                println!("  [SKIP] {label}: {outcome:?}");
            }
            Err(e) => {
                failed += 1;
                println!("  [FAIL] {label}: {e:#}");
            }
        }
    }

    println!(
        "{} {}, {} without an image, {} with a license not allowed, {} failed.",
        stored,
        if apply { "stored" } else { "would be stored" },
        no_image,
        not_allowed,
        failed
    );
    Ok(())
}

fn s3_file_host(cfg: S3Config) -> S3FileHost {
    let config = aws_sdk_s3::Config::builder()
        .endpoint_url(cfg.endpoint_url)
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
    S3FileHost::new(cfg.bucket_name, aws_sdk_s3::Client::from_conf(config), cfg.public_domain)
}
