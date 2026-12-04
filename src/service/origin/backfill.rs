use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistId, OriginArtistName, OriginWork, OriginWorkArtist,
    OriginWorkDao, OriginWorkId, OriginWorkName, SongOriginQueryDao, CREATED_VIA_BACKFILL, STATUS_VERIFIED,
};
use crate::db::song::SongId;
use crate::service::origin::{normalize_origin_key, recount_works_and_artists, ORIGIN_MERGE_LOCK_KEY};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashSet};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackfillSkipReason {
    OriginTypeNotOrigin,
    SongHidden,
    SongPrivate,
    MissingTitle,
    MissingArtist,
}

impl fmt::Display for BackfillSkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::OriginTypeNotOrigin => "origin_type != 0 (derivative source)",
            Self::SongHidden => "song is hidden",
            Self::SongPrivate => "song is private",
            Self::MissingTitle => "missing origin_title",
            Self::MissingArtist => "missing origin_artist (ambiguous identity)",
        };
        f.write_str(label)
    }
}

#[derive(Debug, Clone)]
pub struct BackfillSkippedRow {
    pub origin_row_id: i64,
    pub song_id: SongId,
    pub song_display_id: String,
    pub origin_type: i32,
    pub origin_title: Option<String>,
    pub origin_artist: Option<String>,
    pub reason: BackfillSkipReason,
}

#[derive(Debug, Clone)]
pub struct BackfillCluster {
    pub key_title: String,
    pub key_artist: String,
    pub canonical_title: String,
    pub canonical_artist: String,
    pub reference_url: Option<String>,
    pub origin_row_ids: Vec<i64>,
    pub song_ids: Vec<SongId>,
    pub song_display_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BackfillPlan {
    pub clusters: Vec<BackfillCluster>,
    pub skipped: Vec<BackfillSkippedRow>,
}

#[derive(Debug, Clone)]
pub struct BackfillApplyResult {
    pub created_work_ids: Vec<OriginWorkId>,
    pub created_artist_ids: Vec<OriginArtistId>,
    pub affected_song_ids: Vec<SongId>,
}

fn normalize_key(raw: &str) -> String {
    normalize_origin_key(raw)
}

pub async fn plan_backfill(pool: &PgPool) -> anyhow::Result<BackfillPlan> {
    let rows = sqlx::query!(
        r#"SELECT o.id, o.song_id as "song_id: SongId", o.origin_type, o.origin_title, o.origin_artist, o.origin_url,
                  s.display_id, s.is_hidden, s.is_private
        FROM song_origin_info o
        JOIN songs s ON s.id = o.song_id
        WHERE o.origin_work_id IS NULL
          AND o.origin_song_id IS NULL
        ORDER BY o.id ASC"#
    )
    .fetch_all(pool)
    .await?;

    struct PendingItem {
        row_id: i64,
        song_id: SongId,
        display_id: String,
        title: String,
        artist: String,
        url: Option<String>,
    }

    let mut grouped: BTreeMap<(String, String), Vec<PendingItem>> = BTreeMap::new();
    let mut skipped = Vec::new();

    for row in rows {
        let skip = |reason| BackfillSkippedRow {
            origin_row_id: row.id,
            song_id: row.song_id,
            song_display_id: row.display_id.clone(),
            origin_type: row.origin_type,
            origin_title: row.origin_title.clone(),
            origin_artist: row.origin_artist.clone(),
            reason,
        };

        if row.origin_type != 0 {
            skipped.push(skip(BackfillSkipReason::OriginTypeNotOrigin));
            continue;
        }
        if row.is_hidden {
            skipped.push(skip(BackfillSkipReason::SongHidden));
            continue;
        }
        if row.is_private {
            skipped.push(skip(BackfillSkipReason::SongPrivate));
            continue;
        }

        let Some(title) = row.origin_title.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string) else {
            skipped.push(skip(BackfillSkipReason::MissingTitle));
            continue;
        };
        let Some(artist) = row.origin_artist.as_deref().map(str::trim).filter(|a| !a.is_empty()).map(str::to_string) else {
            skipped.push(skip(BackfillSkipReason::MissingArtist));
            continue;
        };
        let url = row.origin_url.as_deref().map(str::trim).filter(|u| !u.is_empty()).map(str::to_string);

        let key = (normalize_key(&title), normalize_key(&artist));
        grouped.entry(key).or_default().push(PendingItem {
            row_id: row.id,
            song_id: row.song_id,
            display_id: row.display_id,
            title,
            artist,
            url,
        });
    }

    let mut clusters = Vec::with_capacity(grouped.len());
    for ((key_title, key_artist), items) in grouped {
        let canonical_title = items[0].title.clone();
        let canonical_artist = items[0].artist.clone();
        let reference_url = items.iter().find_map(|i| i.url.clone());
        let origin_row_ids = items.iter().map(|i| i.row_id).collect();
        let song_ids = items.iter().map(|i| i.song_id).collect();
        let song_display_ids = items.iter().map(|i| i.display_id.clone()).collect();
        clusters.push(BackfillCluster {
            key_title,
            key_artist,
            canonical_title,
            canonical_artist,
            reference_url,
            origin_row_ids,
            song_ids,
            song_display_ids,
        });
    }

    Ok(BackfillPlan { clusters, skipped })
}

pub async fn apply_backfill(pool: &PgPool, plan: &BackfillPlan) -> anyhow::Result<BackfillApplyResult> {
    if plan.clusters.is_empty() {
        return Ok(BackfillApplyResult {
            created_work_ids: Vec::new(),
            created_artist_ids: Vec::new(),
            affected_song_ids: Vec::new(),
        });
    }

    let now = Utc::now();
    let mut tx = pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock_shared(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let mut artist_cache: std::collections::HashMap<String, OriginArtistId> = std::collections::HashMap::new();
    let mut created_work_ids = Vec::with_capacity(plan.clusters.len());
    let mut created_artist_ids = Vec::new();
    let mut affected_song_set = HashSet::new();
    let mut affected_song_ids = Vec::new();

    for cluster in &plan.clusters {
        let artist_id = if let Some(&existing_id) = artist_cache.get(&cluster.key_artist) {
            existing_id
        } else {
            let id = OriginArtistDao::insert(
                &mut *tx,
                &OriginArtist {
                    id: OriginArtistId(0),
                    canonical_name: cluster.canonical_artist.clone(),
                    normalized_name: normalize_key(&cluster.canonical_artist),
                    default_locale: Some("zh-CN".to_string()),
                    avatar_url: None,
                    avatar_license: None,
                    avatar_attribution: None,
                    status: STATUS_VERIFIED,
                    merged_into_id: None,
                    song_count: 0,
                    created_via: Some(CREATED_VIA_BACKFILL.to_string()),
                    create_time: now,
                    update_time: now,
                },
            )
            .await?;
            OriginArtistDao::insert_names_ignore(
                &mut tx,
                &[OriginArtistName {
                    id: 0,
                    artist_id: id,
                    locale: None,
                    name: cluster.canonical_artist.clone(),
                    normalized_name: normalize_key(&cluster.canonical_artist),
                    is_primary: true,
                    source: "legacy_backfill".to_string(),
                }],
            )
            .await?;
            artist_cache.insert(cluster.key_artist.clone(), id);
            created_artist_ids.push(id);
            id
        };

        let work_id = OriginWorkDao::insert(
            &mut *tx,
            &OriginWork {
                id: OriginWorkId(0),
                canonical_title: cluster.canonical_title.clone(),
                normalized_title: normalize_key(&cluster.canonical_title),
                default_locale: Some("zh-CN".to_string()),
                release_year: None,
                reference_url: cluster.reference_url.clone(),
                status: STATUS_VERIFIED,
                merged_into_id: None,
                song_count: 0,
                created_via: Some(CREATED_VIA_BACKFILL.to_string()),
                create_time: now,
                update_time: now,
            },
        )
        .await?;

        OriginWorkDao::insert_names_ignore(
            &mut tx,
            &[OriginWorkName {
                id: 0,
                work_id,
                locale: None,
                name: cluster.canonical_title.clone(),
                normalized_name: normalize_key(&cluster.canonical_title),
                is_primary: true,
                source: "legacy_backfill".to_string(),
            }],
        )
        .await?;

        OriginWorkDao::replace_artists(
            &mut tx,
            work_id,
            &[OriginWorkArtist {
                work_id,
                artist_id,
                sort_order: 0,
            }],
        )
        .await?;

        sqlx::query!(
            "UPDATE song_origin_info SET origin_work_id = $1 WHERE id = ANY($2) AND origin_work_id IS NULL",
            work_id as OriginWorkId,
            &cluster.origin_row_ids,
        )
        .execute(&mut *tx)
        .await?;

        created_work_ids.push(work_id);
        for &sid in &cluster.song_ids {
            if affected_song_set.insert(sid) {
                affected_song_ids.push(sid);
            }
        }
    }

    recount_works_and_artists(&mut tx, &created_work_ids, &created_artist_ids, now).await?;
    tx.commit().await?;

    Ok(BackfillApplyResult {
        created_work_ids,
        created_artist_ids,
        affected_song_ids,
    })
}
