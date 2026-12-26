//! Creator playback & source analytics service.
//!
//! Architecture (DDIA):
//! - **System of Record**: `song_plays`, `song_likes`, `comments`, `songs`, `playlists`.
//! - **Derived Data**: `song_play_daily_stats`, `song_play_daily_source_stats`, and
//!   `song_play_daily_rollup_dates` (recomputable at any time via [rollup_day] or the backfill CLI).
//! - **Hot/Cold Hybrid Read**: historical `Asia/Shanghai` dates present in the rollup ledger are
//!   read from the compact daily tables, while un-materialized dates (normally only today) are
//!   read live via `idx_song_plays_song_time`. This avoids write-path lock contention while
//!   guaranteeing real-time accuracy with zero double-counting and zero missing days.
//! - **Forward Compatibility**: all extensible identifiers (`channel`, `source_type`, `trigger`,
//!   `granularity`, `referrer_kind`) are open strings with optional fallback labels.

use crate::db::creator_analytics::{
    CreatorAnalyticsDao, CreatorSongRow, LEGACY_SOURCE_TYPE, SongPlayDailyRollupDao,
    SongPlayDailySourceStatsDao, SongPlayDailyStatsDao,
};
use crate::db::playlist::PlaylistId;
use crate::db::song::SongId;
use crate::db::user::UserId;
use crate::service::analytics::{SHANGHAI_TZ_NAME, shanghai_date, shanghai_day_bounds};
use crate::util::redlock::RedLock;
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use metrics::histogram;
use redis::AsyncCommands;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{Duration, Instant};
use tracing::warn;

pub const METRIC_QUERY_DURATION: &str = "creator_analytics_query_duration_seconds";
pub const METRIC_ROLLUP_DURATION: &str = "creator_analytics_rollup_duration_seconds";

const CACHE_TTL_SHORT_SECS: u64 = 120;
const CACHE_TTL_ALL_SECS: u64 = 300;
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const TOP_PLAYLIST_LIMIT: usize = 5;

/// Normalized time window for creator analytics queries.
/// @since 261218
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AnalyticsRange {
    SevenDays,
    ThirtyDays,
    All,
}

impl AnalyticsRange {
    /// Parses a user-supplied range string, defaulting safely to `30d` on missing or unknown input.
    pub fn parse_lenient(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("7d") => Self::SevenDays,
            Some("30d") => Self::ThirtyDays,
            Some("all") => Self::All,
            _ => Self::ThirtyDays,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SevenDays => "7d",
            Self::ThirtyDays => "30d",
            Self::All => "all",
        }
    }

    const fn cache_ttl_secs(self) -> u64 {
        match self {
            Self::SevenDays | Self::ThirtyDays => CACHE_TTL_SHORT_SECS,
            Self::All => CACHE_TTL_ALL_SECS,
        }
    }

    fn window_start_date(self, today: NaiveDate) -> Option<NaiveDate> {
        match self {
            Self::SevenDays => today.checked_sub_days(Days::new(6)),
            Self::ThirtyDays => today.checked_sub_days(Days::new(29)),
            Self::All => None,
        }
    }
}

/// @since 261218
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatorAnalyticsOverviewResp {
    /// `"7d"` | `"30d"` | `"all"`
    pub range: String,
    /// `"day"` | `"week"` | `"month"`
    pub granularity: String,
    /// Canonical natural-day timezone (`"Asia/Shanghai"`).
    pub timezone: String,
    pub generated_at: DateTime<Utc>,
    pub has_songs: bool,
    pub total_songs: i64,
    pub public_songs: i64,
    pub summary: AnalyticsSummary,
    pub trend: Vec<TrendPoint>,
    pub channels: Vec<ChannelStatItem>,
    /// Number of plays in this window whose raw `song_plays.source_type` was `NULL`
    /// (pre-`#1466` history). Included under `app` in `channels` and merged into `app.unknown` in `scenes`.
    pub legacy_plays: i64,
    pub triggers: Vec<TriggerStatItem>,
    pub scenes: Vec<SceneStatItem>,
    pub web_referrers: Vec<ReferrerStatItem>,
    pub top_playlists: Vec<SourcePlaylistItem>,
    /// Aggregated plays from private, hidden, or deleted playlists (never exposes names/IDs).
    pub private_playlist_plays: i64,
    pub songs: Vec<CreatorSongStatRow>,
}

/// @since 261218
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatorSongAnalyticsResp {
    /// `"7d"` | `"30d"` | `"all"`
    pub range: String,
    /// `"day"` | `"week"` | `"month"`
    pub granularity: String,
    /// Canonical natural-day timezone (`"Asia/Shanghai"`).
    pub timezone: String,
    pub generated_at: DateTime<Utc>,
    pub song: CreatorSongBrief,
    pub summary: AnalyticsSummary,
    pub trend: Vec<TrendPoint>,
    pub channels: Vec<ChannelStatItem>,
    pub legacy_plays: i64,
    pub triggers: Vec<TriggerStatItem>,
    pub scenes: Vec<SceneStatItem>,
    pub web_referrers: Vec<ReferrerStatItem>,
    pub top_playlists: Vec<SourcePlaylistItem>,
    pub private_playlist_plays: i64,
}

/// @since 261218
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatorSongBrief {
    pub song_id: SongId,
    pub display_id: String,
    pub title: String,
    pub cover_url: String,
    pub is_private: bool,
    pub is_hidden: bool,
    pub release_time: DateTime<Utc>,
}

/// @since 261218
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AnalyticsSummary {
    pub plays: i64,
    pub lifetime_plays: i64,
    pub signed_plays: i64,
    pub anonymous_plays: i64,
    /// Exact combined distinct listeners (`signed + anonymous`) for bounded windows (`7d` / `30d`).
    /// `None` for `"all"` to protect database memory/CPU on unbounded ranges.
    pub unique_listeners: Option<i64>,
    pub unique_signed_listeners: Option<i64>,
    pub unique_anonymous_listeners: Option<i64>,
    pub likes: i64,
    pub lifetime_likes: i64,
    pub comments: i64,
    pub lifetime_comments: i64,
}

/// @since 261218
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TrendPoint {
    /// Bucket start date (`"YYYY-MM-DD"` in `Asia/Shanghai`).
    pub date: String,
    pub plays: i64,
    pub likes: i64,
}

/// @since 261218
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChannelStatItem {
    /// Open channel identifier: `"app"`, `"web_preview"`, `"vrchat"`, `"radio"`, or future values.
    pub channel: String,
    /// Optional server fallback label; clients prefer local i18n for known channels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub plays: i64,
}

/// @since 261218
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SceneStatItem {
    /// Open scene identifier (e.g. `"app.home.recommend"`, `"app.playlist"`, `"app.unknown"`,
    /// `"web_preview.song_page"`).
    pub source_type: String,
    /// Top-level channel prefix (e.g. `"app"`, `"web_preview"`, `"vrchat"`).
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub plays: i64,
}

/// @since 261218
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TriggerStatItem {
    /// Open trigger identifier: `"manual"`, `"auto"`, or future values.
    pub trigger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub plays: i64,
}

/// @since 261218
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ReferrerStatItem {
    /// Open referrer identifier: `"bilibili"`, `"search"`, `"social"`, `"direct"`, `"other"`.
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub plays: i64,
}

/// @since 261218
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SourcePlaylistItem {
    pub playlist_id: PlaylistId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    pub plays: i64,
}

/// @since 261218
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatorSongStatRow {
    pub song_id: SongId,
    pub display_id: String,
    pub title: String,
    pub cover_url: String,
    pub is_private: bool,
    pub is_hidden: bool,
    pub release_time: DateTime<Utc>,
    pub plays: i64,
    pub lifetime_plays: i64,
    pub likes: i64,
    pub lifetime_likes: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_source_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_source_label: Option<String>,
    pub top_source_plays: i64,
}

/// Summary returned by [rollup_day].
/// @since 261218
#[derive(Debug, Clone, Copy)]
pub struct CreatorPlayDayRollup {
    pub stat_date: NaiveDate,
    pub song_rows: u64,
    pub source_rows: u64,
}

/// Materializes per-song daily play & source stats for a single `Asia/Shanghai` natural date.
/// Safe to re-run idempotently at any time.
/// @since 261218
pub async fn rollup_day(pool: &PgPool, date: NaiveDate) -> anyhow::Result<CreatorPlayDayRollup> {
    let start = Instant::now();
    let (start_utc, end_utc) = shanghai_day_bounds(date);
    let computed_at = Utc::now();

    let mut tx = pool.begin().await?;
    let song_rows =
        SongPlayDailyStatsDao::replace_day(&mut tx, date, start_utc, end_utc, computed_at).await?;
    let source_rows =
        SongPlayDailySourceStatsDao::replace_day(&mut tx, date, start_utc, end_utc, computed_at)
            .await?;
    SongPlayDailyRollupDao::mark_rolled_up(&mut *tx, date, computed_at).await?;
    tx.commit().await?;

    histogram!(METRIC_ROLLUP_DURATION).record(start.elapsed().as_secs_f64());

    Ok(CreatorPlayDayRollup {
        stat_date: date,
        song_rows,
        source_rows,
    })
}

/// Fetches creator-wide analytics overview for `uid` (always the authenticated caller).
/// @since 261218
pub async fn get_overview(
    redis: &mut ConnectionManager,
    red_lock: &RedLock,
    pool: &PgPool,
    uid: UserId,
    range: AnalyticsRange,
) -> anyhow::Result<CreatorAnalyticsOverviewResp> {
    let started = Instant::now();
    let cache_key = format!("creator:analytics:overview:v1:{}:{}", uid, range.as_str());

    if let Some(cached) = get_cached::<CreatorAnalyticsOverviewResp>(redis, &cache_key).await {
        record_query_metric("overview", range, "hit", started);
        return Ok(cached);
    }

    let lock_key = format!("lock:{cache_key}");
    let _guard = match red_lock.lock_with_timeout(&lock_key, LOCK_TIMEOUT).await {
        Ok(guard) => guard,
        Err(e) => {
            warn!("Failed to acquire creator analytics lock {lock_key}: {e:#}; proceeding without lock");
            None
        }
    };

    if let Some(cached) = get_cached::<CreatorAnalyticsOverviewResp>(redis, &cache_key).await {
        record_query_metric("overview", range, "hit", started);
        return Ok(cached);
    }

    let resp = compute_overview(pool, uid, range, Utc::now()).await?;
    set_cached(redis, &cache_key, &resp, range.cache_ttl_secs()).await;
    record_query_metric("overview", range, "miss", started);
    Ok(resp)
}

/// Fetches single-song analytics for `song_id`, enforcing ownership (`song.uploader_uid == uid`).
/// Returns `Ok(None)` if the song does not exist or belongs to someone else.
/// @since 261218
pub async fn get_song_analytics(
    redis: &mut ConnectionManager,
    red_lock: &RedLock,
    pool: &PgPool,
    uid: UserId,
    song_id: SongId,
    range: AnalyticsRange,
) -> anyhow::Result<Option<CreatorSongAnalyticsResp>> {
    let started = Instant::now();
    let cache_key = format!(
        "creator:analytics:song:v1:{}:{}:{}",
        uid,
        song_id,
        range.as_str()
    );

    if let Some(cached) = get_cached::<CreatorSongAnalyticsResp>(redis, &cache_key).await {
        record_query_metric("song", range, "hit", started);
        return Ok(Some(cached));
    }

    let lock_key = format!("lock:{cache_key}");
    let _guard = match red_lock.lock_with_timeout(&lock_key, LOCK_TIMEOUT).await {
        Ok(guard) => guard,
        Err(e) => {
            warn!("Failed to acquire creator analytics lock {lock_key}: {e:#}; proceeding without lock");
            None
        }
    };

    if let Some(cached) = get_cached::<CreatorSongAnalyticsResp>(redis, &cache_key).await {
        record_query_metric("song", range, "hit", started);
        return Ok(Some(cached));
    }

    let Some(resp) = compute_song_analytics(pool, uid, song_id, range, Utc::now()).await? else {
        return Ok(None);
    };
    set_cached(redis, &cache_key, &resp, range.cache_ttl_secs()).await;
    record_query_metric("song", range, "miss", started);
    Ok(Some(resp))
}

fn record_query_metric(scope: &'static str, range: AnalyticsRange, cache: &'static str, started: Instant) {
    histogram!(
        METRIC_QUERY_DURATION,
        "scope" => scope,
        "range" => range.as_str(),
        "cache" => cache,
    )
    .record(started.elapsed().as_secs_f64());
}

async fn get_cached<T: serde::de::DeserializeOwned>(
    redis: &mut ConnectionManager,
    key: &str,
) -> Option<T> {
    match redis.get::<_, Option<String>>(key).await {
        Ok(Some(raw)) => match serde_json::from_str::<T>(&raw) {
            Ok(v) => Some(v),
            Err(e) => {
                warn!("Failed to deserialize creator analytics cache {key}: {e:#}");
                None
            }
        },
        Ok(None) => None,
        Err(e) => {
            warn!("Failed to read creator analytics cache {key}: {e:#}");
            None
        }
    }
}

async fn set_cached<T: Serialize>(
    redis: &mut ConnectionManager,
    key: &str,
    value: &T,
    ttl_secs: u64,
) {
    let Ok(serialized) = serde_json::to_string(value) else {
        return;
    };
    if let Err(e) = redis.set_ex::<_, _, ()>(key, serialized, ttl_secs).await {
        warn!("Failed to write creator analytics cache {key}: {e:#}");
    }
}

/// Internal aggregate shared between overview and single-song responses.
struct ComputedBundle {
    granularity: String,
    summary: AnalyticsSummary,
    trend: Vec<TrendPoint>,
    channels: Vec<ChannelStatItem>,
    legacy_plays: i64,
    triggers: Vec<TriggerStatItem>,
    scenes: Vec<SceneStatItem>,
    web_referrers: Vec<ReferrerStatItem>,
    top_playlists: Vec<SourcePlaylistItem>,
    private_playlist_plays: i64,
    song_period_plays: HashMap<SongId, i64>,
    song_lifetime_plays: HashMap<SongId, i64>,
    song_period_likes: HashMap<SongId, i64>,
    song_lifetime_likes: HashMap<SongId, i64>,
    song_scene_counts: HashMap<SongId, HashMap<String, i64>>,
}

/// Core computation for creator overview (exposed for direct tests without Redis).
pub async fn compute_overview(
    pool: &PgPool,
    uid: UserId,
    range: AnalyticsRange,
    now: DateTime<Utc>,
) -> anyhow::Result<CreatorAnalyticsOverviewResp> {
    let songs = CreatorAnalyticsDao::list_songs_by_uploader(pool, uid).await?;
    let total_songs = songs.len() as i64;
    let public_songs = songs.iter().filter(|s| !s.is_private && !s.is_hidden).count() as i64;

    if songs.is_empty() {
        let today = shanghai_date(now);
        let (granularity, trend) = build_trend_series(range, today, None, &BTreeMap::new(), &BTreeMap::new());
        return Ok(CreatorAnalyticsOverviewResp {
            range: range.as_str().to_string(),
            granularity,
            timezone: SHANGHAI_TZ_NAME.to_string(),
            generated_at: now,
            has_songs: false,
            total_songs: 0,
            public_songs: 0,
            summary: AnalyticsSummary {
                unique_listeners: if range == AnalyticsRange::All { None } else { Some(0) },
                unique_signed_listeners: if range == AnalyticsRange::All { None } else { Some(0) },
                unique_anonymous_listeners: if range == AnalyticsRange::All { None } else { Some(0) },
                ..Default::default()
            },
            trend,
            channels: Vec::new(),
            legacy_plays: 0,
            triggers: Vec::new(),
            scenes: Vec::new(),
            web_referrers: Vec::new(),
            top_playlists: Vec::new(),
            private_playlist_plays: 0,
            songs: Vec::new(),
        });
    }

    let bundle = compute_bundle(pool, uid, &songs, range, now).await?;
    let mut song_rows: Vec<CreatorSongStatRow> = songs
        .into_iter()
        .map(|s| {
            let plays = bundle.song_period_plays.get(&s.id).copied().unwrap_or(0);
            let lifetime_plays = bundle.song_lifetime_plays.get(&s.id).copied().unwrap_or(0);
            let likes = bundle.song_period_likes.get(&s.id).copied().unwrap_or(0);
            let lifetime_likes = bundle.song_lifetime_likes.get(&s.id).copied().unwrap_or(0);
            let (top_source_type, top_source_label, top_source_plays) = bundle
                .song_scene_counts
                .get(&s.id)
                .and_then(|map| pick_top_song_scene(map))
                .map(|(st, cnt)| (Some(st.clone()), fallback_scene_label(&st), cnt))
                .unwrap_or((None, None, 0));

            CreatorSongStatRow {
                song_id: s.id,
                display_id: s.display_id,
                title: s.title,
                cover_url: s.cover_art_url,
                is_private: s.is_private,
                is_hidden: s.is_hidden,
                release_time: s.release_time,
                plays,
                lifetime_plays,
                likes,
                lifetime_likes,
                top_source_type,
                top_source_label,
                top_source_plays,
            }
        })
        .collect();

    song_rows.sort_by(|a, b| {
        b.plays
            .cmp(&a.plays)
            .then_with(|| b.lifetime_plays.cmp(&a.lifetime_plays))
            .then_with(|| b.song_id.cmp(&a.song_id))
    });

    Ok(CreatorAnalyticsOverviewResp {
        range: range.as_str().to_string(),
        granularity: bundle.granularity,
        timezone: SHANGHAI_TZ_NAME.to_string(),
        generated_at: now,
        has_songs: true,
        total_songs,
        public_songs,
        summary: bundle.summary,
        trend: bundle.trend,
        channels: bundle.channels,
        legacy_plays: bundle.legacy_plays,
        triggers: bundle.triggers,
        scenes: bundle.scenes,
        web_referrers: bundle.web_referrers,
        top_playlists: bundle.top_playlists,
        private_playlist_plays: bundle.private_playlist_plays,
        songs: song_rows,
    })
}

/// Core computation for single-song analytics (exposed for direct tests without Redis).
pub async fn compute_song_analytics(
    pool: &PgPool,
    uid: UserId,
    song_id: SongId,
    range: AnalyticsRange,
    now: DateTime<Utc>,
) -> anyhow::Result<Option<CreatorSongAnalyticsResp>> {
    let Some(song) = CreatorAnalyticsDao::get_song_by_id_and_uploader(pool, song_id, uid).await?
    else {
        return Ok(None);
    };

    let bundle = compute_bundle(pool, uid, std::slice::from_ref(&song), range, now).await?;
    Ok(Some(CreatorSongAnalyticsResp {
        range: range.as_str().to_string(),
        granularity: bundle.granularity,
        timezone: SHANGHAI_TZ_NAME.to_string(),
        generated_at: now,
        song: CreatorSongBrief {
            song_id: song.id,
            display_id: song.display_id,
            title: song.title,
            cover_url: song.cover_art_url,
            is_private: song.is_private,
            is_hidden: song.is_hidden,
            release_time: song.release_time,
        },
        summary: bundle.summary,
        trend: bundle.trend,
        channels: bundle.channels,
        legacy_plays: bundle.legacy_plays,
        triggers: bundle.triggers,
        scenes: bundle.scenes,
        web_referrers: bundle.web_referrers,
        top_playlists: bundle.top_playlists,
        private_playlist_plays: bundle.private_playlist_plays,
    }))
}

/// Determines the tightest `live_start_utc` and `exclude_dates` for querying un-materialized
/// dates in `song_plays`.
///
/// When `rolled_up_dates` covers every natural date in `[expected_from, yesterday]` contiguously,
/// returns `(Some(today_start_utc), Vec::new())`, allowing PostgreSQL to scan ONLY today's rows
/// via `idx_song_plays_song_time`.
fn plan_live_query_window(
    expected_from: Option<NaiveDate>,
    today: NaiveDate,
    rolled_up_dates: &[NaiveDate],
) -> (Option<DateTime<Utc>>, Vec<NaiveDate>) {
    let today_start_utc = shanghai_day_bounds(today).0;
    let Some(yesterday) = today.checked_sub_days(Days::new(1)) else {
        return (Some(today_start_utc), Vec::new());
    };

    if let Some(from) = expected_from {
        if from > yesterday {
            return (Some(today_start_utc), Vec::new());
        }
        let rolled_set: HashSet<NaiveDate> = rolled_up_dates.iter().copied().collect();
        let mut cursor = from;
        let mut first_missing: Option<NaiveDate> = None;
        while cursor <= yesterday {
            if !rolled_set.contains(&cursor) {
                first_missing = Some(cursor);
                break;
            }
            let Some(next) = cursor.checked_add_days(Days::new(1)) else {
                break;
            };
            cursor = next;
        }
        match first_missing {
            None => (Some(today_start_utc), Vec::new()),
            Some(missing) => {
                let exclude = rolled_up_dates
                    .iter()
                    .copied()
                    .filter(|&d| d >= missing && d <= yesterday)
                    .collect();
                (Some(shanghai_day_bounds(missing).0), exclude)
            }
        }
    } else {
        // Unbounded `all`: cannot prove there are no plays earlier than `rolled_up_dates[0]`
        // unless we know the earliest possible date; pass `None` with full `exclude_dates` unless
        // caller supplies an `earliest_song_date` bound.
        (None, rolled_up_dates.to_vec())
    }
}

/// Determines the tightest `live_start_utc` and `exclude_dates` for an unbounded (`all` or
/// lifetime) query. Only fast-paths to `today_start_utc` when the rollup ledger already covers
/// every natural day from `<= earliest_song_date` through `yesterday` with zero gaps.
fn plan_unbounded_live_window(
    earliest_song_date: Option<NaiveDate>,
    today: NaiveDate,
    rolled_up_dates: &[NaiveDate],
) -> (Option<DateTime<Utc>>, Vec<NaiveDate>) {
    let today_start_utc = shanghai_day_bounds(today).0;
    let Some(yesterday) = today.checked_sub_days(Days::new(1)) else {
        return (Some(today_start_utc), Vec::new());
    };
    let (Some(&first_rolled), Some(earliest_song)) = (rolled_up_dates.first(), earliest_song_date) else {
        return (None, rolled_up_dates.to_vec());
    };
    if first_rolled > earliest_song {
        return (None, rolled_up_dates.to_vec());
    }
    let expected_len = ((yesterday - first_rolled).num_days() + 1) as usize;
    if rolled_up_dates.len() == expected_len && rolled_up_dates.last() == Some(&yesterday) {
        (Some(today_start_utc), Vec::new())
    } else {
        (None, rolled_up_dates.to_vec())
    }
}

async fn compute_bundle(
    pool: &PgPool,
    uid: UserId,
    songs: &[CreatorSongRow],
    range: AnalyticsRange,
    now: DateTime<Utc>,
) -> anyhow::Result<ComputedBundle> {
    let song_ids: Vec<SongId> = songs.iter().map(|s| s.id).collect();
    let today = shanghai_date(now);
    let yesterday = today
        .checked_sub_days(Days::new(1))
        .expect("valid yesterday");
    let today_end_utc = shanghai_day_bounds(today).1;
    let from_date = range.window_start_date(today);
    let range_start_utc = from_date.map(|d| shanghai_day_bounds(d).0);

    // Earliest Asia/Shanghai date any of these songs existed in `songs`.
    // Deliberately uses `create_time` (actual DB insertion timestamp), NEVER `release_time`
    // (which may be user-entered years before Hachimi World existed and would both defeat the
    // rollup fast-path and prepend years of empty buckets to `all` trend charts).
    let earliest_create_date = songs.iter().map(|s| shanghai_date(s.create_time)).min();

    // Use a single PostgreSQL REPEATABLE READ READ ONLY snapshot for the entire computation so
    // concurrent daily rollup commits or incoming plays can never cause double-counting, dropped
    // days, or cross-card discrepancies (e.g. `sum(channels) != summary.plays`).
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;

    // 1. Check which historical dates (<= yesterday) have been materialized in the rollup ledger.
    let window_rolled_dates =
        SongPlayDailyRollupDao::list_rolled_up_dates(&mut *tx, from_date, yesterday).await?;
    let window_rolled_set: HashSet<NaiveDate> = window_rolled_dates.iter().copied().collect();
    let (live_start_utc, live_exclude_dates) = if from_date.is_some() {
        plan_live_query_window(from_date, today, &window_rolled_dates)
    } else {
        plan_unbounded_live_window(earliest_create_date, today, &window_rolled_dates)
    };

    // 2. Fetch historical rolled-up plays + live un-materialized plays.
    let hist_daily = if window_rolled_dates.is_empty() {
        Vec::new()
    } else {
        SongPlayDailyStatsDao::list_by_songs(&mut *tx, &song_ids, from_date, yesterday).await?
    };
    let live_daily = CreatorAnalyticsDao::aggregate_live_plays_by_songs(
        &mut *tx,
        &song_ids,
        live_start_utc,
        today_end_utc,
        &live_exclude_dates,
        SHANGHAI_TZ_NAME,
    )
    .await?;

    let hist_sources = if window_rolled_dates.is_empty() {
        Vec::new()
    } else {
        SongPlayDailySourceStatsDao::list_by_songs(&mut *tx, &song_ids, from_date, yesterday)
            .await?
    };
    let live_sources = CreatorAnalyticsDao::aggregate_live_sources_by_songs(
        &mut *tx,
        &song_ids,
        live_start_utc,
        today_end_utc,
        &live_exclude_dates,
        SHANGHAI_TZ_NAME,
    )
    .await?;

    // 3. Merge daily play stats.
    let mut daily_plays: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    let mut song_period_plays: HashMap<SongId, i64> = HashMap::new();
    let mut total_plays: i64 = 0;
    let mut signed_plays: i64 = 0;
    let mut anonymous_plays: i64 = 0;
    let mut manual_plays: i64 = 0;
    let mut auto_plays: i64 = 0;

    for r in hist_daily {
        if !window_rolled_set.contains(&r.stat_date) {
            continue;
        }
        if let Some(from) = from_date {
            if r.stat_date < from {
                continue;
            }
        }
        *daily_plays.entry(r.stat_date).or_default() += r.total_plays;
        *song_period_plays.entry(r.song_id).or_default() += r.total_plays;
        total_plays += r.total_plays;
        signed_plays += r.signed_plays;
        anonymous_plays += r.anonymous_plays;
        manual_plays += r.manual_plays;
        auto_plays += r.auto_plays;
    }
    for r in &live_daily {
        if let Some(from) = from_date {
            if r.stat_date < from {
                continue;
            }
        }
        *daily_plays.entry(r.stat_date).or_default() += r.total_plays;
        *song_period_plays.entry(r.song_id).or_default() += r.total_plays;
        total_plays += r.total_plays;
        signed_plays += r.signed_plays;
        anonymous_plays += r.anonymous_plays;
        manual_plays += r.manual_plays;
        auto_plays += r.auto_plays;
    }

    // 4. Lifetime plays per song (reused directly when range == All, and reuses `live_daily`
    //    when the live query window matches so we avoid scanning today's `song_plays` twice).
    let song_lifetime_plays = if range == AnalyticsRange::All {
        song_period_plays.clone()
    } else {
        let all_rolled_dates =
            SongPlayDailyRollupDao::list_rolled_up_dates(&mut *tx, None, yesterday).await?;
        let (lt_live_start, lt_live_exclude) =
            plan_unbounded_live_window(earliest_create_date, today, &all_rolled_dates);

        let mut lt_map = if all_rolled_dates.is_empty() {
            HashMap::new()
        } else {
            SongPlayDailyStatsDao::sum_by_songs(&mut *tx, &song_ids, yesterday).await?
        };
        if lt_live_start == live_start_utc && lt_live_exclude == live_exclude_dates {
            for r in &live_daily {
                *lt_map.entry(r.song_id).or_default() += r.total_plays;
            }
        } else {
            let lt_live = CreatorAnalyticsDao::aggregate_live_plays_by_songs(
                &mut *tx,
                &song_ids,
                lt_live_start,
                today_end_utc,
                &lt_live_exclude,
                SHANGHAI_TZ_NAME,
            )
            .await?;
            for r in lt_live {
                *lt_map.entry(r.song_id).or_default() += r.total_plays;
            }
        }
        lt_map
    };
    let lifetime_plays: i64 = song_lifetime_plays.values().copied().sum();

    // 5. Merge source_type stats (preserving raw legacy count while folding into app/app.unknown).
    let mut raw_source_totals: HashMap<String, i64> = HashMap::new();
    let mut song_scene_counts: HashMap<SongId, HashMap<String, i64>> = HashMap::new();

    for r in hist_sources {
        if !window_rolled_set.contains(&r.stat_date) {
            continue;
        }
        if let Some(from) = from_date {
            if r.stat_date < from {
                continue;
            }
        }
        *raw_source_totals.entry(r.source_type.clone()).or_default() += r.play_count;
        let canonical = canonical_scene_key(&r.source_type);
        *song_scene_counts
            .entry(r.song_id)
            .or_default()
            .entry(canonical)
            .or_default() += r.play_count;
    }
    for r in live_sources {
        if let Some(from) = from_date {
            if r.stat_date < from {
                continue;
            }
        }
        *raw_source_totals.entry(r.source_type.clone()).or_default() += r.play_count;
        let canonical = canonical_scene_key(&r.source_type);
        *song_scene_counts
            .entry(r.song_id)
            .or_default()
            .entry(canonical)
            .or_default() += r.play_count;
    }

    let legacy_plays = raw_source_totals
        .get(LEGACY_SOURCE_TYPE)
        .copied()
        .unwrap_or(0);
    let channels = aggregate_channels(&raw_source_totals);
    let scenes = aggregate_scenes(&raw_source_totals);
    let triggers = aggregate_triggers(manual_plays, auto_plays);

    // 6. Distinct listeners (7d / 30d only; None for All).
    let (unique_listeners, unique_signed_listeners, unique_anonymous_listeners) =
        if let Some(start_utc) = range_start_utc {
            let counts = CreatorAnalyticsDao::count_distinct_listeners(
                &mut *tx,
                &song_ids,
                start_utc,
                today_end_utc,
            )
            .await?;
            (
                Some(counts.signed_listeners + counts.anonymous_listeners),
                Some(counts.signed_listeners),
                Some(counts.anonymous_listeners),
            )
        } else {
            (None, None, None)
        };

    // 7. Likes (daily + per-song + lifetime) and comments (period + lifetime).
    let daily_like_rows = CreatorAnalyticsDao::aggregate_likes_daily(
        &mut *tx,
        uid,
        &song_ids,
        range_start_utc,
        today_end_utc,
        SHANGHAI_TZ_NAME,
    )
    .await?;
    let mut daily_likes: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    let mut song_period_likes: HashMap<SongId, i64> = HashMap::new();
    let mut period_likes: i64 = 0;
    for (dt, song_id, cnt) in daily_like_rows {
        *daily_likes.entry(dt).or_default() += cnt;
        *song_period_likes.entry(song_id).or_default() += cnt;
        period_likes += cnt;
    }

    let song_lifetime_likes = if range == AnalyticsRange::All {
        song_period_likes.clone()
    } else {
        CreatorAnalyticsDao::count_lifetime_likes_by_songs(&mut *tx, uid, &song_ids, today_end_utc)
            .await?
    };
    let lifetime_likes: i64 = song_lifetime_likes.values().copied().sum();

    let (period_comments, lifetime_comments) = CreatorAnalyticsDao::count_comments(
        &mut *tx,
        uid,
        &song_ids,
        range_start_utc,
        today_end_utc,
    )
    .await?;

    // 8. Conditional drilldowns: web_preview referrers & top public playlists.
    let has_web_preview = raw_source_totals
        .iter()
        .any(|(k, &v)| v > 0 && k == "web_preview.song_page");
    let web_referrers = if has_web_preview {
        CreatorAnalyticsDao::aggregate_web_referrers(
            &mut *tx,
            &song_ids,
            range_start_utc,
            today_end_utc,
        )
        .await?
        .into_iter()
        .map(|(kind, plays)| ReferrerStatItem {
            label: fallback_referrer_label(&kind),
            kind,
            plays,
        })
        .collect()
    } else {
        Vec::new()
    };

    let has_playlist_plays = raw_source_totals
        .get("app.playlist")
        .copied()
        .unwrap_or(0)
        > 0;
    let (top_playlists, private_playlist_plays) = if has_playlist_plays {
        let raw_playlists = CreatorAnalyticsDao::aggregate_source_playlists(
            &mut *tx,
            &song_ids,
            range_start_utc,
            today_end_utc,
        )
        .await?;
        let playlist_ids: Vec<PlaylistId> = raw_playlists.iter().map(|(id, _)| *id).collect();
        let public_rows =
            CreatorAnalyticsDao::list_public_playlists_by_ids(&mut *tx, &playlist_ids).await?;
        let public_map: HashMap<PlaylistId, _> =
            public_rows.into_iter().map(|p| (p.id, p)).collect();

        let mut top = Vec::new();
        let mut private_plays: i64 = 0;
        for (pid, plays) in raw_playlists {
            if let Some(pl) = public_map.get(&pid) {
                if top.len() < TOP_PLAYLIST_LIMIT {
                    top.push(SourcePlaylistItem {
                        playlist_id: pl.id,
                        name: pl.name.clone(),
                        cover_url: pl.cover_url.clone(),
                        plays,
                    });
                }
            } else {
                private_plays += plays;
            }
        }
        (top, private_plays)
    } else {
        (Vec::new(), 0)
    };

    tx.commit().await?;

    // 9. Build trend series (auto-bucketing to week/month for long `all` spans).
    let (granularity, trend) =
        build_trend_series(range, today, earliest_create_date, &daily_plays, &daily_likes);

    Ok(ComputedBundle {
        granularity,
        summary: AnalyticsSummary {
            plays: total_plays,
            lifetime_plays,
            signed_plays,
            anonymous_plays,
            unique_listeners,
            unique_signed_listeners,
            unique_anonymous_listeners,
            likes: period_likes,
            lifetime_likes,
            comments: period_comments,
            lifetime_comments,
        },
        trend,
        channels,
        legacy_plays,
        triggers,
        scenes,
        web_referrers,
        top_playlists,
        private_playlist_plays,
        song_period_plays,
        song_lifetime_plays,
        song_period_likes,
        song_lifetime_likes,
        song_scene_counts,
    })
}

/// Maps a raw `source_type` to its top-level channel.
/// Pre-`#1466` legacy (`__legacy__`) plays were recorded exclusively via `/play_history/touch*`
/// and therefore belong to `"app"`.
pub fn channel_for_source_type(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == LEGACY_SOURCE_TYPE {
        return "app".to_string();
    }
    trimmed
        .split('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("app")
        .to_string()
}

/// Maps raw `source_type` into canonical scene key for presentation.
/// Merges `__legacy__` with `"app.unknown"` so both historical and older-client unattributed
/// in-app plays appear together as `"app.unknown"` without losing counts.
pub fn canonical_scene_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == LEGACY_SOURCE_TYPE {
        "app.unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn aggregate_channels(raw_sources: &HashMap<String, i64>) -> Vec<ChannelStatItem> {
    let mut totals: HashMap<String, i64> = HashMap::new();
    for (raw, &plays) in raw_sources {
        if plays <= 0 {
            continue;
        }
        let ch = channel_for_source_type(raw);
        *totals.entry(ch).or_default() += plays;
    }
    let mut items: Vec<ChannelStatItem> = totals
        .into_iter()
        .map(|(channel, plays)| ChannelStatItem {
            label: fallback_channel_label(&channel),
            channel,
            plays,
        })
        .collect();
    items.sort_by(|a, b| b.plays.cmp(&a.plays).then_with(|| a.channel.cmp(&b.channel)));
    items
}

pub fn aggregate_scenes(raw_sources: &HashMap<String, i64>) -> Vec<SceneStatItem> {
    let mut totals: HashMap<String, i64> = HashMap::new();
    for (raw, &plays) in raw_sources {
        if plays <= 0 {
            continue;
        }
        let key = canonical_scene_key(raw);
        *totals.entry(key).or_default() += plays;
    }
    let mut items: Vec<SceneStatItem> = totals
        .into_iter()
        .map(|(source_type, plays)| {
            let channel = channel_for_source_type(&source_type);
            SceneStatItem {
                label: fallback_scene_label(&source_type),
                source_type,
                channel,
                plays,
            }
        })
        .collect();
    // Put concrete attributed scenes first (by plays DESC), and place unattributed `app.unknown`
    // at the end so creators immediately read actionable discovery entrances without losing total sum.
    items.sort_by(|a, b| {
        let a_unattr = a.source_type == "app.unknown";
        let b_unattr = b.source_type == "app.unknown";
        a_unattr
            .cmp(&b_unattr)
            .then_with(|| b.plays.cmp(&a.plays))
            .then_with(|| a.source_type.cmp(&b.source_type))
    });
    items
}

pub fn aggregate_triggers(manual_plays: i64, auto_plays: i64) -> Vec<TriggerStatItem> {
    let mut items = Vec::new();
    if manual_plays > 0 {
        items.push(TriggerStatItem {
            trigger: "manual".to_string(),
            label: Some("主动点播".to_string()),
            plays: manual_plays,
        });
    }
    if auto_plays > 0 {
        items.push(TriggerStatItem {
            trigger: "auto".to_string(),
            label: Some("队列连播".to_string()),
            plays: auto_plays,
        });
    }
    items
}

fn pick_top_song_scene(scenes: &HashMap<String, i64>) -> Option<(String, i64)> {
    // Prefer the top concrete attributed scene; fall back to `app.unknown` if no concrete scene exists.
    let concrete = scenes
        .iter()
        .filter(|(k, v)| **v > 0 && k.as_str() != "app.unknown")
        .max_by(|(ka, va), (kb, vb)| va.cmp(vb).then_with(|| kb.cmp(ka)));
    if let Some((k, &v)) = concrete {
        return Some((k.clone(), v));
    }
    scenes
        .get("app.unknown")
        .copied()
        .filter(|&v| v > 0)
        .map(|v| ("app.unknown".to_string(), v))
}

fn build_trend_series(
    range: AnalyticsRange,
    today: NaiveDate,
    earliest_create: Option<NaiveDate>,
    daily_plays: &BTreeMap<NaiveDate, i64>,
    daily_likes: &BTreeMap<NaiveDate, i64>,
) -> (String, Vec<TrendPoint>) {
    let start_date = match range {
        AnalyticsRange::SevenDays => today.checked_sub_days(Days::new(6)).unwrap_or(today),
        AnalyticsRange::ThirtyDays => today.checked_sub_days(Days::new(29)).unwrap_or(today),
        AnalyticsRange::All => {
            let earliest_play = daily_plays.keys().next().copied();
            let earliest_like = daily_likes.keys().next().copied();
            [earliest_play, earliest_like, earliest_create]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(today)
                .min(today)
        }
    };

    let span_days = (today - start_date).num_days().max(0) + 1;
    let granularity = if range != AnalyticsRange::All || span_days <= 60 {
        "day"
    } else if span_days <= 420 {
        "week"
    } else {
        "month"
    };

    match granularity {
        "day" => {
            let mut pts = Vec::with_capacity(span_days as usize);
            let mut cursor = start_date;
            while cursor <= today {
                pts.push(TrendPoint {
                    date: cursor.format("%Y-%m-%d").to_string(),
                    plays: daily_plays.get(&cursor).copied().unwrap_or(0),
                    likes: daily_likes.get(&cursor).copied().unwrap_or(0),
                });
                let Some(next) = cursor.checked_add_days(Days::new(1)) else {
                    break;
                };
                cursor = next;
            }
            ("day".to_string(), pts)
        }
        "week" => {
            // Monday-aligned weekly buckets.
            let mut buckets: BTreeMap<NaiveDate, (i64, i64)> = BTreeMap::new();
            let first_monday = monday_of(start_date);
            let last_monday = monday_of(today);
            let mut cursor = first_monday;
            while cursor <= last_monday {
                buckets.entry(cursor).or_insert((0, 0));
                let Some(next) = cursor.checked_add_days(Days::new(7)) else {
                    break;
                };
                cursor = next;
            }
            for (&d, &p) in daily_plays {
                if d >= start_date && d <= today {
                    buckets.entry(monday_of(d)).or_insert((0, 0)).0 += p;
                }
            }
            for (&d, &l) in daily_likes {
                if d >= start_date && d <= today {
                    buckets.entry(monday_of(d)).or_insert((0, 0)).1 += l;
                }
            }
            let pts = buckets
                .into_iter()
                .map(|(d, (plays, likes))| TrendPoint {
                    date: d.format("%Y-%m-%d").to_string(),
                    plays,
                    likes,
                })
                .collect();
            ("week".to_string(), pts)
        }
        _ => {
            let mut buckets: BTreeMap<NaiveDate, (i64, i64)> = BTreeMap::new();
            let mut cursor = first_of_month(start_date);
            let last_month = first_of_month(today);
            while cursor <= last_month {
                buckets.entry(cursor).or_insert((0, 0));
                cursor = next_month(cursor);
            }
            for (&d, &p) in daily_plays {
                if d >= start_date && d <= today {
                    buckets.entry(first_of_month(d)).or_insert((0, 0)).0 += p;
                }
            }
            for (&d, &l) in daily_likes {
                if d >= start_date && d <= today {
                    buckets.entry(first_of_month(d)).or_insert((0, 0)).1 += l;
                }
            }
            let pts = buckets
                .into_iter()
                .map(|(d, (plays, likes))| TrendPoint {
                    date: d.format("%Y-%m-%d").to_string(),
                    plays,
                    likes,
                })
                .collect();
            ("month".to_string(), pts)
        }
    }
}

fn monday_of(date: NaiveDate) -> NaiveDate {
    let offset = date.weekday().num_days_from_monday() as u64;
    date.checked_sub_days(Days::new(offset)).unwrap_or(date)
}

fn first_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}

fn next_month(date: NaiveDate) -> NaiveDate {
    if date.month() == 12 {
        NaiveDate::from_ymd_opt(date.year() + 1, 1, 1).unwrap_or(date)
    } else {
        NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1).unwrap_or(date)
    }
}

fn fallback_channel_label(channel: &str) -> Option<String> {
    let label = match channel {
        "app" => "App 站内",
        "web_preview" => "官网试听",
        "vrchat" => "VRChat 唱片行",
        "radio" => "FM 电台",
        _ => return None,
    };
    Some(label.to_string())
}

fn fallback_scene_label(source_type: &str) -> Option<String> {
    let label = match source_type {
        "app.home.recommend" => "首页 · 推荐",
        "app.home.hot_weekly" => "首页 · 本周热门",
        "app.home.recent" => "首页 · 最新投稿",
        "app.home.creators" => "首页 · 幕后神人",
        "app.category" => "分类标签",
        "app.search" => "搜索结果",
        "app.playlist" => "歌单播放",
        "app.queue" => "播放队列",
        "app.share" => "分享链接",
        "app.recent_play" => "最近播放",
        "app.likes" => "红心喜欢",
        "app.user_space" => "个人空间",
        "app.moment" => "动态广场",
        "app.comment" => "评论区",
        "app.origin" => "原曲关联",
        "app.unknown" => "站内常规 / 未细分",
        "web_preview.song_page" => "官网单曲试听",
        "vrchat.channel.hot" => "VRChat 热榜槽位",
        "vrchat.channel.recommend" => "VRChat 推荐槽位",
        "vrchat.channel.recent" => "VRChat 新曲槽位",
        "vrchat.random" => "VRChat 随机点歌",
        "vrchat.queue" => "VRChat 点歌队列",
        "vrchat.song" => "VRChat 播放",
        _ => return None,
    };
    Some(label.to_string())
}

fn fallback_referrer_label(kind: &str) -> Option<String> {
    let label = match kind {
        "bilibili" => "B 站引流",
        "search" => "搜索引擎",
        "social" => "社交分享",
        "direct" => "直接打开",
        "other" => "其他外链",
        _ => return None,
    };
    Some(label.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_parses_leniently_and_defaults_to_30d() {
        assert_eq!(AnalyticsRange::parse_lenient(Some("7d")), AnalyticsRange::SevenDays);
        assert_eq!(AnalyticsRange::parse_lenient(Some(" 30D ")), AnalyticsRange::ThirtyDays);
        assert_eq!(AnalyticsRange::parse_lenient(Some("all")), AnalyticsRange::All);
        assert_eq!(AnalyticsRange::parse_lenient(None), AnalyticsRange::ThirtyDays);
        assert_eq!(AnalyticsRange::parse_lenient(Some("999d")), AnalyticsRange::ThirtyDays);
    }

    #[test]
    fn legacy_merges_into_app_channel_and_app_unknown_scene_conserving_totals() {
        let mut raw = HashMap::new();
        raw.insert(LEGACY_SOURCE_TYPE.to_string(), 1000);
        raw.insert("app.unknown".to_string(), 120);
        raw.insert("app.home.recommend".to_string(), 300);
        raw.insert("web_preview.song_page".to_string(), 80);
        raw.insert("future_channel.widget".to_string(), 25);

        let channels = aggregate_channels(&raw);
        let ch_total: i64 = channels.iter().map(|c| c.plays).sum();
        assert_eq!(ch_total, 1525);
        assert_eq!(channels[0].channel, "app");
        assert_eq!(channels[0].plays, 1420);
        assert_eq!(channels[1].channel, "web_preview");
        assert_eq!(channels[1].plays, 80);
        assert_eq!(channels[2].channel, "future_channel");
        assert_eq!(channels[2].plays, 25);
        assert_eq!(channels[2].label, None);

        let scenes = aggregate_scenes(&raw);
        let sc_total: i64 = scenes.iter().map(|s| s.plays).sum();
        assert_eq!(sc_total, 1525);
        // Concrete scenes appear before app.unknown; app.unknown combines legacy + app.unknown.
        assert_eq!(scenes[0].source_type, "app.home.recommend");
        assert_eq!(scenes[0].plays, 300);
        assert_eq!(scenes[1].source_type, "web_preview.song_page");
        assert_eq!(scenes[2].source_type, "future_channel.widget");
        assert_eq!(scenes[3].source_type, "app.unknown");
        assert_eq!(scenes[3].plays, 1120);
    }

    #[test]
    fn live_window_planner_scans_only_today_when_history_is_contiguous() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let from = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
        let rolled: Vec<NaiveDate> = (12..=17)
            .map(|d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap())
            .collect();

        let (start_utc, exclude) = plan_live_query_window(Some(from), today, &rolled);
        assert_eq!(start_utc, Some(shanghai_day_bounds(today).0));
        assert!(exclude.is_empty());
    }

    #[test]
    fn live_window_planner_handles_missing_gap_without_double_counting() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let from = NaiveDate::from_ymd_opt(2026, 12, 12).unwrap();
        // Day 15 is missing; days 16 and 17 are rolled up.
        let rolled = vec![
            NaiveDate::from_ymd_opt(2026, 12, 12).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
        ];

        let (start_utc, exclude) = plan_live_query_window(Some(from), today, &rolled);
        assert_eq!(
            start_utc,
            Some(shanghai_day_bounds(NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()).0)
        );
        assert_eq!(
            exclude,
            vec![
                NaiveDate::from_ymd_opt(2026, 12, 16).unwrap(),
                NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
            ]
        );
    }

    #[test]
    fn trend_bucketing_switches_from_day_to_week_to_month_for_long_all_windows() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let (g7, pts7) =
            build_trend_series(AnalyticsRange::SevenDays, today, None, &BTreeMap::new(), &BTreeMap::new());
        assert_eq!(g7, "day");
        assert_eq!(pts7.len(), 7);
        assert_eq!(pts7.first().unwrap().date, "2026-12-12");
        assert_eq!(pts7.last().unwrap().date, "2026-12-18");

        let (g_week, pts_week) = build_trend_series(
            AnalyticsRange::All,
            today,
            NaiveDate::from_ymd_opt(2026, 6, 1),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(g_week, "week");
        assert!(pts_week.len() >= 25 && pts_week.len() <= 35);

        let (g_month, pts_month) = build_trend_series(
            AnalyticsRange::All,
            today,
            NaiveDate::from_ymd_opt(2025, 9, 11),
            &BTreeMap::new(),
            &BTreeMap::new(),
        );
        assert_eq!(g_month, "month");
        assert_eq!(pts_month.first().unwrap().date, "2025-09-01");
        assert_eq!(pts_month.last().unwrap().date, "2026-12-01");
        assert_eq!(pts_month.len(), 16);
    }

    #[test]
    fn unbounded_live_window_fast_paths_day_one_songs_and_falls_back_on_gaps() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let rolled: Vec<NaiveDate> = (10..=17)
            .map(|d| NaiveDate::from_ymd_opt(2026, 12, d).unwrap())
            .collect();

        // Day-1 song created on first_rolled still fast-paths to today only.
        let (start, exclude) =
            plan_unbounded_live_window(Some(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()), today, &rolled);
        assert_eq!(start, Some(shanghai_day_bounds(today).0));
        assert!(exclude.is_empty());

        // Song created before first_rolled must scan earlier history while excluding rolled days.
        let (start, exclude) =
            plan_unbounded_live_window(Some(NaiveDate::from_ymd_opt(2026, 12, 9).unwrap()), today, &rolled);
        assert_eq!(start, None);
        assert_eq!(exclude, rolled);

        // Missing middle day in rollup ledger disables fast-path and excludes only rolled days.
        let mut gapped = rolled.clone();
        gapped.remove(3); // remove Dec 13
        let (start, exclude) =
            plan_unbounded_live_window(Some(NaiveDate::from_ymd_opt(2026, 12, 10).unwrap()), today, &gapped);
        assert_eq!(start, None);
        assert_eq!(exclude, gapped);
    }
}
