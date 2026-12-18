//! The message center: unread counts of every kind of message, and the kinds that are read as a
//! whole, received likes, new followers and replies. Each of those keeps one read time per user;
//! opening it marks everything up to now read. System notifications are read one by one, see
//! [crate::service::notification].

use crate::db::follow::FollowDao;
use crate::db::message_read_mark::{MessageReadMark, MessageReadMarkDao};
use crate::db::received_like::ReceivedLikeDao;
use crate::db::song::{ISongDao, Song, SongDao, SongId};
use crate::db::user::{IUserDao, UserDao, UserId};
use crate::service::comment;
use crate::service::mention;
use crate::service::notification;
use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::HashMap;

/// Before a user first opens a kind, only messages from this many days back are unread, so a
/// long-time user doesn't start with thousands.
const DEFAULT_UNREAD_DAYS: i64 = 30;
/// Likers shown per song.
const LATEST_LIKERS: i64 = 3;

/// A kind of message read as a whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Like,
    Follow,
    /// Replies to the user's comments, and comments on their songs.
    /// @since 261021
    Reply,
    /// `@` mentions of the user in comments, moments, or future sources.
    /// @since 261216
    Mention,
}

impl Channel {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "like" => Some(Self::Like),
            "follow" => Some(Self::Follow),
            "reply" => Some(Self::Reply),
            "mention" => Some(Self::Mention),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Like => "like",
            Self::Follow => "follow",
            Self::Reply => "reply",
            Self::Mention => "mention",
        }
    }
}

/// @since 261006
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summary {
    pub system_unread: i64,
    pub like_unread: i64,
    pub follow_unread: i64,
    /// At most [comment::MAX_UNREAD_REPLIES], shown as "99+".
    /// @since 261021
    pub reply_unread: i64,
    /// At most [mention::MAX_UNREAD_MENTIONS], shown as "99+".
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

pub async fn summary(pool: &PgPool, uid: UserId) -> sqlx::Result<Summary> {
    let marks: HashMap<String, DateTime<Utc>> = MessageReadMarkDao::list_by_uid(pool, uid).await?
        .into_iter()
        .map(|x| (x.channel, x.read_time))
        .collect();
    let default_read_time = Utc::now() - Duration::days(DEFAULT_UNREAD_DAYS);
    let read_time = |channel: Channel| marks.get(channel.as_str()).copied().unwrap_or(default_read_time);
    let like_read_time = read_time(Channel::Like);
    let follow_read_time = read_time(Channel::Follow);
    let reply_read_time = read_time(Channel::Reply);
    let mention_read_time = read_time(Channel::Mention);

    Ok(Summary {
        system_unread: notification::unread_count(pool, uid).await?,
        like_unread: ReceivedLikeDao::count_after(pool, uid, like_read_time).await?,
        follow_unread: FollowDao::count_followers_after(pool, uid, follow_read_time).await?,
        reply_unread: comment::count_received_replies_after(pool, uid, reply_read_time).await?,
        mention_unread: mention::count_unread_after(pool, uid, mention_read_time).await?,
        like_read_time,
        follow_read_time,
        reply_read_time,
        mention_read_time,
    })
}

/// Marks everything in `channel` up to now read. Returns the new read time.
pub async fn mark_read(pool: &PgPool, uid: UserId, channel: Channel) -> sqlx::Result<DateTime<Utc>> {
    // PostgreSQL keeps microseconds; return what is stored
    let now = Utc::now().trunc_subsecs(6);
    let mark = MessageReadMark {
        uid,
        channel: channel.as_str().to_string(),
        read_time: now,
        update_time: now,
    };
    MessageReadMarkDao::upsert(pool, &mark).await?;
    Ok(now)
}

/// @since 261006
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Liker {
    pub uid: UserId,
    pub username: String,
    pub avatar_url: Option<String>,
    /// @since 261218
    #[serde(default)]
    pub is_creator: bool,
}

/// The likes one song received from others.
/// @since 261006
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedLikeItem {
    pub song_id: SongId,
    pub song_display_id: String,
    pub song_title: String,
    pub cover_url: String,
    /// All likes from others, not only unread ones.
    pub like_count: i64,
    pub latest_like_time: DateTime<Utc>,
    /// The latest few, newest first.
    pub latest_likers: Vec<Liker>,
}

/// Songs of `uid` with likes from others, most recently liked first. Returns the page and whether
/// there are more.
pub async fn received_likes(
    pool: &PgPool,
    uid: UserId,
    before: Option<(DateTime<Utc>, SongId)>,
    limit: i64,
) -> sqlx::Result<(Vec<ReceivedLikeItem>, bool)> {
    let mut liked = ReceivedLikeDao::list_liked_songs(pool, uid, before, limit + 1).await?;
    let has_more = liked.len() as i64 > limit;
    liked.truncate(limit as usize);

    let song_ids: Vec<SongId> = liked.iter().map(|x| x.song_id).collect();
    let mut songs: HashMap<SongId, Song> = SongDao::list_by_ids(pool, &song_ids).await?
        .into_iter()
        .map(|x| (x.id, x))
        .collect();
    let latest = ReceivedLikeDao::list_latest_by_songs(pool, &song_ids, LATEST_LIKERS).await?;
    let user_ids: Vec<UserId> = latest.iter().map(|x| x.user_id).collect();
    let (user_rows, creator_uids) = tokio::try_join!(
        UserDao::list_by_ids(pool, &user_ids),
        crate::service::user::load_public_creator_uids(pool, &user_ids),
    )?;
    let users: HashMap<UserId, Liker> = user_rows
        .into_iter()
        .map(|x| {
            let is_creator = !x.is_banned && creator_uids.contains(&x.id);
            (x.id, Liker { uid: x.id, username: x.username, avatar_url: x.avatar_url, is_creator })
        })
        .collect();
    let mut likers: HashMap<SongId, Vec<Liker>> = HashMap::new();
    for like in latest {
        if let Some(user) = users.get(&like.user_id) {
            likers.entry(like.song_id).or_default().push(user.clone());
        }
    }

    let items = liked.into_iter().filter_map(|x| {
        let song = songs.remove(&x.song_id)?;
        Some(ReceivedLikeItem {
            latest_likers: likers.remove(&x.song_id).unwrap_or_default(),
            song_id: x.song_id,
            song_display_id: song.display_id,
            song_title: song.title,
            cover_url: song.cover_art_url,
            like_count: x.like_count,
            latest_like_time: x.latest_like_time,
        })
    }).collect();
    Ok((items, has_more))
}
