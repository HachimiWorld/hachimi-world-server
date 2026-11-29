//! Clusters eligible public legacy `song_origin_info` rows (`origin_work_id IS NULL`,
//! `origin_type = 0`, non-hidden, non-private, with non-empty title and artist) into
//! `origin_works` and `origin_artists` (`status = 1`), backfills `song_origin_info.origin_work_id`,
//! recalculates `song_count`, and indexes new documents in Meilisearch.
//!
//! Dry run by default: prints every planned cluster and every skipped row with skip reasons.
//! Pass `--apply` to execute database writes and Meilisearch updates.
//! Reads `db` and `meilisearch` from the config at `$CONFIG_PATH` (default `config.yaml`).

use hachimi_world_server::config::Config;
use hachimi_world_server::search::{self, SearchClient};
use hachimi_world_server::service::origin::backfill::{apply_backfill, plan_backfill};
use serde::Deserialize;
use std::collections::HashSet;
use std::env;

#[derive(Deserialize, Clone, Debug)]
struct DatabaseConfig {
    pub address: String,
    pub username: String,
    pub password: String,
    pub database: String,
}

#[derive(Deserialize, Clone, Debug)]
struct MeilisearchConfig {
    pub host: String,
    pub api_key: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let apply = env::args().any(|x| x == "--apply");
    let config = Config::parse(env::var("CONFIG_PATH").unwrap_or_else(|_| String::from("config.yaml")))?;
    let db: DatabaseConfig = config.get_and_parse("db")?;
    let sql_pool = sqlx::PgPool::connect(&format!(
        "postgres://{}:{}@{}/{}",
        db.username,
        urlencoding::encode(&db.password),
        db.address,
        db.database
    ))
    .await?;

    if !apply {
        println!("Dry run. Pass --apply to backfill origin works and artists.");
    }

    let plan = plan_backfill(&sql_pool).await?;
    let distinct_artists: HashSet<&str> = plan
        .clusters
        .iter()
        .map(|c| c.key_artist.as_str())
        .collect();
    let total_rows: usize = plan.clusters.iter().map(|c| c.origin_row_ids.len()).sum();

    println!(
        "Planned {} eligible rows across {} work clusters and {} artist clusters; skipped {} rows.",
        total_rows,
        plan.clusters.len(),
        distinct_artists.len(),
        plan.skipped.len()
    );

    if !apply {
        for (idx, cluster) in plan.clusters.iter().enumerate() {
            println!(
                "  [CLUSTER #{idx}] title={:?} artist={:?} url={:?} rows={:?} songs={:?}",
                cluster.canonical_title,
                cluster.canonical_artist,
                cluster.reference_url,
                cluster.origin_row_ids,
                cluster.song_display_ids
            );
        }
        for row in &plan.skipped {
            println!(
                "  [SKIP] origin_row={} song={} ({}) origin_type={} title={:?} artist={:?} reason={}",
                row.origin_row_id,
                row.song_display_id,
                row.song_id.0,
                row.origin_type,
                row.origin_title,
                row.origin_artist,
                row.reason
            );
        }
        return Ok(());
    }

    let applied = apply_backfill(&sql_pool, &plan).await?;
    println!(
        "Backfilled {} origin works and {} origin artists across {} songs.",
        applied.created_work_ids.len(),
        applied.created_artist_ids.len(),
        applied.affected_song_ids.len()
    );

    if let Ok(meili_cfg) = config.get_and_parse::<MeilisearchConfig>("meilisearch") {
        let client = meilisearch_sdk::client::Client::new(&meili_cfg.host, Some(&meili_cfg.api_key))?;
        let search_client = SearchClient::new(client, "");
        search::origin_artist::add_or_replace_documents(
            &search_client,
            &sql_pool,
            &applied.created_artist_ids,
        )
        .await?;
        search::origin_work::add_or_replace_documents(
            &search_client,
            &sql_pool,
            &applied.created_work_ids,
        )
        .await?;
        search::song::add_or_replace_document(
            &search_client,
            &sql_pool,
            &applied.affected_song_ids,
        )
        .await?;
        println!("Indexed backfilled origin entities and updated affected songs in Meilisearch.");
    }

    Ok(())
}
