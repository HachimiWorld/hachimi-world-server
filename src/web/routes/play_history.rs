use crate::db::moment::MomentId;
use crate::db::origin::OriginWorkId;
use crate::db::playlist::PlaylistId;
use crate::db::song::SongId;
use crate::db::user::UserId;
use crate::db::user_play_history::{IUserPlayHistory, UserPlayHistoryDao};
use crate::service::{analytics, song};
use crate::service::song::PublicSongDetail;
use crate::service::song_play::{
    self, PlayActor, PlayChannel, PlayCooldown, PlaySourceSpec, RecordPlayOutcome,
    RecordPlayParams,
};
use crate::web::extractors::{RequestClientInfo, XRealIP};
use crate::web::jwt::Claims;
use crate::web::result::WebResult;
use crate::web::state::AppState;
use crate::{err, ok, util};
use aide::axum::routing::{get, post};
use aide::axum::ApiRouter;
use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use tracing::debug;

pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/cursor", get(cursor))
        .api_route("/touch", post(touch))
        .api_route("/touch_anonymous", post(touch_anonymous))
        .api_route("/delete", post(delete))
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CursorReq {
    pub cursor: Option<DateTime<Utc>>,
    pub size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CursorResp {
    pub list: Vec<PlayHistoryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PlayHistoryItem {
    /// @deprecated since 260331
    /// @remove in 260901
    #[schemars(extend("deprecated" = true))]
    pub id: SongId,
    pub song_info: PublicSongDetail,
    pub play_time: DateTime<Utc>,
}

async fn cursor(
    claims: Claims,
    state: State<AppState>,
    req: Query<CursorReq>,
) -> WebResult<CursorResp> {
    if req.size > 64 {
        err!("size_exceeded", "Page size must be less than 64")
    }
    let before_time = req.cursor.unwrap_or_else(|| Utc::now());
    let history =
        UserPlayHistoryDao::cursor_by_user_id(&state.sql_pool, claims.uid(), before_time, req.size)
            .await?;

    let song_ids_distinct = history
        .iter()
        .map(|x| x.song_id)
        .collect::<HashSet<SongId>>()
        .into_iter()
        .collect_vec();
    let songs = song::get_public_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        song_ids_distinct.as_slice(),
    )
    .await?;

    let result = history
        .into_iter()
        .filter_map(|x| {
            songs.get(&x.song_id).and_then(|song| {
                Some(PlayHistoryItem {
                    id: song.id, // Will be deprecated
                    song_info: song.clone(),
                    play_time: x.create_time,
                })
            })
        })
        .collect_vec();

    ok!(CursorResp { list: result })
}

/// How playback was triggered in the client.
/// @since 261216
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlayTrigger {
    Manual,
    Auto,
}

/// Bounded, low-cardinality context accepted on `/play_history/touch` and `/play_history/touch_anonymous`.
///
/// Only whitelisted typed fields belonging to the resolved `source` scene are kept; empty fields
/// and unrelated entity IDs are stripped, and an all-empty payload maps to SQL `NULL`.
/// @since 261216
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AppPlaySourceExtra {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_id: Option<PlaylistId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_uid: Option<UserId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moment_id: Option<MomentId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_work_id: Option<OriginWorkId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<PlayTrigger>,
}

/// Whitelisted client playback scenes inside the `app` channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AppPlayScene {
    HomeRecommend,
    HomeHotWeekly,
    HomeRecent,
    HomeCreators,
    Category,
    Search,
    Playlist,
    Queue,
    Share,
    RecentPlay,
    Likes,
    UserSpace,
    Moment,
    Comment,
    Origin,
    Unknown,
}

impl AppPlayScene {
    fn from_client(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Unknown;
        };
        let normalized = raw.trim().to_ascii_lowercase();
        let scene = normalized.strip_prefix("app.").unwrap_or(&normalized);
        match scene {
            "home.recommend" => Self::HomeRecommend,
            "home.hot_weekly" => Self::HomeHotWeekly,
            "home.recent" => Self::HomeRecent,
            "home.creators" => Self::HomeCreators,
            "category" => Self::Category,
            "search" => Self::Search,
            "playlist" => Self::Playlist,
            "queue" => Self::Queue,
            "share" => Self::Share,
            "recent_play" => Self::RecentPlay,
            "likes" => Self::Likes,
            "user_space" => Self::UserSpace,
            "moment" => Self::Moment,
            "comment" => Self::Comment,
            "origin" => Self::Origin,
            "unknown" | "" => Self::Unknown,
            other => {
                debug!(
                    scene = other,
                    "Unrecognized app play source scene; falling back to app.unknown"
                );
                Self::Unknown
            }
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::HomeRecommend => "home.recommend",
            Self::HomeHotWeekly => "home.hot_weekly",
            Self::HomeRecent => "home.recent",
            Self::HomeCreators => "home.creators",
            Self::Category => "category",
            Self::Search => "search",
            Self::Playlist => "playlist",
            Self::Queue => "queue",
            Self::Share => "share",
            Self::RecentPlay => "recent_play",
            Self::Likes => "likes",
            Self::UserSpace => "user_space",
            Self::Moment => "moment",
            Self::Comment => "comment",
            Self::Origin => "origin",
            Self::Unknown => "unknown",
        }
    }
}

/// Anti-corruption layer adapter turning untrusted `/play_history/touch*` payloads into a
/// validated [PlaySourceSpec] locked to [PlayChannel::App].
#[derive(Debug, Clone, PartialEq, Eq)]
struct AppPlaySource {
    scene: AppPlayScene,
    extra: Option<serde_json::Value>,
}

impl AppPlaySource {
    fn from_request(source: Option<&str>, extra: Option<AppPlaySourceExtra>) -> Self {
        let scene = AppPlayScene::from_client(source);
        let extra = extra.and_then(|raw| sanitize_extra_for_scene(scene, raw));
        Self { scene, extra }
    }
}

impl PlaySourceSpec for AppPlaySource {
    fn channel(&self) -> PlayChannel {
        PlayChannel::App
    }

    fn scene(&self) -> &'static str {
        self.scene.as_str()
    }

    fn extra(&self) -> Option<serde_json::Value> {
        self.extra.clone()
    }
}

/// Retains only fields valid for `scene` and drops non-positive IDs; returns `None` when empty.
fn sanitize_extra_for_scene(
    scene: AppPlayScene,
    raw: AppPlaySourceExtra,
) -> Option<serde_json::Value> {
    let mut sanitized = AppPlaySourceExtra {
        trigger: raw.trigger,
        ..Default::default()
    };

    match scene {
        AppPlayScene::Playlist => {
            sanitized.playlist_id = raw.playlist_id.filter(|id| id.0 > 0);
        }
        AppPlayScene::Category => {
            sanitized.tag_id = raw.tag_id.filter(|&id| id > 0);
        }
        AppPlayScene::UserSpace | AppPlayScene::HomeCreators => {
            sanitized.profile_uid = raw.profile_uid.filter(|id| id.0 > 0);
        }
        AppPlayScene::Moment => {
            sanitized.moment_id = raw.moment_id.filter(|id| id.0 > 0);
        }
        AppPlayScene::Origin => {
            sanitized.origin_work_id = raw.origin_work_id.filter(|id| id.0 > 0);
        }
        AppPlayScene::HomeRecommend
        | AppPlayScene::HomeHotWeekly
        | AppPlayScene::HomeRecent
        | AppPlayScene::Search
        | AppPlayScene::Queue
        | AppPlayScene::Share
        | AppPlayScene::RecentPlay
        | AppPlayScene::Likes
        | AppPlayScene::Comment
        | AppPlayScene::Unknown => {}
    }

    if sanitized == AppPlaySourceExtra::default() {
        return None;
    }
    serde_json::to_value(sanitized).ok()
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TouchReq {
    pub song_id: SongId,
    /// Optional playback scene within the `app` namespace (e.g. `home.hot_weekly`, `playlist`,
    /// `queue`, `share`). Omitted or unrecognized values fall back to `app.unknown`.
    /// @since 261216
    #[serde(default)]
    pub source: Option<String>,
    /// Optional bounded structured context for the playback scene (e.g. `playlist_id`, `trigger`).
    /// @since 261216
    #[serde(default)]
    pub source_extra: Option<AppPlaySourceExtra>,
}

async fn ensure_touch_allowed(
    state: &AppState,
    song_id: SongId,
    viewer_uid: Option<UserId>,
) -> anyhow::Result<bool> {
    let mut details = song::get_detail_with_cache(
        state.redis_conn.clone(),
        &state.sql_pool,
        &[song_id],
    )
    .await?;
    if let Some(song) = details.remove(&song_id)
        && !song.is_public()
        && viewer_uid != Some(song.uploader_uid)
    {
        return Ok(false);
    }
    Ok(true)
}

async fn touch(
    claims: Claims,
    RequestClientInfo(client): RequestClientInfo,
    State(mut state): State<AppState>,
    Json(req): Json<TouchReq>,
) -> WebResult<()> {
    if !ensure_touch_allowed(&state, req.song_id, Some(claims.uid())).await? {
        err!("not_found", "Song not found");
    }

    let source = AppPlaySource::from_request(req.source.as_deref(), req.source_extra);
    let outcome = song_play::record_play(
        &mut state.redis_conn,
        &state.sql_pool,
        RecordPlayParams {
            song_id: req.song_id,
            actor: PlayActor::User(claims.uid()),
            source,
            cooldown: Some(PlayCooldown::app_touch(claims.uid().0, req.song_id)),
            update_user_history: true,
        },
    )
    .await?;
    if outcome == RecordPlayOutcome::CooldownSkipped {
        err!("cooldown", "Please wait 60 seconds before touching again");
    }

    analytics::record_signed_in_activity(
        &state.sql_pool,
        &state.redis_conn,
        &state.daily_seen_cache,
        claims.uid(),
        &client,
        true,
        Utc::now(),
    )
    .await;

    ok!(())
}

async fn touch_anonymous(
    ip: XRealIP,
    State(mut state): State<AppState>,
    Json(req): Json<TouchReq>,
) -> WebResult<()> {
    if !ensure_touch_allowed(&state, req.song_id, None).await? {
        err!("not_found", "Song not found");
    }

    // Convert to anonymous uid
    let anonymous_uid = util::convert_ip_to_anonymous_uid(&ip.0)?;

    let source = AppPlaySource::from_request(req.source.as_deref(), req.source_extra);
    let outcome = song_play::record_play(
        &mut state.redis_conn,
        &state.sql_pool,
        RecordPlayParams {
            song_id: req.song_id,
            actor: PlayActor::Anonymous(anonymous_uid),
            source,
            cooldown: Some(PlayCooldown::app_touch(anonymous_uid, req.song_id)),
            update_user_history: false,
        },
    )
    .await?;
    if outcome == RecordPlayOutcome::CooldownSkipped {
        err!("cooldown", "Please wait 60 seconds before touching again");
    }

    analytics::record_anonymous_play(&state.redis_conn, anonymous_uid, Utc::now()).await;
    ok!(())
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DeleteReq {
    /// Same value as `PlayHistoryItem.id`, which is the song id
    pub history_id: SongId,
}

async fn delete(
    claims: Claims,
    state: State<AppState>,
    req: Json<DeleteReq>,
) -> WebResult<()> {
    UserPlayHistoryDao::delete(&state.sql_pool, claims.uid(), req.history_id).await?;
    ok!(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn app_source_parses_all_whitelisted_scenes() {
        let cases = [
            ("home.recommend", "app.home.recommend"),
            ("home.hot_weekly", "app.home.hot_weekly"),
            ("home.recent", "app.home.recent"),
            ("home.creators", "app.home.creators"),
            ("category", "app.category"),
            ("search", "app.search"),
            ("playlist", "app.playlist"),
            ("queue", "app.queue"),
            ("share", "app.share"),
            ("recent_play", "app.recent_play"),
            ("likes", "app.likes"),
            ("user_space", "app.user_space"),
            ("moment", "app.moment"),
            ("comment", "app.comment"),
            ("origin", "app.origin"),
            ("unknown", "app.unknown"),
            ("app.playlist", "app.playlist"),
            ("  HOME.HOT_WEEKLY  ", "app.home.hot_weekly"),
        ];

        for (input, expected) in cases {
            let src = AppPlaySource::from_request(Some(input), None);
            assert_eq!(src.channel(), PlayChannel::App);
            assert_eq!(src.source_type(), expected, "input={input}");
            assert_eq!(src.extra(), None);
        }
    }

    #[test]
    fn app_source_blocks_cross_namespace_spoofing_and_unknowns() {
        let spoofed_or_unknown = [
            None,
            Some(""),
            Some("   "),
            Some("vrchat"),
            Some("vrchat.chart"),
            Some("app.vrchat.chart"),
            Some("radio.channel"),
            Some("web_preview.song_page"),
            Some("nonexistent_scene"),
        ];

        for input in spoofed_or_unknown {
            let src = AppPlaySource::from_request(input, None);
            assert_eq!(src.channel(), PlayChannel::App);
            assert_eq!(src.source_type(), "app.unknown", "input={input:?}");
        }
    }

    #[test]
    fn app_source_prunes_fields_unrelated_to_scene_and_non_positive_ids() {
        let noisy_extra = AppPlaySourceExtra {
            playlist_id: Some(PlaylistId(42)),
            tag_id: Some(7),
            profile_uid: Some(UserId(88)),
            moment_id: Some(MomentId(99)),
            origin_work_id: Some(OriginWorkId(12)),
            trigger: Some(PlayTrigger::Manual),
        };

        assert_eq!(
            AppPlaySource::from_request(Some("playlist"), Some(noisy_extra.clone())).extra(),
            Some(json!({ "playlist_id": 42, "trigger": "manual" }))
        );
        assert_eq!(
            AppPlaySource::from_request(Some("category"), Some(noisy_extra.clone())).extra(),
            Some(json!({ "tag_id": 7, "trigger": "manual" }))
        );
        assert_eq!(
            AppPlaySource::from_request(Some("user_space"), Some(noisy_extra.clone())).extra(),
            Some(json!({ "profile_uid": 88, "trigger": "manual" }))
        );
        assert_eq!(
            AppPlaySource::from_request(Some("moment"), Some(noisy_extra.clone())).extra(),
            Some(json!({ "moment_id": 99, "trigger": "manual" }))
        );
        assert_eq!(
            AppPlaySource::from_request(Some("origin"), Some(noisy_extra.clone())).extra(),
            Some(json!({ "origin_work_id": 12, "trigger": "manual" }))
        );
        assert_eq!(
            AppPlaySource::from_request(Some("search"), Some(noisy_extra)).extra(),
            Some(json!({ "trigger": "manual" }))
        );

        let non_positive = AppPlaySourceExtra {
            playlist_id: Some(PlaylistId(0)),
            ..Default::default()
        };
        assert_eq!(
            AppPlaySource::from_request(Some("playlist"), Some(non_positive)).extra(),
            None
        );
    }
}
