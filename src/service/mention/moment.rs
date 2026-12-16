//! Moments as a mention source.

use super::{
    hydrate_with_usernames, parse_stored, MentionSourceAdapter, MentionSourceView,
    MomentMentionView, StoredMention,
};
use crate::db::moment::{MomentDao, MomentId};
use crate::db::user::{IUserDao, UserDao, UserId};
use crate::service::moment::StoredImage;
use sqlx::PgPool;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MomentMentions;

impl MentionSourceAdapter for MomentMentions {
    fn name(&self) -> &'static str {
        "moment"
    }

    async fn load_many(
        &self,
        pool: &PgPool,
        _viewer_uid: UserId,
        source_ids: &[i64],
    ) -> anyhow::Result<HashMap<i64, MentionSourceView>> {
        let ids: Vec<MomentId> = source_ids.iter().map(|&id| MomentId(id)).collect();
        let moments: Vec<_> = MomentDao::list_by_ids(pool, &ids)
            .await?
            .into_iter()
            .filter(|m| m.is_visible())
            .collect();
        if moments.is_empty() {
            return Ok(HashMap::new());
        }

        let stored_spans: Vec<Vec<StoredMention>> =
            moments.iter().map(|m| parse_stored(&m.mentions)).collect();
        let mut mention_uids: Vec<UserId> = stored_spans
            .iter()
            .flat_map(|list| list.iter().map(|x| x.uid))
            .collect();
        mention_uids.sort();
        mention_uids.dedup();
        let usernames: HashMap<UserId, String> = if mention_uids.is_empty() {
            HashMap::new()
        } else {
            UserDao::list_by_ids(pool, &mention_uids)
                .await?
                .into_iter()
                .map(|u| (u.id, u.username))
                .collect()
        };

        let mut views = HashMap::with_capacity(moments.len());
        for (moment, spans) in moments.into_iter().zip(stored_spans) {
            let images: Vec<StoredImage> =
                serde_json::from_value(moment.images).unwrap_or_default();
            let image_thumb_url = images.into_iter().next().map(|img| img.thumb_url);
            views.insert(
                moment.id.0,
                MentionSourceView::Moment(MomentMentionView {
                    moment_id: moment.id,
                    content: moment.content,
                    mentions: hydrate_with_usernames(spans, &usernames),
                    image_thumb_url,
                }),
            );
        }
        Ok(views)
    }
}
