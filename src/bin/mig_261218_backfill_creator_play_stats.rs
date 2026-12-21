//! Backfills derived `song_play_daily_stats`, `song_play_daily_source_stats`, and
//! `song_play_daily_rollup_dates` rows across historical `Asia/Shanghai` natural days.
//!
//! Dry run by default. Pass `--apply` to persist the idempotent rollup. Optional flags:
//! - `--from YYYY-MM-DD` (inclusive `Asia/Shanghai` start date)
//! - `--to YYYY-MM-DD` (inclusive `Asia/Shanghai` end date, clamped to `<= yesterday`)
//!
//! Reads `db` from `$CONFIG_PATH` (default `config.yaml`).

use chrono::NaiveDate;
use hachimi_world_server::config::Config;
use hachimi_world_server::mig::creator_play_stats_backfill::{apply_backfill, plan_backfill};
use serde::Deserialize;
use std::env;

#[derive(Deserialize, Clone, Debug)]
struct DatabaseConfig {
    pub address: String,
    pub username: String,
    pub password: String,
    pub database: String,
}

fn parse_date_arg(args: &[String], flag: &str) -> anyhow::Result<Option<NaiveDate>> {
    let Some(pos) = args.iter().position(|a| a == flag) else {
        return Ok(None);
    };
    let raw = args
        .get(pos + 1)
        .ok_or_else(|| anyhow::anyhow!("Missing value after {flag} (expected YYYY-MM-DD)"))?;
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|e| anyhow::anyhow!("Invalid date for {flag} ({raw:?}): {e}"))?;
    Ok(Some(date))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let args: Vec<String> = env::args().collect();
    let apply = args.iter().any(|x| x == "--apply");
    let from = parse_date_arg(&args, "--from")?;
    let to = parse_date_arg(&args, "--to")?;

    let config_path = env::var("CONFIG_PATH").unwrap_or_else(|_| String::from("config.yaml"));
    let config = Config::parse(config_path)?;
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
        println!("Dry run. Pass --apply to persist song_play_daily_stats and song_play_daily_source_stats.");
    }

    let Some(plan) = plan_backfill(&sql_pool, from, to).await? else {
        println!("No historical song_plays before today found; nothing to backfill.");
        return Ok(());
    };

    println!(
        "Planned creator play stats backfill for Asia/Shanghai dates {}..={} ({} days); ~{} (date, song_id) rows.",
        plan.from, plan.to, plan.total_days, plan.estimated_song_days
    );

    if !apply {
        println!("Dry run complete; no rows modified.");
        return Ok(());
    }

    let summary = apply_backfill(&sql_pool, &plan).await?;
    println!(
        "Backfill complete: marked {} days ({}..={}), wrote {} song_play_daily_stats rows and {} song_play_daily_source_stats rows.",
        summary.days_marked,
        summary.from,
        summary.to,
        summary.song_rows_written,
        summary.source_rows_written,
    );
    Ok(())
}
