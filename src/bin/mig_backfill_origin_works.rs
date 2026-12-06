//! Binds eligible public legacy `song_origin_info` rows (`origin_work_id IS NULL`, `origin_type = 0`,
//! non-hidden, non-private, with non-empty title and artist) to origin works. Rows are clustered by
//! normalized (title, artist); each cluster goes through the same matching as the free-text fallback: an
//! existing work is reused, ambiguous names are left unbound, and only text matching nothing creates
//! works and artists (`created_via = backfill`). Then `song_count` is recalculated and Meilisearch updated.
//!
//! Dry run by default: runs each cluster in a transaction that is rolled back, and prints each cluster's
//! outcome and every skipped row. Pass `--apply` to commit and update Meilisearch.
//! Each cluster commits on its own and locks like a free-text approval (merge lock shared plus its text), so the
//! site keeps running; a run that stops halfway is finished by running it again.
//! Reads `db` and `meilisearch` from the config at `$CONFIG_PATH` (default `config.yaml`).

use hachimi_world_server::config::Config;
use hachimi_world_server::search::{self, SearchClient};
use hachimi_world_server::mig::origin_backfill::{apply_backfill, plan_backfill};
use hachimi_world_server::service::origin::FreeTextResolution;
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

    let result = apply_backfill(&sql_pool, &plan, apply).await?;
    let mut matched = 0;
    let mut created = 0;
    let mut ambiguous = 0;
    for (idx, (cluster, resolution)) in plan.clusters.iter().zip(&result.resolutions).enumerate() {
        let outcome = match resolution {
            FreeTextResolution::Matched(id) => {
                matched += 1;
                format!("matched existing work #{}", id.0)
            }
            FreeTextResolution::Created { artist, .. } => {
                created += 1;
                if artist.is_some() { "new work and artist".to_string() } else { "new work".to_string() }
            }
            FreeTextResolution::Ambiguous => {
                ambiguous += 1;
                "skipped: names are ambiguous".to_string()
            }
            FreeTextResolution::NotCreated => "skipped: not created".to_string(),
        };
        println!(
            "  [CLUSTER #{idx}] {outcome}: title={:?} artist={:?} url={:?} rows={:?} songs={:?}",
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
    println!(
        "{} clusters matched existing works, {} created new ones ({} works, {} artists), {} left unbound as ambiguous; {} songs affected.",
        matched,
        created,
        result.created_work_ids.len(),
        result.created_artist_ids.len(),
        ambiguous,
        result.affected_song_ids.len()
    );
    if !apply {
        println!("Dry run: rolled back.");
        return Ok(());
    }
    let applied = result;

    if let Ok(meili_cfg) = config.get_and_parse::<MeilisearchConfig>("meilisearch") {
        let client = meilisearch_sdk::client::Client::new(&meili_cfg.host, Some(&meili_cfg.api_key))?;
        let search_client = SearchClient::new(client, "");
        search::origin_artist::add_or_replace_documents(
            &search_client,
            &sql_pool,
            &applied.affected_artist_ids,
        )
        .await?;
        search::origin_work::add_or_replace_documents(
            &search_client,
            &sql_pool,
            &applied.affected_work_ids,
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
