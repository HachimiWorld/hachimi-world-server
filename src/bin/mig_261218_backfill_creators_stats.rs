//! Backfills legacy random-JMID uploaders (`jmid_prefix = NULL, active = false`) into `creators`
//! and populates derived statistics (`public_song_count`, `total_play_count`, `first_release_time`,
//! `latest_release_time`, `stats_updated_at`) for all creators.
//!
//! Dry run by default: prints a read-only summary of planned changes without writing.
//! Pass `--apply` to execute the idempotent backfill transactionally.
//!
//! Reads `db` from `$CONFIG_PATH` (default `config.yaml`).

use chrono::Utc;
use hachimi_world_server::config::Config;
use hachimi_world_server::db::creator::CreatorDao;
use serde::Deserialize;
use std::env;

#[derive(Deserialize, Clone, Debug)]
struct DatabaseConfig {
    pub address: String,
    pub username: String,
    pub password: String,
    pub database: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();
    let apply = env::args().any(|x| x == "--apply");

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
        println!("Dry run. Pass --apply to persist backfilled creators and derived statistics.");
    }

    let preview = sqlx::query!(
        r#"
        WITH public_uploaders AS (
            SELECT
                s.uploader_uid AS user_id,
                COUNT(*)::BIGINT AS song_count
            FROM songs s
            WHERE NOT s.is_private
              AND NOT s.is_hidden
            GROUP BY s.uploader_uid
        ),
        public_plays AS (
            SELECT COUNT(*)::BIGINT AS play_count
            FROM songs s
            JOIN song_plays sp ON sp.song_id = s.id
            WHERE NOT s.is_private
              AND NOT s.is_hidden
        )
        SELECT
            (SELECT COUNT(*)::BIGINT FROM creators) AS "existing_creator_rows!",
            (SELECT COUNT(*)::BIGINT FROM public_uploaders) AS "total_public_uploaders!",
            (
                SELECT COUNT(*)::BIGINT
                FROM public_uploaders pu
                LEFT JOIN creators c ON c.user_id = pu.user_id
                WHERE c.id IS NULL
            ) AS "new_null_prefix_creators!",
            (SELECT COALESCE(SUM(song_count), 0)::BIGINT FROM public_uploaders) AS "total_public_songs!",
            (SELECT play_count FROM public_plays) AS "total_public_plays!"
        "#
    )
    .fetch_one(&sql_pool)
    .await?;

    println!(
        "Planned backfill: existing_creator_rows={}, total_public_uploaders={} (new_null_prefix_creators={}), total_public_songs={}, total_public_plays={}.",
        preview.existing_creator_rows,
        preview.total_public_uploaders,
        preview.new_null_prefix_creators,
        preview.total_public_songs,
        preview.total_public_plays,
    );

    if !apply {
        println!("Dry run complete; no rows modified.");
        return Ok(());
    }

    let now = Utc::now();
    let mut tx = sql_pool.begin().await?;
    let report = CreatorDao::reconcile_all_stats(&mut tx, now).await?;
    let stamped_pending = sqlx::query!(
        "UPDATE creators SET stats_updated_at = $1 WHERE stats_updated_at IS NULL",
        now,
    )
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;

    println!(
        "Backfill complete: upserted_rows={}, zeroed_rows={}, stamped_pending_rows={}.",
        report.upserted_rows, report.zeroed_rows, stamped_pending
    );

    Ok(())
}
