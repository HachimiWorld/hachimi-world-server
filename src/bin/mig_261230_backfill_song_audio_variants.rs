//! One-off migration binary: puts the missing audio variants of all songs into `song_transcode_queue`,
//! currently a 320 kbit/s MP3 of every song that was uploaded as something else. The servers make the
//! files, a few seconds each, starting within half a minute.
//!
//! Dry run by default: prints which songs need a file and which files are not finished or were given up.
//! Pass `--apply` to queue the missing ones. Safe to re-run, also to see how far the servers are.
//!
//! Apply it after the new version has replaced every old server: an old one doesn't queue the songs it
//! publishes.
//!
//! Reads `db` from `$CONFIG_PATH` (default `config.yaml`).
//!
//! Usage:
//!   cargo run --bin mig_261230_backfill_song_audio_variants -- [--apply]

use anyhow::bail;
use hachimi_world_server::config::Config;
use hachimi_world_server::db::song_audio_variant::SongAudioVariantDao;
use hachimi_world_server::db::song_transcode_queue::SongTranscodeQueueDao;
use hachimi_world_server::mig::song_audio_variant_backfill::{enqueue, list_missing};
use serde::Deserialize;
use std::env;

#[derive(Deserialize)]
struct DatabaseConfig {
    address: String,
    username: String,
    password: String,
    database: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let mut apply = false;
    for arg in env::args().skip(1) {
        match arg.as_str() {
            "--apply" => apply = true,
            other => bail!("Unknown argument: {other}. Usage: [--apply]"),
        }
    }

    let config = Config::parse(&env::var("CONFIG_PATH").unwrap_or_else(|_| "config.yaml".to_string()))?;
    let db: DatabaseConfig = config.get_and_parse("db")?;
    let pool = sqlx::PgPool::connect(&format!(
        "postgres://{}:{}@{}/{}",
        db.username, urlencoding::encode(&db.password), db.address, db.database
    )).await?;

    println!("{} file(s) are ready.", SongAudioVariantDao::list(&pool).await?.len());
    for x in SongTranscodeQueueDao::list(&pool).await? {
        let state = if x.dead_time.is_some() { "GIVEN UP" } else { "waiting" };
        println!("  [{state}] {} {}, {} attempt(s): {}", x.song_id, x.quality, x.attempt_count, x.last_error.as_deref().unwrap_or("-"));
    }

    let missing = list_missing(&pool).await?;
    println!("{} song(s) are not queued yet:", missing.len());
    for song in &missing {
        println!("  {} {} {} ({})", song.id, song.display_id, song.title, song.file_url);
    }
    if apply {
        let ids: Vec<_> = missing.iter().map(|x| x.id).collect();
        println!("Queued {} file(s).", enqueue(&pool, &ids).await?);
    } else if !missing.is_empty() {
        println!("Dry run. Pass --apply to queue them.");
    }
    Ok(())
}
