//! Typed origin text (a title and an artist name): cleaning it, matching it to entries, and creating
//! entries for it at approval or in the backfill.

use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistId, OriginWork, OriginWorkArtist, OriginWorkDao, OriginWorkId,
    SongOriginQueryDao, CREATED_VIA_FREE_TEXT, CREATED_VIA_MANUAL, STATUS_UNVERIFIED, STATUS_VERIFIED,
};
use crate::db::song::{SongOriginInfo, ORIGIN_TYPE_ORIGINAL};
use super::{
    ORIGIN_MERGE_LOCK_KEY, ext_id_advisory_key, normalize_origin_key, pick_unique_artist_id, pick_unique_work_id,
};
use super::query::find_all_existing_works_by_external_ids_conn;
use chrono::Utc;
use sqlx::{PgConnection, PgPool, PgTransaction};

/// Typed origin text that only says there is no name, compared after [`normalize_origin_key`](super::normalize_origin_key).
const PLACEHOLDER_NAMES: &[&str] = &["n/a", "na", "none", "null", "unknown", "无", "未知", "不详", "暂无", "提供"];

/// Pairs that users wrap a whole title in, as in 《千本桜》 or "Routine".
const TITLE_WRAPPERS: &[(char, char)] = &[
    ('《', '》'),
    ('〈', '〉'),
    ('「', '」'),
    ('『', '』'),
    ('【', '】'),
    ('“', '”'),
    ('‘', '’'),
    ('"', '"'),
    ('\'', '\''),
];

/// Longest canonical title or name an entry stores, in characters.
const MAX_NAME_CHARS: usize = 255;

fn is_placeholder_name(text: &str) -> bool {
    !text.chars().any(char::is_alphanumeric) || PLACEHOLDER_NAMES.contains(&normalize_origin_key(text).as_str())
}

/// A typed origin title as an entry title: trimmed, with wrapping marks removed while they wrap the
/// whole of it (《千本桜》 → 千本桜, but not 《A》与《B》), and cut to what an entry stores, so the text
/// matches the entry it creates. `None` when nothing or only a placeholder is left.
pub fn clean_free_text_title(raw: &str) -> Option<&str> {
    let mut title = raw.trim();
    while let Some(inner) = strip_title_wrapper(title) {
        title = inner;
    }
    let title = cut_to_entry_length(title);
    (!is_placeholder_name(title)).then_some(title)
}

/// `text` cut to [`MAX_NAME_CHARS`] characters, without trailing whitespace left by the cut.
fn cut_to_entry_length(text: &str) -> &str {
    match text.char_indices().nth(MAX_NAME_CHARS) {
        Some((end, _)) => text[..end].trim_end(),
        None => text,
    }
}

/// The title inside one pair of [`TITLE_WRAPPERS`], when that pair wraps the whole title.
fn strip_title_wrapper(title: &str) -> Option<&str> {
    TITLE_WRAPPERS.iter().find_map(|&(open, close)| {
        let inner = title.strip_prefix(open)?.strip_suffix(close)?.trim();
        let wraps_whole = !inner.is_empty() && !inner.contains(close) && (open == close || !inner.contains(open));
        wraps_whole.then_some(inner)
    })
}

/// A typed origin artist as an artist name: trimmed and cut like a title, and `None` when it only says
/// there is none ("N/A", "未知", "-"), so the text is treated as having no artist instead of creating one
/// by that name.
pub fn clean_free_text_artist(raw: &str) -> Option<&str> {
    let artist = cut_to_entry_length(raw.trim());
    (!is_placeholder_name(artist)).then_some(artist)
}

/// What creating an origin entry from free text (`origin_title` / `origin_artist` / `origin_url`) looks like
/// for one caller. The matching rules are the same for every caller; only creation differs.
#[derive(Debug, Clone, Copy)]
pub struct FreeTextOriginPolicy {
    /// `status` of created works and artists.
    pub new_status: i16,
    /// `created_via` of created works and artists.
    pub created_via: &'static str,
    /// `default_locale` of created entries.
    pub default_locale: Option<&'static str>,
    /// Whether a work without artist may be created when the free text has no artist.
    pub create_artistless: bool,
}

/// Free text from a song's origins (a legacy client's, or a new client's manual entry), resolved when the song
/// is approved. Nobody vouches for the entries it creates, so they stay unverified until a contributor
/// verifies them or links them to an external entry.
pub const FREE_TEXT_POLICY: FreeTextOriginPolicy = FreeTextOriginPolicy {
    new_status: STATUS_UNVERIFIED,
    created_via: CREATED_VIA_FREE_TEXT,
    default_locale: None,
    create_artistless: true,
};

/// Artists a contributor names while creating a work, when no existing artist has that name. The
/// contributor vouches for them, so they start verified.
pub(super) const INLINE_ARTIST_POLICY: FreeTextOriginPolicy = FreeTextOriginPolicy {
    new_status: STATUS_VERIFIED,
    created_via: CREATED_VIA_MANUAL,
    default_locale: None,
    create_artistless: true,
};

/// What [`resolve_free_text_origin_tx`] did with one piece of free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreeTextResolution {
    /// Bound to an existing work: by an external ID in the URL, or by artist and title.
    Matched(OriginWorkId),
    /// A new work was created; `artist` is set when a new artist was created for it too.
    Created { work: OriginWorkId, artist: Option<OriginArtistId> },
    /// The names match several entries and none of them is the single verified one: left unbound.
    Ambiguous,
    /// Nothing matched and the policy does not create works without artist: left unbound.
    NotCreated,
}

impl FreeTextResolution {
    pub fn work_id(&self) -> Option<OriginWorkId> {
        match *self {
            Self::Matched(id) => Some(id),
            Self::Created { work, .. } => Some(work),
            Self::Ambiguous | Self::NotCreated => None,
        }
    }
}

enum FreeTextMatch {
    Work(OriginWorkId),
    Ambiguous,
    /// No work matched. `artist` is the one artist the artist name matched, if any.
    NoWork { artist: Option<OriginArtistId> },
}

fn trimmed_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Matching shared by the read-only match at submit time and by [`resolve_free_text_origin_tx`]:
/// 1. an external ID in the URL (BV / sm / VocaDB / MusicBrainz) owned by exactly one work;
/// 2. the artist name, then the title among that artist's works (or among works without artist when the
///    free text has no artist), by normalized name.
/// Several candidates resolve only to the single verified one; otherwise the result is `Ambiguous`.
async fn match_free_text_origin(
    conn: &mut PgConnection,
    title: &str,
    artist: Option<&str>,
    url: Option<&str>,
) -> anyhow::Result<FreeTextMatch> {
    if let Some(url) = url {
        let ext_ids = crate::service::origin::external::client::crosslink::extract_work_external_ids_from_urls([url]);
        if !ext_ids.is_empty() {
            let matched = find_all_existing_works_by_external_ids_conn(&mut *conn, &ext_ids).await?;
            if matched.len() == 1 {
                return Ok(FreeTextMatch::Work(matched[0]));
            }
        }
    }

    let normalized_title = normalize_origin_key(title);
    let Some(artist) = artist else {
        let works = OriginWorkDao::find_active_artistless_by_normalized_title(&mut *conn, &normalized_title).await?;
        return Ok(match (works.is_empty(), pick_unique_work_id(&works)) {
            (true, _) => FreeTextMatch::NoWork { artist: None },
            (false, Some(id)) => FreeTextMatch::Work(id),
            (false, None) => FreeTextMatch::Ambiguous,
        });
    };

    let artists = OriginArtistDao::find_active_by_normalized_name(&mut *conn, &normalize_origin_key(artist)).await?;
    if artists.is_empty() {
        return Ok(FreeTextMatch::NoWork { artist: None });
    }
    let Some(artist_id) = pick_unique_artist_id(&artists) else {
        return Ok(FreeTextMatch::Ambiguous);
    };
    let works =
        OriginWorkDao::find_active_by_artist_and_normalized_title(&mut *conn, artist_id, &normalized_title).await?;
    Ok(match (works.is_empty(), pick_unique_work_id(&works)) {
        (true, _) => FreeTextMatch::NoWork { artist: Some(artist_id) },
        (false, Some(id)) => FreeTextMatch::Work(id),
        (false, None) => FreeTextMatch::Ambiguous,
    })
}

/// Read-only match of a legacy client's free text at submit / modify time. Never creates anything.
pub async fn match_free_text_origin_readonly(
    pool: &PgPool,
    title: Option<&str>,
    artist: Option<&str>,
    url: Option<&str>,
) -> anyhow::Result<Option<OriginWorkId>> {
    let Some(title) = title.and_then(clean_free_text_title) else {
        return Ok(None);
    };
    let artist = artist.and_then(clean_free_text_artist);
    let mut conn = pool.acquire().await?;
    Ok(match match_free_text_origin(&mut conn, title, artist, trimmed_non_empty(url)).await? {
        FreeTextMatch::Work(id) => Some(id),
        FreeTextMatch::Ambiguous | FreeTextMatch::NoWork { .. } => None,
    })
}

/// Advisory lock keys that serialize creation from the same free text. Lock them in ascending order.
pub fn free_text_origin_lock_keys(title: &str, artist: Option<&str>) -> Vec<i64> {
    let title_key = clean_free_text_title(title).map(normalize_origin_key).unwrap_or_default();
    let artist_key = artist.and_then(clean_free_text_artist).map(normalize_origin_key).unwrap_or_default();
    let mut keys = vec![ext_id_advisory_key("free_text_work", &artist_key, &title_key)];
    if !artist_key.is_empty() {
        keys.push(ext_id_advisory_key("free_text_artist", "name", &artist_key));
    }
    keys
}

/// Binds one piece of free text to an origin work: matches as [`match_free_text_origin`] does, creates a
/// work (and an artist when the artist name matched none) only when nothing matched, and leaves ambiguous
/// names unbound, since another entry would make every later match of that name ambiguous too.
///
/// The caller holds `ORIGIN_MERGE_LOCK_KEY` (shared) and the [`free_text_origin_lock_keys`] of this text, or
/// `ORIGIN_MERGE_LOCK_KEY` exclusively. Recounting `song_count` and indexing are left to the caller.
pub async fn resolve_free_text_origin_tx(
    tx: &mut PgTransaction<'_>,
    title: &str,
    artist: Option<&str>,
    url: Option<&str>,
    policy: &FreeTextOriginPolicy,
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<FreeTextResolution> {
    let Some(title) = clean_free_text_title(title) else {
        return Ok(FreeTextResolution::NotCreated);
    };
    let artist = artist.and_then(clean_free_text_artist);
    let url = trimmed_non_empty(url);
    let existing_artist = match match_free_text_origin(&mut **tx, title, artist, url).await? {
        FreeTextMatch::Work(id) => return Ok(FreeTextResolution::Matched(id)),
        FreeTextMatch::Ambiguous => return Ok(FreeTextResolution::Ambiguous),
        FreeTextMatch::NoWork { artist } => artist,
    };
    if artist.is_none() && !policy.create_artistless {
        return Ok(FreeTextResolution::NotCreated);
    }

    let mut created_artist = None;
    let artist_id = match (existing_artist, artist) {
        (Some(id), _) => Some(id),
        (None, Some(name)) => {
            let id = insert_artist_tx(tx, name, policy, now).await?;
            created_artist = Some(id);
            Some(id)
        }
        (None, None) => None,
    };

    let canonical_title = title.to_string();
    let normalized_title = normalize_origin_key(&canonical_title);
    let reference_url = url
        .filter(|u| u.starts_with("https://") && u.chars().count() <= 500)
        .map(str::to_string);
    let work_id = OriginWorkDao::insert(
        &mut **tx,
        &OriginWork {
            id: OriginWorkId(0),
            canonical_title,
            normalized_title,
            default_locale: policy.default_locale.map(str::to_string),
            release_year: None,
            reference_url,
            status: policy.new_status,
            merged_into_id: None,
            song_count: 0,
            created_via: policy.created_via.to_string(),
            create_time: now,
            update_time: now,
        },
    )
    .await?;
    if let Some(artist_id) = artist_id {
        OriginWorkDao::insert_artists_ignore(
            tx,
            &[OriginWorkArtist {
                work_id,
                artist_id,
                sort_order: 0,
            }],
        )
        .await?;
    }
    Ok(FreeTextResolution::Created { work: work_id, artist: created_artist })
}

/// Inserts an artist called `name` (already trimmed). Like every entry's canonical name, the name is not
/// repeated in the names table.
pub(super) async fn insert_artist_tx(
    tx: &mut PgTransaction<'_>,
    name: &str,
    policy: &FreeTextOriginPolicy,
    now: chrono::DateTime<Utc>,
) -> anyhow::Result<OriginArtistId> {
    let id = OriginArtistDao::insert(
        &mut **tx,
        &OriginArtist {
            id: OriginArtistId(0),
            canonical_name: name.to_string(),
            normalized_name: normalize_origin_key(name),
            default_locale: policy.default_locale.map(str::to_string),
            avatar_url: None,
            avatar_license: None,
            avatar_attribution: None,
            status: policy.new_status,
            merged_into_id: None,
            song_count: 0,
            created_via: policy.created_via.to_string(),
            create_time: now,
            update_time: now,
        },
    )
    .await?;
    Ok(id)
}

/// Approval step: binds each unbound free-text origin with [`FREE_TEXT_POLICY`].
/// The works and artists it creates are linked to the origins, so the caller's recount covers them.
pub(super) async fn resolve_or_create_free_text_origins_tx(
    tx: &mut PgTransaction<'_>,
    origins: &mut [SongOriginInfo],
) -> anyhow::Result<()> {
    let eligible_indices: Vec<usize> = origins
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            o.origin_type == ORIGIN_TYPE_ORIGINAL
                && o.origin_song_id.is_none()
                && o.origin_work_id.is_none()
                && trimmed_non_empty(o.origin_title.as_deref()).is_some()
        })
        .map(|(i, _)| i)
        .collect();
    if eligible_indices.is_empty() {
        return Ok(());
    }

    SongOriginQueryDao::advisory_xact_lock_shared(tx, ORIGIN_MERGE_LOCK_KEY).await?;
    let mut lock_keys: Vec<i64> = eligible_indices
        .iter()
        .flat_map(|&idx| {
            let o = &origins[idx];
            free_text_origin_lock_keys(
                o.origin_title.as_deref().unwrap_or_default(),
                trimmed_non_empty(o.origin_artist.as_deref()),
            )
        })
        .collect();
    lock_keys.sort_unstable();
    lock_keys.dedup();
    for key in lock_keys {
        SongOriginQueryDao::advisory_xact_lock(tx, key).await?;
    }

    let now = Utc::now();
    for idx in eligible_indices {
        let o = &origins[idx];
        let resolution = resolve_free_text_origin_tx(
            tx,
            o.origin_title.as_deref().unwrap_or_default(),
            o.origin_artist.as_deref(),
            o.origin_url.as_deref(),
            &FREE_TEXT_POLICY,
            now,
        )
        .await?;
        origins[idx].origin_work_id = resolution.work_id();
    }
    Ok(())
}

#[cfg(test)]
mod free_text_tests {
    use super::*;

    #[test]
    fn titles_lose_wrappers_around_the_whole_title() {
        let clean = clean_free_text_title;
        assert_eq!(clean(" 《千本桜》 "), Some("千本桜"));
        assert_eq!(clean("“《Routine》”"), Some("Routine"));
        assert_eq!(clean("\"Cloud 9\""), Some("Cloud 9"));
        assert_eq!(clean("《A》与《B》"), Some("《A》与《B》"));
        assert_eq!(clean("【初音ミク】千本桜"), Some("【初音ミク】千本桜"));
        assert_eq!(clean("《》"), None);
        assert_eq!(clean("N/A"), None);
        assert_eq!(clean("???"), None);
    }

    #[test]
    fn placeholder_artists_are_none() {
        for raw in ["N/A", " n/a ", "未知", "-", "——", "?", "提供", "Unknown", ""] {
            assert_eq!(clean_free_text_artist(raw), None, "{raw:?}");
        }
        assert_eq!(clean_free_text_artist(" Alan Walker "), Some("Alan Walker"));
        assert_eq!(clean_free_text_artist("NA-Project"), Some("NA-Project"));
    }

    #[test]
    fn long_text_is_cut_to_what_an_entry_stores() {
        let long = format!("{} {}", "あ".repeat(254), "い".repeat(10));
        let title = clean_free_text_title(&long).unwrap();
        assert_eq!(title, "あ".repeat(254));
        assert_eq!(clean_free_text_title(title), Some(title));
        assert_eq!(clean_free_text_artist(&long), Some(title));
        assert_eq!(clean_free_text_title(&"x".repeat(255)), Some("x".repeat(255).as_str()));
    }
}
