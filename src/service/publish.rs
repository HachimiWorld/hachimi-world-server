//! Shared song publish and review approval business logic.
//!
//! Both manual contributor approval (`POST /publish/review/approve`) and automatic machine-check
//! approval (`service::song_publish_check`) execute through [approve_review] so DB updates,
//! search indexing, caches, notifications, and emails stay identical.

use crate::db::content_check::ContentCheckDao;
use crate::db::creator::CreatorDao;
use crate::db::song::{
    Song, SongDao, SongExternalLink, SongId, SongOriginInfo, SongProductionCrew,
};
use crate::db::song_publishing_review::{
    self, PublishContentCheckStatus, ReviewCheckData, SongPublishingReview,
    SongPublishingReviewDao,
};
use crate::db::song_publishing_review_history::{
    self, ISongPublishingReviewHistoryDao, SongPublishingReviewHistory,
    SongPublishingReviewHistoryDao,
};
use crate::db::song_tag::SongTag;
use crate::db::user::{UserDao, UserId};
use crate::db::CrudDao;
use crate::service::notification::{to_plain_text, ContentIntent, NewNotification};
use crate::service::{approval_celebration, audio_variant, email_outbox, mailer, notification, origin, recommend_v2, song};
use crate::web::result::{CommonError, WebError};
use crate::web::state::AppState;
use crate::{common, err, search};
use anyhow::Context;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Postgres, Transaction};
use std::sync::LazyLock;
use tracing::{error, info};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InternalSongPublishReviewData {
    pub song_info: Song,
    pub song_origin_infos: Vec<SongOriginInfo>,
    pub song_production_crew: Vec<SongProductionCrew>,
    pub song_tags: Vec<SongTag>,
    pub song_external_links: Vec<SongExternalLink>,
}

/// Who approved a song publish/modify review.
/// @since 261215
#[derive(Debug, Clone)]
pub enum ApprovalActor {
    Contributor {
        uid: UserId,
        comment: Option<String>,
    },
    AutoModeration {
        expected_revision: i32,
        check_data: ReviewCheckData,
        now: DateTime<Utc>,
    },
}

/// Outcome of [approve_review].
/// @since 261215
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApproveOutcome {
    Approved { song_id: SongId },
    /// Returned only for [ApprovalActor::AutoModeration] when state changed before commit.
    AutoApproveSkipped { reason: &'static str },
}

pub fn parse_jmid(input: &str) -> Option<(&str, &str)> {
    static RE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^JM-([A-Z]{3,4})-?(\d{3})$").expect("valid jmid regex")
    });
    let captures = RE.captures(input)?;
    Some((captures.get(1)?.as_str(), captures.get(2)?.as_str()))
}

/// Single source of truth for whether a `TYPE_MODIFY` snapshot is eligible for auto-approval.
/// @since 261215
pub fn can_auto_approve_modify(orig: &Song, data: &InternalSongPublishReviewData) -> bool {
    !orig.is_hidden && data.song_info.file_url == orig.file_url
}

/// Updates an existing `STATUS_PENDING` review in place, incrementing `revision`, recording
/// `ACTION_SUBMIT` (if missing) + `ACTION_MODIFY` in history, and resetting its check state.
/// Caller must hold a `FOR UPDATE` lock on `existing`.
/// @since 261215
pub async fn update_pending_review_snapshot_tx(
    tx: &mut Transaction<'_, Postgres>,
    existing: &SongPublishingReview,
    serialized_data: Value,
    comment: Option<String>,
    now: DateTime<Utc>,
    content_check_enabled: bool,
) -> Result<(), WebError<CommonError>> {
    if SongPublishingReviewHistoryDao::count_by_review_id(&mut **tx, existing.id).await? == 0 {
        SongPublishingReviewHistoryDao::insert(
            &mut **tx,
            &SongPublishingReviewHistory {
                id: 0,
                review_id: existing.id,
                user_id: existing.user_id,
                action_type: song_publishing_review_history::ACTION_SUBMIT,
                note: existing.comment.clone(),
                snapshot_data: existing.data.clone(),
                create_time: existing.submit_time,
            },
        )
        .await?;
    }

    let mut updated = existing.clone();
    updated.data = serialized_data.clone();
    updated.update_time = now;
    updated.comment = comment.clone();
    updated.revision += 1;
    if content_check_enabled {
        updated.set_check_state(PublishContentCheckStatus::Pending, &ReviewCheckData::default())?;
    } else {
        updated.skip_if_check_pending();
    }
    SongPublishingReviewDao::update_by_id(&mut **tx, &updated).await?;

    SongPublishingReviewHistoryDao::insert(
        &mut **tx,
        &SongPublishingReviewHistory {
            id: 0,
            review_id: existing.id,
            user_id: existing.user_id,
            action_type: song_publishing_review_history::ACTION_MODIFY,
            note: comment,
            snapshot_data: serialized_data,
            create_time: now,
        },
    )
    .await?;

    Ok(())
}

/// Approves a pending `song_publishing_review` (`TYPE_CREATE` or `TYPE_MODIFY`) inside a single
/// transaction, then refreshes Meilisearch, Redis caches, and origin counts after commit.
/// @since 261215
pub async fn approve_review(
    state: &AppState,
    review_id: i64,
    actor: ApprovalActor,
) -> Result<ApproveOutcome, WebError<CommonError>> {
    let mut tx = state.sql_pool.begin().await?;

    let Some(mut review) = SongPublishingReviewDao::get_by_id_for_update(&mut *tx, review_id).await? else {
        return match actor {
            ApprovalActor::Contributor { .. } => err!("not_found", "Review not found"),
            ApprovalActor::AutoModeration { .. } => skip_tx(tx, "review_not_found").await,
        };
    };

    if review.status != song_publishing_review::STATUS_PENDING {
        return match actor {
            ApprovalActor::Contributor { .. } => err!("invalid_status", "Invalid review status"),
            ApprovalActor::AutoModeration { .. } => skip_tx(tx, "review_already_closed").await,
        };
    }

    if let ApprovalActor::AutoModeration { expected_revision, .. } = &actor {
        if review.revision != *expected_revision {
            return skip_tx(tx, "revision_mismatch").await;
        }
        if review.parsed_check_status() != Some(PublishContentCheckStatus::Pending) {
            return skip_tx(tx, "check_already_settled").await;
        }
    }

    let mut data: InternalSongPublishReviewData = serde_json::from_value(review.data.clone())
        .with_context(|| format!("Error during decoding song publish review({}) data", review.id))?;
    let uploader = UserDao::get_by_id(&mut *tx, review.user_id).await?
        .with_context(|| format!("User {} not found", review.user_id))?;

    let now = match &actor {
        ApprovalActor::Contributor { .. } => Utc::now(),
        ApprovalActor::AutoModeration { now, .. } => *now,
    };
    let is_auto = matches!(actor, ApprovalActor::AutoModeration { .. });

    let (song_id, display_id, song_title, affected_origins, unhidden) = match review.r#type {
        song_publishing_review::TYPE_CREATE => {
            if is_auto {
                return skip_tx(tx, "create_not_eligible").await;
            }
            data.song_info.create_time = now;
            let song_id = SongDao::insert(&mut *tx, &data.song_info).await?;
            audio_variant::sync_song_tx(&mut tx, song_id, &data.song_info.file_url, now).await?;
            let affected_origins = apply_song_relations_tx(&mut tx, song_id, &mut data).await?;

            let check_ids = review.parsed_check_data().content_check_ids;
            if !check_ids.is_empty() {
                ContentCheckDao::set_target_id(&mut *tx, &check_ids, song_id.0).await?;
            }

            let (prefix, _) = parse_jmid(&review.song_display_id)
                .ok_or_else(|| common!("invalid_song_display_id", "Invalid song display id"))?;
            if let Some(creator) = CreatorDao::get_by_user_id(&mut *tx, review.user_id).await?
                && creator.jmid_prefix.as_deref() == Some(prefix)
                && !creator.jmid_prefix_active
            {
                CreatorDao::activate_jmid_prefix(&mut *tx, creator.id, now).await?;
            }
            CreatorDao::recompute_song_stats_for_user(&mut tx, data.song_info.uploader_uid, now).await?;

            (song_id, data.song_info.display_id.clone(), data.song_info.title.clone(), affected_origins, None)
        }
        song_publishing_review::TYPE_MODIFY => {
            let song_id = data.song_info.id;
            let Some(orig_song) = SongDao::get_by_id_for_update(&mut *tx, song_id).await? else {
                return match actor {
                    ApprovalActor::Contributor { .. } => err!("not_found", "Song not found"),
                    ApprovalActor::AutoModeration { .. } => skip_tx(tx, "song_not_found").await,
                };
            };
            if is_auto && !can_auto_approve_modify(&orig_song, &data) {
                return skip_tx(tx, if orig_song.is_hidden { "song_is_hidden" } else { "audio_replaced" }).await;
            }

            let new_song = Song {
                title: data.song_info.title.clone(),
                subtitle: data.song_info.subtitle.clone(),
                description: data.song_info.description.clone(),
                artist: data.song_info.artist.clone(),
                file_url: data.song_info.file_url.clone(),
                cover_art_url: data.song_info.cover_art_url.clone(),
                lyrics: data.song_info.lyrics.clone(),
                duration_seconds: data.song_info.duration_seconds,
                creation_type: data.song_info.creation_type,
                update_time: now,
                explicit: data.song_info.explicit,
                gain: data.song_info.gain,
                ..orig_song.clone()
            };
            SongDao::update_by_id(&mut *tx, &new_song).await?;
            audio_variant::sync_song_tx(&mut tx, song_id, &new_song.file_url, now).await?;
            let affected_origins = apply_song_relations_tx(&mut tx, song_id, &mut data).await?;
            let unhidden = if orig_song.is_hidden && !is_auto {
                song::set_hidden(&mut tx, song_id, false).await?
            } else {
                None
            };

            (song_id, new_song.display_id, new_song.title, affected_origins, unhidden)
        }
        _ => err!("invalid_review_type", "Unsupported review type"),
    };

    let (reviewer_uid, review_comment) = match actor {
        ApprovalActor::Contributor { uid, comment } => {
            review.skip_if_check_pending();
            (Some(uid), comment)
        }
        ApprovalActor::AutoModeration { check_data, .. } => {
            review.set_check_state(PublishContentCheckStatus::Passed, &check_data)?;
            (None, None)
        }
    };

    review.review_comment = review_comment;
    review.review_time = Some(now);
    review.status = song_publishing_review::STATUS_APPROVED;
    SongPublishingReviewDao::update_by_id(&mut *tx, &review).await?;

    let mut notif = review_result_notification(&review, &song_title);
    if let Some(ref updated) = unhidden {
        if updated.is_private {
            notif.body.push_str("\n\n作品平台隐藏已解除，当前仍为仅自己可见。");
        } else {
            notif.body.push_str("\n\n作品已恢复显示。");
        }
    }
    notification::send_notification(&mut tx, notif).await?;

    let email = if review.r#type == song_publishing_review::TYPE_CREATE {
        mailer::review_approved_email(review.id, &display_id, &song_title, &uploader.username, review.review_comment.as_deref())
    } else {
        mailer::review_modify_approved_email(&display_id, &uploader.username, review.review_comment.as_deref())
    };
    email_outbox::enqueue(&mut tx, &uploader.email, email).await?;

    tx.commit().await?;
    info!(review_id = review.id, review_type = review.r#type, song_id = song_id.0, auto = is_auto, reviewer_uid = ?reviewer_uid, "Song publish review approved");
    email_outbox::wake_relay();
    audio_variant::wake_worker();

    refresh_song_search_and_caches(state, song_id).await;
    if let Some(ref updated) = unhidden {
        song::refresh_after_visibility_change(state, updated).await;
    }
    origin::refresh_origin_search(state, &affected_origins.work_ids, &affected_origins.artist_ids).await;
    Ok(ApproveOutcome::Approved { song_id })
}

async fn skip_tx(
    tx: Transaction<'_, Postgres>,
    reason: &'static str,
) -> Result<ApproveOutcome, WebError<CommonError>> {
    tx.rollback().await?;
    Ok(ApproveOutcome::AutoApproveSkipped { reason })
}

async fn apply_song_relations_tx(
    tx: &mut Transaction<'_, Postgres>,
    song_id: SongId,
    data: &mut InternalSongPublishReviewData,
) -> Result<origin::AffectedOrigins, WebError<CommonError>> {
    let tag_ids = data.song_tags.iter().map(|x| x.id).collect();
    let affected = origin::apply_approved_song_origins_tx(tx, song_id, &mut data.song_origin_infos).await?;
    SongDao::update_song_production_crew(tx, song_id, &data.song_production_crew).await?;
    SongDao::update_song_external_links(tx, song_id, &data.song_external_links).await?;
    SongDao::update_song_tags(tx, song_id, tag_ids).await?;
    Ok(affected)
}

/// In-app notification telling the uploader the review result. `review` must already have its
/// final status, comment and review time.
pub fn review_result_notification(review: &SongPublishingReview, song_title: &str) -> NewNotification {
    let approved = review.status == song_publishing_review::STATUS_APPROVED;
    let is_create = review.r#type == song_publishing_review::TYPE_CREATE;
    let song = format!("《{}》（{}）", to_plain_text(song_title), review.song_display_id);
    let (notification_type, title, body) = match (is_create, approved) {
        (true, true) => {
            let c = approval_celebration::for_review(review.id, &to_plain_text(song_title), &review.song_display_id);
            ("publish.review_approved", c.title, c.body)
        }
        (true, false) => ("publish.review_rejected", "作品未通过审核".to_string(), format!("你投稿的{song}未通过审核，已退回。")),
        (false, true) => ("publish.modify_approved", "作品修改已通过".to_string(), format!("你对{song}提交的修改已通过审核并生效。")),
        (false, false) => ("publish.modify_rejected", "作品修改未通过".to_string(), format!("你对{song}提交的修改未通过审核。")),
    };
    // A first publish is a celebration, so the reviewer's words read as a note, not a verdict
    let comment_label = if is_create && approved { "附言" } else { "审核留言" };
    let body = match review.review_comment.as_deref().map(to_plain_text) {
        Some(comment) if !comment.trim().is_empty() => format!("{body}\n\n{comment_label}：{}", comment.trim()),
        _ => body,
    };
    let mut data = serde_json::Map::new();
    data.insert("review_id".to_string(), review.id.into());
    NewNotification {
        id: Uuid::now_v7(),
        recipient_uid: review.user_id,
        notification_type,
        title,
        body,
        content_intent: Some(ContentIntent::new("creation.review.view", data)),
        occurred_at: review.review_time.unwrap_or_else(Utc::now),
    }
}

/// Updates the search index and clears the caches of a song after its change is committed.
pub async fn refresh_song_search_and_caches(state: &AppState, song_id: SongId) {
    if let Ok(Some(song)) = SongDao::get_by_id(&state.sql_pool, song_id).await {
        let index_res = if song.is_public() {
            search::song::add_or_replace_document(&state.meilisearch, &state.sql_pool, &[song_id]).await
        } else {
            search::song::delete_song_document(&state.meilisearch, &[song_id])
                .await
                .map_err(anyhow::Error::from)
        };
        if let Err(e) = index_res {
            error!(song_id = song_id.0, "Failed to update the song search index: {e:?}");
        }
        song::clear_detail_cache(state.redis_conn.clone(), song.id, &song.display_id).await;
        song::clear_user_songs_cache(state.redis_conn.clone(), song.uploader_uid).await;
    } else if let Err(e) = search::song::delete_song_document(&state.meilisearch, &[song_id]).await {
        error!(song_id = song_id.0, "Failed to delete song search document: {e:?}");
    }
    if let Err(e) = recommend_v2::notify_update(song_id, state.redis_conn.clone()).await {
        error!(song_id = song_id.0, "Failed to clear song caches: {e:?}");
    }
}
