pub mod review;
pub mod jmid;

use crate::audio::ParseError;
use crate::config::Config;
use crate::db::creator::{Creator, CreatorDao};
use crate::db::origin::OriginWorkId;
use crate::db::song::{
    ISongDao, Song, SongDao, SongExternalLink, SongId, SongOriginInfo, SongProductionCrew, ORIGIN_TYPE_ORIGINAL,
};
use crate::db::song_publishing_review::{ISongPublishingReviewDao, SongPublishingReview, SongPublishingReviewDao};
use crate::db::song_publishing_review_history::{self, SongPublishingReviewHistory, SongPublishingReviewHistoryDao};
use crate::db::song_tag::{ISongTagDao, SongTagDao};
use crate::db::user::{UserDao, UserId};
use crate::db::{song_publishing_review, CrudDao};
use crate::service::contributor::CommunityCfg;
use crate::service::email_outbox;
use crate::service::mailer::NotificationEmail;
pub use crate::service::publish::{parse_jmid, refresh_song_search_and_caches, InternalSongPublishReviewData};
use crate::service::song::{CreationTypeInfo, ExternalLink};
use crate::service::song_publish_check::{self, PublishReviewContentCheckSummary};
use crate::service::upload::prepare_song_cover;
use crate::util::validate_platforms;
use crate::web::jwt::Claims;
use crate::web::result::{CommonError, WebError, WebResult};
use crate::web::routes::publish::jmid::check_jmid_available;
use crate::web::state::AppState;
use crate::{audio, common, err, ok, service};
use anyhow::Context;
use async_backtrace::framed;
use aide::axum::routing::{get, post, get_with, post_with};
use crate::web::routes::since_experimental;
use aide::axum::ApiRouter;
use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::Json;
use chrono::{DateTime, Utc};
use itertools::Itertools;
use redis::AsyncTypedCommands;
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use std::io::Cursor;
use tracing::{info, warn};

pub(crate) fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/upload_audio_file", post(upload_audio_file).layer(DefaultBodyLimit::max(20 * 1024 * 1024)) )
        .api_route("/upload_cover_image", post(upload_cover_image).layer(DefaultBodyLimit::max(10 * 1024 * 1024)) )
        .api_route("/publish", post(publish))
        .api_route("/modify", post(modify))
        .api_route("/delete", post(delete))
        .api_route("/change_jmid", post(change_jmid))
        .api_route("/review/page", get(review::page))
        .api_route("/review/page_contributor", get(review::page_contributor))
        .api_route("/review/detail", get(review::detail))
        .api_route("/review/approve", post(review::review_approve))
        .api_route("/review/reject", post(review::review_reject))
        .api_route("/review/modify", post_with(review::review_modify, since_experimental("260407")))
        .api_route("/review/comment/create", post_with(review::review_comment_create, since_experimental("260407")))
        .api_route("/review/comment/list", get_with(review::review_comment_list, since_experimental("260407")))
        .api_route("/review/comment/delete", post_with(review::review_comment_delete, since_experimental("260407")))
        .api_route("/review/history/list", get_with(review::review_history_list, since_experimental("260407")))
        // .api_route("/review/suggestion/create", post(review_suggestion_create))
        // .api_route("/review/suggestion/delete", post(review_suggestion_delete))
        // .api_route("/review/suggestion/list", get(review_suggestion_list))
        // .api_route("/review/suggestion/accept", post(review_suggestion_accept))
        // .api_route("/review/suggestion/reject", post(review_suggestion_reject))
        .api_route("/jmid/check_prefix", get(jmid::jmid_check_prefix))
        .api_route("/jmid/check", get(jmid::jmid_check))
        .api_route("/jmid/mine", get(jmid::jmid_mine))
        .api_route("/jmid/get_next", get(jmid::jmid_get_next))
}


#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishReq {
    pub song_temp_id: String,
    pub cover_temp_id: String,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub lyrics: String,
    pub tag_ids: Vec<i64>,
    pub creation_info: CreationInfo,
    pub production_crew: Vec<ProductionItem>,
    pub external_links: Vec<ExternalLink>,
    /// @since 251105, should be required in new client.
    pub explicit: Option<bool>,
    /// @since 251114, should be required in new client.
    pub jmid: Option<String>,
    /// @since 251114
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreationInfo {
    /// 0: original, 1: derivative work, 2: tertiary work
    pub creation_type: i32,
    pub origin_info: Option<CreationTypeInfo>,
    /// Multi-origin list; when non-empty, supersedes `origin_info`.
    /// @since 261128
    #[serde(default)]
    pub origin_infos: Option<Vec<CreationTypeInfo>>,
    pub derivative_info: Option<CreationTypeInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ProductionItem {
    pub role: String,
    pub uid: Option<UserId>,
    pub name: Option<String>,
}


#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PublishResp {
    pub review_id: i64,
    pub song_display_id: String,
}

#[framed]
pub async fn publish(
    claims: Claims,
    mut state: State<AppState>,
    mut req: Json<PublishReq>,
) -> WebResult<PublishResp> {
    let _guard = state.red_lock.try_lock(&format!("lock:song_publish:{}", claims.uid())).await?
        .ok_or_else(|| common!("operation_in_progress", "Operation in progress"))?;

    let uid = claims.uid();
    let user = UserDao::get_by_id(&state.sql_pool, uid).await?.ok_or_else(|| common!("user_not_found", "User not found"))?;

    // Processing data
    let song_temp_data: Option<String> = state.redis_conn.get(build_temp_key(&req.song_temp_id)).await?;
    let song_temp_data = song_temp_data.ok_or_else(|| common!("invalid_song_temp_id", "Invalid song temp id"))?;
    let song_temp_data: SongTempData = serde_json::from_str(&song_temp_data)?;

    let cover_url: Option<String> = state.redis_conn.get(build_image_temp_key(&req.cover_temp_id)).await?;
    let cover_url = cover_url.ok_or_else(|| common!("invalid_cover_temp_id", "Invalid cover temp id"))?;

    // Check the jmid
    let jmid_prefix_action: JmidPrefixAction;
    let jmid = match &req.jmid {
        Some(x) => {
            // The creator provided a jmid. We check whether the jmid is available
            // Firstly, check the prefix
            let (prefix, _) = parse_jmid(&x).ok_or_else(|| common!("invalid_jmid", "Invalid jmid"))?;
            jmid_prefix_action = check_jmid_prefix_for_publication(&state.sql_pool, claims.uid(), prefix).await?;

            // Secondly, check the full jmid
            let available = check_jmid_available(&state.sql_pool, &x).await?;
            if !available {
                err!("jmid_already_used", "The jmid ({}) is already used", x)
            }

            // Take the user provided jmid
            x.clone()
        }
        None => {
            // For backward compatibility. If the creator doesn't provide a jmid, we use the random jm-id, and do not insert to creators table
            jmid_prefix_action = JmidPrefixAction::UseExisting;
            loop {
                let id = service::song::generate_song_display_id();
                if SongDao::get_by_display_id(&state.sql_pool, &id).await?.is_some() {
                    continue;
                }
                break id;
            }
        }
    };


    let now = Utc::now();

    let song = Song {
        id: SongId(0),
        display_id: jmid.to_string(),
        title: req.title.to_string(),
        subtitle: req.subtitle.to_string(),
        description: req.description.to_string(),
        artist: user.username.to_string(),
        file_url: song_temp_data.file_url.to_string(),
        cover_art_url: cover_url.to_string(),
        lyrics: req.lyrics.to_string(),
        duration_seconds: song_temp_data.duration_secs as i32, // Fuck the num type
        uploader_uid: user.id,
        creation_type: req.creation_info.creation_type,
        play_count: 0,
        like_count: 0,
        is_private: false,
        is_hidden: false,
        release_time: now,
        create_time: now,
        update_time: now, // Do we really need three time data?
        gain: song_temp_data.gain,
        explicit: req.explicit,
    };

    let review_data = build_internal_review_data(
        &state.sql_pool,
        song,
        &req.tag_ids,
        &req.creation_info,
        &req.production_crew,
        &req.external_links,
        None,
    ).await?;

    let submit_comment = req.comment.clone();
    let check_enabled = state.content_checker.is_some();
    let mut review = SongPublishingReview {
        id: 0,
        user_id: claims.uid(),
        song_display_id: jmid.clone(),
        data: serde_json::to_value(&review_data)?,
        submit_time: now,
        update_time: now,
        review_time: None,
        review_comment: None,
        status: song_publishing_review::STATUS_PENDING,
        r#type: song_publishing_review::TYPE_CREATE,
        comment: req.comment.take(),
        revision: 1,
        check_status: None,
        check_data: None,
    };
    if check_enabled {
        review.set_check_state(
            song_publishing_review::PublishContentCheckStatus::Pending,
            &song_publishing_review::ReviewCheckData::default(),
        )?;
    }

    let mut tx = state.sql_pool.begin().await?;
    let review_id = SongPublishingReviewDao::insert(&mut *tx, &review).await?;
    SongPublishingReviewHistoryDao::insert(&mut *tx, &SongPublishingReviewHistory {
        id: 0,
        review_id,
        user_id: claims.uid(),
        action_type: song_publishing_review_history::ACTION_SUBMIT,
        note: submit_comment,
        snapshot_data: serde_json::to_value(&review_data)?,
        create_time: now,
    }).await?;

    match jmid_prefix_action {
        JmidPrefixAction::UseExisting => {}
        JmidPrefixAction::InsertNewCreator => {
            let (jmid_prefix, _) = parse_jmid(&jmid).ok_or_else(|| common!("invalid_jmid", "Invalid jmid"))?;
            let _guard = state.red_lock.try_lock(&format!("lock:jmid_creation:{}", jmid_prefix)).await?
                .ok_or_else(|| common!("operation_in_progress", "Operation in progress"))?;

            if let Some(other) = CreatorDao::get_by_jmid_prefix(&mut *tx, jmid_prefix).await? {
                err!(
                    "jmid_prefix_already_used",
                    "The jmid prefix ({}) is already used by another user {}",
                    jmid_prefix,
                    other.user_id
                )
            }

            // Lock the jmid by creating a creator record with `active=false`
            CreatorDao::insert(&mut *tx, &Creator {
                id: 0,
                user_id: claims.uid(),
                jmid_prefix: Some(jmid_prefix.into()),
                active: false,
                create_time: now,
                update_time: now,
            }).await?;
        }
        JmidPrefixAction::ReserveOnExistingCreator(creator_id) => {
            let (jmid_prefix, _) = parse_jmid(&jmid).ok_or_else(|| common!("invalid_jmid", "Invalid jmid"))?;
            let _guard = state.red_lock.try_lock(&format!("lock:jmid_creation:{}", jmid_prefix)).await?
                .ok_or_else(|| common!("operation_in_progress", "Operation in progress"))?;

            if let Some(other) = CreatorDao::get_by_jmid_prefix(&mut *tx, jmid_prefix).await? {
                err!(
                    "jmid_prefix_already_used",
                    "The jmid prefix ({}) is already used by another user {}",
                    jmid_prefix,
                    other.user_id
                )
            }

            let reserved = CreatorDao::reserve_jmid_prefix(&mut *tx, creator_id, jmid_prefix, now).await?;
            if !reserved {
                err!("pending", "Please wait for your first publishing to complete.")
            }
        }
    }
    enqueue_maintainer_email(&mut tx, &state.config, &req.title, &user.username).await?;
    tx.commit().await?;
    email_outbox::wake_relay();
    if state.content_checker.is_some() {
        song_publish_check::wake_worker();
    }

    ok!(PublishResp {
        review_id: review_id,
        song_display_id: jmid
    })
}

/// Emails the first contributor about a new submission.
async fn enqueue_maintainer_email(
    tx: &mut Transaction<'_, Postgres>,
    config: &Config,
    title: &str,
    author: &str
) -> anyhow::Result<()> {
    let community_cfg: CommunityCfg = config.get_and_parse("community")?;
    if let Some(to) = community_cfg.contributors.first() {
        email_outbox::enqueue(tx, to, NotificationEmail {
            subject: "有新的稿件待审核".to_string(),
            body: format!("{} - {}", title, author),
        }).await?;
    }
    Ok(())
}

async fn build_internal_review_data(
    sql_pool: &PgPool,
    mut song: Song,
    tag_ids: &[i64],
    creation_info: &CreationInfo,
    production_crew_req: &[ProductionItem],
    external_links_req: &[ExternalLink],
    existing_origins: Option<&[SongOriginInfo]>,
) -> Result<InternalSongPublishReviewData, WebError<CommonError>> {
    let previous_original: Vec<SongOriginInfo> = existing_origins
        .unwrap_or_default()
        .iter()
        .filter(|o| o.origin_type == ORIGIN_TYPE_ORIGINAL)
        .cloned()
        .collect();
    let previous_first_display_id = match previous_original.first().and_then(|o| o.origin_song_id) {
        Some(sid) => SongDao::get_by_id(sql_pool, sid).await?.map(|s| s.display_id),
        None => None,
    };
    let OriginalOrigins { from_request: origin_entries, kept: preserved_original } =
        plan_original_origins(creation_info, previous_original, previous_first_display_id.as_deref())?;

    // Validate creation_type
    if creation_info.creation_type == 2 && creation_info.derivative_info.is_none() {
        err!("missing_origin_info", "Missing derivative info for derivative song");
    }

    // Validate and load tags
    let tags = SongTagDao::list_by_ids(sql_pool, tag_ids).await?;
    if tags.len() != tag_ids.len() {
        err!("tag_not_found", "Some tags not found");
    }

    // Origin infos (new/edited origins + optional derivative_info)
    let mut all_origin_items: Vec<CreationTypeInfo> = origin_entries;
    if let Some(ref derivative) = creation_info.derivative_info {
        all_origin_items.push(derivative.clone());
    }
    // Only an original-work origin cites an origin work; a derivative source cites a song.
    if all_origin_items.iter().any(|x| x.origin_type != ORIGIN_TYPE_ORIGINAL && x.origin_work_id.is_some()) {
        err!("invalid_origin_info", "Only original-work origins may set origin_work_id");
    }

    // Read-only free-text match at submit/modify time (never creates DB records before approval)
    for item in &mut all_origin_items {
        if item.origin_type == ORIGIN_TYPE_ORIGINAL
            && item.song_display_id.is_none()
            && item.origin_work_id.is_none()
            && item.title.as_deref().is_some_and(|t| !t.trim().is_empty())
        {
            item.origin_work_id = service::origin::match_free_text_origin_readonly(
                sql_pool,
                item.title.as_deref(),
                item.artist.as_deref(),
                item.url.as_deref(),
            )
            .await?;
        }
    }

    let requested_work_ids: Vec<OriginWorkId> = all_origin_items.iter().filter_map(|x| x.origin_work_id).collect();
    let work_brief_map = service::origin::build_work_briefs_following_merges(sql_pool, &requested_work_ids).await?;
    if let Some(missing) = requested_work_ids.iter().find(|id| !work_brief_map.contains_key(id)) {
        err!("origin_work_not_found", "The origin work (ID={}) specified in origin info was not found", missing);
    }

    let mut song_origin_infos = preserved_original;
    for item in all_origin_items {
        // Validate, must set one of the id, origin_work_id, or title
        if item.song_display_id.is_none() && item.origin_work_id.is_none() && item.title.is_none() {
            err!("title_missed", "Origin info title must not be empty")
        }
        // Parse internal song id
        let song_ref = if let Some(ref display_id) = item.song_display_id {
            let song = SongDao::get_by_display_id(sql_pool, display_id)
                .await?
                .ok_or_else(|| {
                    common!(
                            "song_not_found",
                            "The song (ID={}) specified in origin info was not found",
                            display_id
                        )
                })?;
            Some(song)
        } else {
            None
        };
        let work_brief = item.origin_work_id.and_then(|wid| work_brief_map.get(&wid));

        let origin_title = item
            .title
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| work_brief.map(|w| w.display_title.clone()))
            .map(|s| service::origin::truncate_chars(&s, 255));
        let origin_artist = item
            .artist
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                work_brief.and_then(|w| {
                    let joined = w.artists.iter().map(|a| a.display_name.as_str()).join(", ");
                    (!joined.is_empty()).then_some(joined)
                })
            })
            .map(|s| service::origin::truncate_chars(&s, 255));
        let origin_url = item
            .url
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| work_brief.and_then(|w| w.reference_url.clone()))
            .map(|s| service::origin::truncate_chars(&s, 500));

        // Add to batch
        song_origin_infos.push(SongOriginInfo {
            id: 0,
            song_id: SongId(0),
            origin_type: item.origin_type,
            origin_song_id: song_ref.map(|x| x.id),
            origin_work_id: work_brief.map(|w| w.id),
            origin_title,
            origin_artist,
            origin_url,
        });
    }

    // Production crew
    let mut production_crew = Vec::new();
    for member in production_crew_req {
        if member.uid.is_none() && member.name.is_none() {
            err!("name_missed", "One of uid or name must be set")
        }

        if let Some(uid) = member.uid {
            let user = UserDao::get_by_id(sql_pool, uid).await?
                .ok_or_else(|| common!("crew_user_not_found", "Crew user not found"))?;
            production_crew.push(SongProductionCrew {
                id: 0,
                song_id: SongId(0),
                role: member.role.clone(),
                uid: Some(user.id),
                person_name: Some(user.username),
            });
        } else if let Some(ref name) = member.name {
            production_crew.push(SongProductionCrew {
                id: 0,
                song_id: SongId(0),
                role: member.role.clone(),
                uid: None,
                person_name: Some(name.clone()),
            });
        }
    }

    // Update artist based on production crew
    song.artist = production_crew
        .iter()
        .map(|x| {
            x.person_name
                .clone()
                .unwrap_or_else(|| "Unknown".to_string())
        })
        .join(", ");

    // External links
    let mut links = Vec::new();
    for link in external_links_req {
        validate_platforms(&link.platform, &link.url)?;

        let x = SongExternalLink {
            id: 0,
            song_id: SongId(0),
            platform: link.platform.clone(),
            url: link.url.clone(),
        };
        links.push(x)
    }

    Ok(InternalSongPublishReviewData {
        song_info: song,
        song_origin_infos,
        song_production_crew: production_crew,
        song_tags: tags,
        song_external_links: links,
    })
}

/// What needs to happen to the `creators` table when publishing with a custom JMID prefix.
enum JmidPrefixAction {
    /// Creator already owns this active prefix; nothing to write to `creators`.
    UseExisting,
    /// User has no `creators` row yet; insert a new row with `active = false`.
    InsertNewCreator,
    /// User already has a `creators` row with `jmid_prefix = None`; reserve the prefix on it.
    ReserveOnExistingCreator(i64),
}

/// Check whether the `jmid_prefix` is available for publication, returning what `creators` write
/// (if any) is needed. Error if the jmid is not available.
///
/// The `jmid_prefix` is unique for each creator. It could be locked by a user because we have an audition procedure.
///
/// Basically, we have these situations:
/// - `never_used`: We can lock (insert or update the user's creator row with `active == false`) it for the first time.
/// - `owned`: We can just use it.
/// - `not_match`: The prefix does not match the creator's own prefix.
/// - `locked_by_self`: The first publishing request is in progress.
/// - `used`: Locked or owned by another user.
async fn check_jmid_prefix_for_publication(
    sql_pool: &PgPool,
    user_id: UserId,
    jmid_prefix: &str
) -> Result<JmidPrefixAction, WebError<CommonError>> {
    let creator = CreatorDao::get_by_user_id(sql_pool, user_id).await?;
    match creator {
        Some(Creator { jmid_prefix: Some(existing_prefix), active, .. }) => {
            // owned or locked_by_self
            if active {
                if existing_prefix == jmid_prefix {
                    Ok(JmidPrefixAction::UseExisting)
                } else {
                    err!(
                        "jmid_prefix_mismatch",
                        "The jmid prefix ({}) does not match the your prefix ({})",
                        jmid_prefix,
                        existing_prefix
                    )
                }
            } else {
                err!("pending", "Please wait for your first publishing to complete.")
            }
        }
        other_row => {
            // Either no `creators` row yet, or an existing creator row without a custom prefix yet.
            let existing_holder = CreatorDao::get_by_jmid_prefix(sql_pool, jmid_prefix).await?;
            match existing_holder {
                Some(holder) => {
                    err!(
                        "jmid_prefix_already_used",
                        "The jmid prefix ({}) is already used by another user {}",
                        jmid_prefix,
                        holder.user_id
                    )
                }
                None => {
                    info!("lock the new jmid {}", jmid_prefix);
                    match other_row {
                        Some(row) => Ok(JmidPrefixAction::ReserveOnExistingCreator(row.id)),
                        None => Ok(JmidPrefixAction::InsertNewCreator),
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ModifyResp {
    pub review_id: i64
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ModifyReq {
    pub song_id: SongId,
    pub song_temp_id: Option<String>,
    pub cover_temp_id: Option<String>,
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub lyrics: String,
    pub tag_ids: Vec<i64>,
    pub creation_info: CreationInfo,
    pub production_crew: Vec<ProductionItem>,
    pub external_links: Vec<ExternalLink>,
    pub explicit: bool, // It's required because this is a new api
    pub comment: Option<String>,
}

pub async fn modify(
    claims: Claims,
    mut state: State<AppState>,
    mut req: Json<ModifyReq>,
) -> WebResult<ModifyResp> {
    let _guard = state.red_lock.try_lock(&format!("lock:song_publish:{}", claims.uid())).await?
        .ok_or_else(|| common!("operation_in_progress", "Operation in progress"))?;

    // Check ownership and load original song
    let orig_song = SongDao::get_by_id(&state.sql_pool, req.song_id)
        .await?
        .ok_or_else(|| common!("song_not_found", "Song was not found"))?;
    if orig_song.uploader_uid != claims.uid() {
        err!("permission_denied", "You are not allowed to modify this song");
    }

    let now = Utc::now();

    // Resolve audio (use temp if provided, otherwise original)
    let (file_url, duration_secs, gain) = if let Some(ref temp_id) = req.song_temp_id {
        let song_temp_data: Option<String> =
            state.redis_conn.get(build_temp_key(temp_id)).await?;
        let song_temp_data = song_temp_data
            .ok_or_else(|| common!("invalid_song_temp_id", "Invalid song temp id"))?;
        let song_temp_data: SongTempData = serde_json::from_str(&song_temp_data)?;
        (
            song_temp_data.file_url,
            song_temp_data.duration_secs,
            song_temp_data.gain,
        )
    } else {
        (
            orig_song.file_url.clone(),
            orig_song.duration_seconds as u64,
            orig_song.gain,
        )
    };

    // Resolve cover (use temp if provided, otherwise original)
    let cover_art_url = if let Some(ref temp_id) = req.cover_temp_id {
        let cover_url: Option<String> =
            state.redis_conn.get(build_image_temp_key(temp_id)).await?;
        cover_url
            .ok_or_else(|| common!("invalid_cover_temp_id", "Invalid cover temp id"))?
    } else {
        orig_song.cover_art_url.clone()
    };

    // Build song snapshot for review (based on original, but with new metadata)
    let song = Song {
        id: orig_song.id,
        display_id: orig_song.display_id.clone(),
        title: req.title.to_string(),
        subtitle: req.subtitle.to_string(),
        description: req.description.to_string(),
        // artist will be overwritten from production crew in helper
        artist: orig_song.artist.clone(),
        file_url,
        cover_art_url,
        lyrics: req.lyrics.to_string(),
        duration_seconds: duration_secs as i32,
        uploader_uid: orig_song.uploader_uid,
        creation_type: req.creation_info.creation_type,
        // keep stats and visibility from original
        play_count: orig_song.play_count,
        like_count: orig_song.like_count,
        is_private: orig_song.is_private,
        is_hidden: orig_song.is_hidden,
        release_time: orig_song.release_time,
        create_time: orig_song.create_time,
        update_time: now,
        gain,
        // If explicit is provided, override; otherwise keep original
        explicit: Some(req.explicit),
    };

    // Reuse the same validation and data-building logic as `publish`
    let existing_origins = SongDao::list_origin_info_by_song_id(&state.sql_pool, orig_song.id).await?;
    let data = build_internal_review_data(
        &state.sql_pool,
        song,
        &req.tag_ids,
        &req.creation_info,
        &req.production_crew,
        &req.external_links,
        Some(&existing_origins),
    )
        .await?;

    let submit_comment = req.comment.take();
    let serialized_data = serde_json::to_value(&data)?;
    let check_enabled = state.content_checker.is_some();

    let mut tx = state.sql_pool.begin().await?;
    // Merge into the latest pending TYPE_MODIFY review for the same song instead of creating a duplicate.
    let existing_pending = SongPublishingReviewDao::list_by_display_id_type_status_for_update(
        &mut *tx,
        &orig_song.display_id,
        song_publishing_review::TYPE_MODIFY,
        song_publishing_review::STATUS_PENDING,
    )
    .await?;

    let review_id = if let Some(existing) = existing_pending.last() {
        service::publish::update_pending_review_snapshot_tx(
            &mut tx,
            existing,
            serialized_data,
            submit_comment,
            now,
            check_enabled,
        )
        .await?;
        existing.id
    } else {
        let mut review = SongPublishingReview {
            id: 0,
            user_id: claims.uid(),
            song_display_id: orig_song.display_id.clone(),
            data: serialized_data.clone(),
            submit_time: now,
            update_time: now,
            review_time: None,
            review_comment: None,
            status: song_publishing_review::STATUS_PENDING,
            r#type: song_publishing_review::TYPE_MODIFY,
            comment: submit_comment.clone(),
            revision: 1,
            check_status: None,
            check_data: None,
        };
        if check_enabled {
            review.set_check_state(
                song_publishing_review::PublishContentCheckStatus::Pending,
                &song_publishing_review::ReviewCheckData::default(),
            )?;
        }
        let review_id = SongPublishingReviewDao::insert(&mut *tx, &review).await?;
        SongPublishingReviewHistoryDao::insert(&mut *tx, &SongPublishingReviewHistory {
            id: 0,
            review_id,
            user_id: claims.uid(),
            action_type: song_publishing_review_history::ACTION_SUBMIT,
            note: submit_comment,
            snapshot_data: serialized_data,
            create_time: now,
        }).await?;
        review_id
    };

    tx.commit().await?;
    if check_enabled {
        song_publish_check::wake_worker();
    }

    ok!(ModifyResp { review_id })

}

pub async fn delete() -> WebResult<()> {
    err!("no_impl", "Not implemented yet");
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UploadAudioFileResp {
    pub temp_id: String,
    pub duration_secs: u64,
    pub title: Option<String>,
    pub bitrate: Option<String>,
    pub artist: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongTempData {
    pub file_url: String,
    pub duration_secs: u64,
    pub gain: Option<f32>,
}

#[framed]
pub async fn upload_audio_file(
    _claims: Claims,
    mut state: State<AppState>,
    mut multipart: Multipart,
) -> WebResult<UploadAudioFileResp> {
    // 1. Receive streams
    let data_field = multipart
        .next_field()
        .await?
        .with_context(|| "No data field found")?;

    let file_name = data_field.file_name().map(|x| x.to_string());

    // TODO[opt](song): decode and receive in parallel
    let bytes = data_field.bytes().await?;
    let cursor = Cursor::new(bytes.clone());

    // 2. Validate metadata
    let metadata =
        match audio::parse_and_validate(Box::new(cursor), file_name.as_ref().map(|x| x.as_str())) {
            Ok(v) => v,
            Err(err) => match err {
                ParseError::FormatUnsupported => {
                    err!("format_unsupported", "Audio format not supported")
                }
                ParseError::TrackNotFound => err!("track_not_found", "Audio track not found"),
                ParseError::MetadataNotFound(key) => err!(
                    "metadata_not_found",
                    "Metadata {key} not found in audio"
                ),
                ParseError::ParsingDurationError => err!("parsing_duration_error", "Failed to parse duration"),
                ParseError::Parse(err) => {
                    tracing::error!("Error parsing audio: {:?}", err);
                    err!("parse_error", "Error parsing audio")
                }
                ParseError::CalculatingGainPeakError => err!("calculating_gain_peak_error", "Failed to calculate gain and peak"),
            },
        };

    // 3. Upload to s3
    // Generate a random filename
    let file_name = format!("{}.{}", uuid::Uuid::new_v4(), metadata.format);
    let result = state
        .file_host
        .upload(bytes, &format!("songs/{}", file_name))
        .await?;

    let temp_id = uuid::Uuid::new_v4().to_string();
    let data = serde_json::to_string(&SongTempData {
        file_url: result.public_url.to_string(),
        duration_secs: metadata.duration_secs,
        gain: Some(metadata.gain_db),
    })?;
    let _: () = state
        .redis_conn
        .set_ex(build_temp_key(&temp_id), data, 3600)
        .await?;

    ok!(UploadAudioFileResp {
        temp_id: temp_id,
        title: metadata.title,
        duration_secs: metadata.duration_secs,
        bitrate: None,
        artist: None,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct UploadImageResp {
    pub temp_id: String,
}

#[framed]
pub async fn upload_cover_image(
    claims: Claims,
    mut state: State<AppState>,
    mut multipart: Multipart,
) -> WebResult<UploadImageResp> {
    let _ = if let Some(x) = UserDao::get_by_id(&state.sql_pool, claims.uid()).await? {
        x
    } else {
        err!("not_found", "User not found")
    };

    let data_field = multipart
        .next_field()
        .await?
        .with_context(|| "No data field found")?;
    let bytes = data_field.bytes().await?;

    // Validate image
    if bytes.len() > 8 * 1024 * 1024 {
        err!("image_too_large", "Image size must be less than 8MB");
    }

    let prepared = tokio::task::spawn_blocking(move || prepare_song_cover(bytes))
        .await
        .context("Failed to process cover image")?
        .map_err(|_| common!("invalid_image", "The image is not supported"))?;

    // Upload both the primary WebP and its derived JPEG before writing the Redis temp reference,
    // so a partial failure never leaves a usable cover URL without its companion JPEG.
    let (result, _) = tokio::try_join!(
        state.file_host.upload(prepared.webp.into(), &prepared.key),
        state.file_host.upload(prepared.jpeg.into(), &prepared.jpeg_key),
    )?;
    let temp_id = uuid::Uuid::new_v4().to_string();
    let _: () = state.redis_conn
        .set_ex(build_image_temp_key(&temp_id), result.public_url, 3600)
        .await?;

    ok!(UploadImageResp { temp_id })
}

fn build_temp_key(temp_id: &str) -> String {
    let key = format!("song_upload:temp:{}", temp_id);
    key
}
fn build_image_temp_key(temp_id: &str) -> String {
    let key = format!("songs_upload:cover_temp:{}", temp_id);
    key
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageReq {
    pub page_index: i64,
    pub page_size: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PageResp {
    pub data: Vec<SongPublishReviewBrief>,
    pub page_index: i64,
    pub page_size: i64,
    pub total: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SongPublishReviewBrief {
    pub review_id: i64,
    pub display_id: String,
    pub title: String,
    pub subtitle: String,
    pub artist: String,
    pub cover_url: String,
    pub submit_time: DateTime<Utc>,
    pub review_time: Option<DateTime<Utc>>,
    pub review_comment: Option<String>,
    pub status: i32,
    /// @since 251117
    pub r#type: i32,
    /// Machine content check summary for the current revision (contributors only; never returned to regular authors).
    /// @since 261215
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_check: Option<PublishReviewContentCheckSummary>,
}

impl SongPublishReviewBrief {
    pub fn from_review(
        value: SongPublishingReview,
        content_check: Option<PublishReviewContentCheckSummary>,
    ) -> Self {
        let (display_id, title, subtitle, artist, cover_url) =
            match serde_json::from_value::<InternalSongPublishReviewData>(value.data) {
                Ok(d) => (
                    d.song_info.display_id,
                    d.song_info.title,
                    d.song_info.subtitle,
                    d.song_info.artist,
                    d.song_info.cover_art_url,
                ),
                Err(err) => {
                    warn!("Error during decoding song publish review data: {:?}", err);
                    let u = || "Unknown".to_string();
                    (u(), u(), u(), u(), u())
                }
            };
        Self {
            review_id: value.id,
            display_id,
            title,
            subtitle,
            artist,
            cover_url,
            submit_time: value.submit_time,
            review_time: value.review_time,
            review_comment: value.review_comment,
            status: value.status,
            r#type: value.r#type,
            content_check,
        }
    }
}

impl TryFrom<SongPublishingReview> for SongPublishReviewBrief {
    type Error = serde_json::Error;
    fn try_from(value: SongPublishingReview) -> Result<Self, Self::Error> {
        serde_json::from_value::<InternalSongPublishReviewData>(value.data).map(|decode|
            SongPublishReviewBrief {
                review_id: value.id,
                display_id: decode.song_info.display_id,
                title: decode.song_info.title,
                subtitle: decode.song_info.subtitle,
                artist: decode.song_info.artist,
                cover_url: decode.song_info.cover_art_url,
                submit_time: value.submit_time,
                review_time: value.review_time,
                review_comment: value.review_comment,
                status: value.status,
                r#type: value.r#type,
                content_check: None,
            }
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChangeJmidReq {
    pub song_id: SongId,
    pub old_jmid: String,
    pub new_jmid: String,
}

/// Change jmid of an artwork. The new jmid should match to the creator's jmid, and do not conflict with other songs.
///
/// Only available for a creator who had already specified a jmid prefix
///
/// If a creator had never specified a jmid prefix, it's better to check and initialize the jmid prefix
async fn change_jmid(
    claims: Claims,
    State(state): State<AppState>,
    req: Json<ChangeJmidReq>,
) -> WebResult<()> {
    // 1. Check if the user is a creator
    let guard = state.red_lock.try_lock(&format!("lock:change_jmid:{}", req.song_id)).await?;
    if guard.is_none() {
        err!("operation_in_progress", "Operation in progress")
    }

    let mut song = SongDao::get_by_id(&state.sql_pool, req.song_id).await?
        .ok_or_else(|| common!("not_found", "Song not found"))?;
    if song.uploader_uid != claims.uid() {
        err!("permission_denied", "Permission denied")
    }

    let creator = CreatorDao::get_by_user_id(&state.sql_pool, claims.uid()).await?;
    let Some((creator, creator_prefix)) = creator.and_then(|c| {
        let prefix = c.jmid_prefix.clone()?;
        Some((c, prefix))
    }) else {
        err!("jmid_prefix_not_specified", "You have not specified a jmid prefix yet")
    };
    if !creator.active {
        err!("jmid_prefix_not_active", "Your jmid prefix is not active yet")
    }
    // 2. Validate the new_jmid format, JM-ABCD-123
    let (prefix, _) = parse_jmid(&req.new_jmid)
        .ok_or_else(|| common!("invalid_jmid", "Invalid jmid format"))?;
    // 3. Check if the new jmid is match to creator's jmid prefix
    if prefix != creator_prefix {
        err!("jmid_prefix_mismatch", "The jmid prefix must match to yours.")
    }
    // 4. Check if the new jmid is already used
    let available = check_jmid_available(&state.sql_pool, &req.new_jmid).await?;
    if !available {
        err!("jmid_already_in_use", "The jmid({}) is already in use", req.new_jmid)
    };
    // 5. Update the song's jmid, and the corresponding review id
    let mut tx = state.sql_pool.begin().await?;

    let old_jmid = song.display_id;
    song.display_id = req.new_jmid.clone();

    // Update song jmid
    SongDao::update_by_id(&mut *tx, &song).await?;

    // 6. Update the corresponding review's jmid field
    SongPublishingReviewDao::swap_jmid(&mut *tx, &old_jmid, &req.new_jmid).await?;

    tx.commit().await?;

    // 7. Update search index
    refresh_song_search_and_caches(&state, song.id).await;
    ok!(())
}


/// Original-work origins (`ORIGIN_TYPE_ORIGINAL`) to write when publishing or modifying a song.
struct OriginalOrigins {
    /// Origins taken from the request.
    from_request: Vec<CreationTypeInfo>,
    /// Origins the song already has and keeps as they are, with their work bindings.
    kept: Vec<SongOriginInfo>,
}

/// Reads the request's original-work origins. A new client sends them all in `origin_infos`. A legacy client sends
/// only the first, in `origin_info`, without an `origin_work_id`: when it sends that first origin back
/// unchanged the song keeps all its origins, and when it changed it only the first is replaced.
/// `previous` holds the song's current original-work origins (empty when publishing), and
/// `previous_first_display_id` the display ID of the song the first one cites, if any.
fn plan_original_origins(
    creation_info: &CreationInfo,
    previous: Vec<SongOriginInfo>,
    previous_first_display_id: Option<&str>,
) -> Result<OriginalOrigins, WebError<CommonError>> {
    if let Some(list) = creation_info.origin_infos.as_ref().filter(|l| !l.is_empty()) {
        return Ok(OriginalOrigins { from_request: list.clone(), kept: Vec::new() });
    }
    let Some(single) = &creation_info.origin_info else {
        if creation_info.creation_type == 1 {
            err!("missing_origin_info", "Missing origin info for derivative song");
        }
        return Ok(OriginalOrigins { from_request: Vec::new(), kept: Vec::new() });
    };
    let Some(first) = previous.first().filter(|_| single.origin_work_id.is_none()) else {
        return Ok(OriginalOrigins { from_request: vec![single.clone()], kept: Vec::new() });
    };

    fn text(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|x| !x.is_empty())
    }
    let unchanged = text(single.song_display_id.as_deref()) == previous_first_display_id
        && text(single.title.as_deref()) == text(first.origin_title.as_deref())
        && text(single.artist.as_deref()) == text(first.origin_artist.as_deref())
        && text(single.url.as_deref()) == text(first.origin_url.as_deref());
    if unchanged {
        Ok(OriginalOrigins { from_request: Vec::new(), kept: previous })
    } else {
        Ok(OriginalOrigins { from_request: vec![single.clone()], kept: previous.into_iter().skip(1).collect() })
    }
}

#[cfg(test)]
mod original_origin_tests {
    use super::*;

    fn typed(title: &str) -> CreationTypeInfo {
        CreationTypeInfo {
            song_display_id: None,
            origin_work_id: None,
            origin_work: None,
            title: Some(title.to_string()),
            artist: Some("Artist".to_string()),
            url: None,
            origin_type: ORIGIN_TYPE_ORIGINAL,
        }
    }

    fn stored(id: i64, title: &str) -> SongOriginInfo {
        SongOriginInfo {
            id,
            song_id: SongId(1),
            origin_type: ORIGIN_TYPE_ORIGINAL,
            origin_song_id: None,
            origin_title: Some(title.to_string()),
            origin_artist: Some("Artist".to_string()),
            origin_url: None,
            origin_work_id: Some(OriginWorkId(100 + id)),
        }
    }

    fn info(creation_type: i32, single: Option<CreationTypeInfo>, list: Option<Vec<CreationTypeInfo>>) -> CreationInfo {
        CreationInfo { creation_type, origin_info: single, origin_infos: list, derivative_info: None }
    }

    fn titles(plan: &OriginalOrigins) -> (Vec<&str>, Vec<i64>) {
        (
            plan.from_request.iter().filter_map(|o| o.title.as_deref()).collect(),
            plan.kept.iter().map(|o| o.id).collect(),
        )
    }

    #[test]
    fn new_client_list_replaces_everything() {
        let req = info(1, Some(typed("A")), Some(vec![typed("X"), typed("Y")]));
        let plan = plan_original_origins(&req, vec![stored(1, "A"), stored(2, "B")], None).unwrap();
        assert_eq!(titles(&plan), (vec!["X", "Y"], vec![]));
    }

    #[test]
    fn derivative_without_origin_is_rejected_and_original_is_not() {
        assert!(plan_original_origins(&info(1, None, Some(vec![])), vec![], None).is_err());
        let plan = plan_original_origins(&info(0, None, None), vec![stored(1, "A")], None).unwrap();
        assert_eq!(titles(&plan), (vec![], vec![]));
    }

    #[test]
    fn legacy_client_sending_the_first_origin_back_keeps_all() {
        let plan = plan_original_origins(&info(1, Some(typed(" A ")), None), vec![stored(1, "A"), stored(2, "B")], None)
            .unwrap();
        assert_eq!(titles(&plan), (vec![], vec![1, 2]));
    }

    #[test]
    fn legacy_client_changing_the_first_origin_replaces_only_it() {
        let plan = plan_original_origins(&info(1, Some(typed("C")), None), vec![stored(1, "A"), stored(2, "B")], None)
            .unwrap();
        assert_eq!(titles(&plan), (vec!["C"], vec![2]));
    }

    #[test]
    fn single_origin_with_a_work_or_on_a_new_song_is_taken_as_is() {
        let mut bound = typed("A");
        bound.origin_work_id = Some(OriginWorkId(7));
        let plan = plan_original_origins(&info(1, Some(bound), None), vec![stored(1, "A")], None).unwrap();
        assert_eq!(titles(&plan), (vec!["A"], vec![]));
        let plan = plan_original_origins(&info(1, Some(typed("A")), None), vec![], None).unwrap();
        assert_eq!(titles(&plan), (vec!["A"], vec![]));
    }
}
