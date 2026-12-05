use crate::db::origin::{OriginArtistId, OriginWorkId, SongOriginQueryDao, CREATED_VIA_BACKFILL, STATUS_UNVERIFIED};
use crate::db::song::SongId;
use crate::service::origin::{
    clean_free_text_artist, clean_free_text_title, normalize_origin_key, on_song_origins_changed_tx,
    resolve_free_text_origin_tx, FreeTextOriginPolicy,
    FreeTextResolution, ORIGIN_MERGE_LOCK_KEY,
};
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
            Self::MissingTitle => "missing or placeholder origin_title",
            Self::MissingArtist => "missing or placeholder origin_artist (ambiguous identity)",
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

/// Backfilled rows are text users typed, like the legacy fallback's, so new entries start unverified and
/// only a contributor verifies them; later approvals do not (see `approval_may_verify`).
pub const BACKFILL_POLICY: FreeTextOriginPolicy = FreeTextOriginPolicy {
    new_status: STATUS_UNVERIFIED,
    created_via: CREATED_VIA_BACKFILL,
    name_source: "legacy_backfill",
    default_locale: Some("zh-CN"),
    create_artistless: false,
};

#[derive(Debug, Clone)]
pub struct BackfillApplyResult {
    /// One per cluster of the plan, in order. In a dry run, `Created` carries IDs that were rolled back.
    pub resolutions: Vec<FreeTextResolution>,
    pub created_work_ids: Vec<OriginWorkId>,
    pub created_artist_ids: Vec<OriginArtistId>,
    /// Works now bound to backfilled rows (matched or created), and their artists: their `song_count` changed.
    pub affected_work_ids: Vec<OriginWorkId>,
    pub affected_artist_ids: Vec<OriginArtistId>,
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

        // Cleaned as the resolver cleans it, so 《X》 and X land in one cluster.
        let Some(title) = clean_free_text_title(row.origin_title.as_deref()) else {
            skipped.push(skip(BackfillSkipReason::MissingTitle));
            continue;
        };
        let Some(artist) = clean_free_text_artist(row.origin_artist.as_deref()) else {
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

/// Resolves each cluster with [`resolve_free_text_origin_tx`] and [`BACKFILL_POLICY`]: an existing work is
/// reused, ambiguous names are left unbound, and only text that matches nothing creates entries. Runs in one
/// transaction holding `ORIGIN_MERGE_LOCK_KEY` exclusively, so approvals, imports and merges wait for it.
/// With `commit = false` the transaction is rolled back: a dry run that reports what would happen.
pub async fn apply_backfill(pool: &PgPool, plan: &BackfillPlan, commit: bool) -> anyhow::Result<BackfillApplyResult> {
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    SongOriginQueryDao::advisory_xact_lock(&mut tx, ORIGIN_MERGE_LOCK_KEY).await?;

    let mut resolutions = Vec::with_capacity(plan.clusters.len());
    let mut bound_work_ids = Vec::new();
    let mut created_work_ids = Vec::new();
    let mut created_artist_ids = Vec::new();
    let mut affected_song_set = HashSet::new();
    let mut affected_song_ids = Vec::new();

    for cluster in &plan.clusters {
        let resolution = resolve_free_text_origin_tx(
            &mut tx,
            &cluster.canonical_title,
            Some(&cluster.canonical_artist),
            cluster.reference_url.as_deref(),
            &BACKFILL_POLICY,
            now,
        )
        .await?;
        resolutions.push(resolution);
        if let FreeTextResolution::Created { work, artist } = resolution {
            created_work_ids.push(work);
            created_artist_ids.extend(artist);
        }
        let Some(work_id) = resolution.work_id() else {
            continue;
        };
        SongOriginQueryDao::update_unbound_work_id_by_ids(&mut *tx, &cluster.origin_row_ids, work_id).await?;
        bound_work_ids.push(work_id);
        for &sid in &cluster.song_ids {
            if affected_song_set.insert(sid) {
                affected_song_ids.push(sid);
            }
        }
    }

    let (affected_work_ids, affected_artist_ids) = if bound_work_ids.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        on_song_origins_changed_tx(&mut tx, &bound_work_ids, &[]).await?
    };
    if commit {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }

    Ok(BackfillApplyResult {
        resolutions,
        created_work_ids,
        created_artist_ids,
        affected_work_ids,
        affected_artist_ids,
        affected_song_ids,
    })
}
