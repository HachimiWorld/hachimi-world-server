use crate::db::comment::CommentId;
use crate::db::song::SongId;
use crate::service::comment::{self, ReceivedReplyItem};
use crate::service::mention::{self, MentionCursor, ReceivedMentionItem};
use crate::service::message_center::{self, Channel, ReceivedLikeItem};
use crate::web::jwt::Claims;
use crate::web::result::WebResult;
use crate::web::state::AppState;
use crate::{err, ok};
use aide::axum::routing::{get_with, post_with};
use crate::web::routes::since;
use aide::axum::ApiRouter;
use axum::extract::{Query, State};
use axum::Json;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// @since 261006
pub fn router() -> ApiRouter<AppState> {
    ApiRouter::new()
        .api_route("/summary", get_with(summary, since("261006")))
        .api_route("/mark_read", post_with(mark_read, since("261006")))
        .api_route("/received_likes", get_with(received_likes, since("261006")))
        .api_route("/received_replies", get_with(received_replies, since("261021")))
        .api_route("/received_mentions", get_with(received_mentions, since("261216")))
}

/// @since 261006
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SummaryResp {
    /// Sum of the unread counts below, for the entry badge.
    pub total_unread: i64,
    pub system_unread: i64,
    pub like_unread: i64,
    pub follow_unread: i64,
    /// At most 100, which the client shows as "99+".
    /// @since 261021
    pub reply_unread: i64,
    /// At most 100, which the client shows as "99+".
    /// @since 261216
    pub mention_unread: i64,
    /// Likes after this are unread.
    pub like_read_time: DateTime<Utc>,
    /// Followers who followed after this are new.
    pub follow_read_time: DateTime<Utc>,
    /// Replies after this are unread.
    /// @since 261021
    pub reply_read_time: DateTime<Utc>,
    /// Mentions after this are unread.
    /// @since 261216
    pub mention_read_time: DateTime<Utc>,
}

async fn summary(claims: Claims, state: State<AppState>) -> WebResult<SummaryResp> {
    let x = message_center::summary(&state.sql_pool, claims.uid()).await?;
    ok!(SummaryResp {
        total_unread: x.system_unread + x.like_unread + x.follow_unread + x.reply_unread + x.mention_unread,
        system_unread: x.system_unread,
        like_unread: x.like_unread,
        follow_unread: x.follow_unread,
        reply_unread: x.reply_unread,
        mention_unread: x.mention_unread,
        like_read_time: x.like_read_time,
        follow_read_time: x.follow_read_time,
        reply_read_time: x.reply_read_time,
        mention_read_time: x.mention_read_time,
    })
}

/// @since 261006
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkReadReq {
    /// `like`, `follow`, `reply` (since 261021) or `mention` (since 261216). System notifications
    /// are marked through `/notification/*`.
    pub channel: String,
}

/// @since 261006
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MarkReadResp {
    pub read_time: DateTime<Utc>,
}

async fn mark_read(claims: Claims, state: State<AppState>, req: Json<MarkReadReq>) -> WebResult<MarkReadResp> {
    let Some(channel) = Channel::parse(&req.channel) else {
        err!("invalid_channel", "Channel must be `like`, `follow`, `reply` or `mention`")
    };
    let read_time = message_center::mark_read(&state.sql_pool, claims.uid(), channel).await?;
    ok!(MarkReadResp { read_time })
}

/// @since 261006
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedLikesReq {
    /// `latest_like_time` of the previous page's last item. Omit both for the first page.
    pub before_time: Option<DateTime<Utc>>,
    /// `song_id` of the previous page's last item.
    pub before_song_id: Option<SongId>,
    /// 1..=50, defaults to 20.
    pub limit: Option<i64>,
}

/// @since 261006
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedLikesResp {
    /// Most recently liked first.
    pub items: Vec<ReceivedLikeItem>,
    pub has_more: bool,
}

async fn received_likes(claims: Claims, state: State<AppState>, req: Query<ReceivedLikesReq>) -> WebResult<ReceivedLikesResp> {
    let before = match (req.before_time, req.before_song_id) {
        (Some(time), Some(song_id)) => Some((time, song_id)),
        (None, None) => None,
        _ => err!("invalid_cursor", "before_time and before_song_id must be given together"),
    };
    let limit = req.limit.unwrap_or(20).clamp(1, 50);
    let (items, has_more) = message_center::received_likes(&state.sql_pool, claims.uid(), before, limit).await?;
    ok!(ReceivedLikesResp { items, has_more })
}

/// @since 261021
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedRepliesReq {
    /// `comment.create_time` of the previous page's last item. Omit both for the first page.
    pub before_time: Option<DateTime<Utc>>,
    /// `comment.id` of the previous page's last item.
    pub before_comment_id: Option<CommentId>,
    /// 1..=50, defaults to 20.
    pub limit: Option<i64>,
}

/// @since 261021
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedRepliesResp {
    /// Newest first.
    pub items: Vec<ReceivedReplyItem>,
    pub has_more: bool,
}

/// Replies to the user's comments and comments on their songs, by others.
async fn received_replies(claims: Claims, state: State<AppState>, req: Query<ReceivedRepliesReq>) -> WebResult<ReceivedRepliesResp> {
    let before = match (req.before_time, req.before_comment_id) {
        (Some(time), Some(id)) => Some((time, id)),
        (None, None) => None,
        _ => err!("invalid_cursor", "before_time and before_comment_id must be given together"),
    };
    let limit = req.limit.unwrap_or(20).clamp(1, 50);
    let (items, has_more) = comment::received_replies(&state.sql_pool, claims.uid(), before, limit).await?;
    ok!(ReceivedRepliesResp { items, has_more })
}

/// @since 261216
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedMentionsReq {
    /// `next_cursor` of the previous page; omit for the first page.
    pub cursor: Option<String>,
    /// 1..=50, defaults to 20.
    pub limit: Option<i64>,
}

/// @since 261216
#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedMentionsResp {
    /// Newest first.
    pub items: Vec<ReceivedMentionItem>,
    /// Pass it back as `cursor` for the next page; `None` when there's no more.
    pub next_cursor: Option<String>,
}

/// Comments and moments that `@` mentioned the user, by others.
async fn received_mentions(claims: Claims, state: State<AppState>, req: Query<ReceivedMentionsReq>) -> WebResult<ReceivedMentionsResp> {
    let cursor = match req.cursor.as_deref() {
        None => None,
        Some(x) => match MentionCursor::decode(x) {
            Some(x) => Some(x),
            None => err!("invalid_cursor", "Invalid cursor"),
        },
    };
    let limit = req.limit.unwrap_or(20).clamp(1, 50);
    let (items, next_cursor) = mention::received_mentions(&state.sql_pool, claims.uid(), cursor, limit).await?;
    ok!(ReceivedMentionsResp { items, next_cursor: next_cursor.map(|x| x.encode()) })
}
