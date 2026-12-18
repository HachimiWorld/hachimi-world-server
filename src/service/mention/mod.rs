//! Inline `@` mentions in comments, moments, and future content sources, plus the derived
//! "Mentions" inbox in the message center.
//!
//! Each content aggregate owns its inline mention spans as JSONB (`comments.mentions`,
//! `moments.mentions`) as the source of truth for rendering. The `received_mentions` table is a
//! derived inbox projection keyed by `(target_uid, create_time DESC, id DESC)`, decoupled from
//! source tables via `is_visible` and [MentionSource] (`enum_dispatch` over [MentionSourceAdapter]).
//! Adding a new mention source (such as post bodies) means a new adapter file and a variant on
//! [MentionSource] and [MentionSourceView]; the inbox DAO and message center do not change.

mod comment;
mod moment;

use crate::db::mention::{ReceivedMentionDao, ReceivedMentionId};
use crate::db::moment::MomentId;
use crate::db::user::{IUserDao, UserDao, UserId};
use crate::service::comment::{CommentItem, ReplyTarget};
use crate::service::errors::{ServiceError, ServiceResult};
use chrono::{DateTime, Utc};
use enum_dispatch::enum_dispatch;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, PgTransaction};
use std::collections::{HashMap, HashSet};
use strum::{EnumIter, IntoEnumIterator};

/// Maximum distinct users mentioned in one comment.
/// @since 261216
pub const COMMENT_MAX_USERS: usize = 5;
/// Maximum total mention spans in one comment.
/// @since 261216
pub const COMMENT_MAX_ENTITIES: usize = 10;
/// Maximum distinct users mentioned in one moment.
/// @since 261216
pub const MOMENT_MAX_USERS: usize = 10;
/// Maximum total mention spans in one moment.
/// @since 261216
pub const MOMENT_MAX_ENTITIES: usize = 20;
/// Unread mentions are counted up to this; clients show > 99 as "99+".
/// @since 261216
pub const MAX_UNREAD_MENTIONS: i64 = 100;

#[derive(Debug, thiserror::Error)]
pub enum MentionError {
    #[error("too many mentions")]
    TooManyMentions,
    #[error("invalid mentions")]
    InvalidMentions,
}

/// An inline mention span as stored in `comments.mentions` / `moments.mentions` and pending
/// content-review payloads. Offsets are UTF-16 code units relative to the trimmed `content`.
/// @since 261216
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMention {
    pub uid: UserId,
    pub offset: u32,
    pub length: u32,
}

/// A mention span submitted by the client when creating a comment or moment.
/// `offset` and `length` are UTF-16 code units relative to the trimmed `content`.
/// @since 261216
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MentionInput {
    pub uid: UserId,
    /// Start index in UTF-16 code units, relative to trimmed `content`.
    pub offset: u32,
    /// Span length in UTF-16 code units (including the leading `@`).
    pub length: u32,
}

/// A hydrated mention span returned alongside a comment or moment.
/// @since 261216
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MentionItem {
    pub uid: UserId,
    /// Start index in UTF-16 code units, relative to `content`.
    pub offset: u32,
    /// Span length in UTF-16 code units (including the leading `@`).
    pub length: u32,
    /// Current username of `uid`; the original `@username` snapshot stays in `content`.
    pub username: String,
}

/// Who created the content that mentioned the viewer.
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MentionActor {
    pub uid: UserId,
    pub username: String,
    pub avatar_url: Option<String>,
    /// @since 261218
    #[serde(default)]
    pub is_creator: bool,
}

/// A comment that mentioned the viewer, and what the comment is on.
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CommentMentionView {
    pub comment: CommentItem,
    pub target: ReplyTarget,
}

/// A lightweight projection of a moment that mentioned the viewer.
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MomentMentionView {
    pub moment_id: MomentId,
    pub content: String,
    pub mentions: Vec<MentionItem>,
    /// Thumbnail of the first image, if any.
    pub image_thumb_url: Option<String>,
}

/// Polymorphic payload of a received mention, tagged by `kind` with `data`.
/// Clients decode unknown `kind`s as `Unknown` so new mention sources never break old clients.
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum MentionSourceView {
    Comment(CommentMentionView),
    Moment(MomentMentionView),
}

/// One item in the "Mentions" channel of the message center.
/// @since 261216
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReceivedMentionItem {
    pub id: ReceivedMentionId,
    pub create_time: DateTime<Utc>,
    pub actor: MentionActor,
    pub source: MentionSourceView,
}

/// Where a page of received mentions ended: `<micros>.<id>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MentionCursor {
    pub time: DateTime<Utc>,
    pub id: ReceivedMentionId,
}

impl MentionCursor {
    pub fn encode(&self) -> String {
        format!("{}.{}", self.time.timestamp_micros(), self.id)
    }

    pub fn decode(s: &str) -> Option<Self> {
        let (time, id) = s.split_once('.')?;
        Some(MentionCursor {
            time: DateTime::from_timestamp_micros(time.parse().ok()?)?,
            id: ReceivedMentionId(id.parse().ok()?),
        })
    }
}

/// Every kind of content that can carry mentions into the inbox.
/// @since 261216
#[enum_dispatch(MentionSourceAdapter)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter)]
pub enum MentionSource {
    Comment(comment::CommentMentions),
    Moment(moment::MomentMentions),
}

#[allow(async_fn_in_trait)]
#[enum_dispatch]
pub trait MentionSourceAdapter {
    /// Name stored in `received_mentions.source_type`, such as `comment` or `moment`.
    fn name(&self) -> &'static str;

    /// Loads visible mention source views for `viewer_uid`, keyed by `source_id`.
    /// Sources that are gone or not visible to `viewer_uid` are omitted.
    async fn load_many(
        &self,
        pool: &PgPool,
        viewer_uid: UserId,
        source_ids: &[i64],
    ) -> anyhow::Result<HashMap<i64, MentionSourceView>>;
}

impl MentionSource {
    pub fn parse(s: &str) -> Option<Self> {
        Self::iter().find(|x| x.name() == s)
    }

    pub fn as_str(self) -> &'static str {
        self.name()
    }

    pub fn comment() -> Self {
        Self::Comment(comment::CommentMentions)
    }

    pub fn moment() -> Self {
        Self::Moment(moment::MomentMentions)
    }
}

/// Slices `s` by UTF-16 code-unit `offset` and `length`. Returns `None` if `length == 0`, the
/// range is out of bounds, or either endpoint lands in the middle of a UTF-16 surrogate pair.
pub fn utf16_slice(s: &str, offset: u32, length: u32) -> Option<&str> {
    if length == 0 {
        return None;
    }
    let end = offset.checked_add(length)?;
    let mut utf16_pos: u32 = 0;
    let mut byte_start: Option<usize> = None;
    let mut byte_end: Option<usize> = None;

    for (byte_idx, ch) in s.char_indices() {
        if utf16_pos == offset {
            byte_start = Some(byte_idx);
        }
        utf16_pos = utf16_pos.checked_add(ch.len_utf16() as u32)?;
        if utf16_pos == end {
            byte_end = Some(byte_idx + ch.len_utf8());
            break;
        }
        if utf16_pos > end {
            break;
        }
    }

    Some(&s[byte_start?..byte_end?])
}

/// Validates submitted mention spans against trimmed `content` and current users.
///
/// Structural errors (too many spans/users, out-of-bounds, split surrogate pairs, overlapping
/// spans) fail with [MentionError]. Spans whose target user does not exist, is banned, or whose
/// current username does not match the `@<name>` slice in `content` are silently dropped so that a
/// concurrent rename never blocks posting and spoofed `uid`s never take effect.
pub async fn validate_and_prepare(
    pool: &PgPool,
    content: &str,
    inputs: &[MentionInput],
    max_users: usize,
    max_entities: usize,
) -> ServiceResult<Vec<StoredMention>, MentionError> {
    if inputs.is_empty() {
        return Ok(vec![]);
    }
    if inputs.len() > max_entities {
        return Err(ServiceError::BusinessError(MentionError::TooManyMentions));
    }

    let mut sorted: Vec<&MentionInput> = inputs.iter().collect();
    sorted.sort_by_key(|x| (x.offset, x.length));

    let mut prev_end: u32 = 0;
    let mut slices: Vec<(&MentionInput, &str)> = Vec::with_capacity(sorted.len());
    let mut distinct_uids: HashSet<UserId> = HashSet::new();

    for input in sorted {
        let Some(slice) = utf16_slice(content, input.offset, input.length) else {
            return Err(ServiceError::BusinessError(MentionError::InvalidMentions));
        };
        let Some(end) = input.offset.checked_add(input.length) else {
            return Err(ServiceError::BusinessError(MentionError::InvalidMentions));
        };
        if input.offset < prev_end {
            return Err(ServiceError::BusinessError(MentionError::InvalidMentions));
        }
        prev_end = end;
        distinct_uids.insert(input.uid);
        slices.push((input, slice));
    }

    if distinct_uids.len() > max_users {
        return Err(ServiceError::BusinessError(MentionError::TooManyMentions));
    }

    let uid_list: Vec<UserId> = distinct_uids.into_iter().collect();
    let users: HashMap<UserId, (String, bool)> = UserDao::list_by_ids(pool, &uid_list)
        .await?
        .into_iter()
        .map(|u| (u.id, (u.username, u.is_banned)))
        .collect();

    let prepared = slices
        .into_iter()
        .filter_map(|(input, slice)| {
            let (username, is_banned) = users.get(&input.uid)?;
            if *is_banned {
                return None;
            }
            let mentioned_name = slice.strip_prefix('@')?;
            if mentioned_name != username {
                return None;
            }
            Some(StoredMention {
                uid: input.uid,
                offset: input.offset,
                length: input.length,
            })
        })
        .collect();

    Ok(prepared)
}

/// Parses a `mentions` JSONB column into stored spans. Returns an empty list on invalid JSON.
pub(crate) fn parse_stored(value: &Value) -> Vec<StoredMention> {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

/// Hydrates stored mention spans using an already-loaded `uid -> username` map.
pub(crate) fn hydrate_with_usernames(
    spans: Vec<StoredMention>,
    usernames: &HashMap<UserId, String>,
) -> Vec<MentionItem> {
    spans
        .into_iter()
        .map(|x| MentionItem {
            username: usernames.get(&x.uid).cloned().unwrap_or_default(),
            uid: x.uid,
            offset: x.offset,
            length: x.length,
        })
        .collect()
}

/// Records derived inbox rows for `mentions` of `(source, source_id)` in the caller's transaction.
/// Self-mentions (`actor_uid`), duplicate target users, and `exclude_uid` (such as a comment's
/// `reply_to_uid` who already receives a reply notification) are left out.
pub async fn record_inbox(
    tx: &mut PgTransaction<'_>,
    source: MentionSource,
    source_id: i64,
    actor_uid: UserId,
    mentions: &[StoredMention],
    exclude_uid: Option<UserId>,
    create_time: DateTime<Utc>,
) -> sqlx::Result<()> {
    let mut seen: HashSet<UserId> = HashSet::new();
    let target_uids: Vec<UserId> = mentions
        .iter()
        .map(|x| x.uid)
        .filter(|&uid| uid != actor_uid && exclude_uid != Some(uid) && seen.insert(uid))
        .collect();
    if target_uids.is_empty() {
        return Ok(());
    }
    ReceivedMentionDao::insert_many(&mut **tx, source.as_str(), source_id, actor_uid, &target_uids, create_time).await
}

/// Keeps the derived `is_visible` flag in `received_mentions` in step with its source's visibility,
/// in the same transaction.
pub async fn set_source_visible(
    tx: &mut PgTransaction<'_>,
    source: MentionSource,
    source_id: i64,
    is_visible: bool,
) -> sqlx::Result<()> {
    ReceivedMentionDao::set_source_visible(&mut **tx, source.as_str(), source_id, is_visible).await
}

/// How many visible mentions `uid` received after `after`, up to [MAX_UNREAD_MENTIONS].
pub async fn count_unread_after(pool: &PgPool, uid: UserId, after: DateTime<Utc>) -> sqlx::Result<i64> {
    ReceivedMentionDao::count_visible_after(pool, uid, after, MAX_UNREAD_MENTIONS).await
}

/// Visible mentions received by `uid`, newest first, continuing before `cursor`.
/// Returns the hydrated page and the next cursor, if any.
pub async fn received_mentions(
    pool: &PgPool,
    uid: UserId,
    cursor: Option<MentionCursor>,
    limit: i64,
) -> anyhow::Result<(Vec<ReceivedMentionItem>, Option<MentionCursor>)> {
    let mut rows = ReceivedMentionDao::page_visible_by_target(
        pool,
        uid,
        cursor.map(|x| (x.time, x.id)),
        limit + 1,
    )
    .await?;
    let next_cursor = if rows.len() as i64 > limit {
        rows.truncate(limit as usize);
        rows.last().map(|x| MentionCursor { time: x.create_time, id: x.id })
    } else {
        None
    };

    if rows.is_empty() {
        return Ok((vec![], next_cursor));
    }

    let mut actor_ids: Vec<UserId> = rows.iter().map(|x| x.actor_uid).collect();
    actor_ids.sort();
    actor_ids.dedup();
    let (actor_rows, creator_uids) = tokio::try_join!(
        UserDao::list_by_ids(pool, &actor_ids),
        crate::service::user::load_public_creator_uids(pool, &actor_ids),
    )?;
    let actors: HashMap<UserId, MentionActor> = actor_rows
        .into_iter()
        .map(|u| {
            let is_creator = !u.is_banned && creator_uids.contains(&u.id);
            (u.id, MentionActor { uid: u.id, username: u.username, avatar_url: u.avatar_url, is_creator })
        })
        .collect();

    let mut views: HashMap<(MentionSource, i64), MentionSourceView> = HashMap::new();
    for source in MentionSource::iter() {
        let ids: Vec<i64> = rows
            .iter()
            .filter(|x| MentionSource::parse(&x.source_type) == Some(source))
            .map(|x| x.source_id)
            .collect();
        if ids.is_empty() {
            continue;
        }
        for (id, view) in source.load_many(pool, uid, &ids).await? {
            views.insert((source, id), view);
        }
    }

    let items = rows
        .into_iter()
        .filter_map(|row| {
            let source_kind = MentionSource::parse(&row.source_type)?;
            let source = views.remove(&(source_kind, row.source_id))?;
            let actor = actors.get(&row.actor_uid).cloned()?;
            Some(ReceivedMentionItem {
                id: row.id,
                create_time: row.create_time,
                actor,
                source,
            })
        })
        .collect();

    Ok((items, next_cursor))
}

#[cfg(test)]
mod tests {
    use super::{utf16_slice, MentionCursor};
    use crate::db::mention::ReceivedMentionId;
    use chrono::{SubsecRound, Utc};

    #[test]
    fn utf16_slice_handles_ascii_cjk_and_emoji() {
        // ASCII + CJK
        let s = "你好 @哈基米 hello";
        // '你'(1) '好'(1) ' '(1) -> offset 3; "@哈基米" -> 4 UTF-16 units
        assert_eq!(utf16_slice(s, 3, 4), Some("@哈基米"));

        // Supplementary emoji (2 UTF-16 units) before mention
        let s2 = "🎵🔥 @Hachimi World!";
        // '🎵'(2) + '🔥'(2) + ' '(1) = 5; "@Hachimi World" = 14
        assert_eq!(utf16_slice(s2, 5, 14), Some("@Hachimi World"));
        // Splitting surrogate pair fails
        assert_eq!(utf16_slice(s2, 1, 2), None);
        assert_eq!(utf16_slice(s2, 0, 1), None);

        // Emoji inside username (ZWJ sequence: ❤️‍🔥 = U+2764(1) + U+FE0F(1) + U+200D(1) + U+1F525(2) = 5 UTF-16 units)
        let s3 = "@❤️‍🔥哈基米 ok";
        assert_eq!(utf16_slice(s3, 0, 1 + 5 + 3), Some("@❤️‍🔥哈基米"));

        // Edge cases
        assert_eq!(utf16_slice(s, 3, 0), None);
        assert_eq!(utf16_slice(s, 100, 1), None);
        assert_eq!(utf16_slice(s, 3, 100), None);
    }

    #[test]
    fn mention_cursor_round_trips() {
        let cursor = MentionCursor {
            time: Utc::now().trunc_subsecs(6),
            id: ReceivedMentionId(42),
        };
        assert_eq!(MentionCursor::decode(&cursor.encode()), Some(cursor));
        assert_eq!(MentionCursor::decode("bad"), None);
        assert_eq!(MentionCursor::decode("123.abc"), None);
    }
}
