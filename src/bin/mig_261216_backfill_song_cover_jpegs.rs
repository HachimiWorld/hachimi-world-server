//! One-off migration binary: backfills derived JPEG song covers (`{key}.jpg`) in R2 for
//! existing `songs` and pending `song_publishing_reviews` (`status = 0`).
//!
//! Dry run by default (also accepts `--dry-run`): checks R2 existence via `HeadObject` and prints
//! what would be generated. Pass `--apply` to download missing primaries, transcode to baseline
//! JPEG (`Fit <= 1024x1024`, quality 85), and upload `{key}.jpg` with `Content-Type: image/jpeg`.
//! Safe to re-run: already existing `.jpg` objects are skipped.
//!
//! Reads `db` and `s3` from `$CONFIG_PATH` (default `config.yaml`).
//!
//! Usage:
//!   cargo run --bin mig_261216_backfill_song_cover_jpegs -- [--dry-run | --apply] [--concurrency 8]

use anyhow::bail;
use aws_sdk_s3::config::Region;
use hachimi_world_server::config::Config;
use hachimi_world_server::file_hosting::S3FileHost;
use hachimi_world_server::mig::song_cover_jpeg_backfill::{
    collect_song_cover_urls, plan_cover_keys, run_backfill, BackfillOptions,
};
use serde::Deserialize;
use std::env;
use std::sync::Arc;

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

fn parse_args() -> anyhow::Result<Option<BackfillOptions>> {
    let mut apply = false;
    let mut force_dry_run = false;
    let mut concurrency: usize = 8;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: mig_261216_backfill_song_cover_jpegs [--dry-run | --apply] [--concurrency <N>]"
                );
                return Ok(None);
            }
            "--apply" => apply = true,
            "--dry-run" => force_dry_run = true,
            "--concurrency" => {
                let val = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--concurrency requires a positive integer"))?;
                concurrency = val
                    .parse::<usize>()
                    .map_err(|_| anyhow::anyhow!("invalid --concurrency value: {val}"))?;
            }
            s if s.starts_with("--concurrency=") => {
                let val = &s["--concurrency=".len()..];
                concurrency = val
                    .parse::<usize>()
                    .map_err(|_| anyhow::anyhow!("invalid --concurrency value: {val}"))?;
            }
            other => {
                bail!(
                    "Unknown argument: {other}. Use --dry-run, --apply, --concurrency <N>, or --help."
                );
            }
        }
    }

    if concurrency == 0 {
        bail!("--concurrency must be >= 1");
    }

    Ok(Some(BackfillOptions {
        apply: apply && !force_dry_run,
        concurrency,
    }))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let Some(opts) = parse_args()? else {
        return Ok(());
    };

    let config_path = env::var("CONFIG_PATH").unwrap_or_else(|_| String::from("config.yaml"));
    let config = Config::parse(&config_path)?;
    let db: DatabaseConfig = config.get_and_parse("db")?;
    let sql_pool = sqlx::PgPool::connect(&format!(
        "postgres://{}:{}@{}/{}",
        db.username,
        urlencoding::encode(&db.password),
        db.address,
        db.database
    ))
    .await?;
    let file_host = Arc::new(s3_file_host(config.get_and_parse("s3")?));

    if !opts.apply {
        println!("Dry run (concurrency={}). Pass --apply to generate missing derived JPEGs.", opts.concurrency);
    } else {
        println!("Applying derived JPEG backfill (concurrency={}).", opts.concurrency);
    }

    let urls = collect_song_cover_urls(&sql_pool).await?;
    let plan = plan_cover_keys(file_host.as_ref(), &urls);
    println!(
        "Collected {} distinct cover URLs -> {} unique hosted R2 keys ({} non-hosted skipped).",
        plan.total_urls,
        plan.keys.len(),
        plan.skipped_non_hosted.len()
    );
    for url in &plan.skipped_non_hosted {
        println!("  [NON-HOSTED SKIP] {url}");
    }

    let summary = run_backfill(file_host, &plan, opts).await;
    println!(
        "Done: total_urls={}, unique_keys={}, non_hosted_skipped={}, skipped_exists={}, generated={}, would_generate={}, failed={}.",
        summary.total_urls,
        summary.unique_keys,
        summary.skipped_non_hosted,
        summary.skipped_exists,
        summary.generated,
        summary.would_generate,
        summary.failed
    );

    if summary.failed > 0 {
        eprintln!("Failed keys:");
        for (key, err) in &summary.failures {
            eprintln!("  {key}: {err}");
        }
        bail!("{} cover(s) failed to backfill", summary.failed);
    }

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
    S3FileHost::new(
        cfg.bucket_name,
        aws_sdk_s3::Client::from_conf(config),
        cfg.public_domain,
    )
}
