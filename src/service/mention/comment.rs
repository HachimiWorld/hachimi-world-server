//! Comments as a mention source.

use super::{CommentMentionView, MentionSourceAdapter, MentionSourceView};
use crate::db::comment::CommentId;
use crate::db::user::UserId;
use crate::service::comment;
use sqlx::PgPool;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CommentMentions;

impl MentionSourceAdapter for CommentMentions {
    fn name(&self) -> &'static str {
        "comment"
    }

    async fn load_many(
        &self,
        pool: &PgPool,
        viewer_uid: UserId,
        source_ids: &[i64],
    ) -> anyhow::Result<HashMap<i64, MentionSourceView>> {
        let ids: Vec<CommentId> = source_ids.iter().map(|&id| CommentId(id)).collect();
        let loaded = comment::load_mention_views(pool, viewer_uid, &ids).await?;
        Ok(loaded
            .into_iter()
            .map(|(id, (comment, target))| {
                (id.0, MentionSourceView::Comment(CommentMentionView { comment, target }))
            })
            .collect())
    }
}
