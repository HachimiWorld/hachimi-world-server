//! Backfills historical `user_daily_activity` (from `song_plays`) and derived `daily_metrics`
//! rows across `Asia/Shanghai` natural days.
//!
//! Dry run by default: prints the resolved date range and estimated row counts without writing.
//! Pass `--apply` to execute the idempotent backfill. Optional flags:
//! - `--from YYYY-MM-DD` (inclusive `Asia/Shanghai` start date)
//! - `--to YYYY-MM-DD` (inclusive `Asia/Shanghai` end date)
//!
//! Reads `db` from `$CONFIG_PATH` (default `config.yaml`).

use chrono::NaiveDate;
use hachimi_world_server::config::Config;
use hachimi_world_server::mig::daily_activity_backfill::{apply_backfill, plan_backfill};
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
        println!("Dry run. Pass --apply to persist user_daily_activity and daily_metrics.");
    }

    let Some(plan) = plan_backfill(&sql_pool, from, to).await? else {
        println!("No historical records found in source tables; nothing to backfill.");
        return Ok(());
    };

    println!(
        "Planned backfill for Asia/Shanghai dates {}..={} ({} days); ~{} distinct (date, user_id) play rows to merge.",
        plan.from, plan.to, plan.total_days, plan.estimated_user_play_days
    );

    if !apply {
        println!("Dry run complete; no rows modified.");
        return Ok(());
    }

    let summary = apply_backfill(&sql_pool, &plan).await?;
    println!(
        "Backfill complete: merged {} user_daily_activity rows, rolled up {} daily_metrics rows ({}..={}).",
        summary.user_activity_rows_affected, summary.days_rolled_up, summary.from, summary.to
    );
    for m in &summary.sample_metrics {
        println!(
            "  {} -> dau={}, play_dau={}, anon_play_dau={}, total_plays={}, new_users={}, new_songs={}, new_comments={}, new_moments={}",
            m.metric_date,
            m.dau,
            m.play_dau,
            m.anonymous_play_dau,
            m.total_plays,
            m.new_users,
            m.new_songs,
            m.new_comments,
            m.new_moments,
        );
    }

    Ok(())
}
