//! Backfills derived JPEG song covers (`{key}.jpg`) in R2 for existing songs and pending
//! publishing reviews. Designed to be idempotent (`FileHost::exists` skip), bounded-concurrency,
//! and safe to re-run after partial failures.

use crate::file_hosting::FileHost;
use crate::service::upload::{derived_jpeg_key, transcode_cover_to_derived_jpeg};
use anyhow::Context;
use futures::stream::{self, StreamExt};
use sqlx::PgPool;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Copy)]
pub struct BackfillOptions {
    pub apply: bool,
    pub concurrency: usize,
}

#[derive(Debug, Clone)]
pub struct CoverPlan {
    pub total_urls: usize,
    pub keys: Vec<String>,
    pub skipped_non_hosted: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BackfillSummary {
    pub total_urls: usize,
    pub unique_keys: usize,
    pub skipped_non_hosted: usize,
    pub skipped_exists: usize,
    pub generated: usize,
    pub would_generate: usize,
    pub failed: usize,
    pub failures: Vec<(String, String)>,
}

enum KeyOutcome {
    SkippedExists,
    WouldGenerate,
    Generated,
    Failed(String),
}

/// Collects distinct cover URLs from `songs` and pending (`status = 0`) `song_publishing_reviews`.
pub async fn collect_song_cover_urls(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    let song_urls: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT cover_art_url FROM songs WHERE cover_art_url IS NOT NULL AND cover_art_url <> ''",
    )
    .fetch_all(pool)
    .await?;

    let review_urls: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT data->'song_info'->>'cover_art_url'
         FROM song_publishing_reviews
         WHERE status = 0
           AND data->'song_info'->>'cover_art_url' IS NOT NULL
           AND data->'song_info'->>'cover_art_url' <> ''",
    )
    .fetch_all(pool)
    .await?;

    let mut seen = HashSet::with_capacity(song_urls.len() + review_urls.len());
    let mut urls = Vec::with_capacity(song_urls.len() + review_urls.len());
    for url in song_urls.into_iter().chain(review_urls) {
        if seen.insert(url.clone()) {
            urls.push(url);
        }
    }
    Ok(urls)
}

/// Resolves hosted R2 keys from cover URLs, deduplicating keys and recording non-hosted URLs.
pub fn plan_cover_keys(file_host: &dyn FileHost, urls: &[String]) -> CoverPlan {
    let mut keys = BTreeSet::new();
    let mut skipped_non_hosted = Vec::new();
    for url in urls {
        match file_host.key_from_public_url(url) {
            Some(key) => {
                keys.insert(key);
            }
            None => skipped_non_hosted.push(url.clone()),
        }
    }
    CoverPlan {
        total_urls: urls.len(),
        keys: keys.into_iter().collect(),
        skipped_non_hosted,
    }
}

/// Runs the backfill (or dry-run) with bounded concurrency. Each key is processed independently
/// so one failure does not abort the batch.
pub async fn run_backfill(
    file_host: Arc<dyn FileHost>,
    plan: &CoverPlan,
    opts: BackfillOptions,
) -> BackfillSummary {
    let total = plan.keys.len();
    let concurrency = opts.concurrency.max(1);
    let mut summary = BackfillSummary {
        total_urls: plan.total_urls,
        unique_keys: total,
        skipped_non_hosted: plan.skipped_non_hosted.len(),
        ..Default::default()
    };

    let mut stream = stream::iter(plan.keys.iter().cloned().enumerate())
        .map(|(idx, primary_key)| {
            let file_host = Arc::clone(&file_host);
            async move {
                let outcome = process_one(file_host.as_ref(), &primary_key, idx + 1, total, opts.apply).await;
                (primary_key, outcome)
            }
        })
        .buffer_unordered(concurrency);

    while let Some((primary_key, outcome)) = stream.next().await {
        match outcome {
            KeyOutcome::SkippedExists => summary.skipped_exists += 1,
            KeyOutcome::WouldGenerate => summary.would_generate += 1,
            KeyOutcome::Generated => summary.generated += 1,
            KeyOutcome::Failed(err) => {
                summary.failed += 1;
                summary.failures.push((primary_key, err));
            }
        }
    }

    summary
}

async fn process_one(
    file_host: &dyn FileHost,
    primary_key: &str,
    pos: usize,
    total: usize,
    apply: bool,
) -> KeyOutcome {
    let derived_key = derived_jpeg_key(primary_key);
    match file_host.exists(&derived_key).await {
        Ok(true) => {
            println!("[{pos}/{total}] [SKIP] {derived_key} already exists");
            return KeyOutcome::SkippedExists;
        }
        Ok(false) => {}
        Err(e) => {
            let msg = format!("head {derived_key}: {e:#}");
            eprintln!("[{pos}/{total}] [FAIL] {primary_key}: {msg}");
            return KeyOutcome::Failed(msg);
        }
    }

    if !apply {
        println!("[{pos}/{total}] [WOULD GENERATE] {primary_key} -> {derived_key}");
        return KeyOutcome::WouldGenerate;
    }

    let raw = match file_host.download(primary_key).await {
        Ok(b) => b,
        Err(e) => {
            let msg = format!("download {primary_key}: {e:#}");
            eprintln!("[{pos}/{total}] [FAIL] {primary_key}: {msg}");
            return KeyOutcome::Failed(msg);
        }
    };

    let jpeg = match tokio::task::spawn_blocking(move || transcode_cover_to_derived_jpeg(&raw))
        .await
        .context("transcode task panicked")
        .and_then(|r| r)
    {
        Ok(j) => j,
        Err(e) => {
            let msg = format!("transcode {primary_key}: {e:#}");
            eprintln!("[{pos}/{total}] [FAIL] {primary_key}: {msg}");
            return KeyOutcome::Failed(msg);
        }
    };

    let jpeg_len = jpeg.len();
    if let Err(e) = file_host.upload(jpeg.into(), &derived_key).await {
        let msg = format!("upload {derived_key}: {e:#}");
        eprintln!("[{pos}/{total}] [FAIL] {primary_key}: {msg}");
        return KeyOutcome::Failed(msg);
    }

    println!("[{pos}/{total}] [OK] {primary_key} -> {derived_key} ({jpeg_len} bytes)");
    KeyOutcome::Generated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_hosting::{MockFileHost, UploadResult};
    use aws_sdk_s3::operation::put_object::PutObjectOutput;
    use bytes::Bytes;
    use image::{ImageBuffer, ImageFormat, Rgb};
    use std::collections::HashMap;
    use std::io::Cursor;
    use std::sync::Mutex;

    fn make_webp_bytes(w: u32, h: u32) -> Bytes {
        let img = ImageBuffer::from_fn(w, h, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 64])
        });
        let dyn_img = image::DynamicImage::ImageRgb8(img);
        webp::Encoder::from_image(&dyn_img)
            .unwrap()
            .encode(90.0)
            .to_vec()
            .into()
    }

    fn memory_file_host(initial: Vec<(&str, Bytes)>) -> (Arc<MockFileHost>, Arc<Mutex<HashMap<String, Bytes>>>) {
        let store = Arc::new(Mutex::new(
            initial
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<HashMap<String, Bytes>>(),
        ));
        let mut mock = MockFileHost::new();
        mock.expect_key_from_public_url().returning(|url| {
            url.strip_prefix("https://cdn.example.com/")
                .filter(|k| !k.is_empty())
                .map(str::to_string)
        });
        mock.expect_exists().returning({
            let store = store.clone();
            move |key| {
                let exists = store.lock().unwrap().contains_key(key);
                Box::pin(async move { Ok(exists) })
            }
        });
        mock.expect_download().returning({
            let store = store.clone();
            move |key| {
                let data = store.lock().unwrap().get(key).cloned();
                let key = key.to_string();
                Box::pin(async move { data.ok_or_else(|| anyhow::anyhow!("missing {key}")) })
            }
        });
        mock.expect_upload().returning({
            let store = store.clone();
            move |bytes, key| {
                store.lock().unwrap().insert(key.to_string(), bytes);
                let key = key.to_string();
                Box::pin(async move {
                    Ok(UploadResult {
                        output: PutObjectOutput::builder().build(),
                        public_url: format!("https://cdn.example.com/{key}"),
                    })
                })
            }
        });
        (Arc::new(mock), store)
    }

    #[test]
    fn test_plan_cover_keys_deduplicates_and_filters_non_hosted() {
        let (host, _) = memory_file_host(vec![]);
        let urls = vec![
            "https://cdn.example.com/images/cover/bbb.webp".to_string(),
            "https://cdn.example.com/images/cover/aaa.webp".to_string(),
            "https://cdn.example.com/images/cover/aaa.webp".to_string(),
            "https://other.example.net/cover.png".to_string(),
        ];
        let plan = plan_cover_keys(host.as_ref(), &urls);
        assert_eq!(plan.total_urls, 4);
        assert_eq!(
            plan.keys,
            vec![
                "images/cover/aaa.webp".to_string(),
                "images/cover/bbb.webp".to_string(),
            ]
        );
        assert_eq!(
            plan.skipped_non_hosted,
            vec!["https://other.example.net/cover.png".to_string()]
        );
    }

    #[tokio::test]
    async fn test_run_backfill_dry_run_checks_exists_without_writing() {
        let (host, store) = memory_file_host(vec![
            ("images/cover/existing.webp", make_webp_bytes(64, 64)),
            ("images/cover/existing.webp.jpg", Bytes::from_static(b"already")),
            ("images/cover/missing.webp", make_webp_bytes(64, 64)),
        ]);
        let plan = CoverPlan {
            total_urls: 2,
            keys: vec![
                "images/cover/existing.webp".to_string(),
                "images/cover/missing.webp".to_string(),
            ],
            skipped_non_hosted: vec![],
        };

        let summary = run_backfill(
            host,
            &plan,
            BackfillOptions {
                apply: false,
                concurrency: 4,
            },
        )
        .await;

        assert_eq!(summary.skipped_exists, 1);
        assert_eq!(summary.would_generate, 1);
        assert_eq!(summary.generated, 0);
        assert_eq!(summary.failed, 0);
        assert!(!store.lock().unwrap().contains_key("images/cover/missing.webp.jpg"));
    }

    #[tokio::test]
    async fn test_run_backfill_apply_generates_missing_and_is_idempotent_on_rerun() {
        let (host, store) = memory_file_host(vec![
            ("images/cover/a.webp", make_webp_bytes(1200, 600)),
            ("images/cover/b.webp", make_webp_bytes(100, 100)),
            ("images/cover/b.webp.jpg", Bytes::from_static(b"sentinel")),
        ]);
        let plan = CoverPlan {
            total_urls: 2,
            keys: vec![
                "images/cover/a.webp".to_string(),
                "images/cover/b.webp".to_string(),
            ],
            skipped_non_hosted: vec![],
        };

        let first = run_backfill(
            host.clone(),
            &plan,
            BackfillOptions {
                apply: true,
                concurrency: 2,
            },
        )
        .await;
        assert_eq!(first.skipped_exists, 1);
        assert_eq!(first.generated, 1);
        assert_eq!(first.failed, 0);

        let jpeg_bytes = store.lock().unwrap().get("images/cover/a.webp.jpg").unwrap().clone();
        let decoded = image::ImageReader::new(Cursor::new(&jpeg_bytes))
            .with_guessed_format()
            .unwrap();
        assert_eq!(decoded.format(), Some(ImageFormat::Jpeg));
        let img = decoded.decode().unwrap();
        assert_eq!((img.width(), img.height()), (1024, 512));
        // Existing derived JPEG was untouched
        assert_eq!(
            store.lock().unwrap().get("images/cover/b.webp.jpg").unwrap().as_ref(),
            b"sentinel"
        );

        let second = run_backfill(
            host,
            &plan,
            BackfillOptions {
                apply: true,
                concurrency: 2,
            },
        )
        .await;
        assert_eq!(second.skipped_exists, 2);
        assert_eq!(second.generated, 0);
        assert_eq!(second.failed, 0);
    }

    #[tokio::test]
    async fn test_run_backfill_continues_after_single_item_failure() {
        let (host, store) = memory_file_host(vec![
            ("images/cover/ok.webp", make_webp_bytes(200, 200)),
        ]);
        let plan = CoverPlan {
            total_urls: 2,
            keys: vec![
                "images/cover/missing_primary.webp".to_string(),
                "images/cover/ok.webp".to_string(),
            ],
            skipped_non_hosted: vec![],
        };

        let summary = run_backfill(
            host,
            &plan,
            BackfillOptions {
                apply: true,
                concurrency: 2,
            },
        )
        .await;
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.generated, 1);
        assert_eq!(summary.failures.len(), 1);
        assert_eq!(summary.failures[0].0, "images/cover/missing_primary.webp");
        assert!(store.lock().unwrap().contains_key("images/cover/ok.webp.jpg"));
    }
}
