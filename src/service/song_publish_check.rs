//! Asynchronous machine content checks for song publish (`TYPE_CREATE`) and modify
//! (`TYPE_MODIFY`) reviews.
//!
//! Check state lives directly on `song_publishing_review` (`check_status`, `check_data`). Each
//! review checks up to 3 subjects in parallel (`song.metadata`, `song.lyrics`, `song.cover`) once:
//! flagged or failed checks stay in the manual review queue and are never exposed to ordinary
//! authors; non-audio `TYPE_MODIFY` reviews on unhidden songs auto-approve when all checks pass.

use crate::db::song::{Song, SongDao};
use crate::db::song_publishing_review::{
    self, SongPublishingReview, SongPublishingReviewDao,
};
pub use crate::db::song_publishing_review::{
    FieldFlaggedReason, PublishContentCheckStatus, ReviewCheckData, SongReviewCheckField,
};
use crate::db::user::UserId;
use crate::db::CrudDao;
use crate::file_hosting::FileHost;
use crate::service::content_check::{
    Checked, ContentChecker, Verdict, SUBJECT_SONG_COVER, SUBJECT_SONG_LYRICS, SUBJECT_SONG_METADATA,
};
use crate::service::publish::{
    self, can_auto_approve_modify, ApprovalActor, ApproveOutcome, InternalSongPublishReviewData,
};
use crate::service::upload;
use crate::util::IsBlank;
use crate::web::state::AppState;
use chrono::{DateTime, Utc};
use futures::future::join_all;
use metrics::{counter, gauge};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::sync::OnceLock;
use std::time::Instant;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10);
const RUN_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);
const BATCH_SIZE: i64 = 10;
const LOCK_NAME: &str = "song_publish_check:run";
const LYRICS_MAX_CHARS: usize = 3_500;

static WORKER_WAKE: Notify = Notify::const_new();

/// Wakes the background worker immediately after a review is committed.
/// @since 261215
pub fn wake_worker() {
    WORKER_WAKE.notify_one();
}

fn subject_of(field: SongReviewCheckField) -> &'static str {
    match field {
        SongReviewCheckField::Metadata => SUBJECT_SONG_METADATA,
        SongReviewCheckField::Lyrics => SUBJECT_SONG_LYRICS,
        SongReviewCheckField::Cover => SUBJECT_SONG_COVER,
    }
}

/// Lightweight check summary returned in contributor review lists (`page_contributor`).
/// @since 261215
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishReviewContentCheckSummary {
    pub status: PublishContentCheckStatus,
    pub flagged_fields: Vec<SongReviewCheckField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errored_fields: Vec<SongReviewCheckField>,
    pub checked_at: Option<DateTime<Utc>>,
}

/// Full check detail returned only to contributors on `review/detail` (never to regular authors).
/// @since 261215
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishReviewContentCheckDetail {
    pub status: PublishContentCheckStatus,
    pub flagged_fields: Vec<SongReviewCheckField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errored_fields: Vec<SongReviewCheckField>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flagged_reasons: Vec<FieldFlaggedReason>,
    pub checked_at: Option<DateTime<Utc>>,
}

impl PublishReviewContentCheckDetail {
    pub fn from_review(review: &SongPublishingReview) -> Option<Self> {
        let status = review.parsed_check_status()?;
        let data = review.parsed_check_data();
        Some(Self {
            status,
            flagged_fields: data.flagged_reasons.iter().map(|r| r.field).collect(),
            errored_fields: data.errored_fields,
            flagged_reasons: data.flagged_reasons,
            checked_at: data.done_time,
        })
    }
}

impl PublishReviewContentCheckSummary {
    pub fn from_review(review: &SongPublishingReview) -> Option<Self> {
        let d = PublishReviewContentCheckDetail::from_review(review)?;
        Some(Self {
            status: d.status,
            flagged_fields: d.flagged_fields,
            errored_fields: d.errored_fields,
            checked_at: d.checked_at,
        })
    }
}

/// Starts the background worker loop (`Notify` wakeup + polling fallback).
/// @since 261215
pub fn start_worker(state: AppState, cancel_token: CancellationToken) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last_reported: Option<Instant> = None;
        loop {
            let polled = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                _ = WORKER_WAKE.notified() => false,
                _ = tokio::time::sleep(POLL_INTERVAL) => true,
            };
            if let Err(e) = run(&state, Utc::now()).await {
                error!("Failed to run song publish content checks: {e:?}");
            }
            if polled || last_reported.is_none_or(|t| t.elapsed() >= POLL_INTERVAL) {
                if let Err(e) = report_pending(&state.sql_pool, Utc::now()).await {
                    error!("Failed to report pending song publish content checks: {e:?}");
                }
                last_reported = Some(Instant::now());
            }
        }
    })
}

fn record_settled(review_type: i32, outcome: &'static str) {
    let type_label = match review_type {
        song_publishing_review::TYPE_CREATE => "create",
        song_publishing_review::TYPE_MODIFY => "modify",
        _ => "unknown",
    };
    counter!("song_publish_check_settled_total", "type" => type_label, "outcome" => outcome).increment(1);
}

pub async fn report_pending(pool: &PgPool, now: DateTime<Utc>) -> sqlx::Result<()> {
    let summary = SongPublishingReviewDao::summarize_by_status_and_check_status(
        pool,
        song_publishing_review::STATUS_PENDING,
        PublishContentCheckStatus::Pending.as_str(),
    )
    .await?;
    let oldest = summary
        .oldest_time
        .map(|t| (now - t).num_seconds().max(0) as f64)
        .unwrap_or(0.0);
    gauge!("song_publish_check_pending").set(summary.count as f64);
    gauge!("song_publish_check_oldest_pending_seconds").set(oldest);
    Ok(())
}

/// Processes pending checks up to [RUN_BUDGET]. Safe to call directly in tests.
/// @since 261215
pub async fn run(state: &AppState, now: DateTime<Utc>) -> anyhow::Result<usize> {
    if !SongPublishingReviewDao::exists_by_status_and_check_status(
        &state.sql_pool,
        song_publishing_review::STATUS_PENDING,
        PublishContentCheckStatus::Pending.as_str(),
    )
    .await?
    {
        return Ok(0);
    }
    let Some(_guard) = state.red_lock.try_lock(LOCK_NAME).await? else {
        return Ok(0);
    };

    let started = Instant::now();
    let mut processed = 0;
    loop {
        let due = SongPublishingReviewDao::list_by_status_and_check_status(
            &state.sql_pool,
            song_publishing_review::STATUS_PENDING,
            PublishContentCheckStatus::Pending.as_str(),
            BATCH_SIZE,
        )
        .await?;
        let batch_len = due.len();
        for review in due {
            if started.elapsed() >= RUN_BUDGET {
                return Ok(processed);
            }
            let (review_id, revision) = (review.id, review.revision);
            if let Err(e) = process_one(state, review, now).await {
                error!(review_id, revision, "Unexpected error processing song check: {e:?}");
                let _ = settle_check(
                    &state.sql_pool,
                    review_id,
                    revision,
                    PublishContentCheckStatus::Failed,
                    ReviewCheckData {
                        done_time: Some(now),
                        last_error: Some(format!("{e:#}")),
                        ..Default::default()
                    },
                )
                .await;
            }
            processed += 1;
        }
        if (batch_len as i64) < BATCH_SIZE {
            return Ok(processed);
        }
    }
}

async fn process_one(
    state: &AppState,
    review: SongPublishingReview,
    now: DateTime<Utc>,
) -> anyhow::Result<()> {
    let pool = &state.sql_pool;

    let Some(checker) = state.content_checker.as_deref() else {
        return settle_check(
            pool,
            review.id,
            review.revision,
            PublishContentCheckStatus::Skipped,
            ReviewCheckData {
                done_time: Some(now),
                last_error: Some("content check disabled".to_string()),
                ..Default::default()
            },
        )
        .await;
    };

    let data: InternalSongPublishReviewData = match serde_json::from_value(review.data.clone()) {
        Ok(d) => d,
        Err(e) => {
            return settle_check(
                pool,
                review.id,
                review.revision,
                PublishContentCheckStatus::Failed,
                ReviewCheckData {
                    done_time: Some(now),
                    last_error: Some(format!("unreadable review snapshot: {e}")),
                    ..Default::default()
                },
            )
            .await;
        }
    };

    let orig_song = if review.r#type == song_publishing_review::TYPE_MODIFY {
        match SongDao::get_by_id(pool, data.song_info.id).await? {
            Some(song) => Some(song),
            None => {
                return settle_check(
                    pool,
                    review.id,
                    review.revision,
                    PublishContentCheckStatus::Failed,
                    ReviewCheckData {
                        done_time: Some(now),
                        last_error: Some("target song not found".to_string()),
                        ..Default::default()
                    },
                )
                .await;
            }
        }
    } else {
        None
    };

    let target_id = orig_song.as_ref().map(|s| s.id.0);
    let tasks = collect_tasks(orig_song.as_ref(), &data);

    // Run metadata, lyrics, and cover checks concurrently outside any DB lock.
    let outcomes = join_all(tasks.iter().map(|t| {
        run_task(pool, checker, state.file_host.as_ref(), review.user_id, target_id, t)
    }))
    .await;

    let mut check_data = ReviewCheckData {
        done_time: Some(now),
        ..Default::default()
    };
    for outcome in outcomes {
        if let Some(id) = outcome.check_id {
            check_data.content_check_ids.push(id);
        }
        match outcome.result {
            TaskResult::Pass => {}
            TaskResult::Flagged(blocked_by) => {
                check_data.flagged_reasons.push(FieldFlaggedReason { field: outcome.field, blocked_by });
            }
            TaskResult::Error(msg) => {
                check_data.errored_fields.push(outcome.field);
                check_data.last_error.get_or_insert(msg);
            }
        }
    }

    if !check_data.flagged_reasons.is_empty() {
        return settle_check(pool, review.id, review.revision, PublishContentCheckStatus::Flagged, check_data).await;
    }
    if !check_data.errored_fields.is_empty() {
        return settle_check(pool, review.id, review.revision, PublishContentCheckStatus::Failed, check_data).await;
    }

    // All checks passed: auto-approve eligible TYPE_MODIFY, otherwise mark `passed` for manual review.
    if orig_song.as_ref().is_some_and(|orig| can_auto_approve_modify(orig, &data)) {
        match publish::approve_review(
            state,
            review.id,
            ApprovalActor::AutoModeration {
                expected_revision: review.revision,
                check_data: check_data.clone(),
                now,
            },
        )
        .await
        .map_err(|e| match e {
            crate::web::result::WebError::Internal(err) => err,
            crate::web::result::WebError::Business(b) => anyhow::anyhow!("{}: {}", b.code, b.msg),
        })? {
            ApproveOutcome::Approved { .. } => {
                record_settled(review.r#type, "auto_approved");
                return Ok(());
            }
            ApproveOutcome::AutoApproveSkipped { reason } => match reason {
                "review_not_found" | "review_already_closed" | "revision_mismatch" | "check_already_settled" => {
                    return Ok(());
                }
                _ => {
                    check_data.last_error = Some(format!("skipped auto-approve: {reason}"));
                    return settle_check(pool, review.id, review.revision, PublishContentCheckStatus::Passed, check_data).await;
                }
            },
        }
    }

    settle_check(pool, review.id, review.revision, PublishContentCheckStatus::Passed, check_data).await
}

/// Saves terminal check state directly on `song_publishing_review` under `FOR UPDATE`, guarded by
/// `status = STATUS_PENDING`, `revision`, and `check_status = Pending`.
async fn settle_check(
    pool: &PgPool,
    review_id: i64,
    expected_revision: i32,
    new_status: PublishContentCheckStatus,
    check_data: ReviewCheckData,
) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    let Some(mut review) = SongPublishingReviewDao::get_by_id_for_update(&mut *tx, review_id).await? else {
        tx.rollback().await?;
        return Ok(());
    };
    if review.status != song_publishing_review::STATUS_PENDING
        || review.revision != expected_revision
        || review.parsed_check_status() != Some(PublishContentCheckStatus::Pending)
    {
        tx.rollback().await?;
        return Ok(());
    }

    review.set_check_state(new_status, &check_data)?;
    SongPublishingReviewDao::update_by_id(&mut *tx, &review).await?;
    tx.commit().await?;

    let outcome = new_status.as_str();
    info!(review_id, revision = expected_revision, outcome, errored = ?check_data.errored_fields, reason = ?check_data.last_error, "Song publish check settled");
    record_settled(review.r#type, outcome);
    Ok(())
}

// ---------------------------------------------------------------------------
// Task collection (3 subjects: song.metadata, song.lyrics, song.cover)
// ---------------------------------------------------------------------------

struct CheckTask {
    field: SongReviewCheckField,
    kind: TaskKind,
}

enum TaskKind {
    Text(String),
    ImageUrl(String),
    PrecheckError(String),
}

fn collect_tasks(orig: Option<&Song>, data: &InternalSongPublishReviewData) -> Vec<CheckTask> {
    let mut tasks = Vec::new();
    let info = &data.song_info;

    // 1. song.metadata
    let mut meta = Vec::new();
    let push_meta = |meta: &mut Vec<String>, label: &str, val: &str| {
        if !val.is_blank() {
            meta.push(format!("{label}: {}", val.trim()));
        }
    };
    if orig.is_none_or(|s| s.title != info.title) {
        push_meta(&mut meta, "标题", &info.title);
    }
    if orig.is_none_or(|s| s.subtitle != info.subtitle) {
        push_meta(&mut meta, "副标题", &info.subtitle);
    }
    if orig.is_none_or(|s| s.description != info.description) {
        push_meta(&mut meta, "简介", &info.description);
    }
    for tag in &data.song_tags {
        let mut s = tag.name.trim().to_string();
        if let Some(d) = tag.description.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            s.push_str(&format!(": {d}"));
        }
        push_meta(&mut meta, "标签", &s);
    }
    for crew in &data.song_production_crew {
        let role = crew.role.trim();
        let name = crew.uid.is_none().then(|| crew.person_name.as_deref().map(str::trim).filter(|s| !s.is_empty())).flatten();
        let entry = match (role.is_empty(), name) {
            (false, Some(n)) => format!("{role}: {n}"),
            (false, None) => role.to_string(),
            (true, Some(n)) => n.to_string(),
            (true, None) => continue,
        };
        push_meta(&mut meta, "创作人员", &entry);
    }
    for link in &data.song_external_links {
        push_meta(&mut meta, "外链", &format!("{}: {}", link.platform.trim(), link.url.trim()));
    }
    for o in data.song_origin_infos.iter().filter(|o| o.origin_work_id.is_none() && o.origin_song_id.is_none()) {
        let parts: Vec<&str> = [o.origin_title.as_deref(), o.origin_artist.as_deref(), o.origin_url.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            push_meta(&mut meta, "原曲", &parts.join(" / "));
        }
    }
    if !meta.is_empty() {
        tasks.push(CheckTask { field: SongReviewCheckField::Metadata, kind: TaskKind::Text(meta.join("\n")) });
    }

    // 2. song.lyrics: strip LRC time tags; <= 3,500 chars single shot, > 3,500 routes to manual review
    if orig.is_none_or(|s| s.lyrics != info.lyrics) {
        let text = strip_lrc_timestamps(&info.lyrics);
        if !text.is_blank() {
            let len = text.chars().count();
            let kind = if len <= LYRICS_MAX_CHARS {
                TaskKind::Text(text)
            } else {
                TaskKind::PrecheckError(format!("lyrics length ({len}) exceeds limit ({LYRICS_MAX_CHARS})"))
            };
            tasks.push(CheckTask { field: SongReviewCheckField::Lyrics, kind });
        }
    }

    // 3. song.cover
    if orig.is_none_or(|s| s.cover_art_url != info.cover_art_url) && !info.cover_art_url.is_blank() {
        tasks.push(CheckTask { field: SongReviewCheckField::Cover, kind: TaskKind::ImageUrl(info.cover_art_url.clone()) });
    }

    tasks
}

/// Strips `[mm:ss(.fff)]` and `<mm:ss(.fff)>` time tags while keeping header tags (`[ti:]`, `[by:]`, etc.).
fn strip_lrc_timestamps(raw: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?:\[\d{1,3}:\d{2}(?:[.:]\d{1,3})?\]|<\d{1,3}:\d{2}(?:[.:]\d{1,3})?>)")
            .expect("valid LRC regex")
    });
    raw.lines()
        .map(|l| re.replace_all(l, "").trim().to_string())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

// ---------------------------------------------------------------------------
// Task execution
// ---------------------------------------------------------------------------

struct TaskOutcome {
    field: SongReviewCheckField,
    check_id: Option<i64>,
    result: TaskResult,
}

enum TaskResult {
    Pass,
    Flagged(Vec<String>),
    Error(String),
}

impl TaskOutcome {
    fn err(field: SongReviewCheckField, msg: impl Into<String>) -> Self {
        Self { field, check_id: None, result: TaskResult::Error(msg.into()) }
    }

    fn from_checked(field: SongReviewCheckField, checked: Checked) -> Self {
        let result = match checked.verdict {
            Some(Verdict::Pass) => TaskResult::Pass,
            Some(Verdict::Blocked(ids)) => TaskResult::Flagged(ids),
            None => TaskResult::Error("content check failed; see content_checks".to_string()),
        };
        Self { field, check_id: Some(checked.record_id), result }
    }
}

async fn run_task(
    pool: &PgPool,
    checker: &ContentChecker,
    file_host: &dyn FileHost,
    actor_uid: UserId,
    target_id: Option<i64>,
    task: &CheckTask,
) -> TaskOutcome {
    let subject = subject_of(task.field);
    match &task.kind {
        TaskKind::PrecheckError(msg) => TaskOutcome::err(task.field, msg.clone()),
        TaskKind::Text(text) => match checker.try_check_text(pool, subject, actor_uid, target_id, text).await {
            Ok(checked) => TaskOutcome::from_checked(task.field, checked),
            Err(e) => TaskOutcome::err(task.field, format!("{e:#}")),
        },
        TaskKind::ImageUrl(url) => {
            let Some(key) = file_host.key_from_public_url(url) else {
                return TaskOutcome::err(task.field, "cover URL is not hosted on FileHost");
            };
            let stored = match file_host.download(&key).await {
                Ok(b) => b,
                Err(e) => {
                    warn!(key, "Failed to download song cover for content check: {e:#}");
                    return TaskOutcome::err(task.field, format!("failed to download cover: {e:#}"));
                }
            };
            match checker.reuse_image(pool, subject, actor_uid, target_id, &stored, &key, &key).await {
                Ok(Some(checked)) => return TaskOutcome::from_checked(task.field, checked),
                Ok(None) => {}
                Err(e) => return TaskOutcome::err(task.field, format!("{e:#}")),
            }
            let jpeg = match tokio::task::spawn_blocking({
                let stored = stored.clone();
                move || upload::to_content_check_jpeg(&stored)
            })
            .await
            {
                Ok(Ok(j)) => j,
                Ok(Err(e)) => return TaskOutcome::err(task.field, format!("invalid cover image: {e:#}")),
                Err(e) => return TaskOutcome::err(task.field, format!("cover conversion panicked: {e}")),
            };
            match checker.try_check_image(pool, subject, actor_uid, target_id, &stored, &jpeg, &key, &key).await {
                Ok(checked) => TaskOutcome::from_checked(task.field, checked),
                Err(e) => TaskOutcome::err(task.field, format!("{e:#}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_lrc_removes_time_tags_and_preserves_headers() {
        assert_eq!(
            strip_lrc_timestamps("[ti:测试]\n[by: 加微信123]\n[00:12.34]第一句<00:13.00>歌词\n[03:00.000]\n"),
            "[ti:测试]\n[by: 加微信123]\n第一句歌词"
        );
        assert!(strip_lrc_timestamps("[00:00.000]\n[00:10.00]  ").is_blank());
    }
}
