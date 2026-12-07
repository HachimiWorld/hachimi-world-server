pub mod avatar;
pub mod config;
mod derived;
mod edit;
mod error;
pub mod external;
mod free_text;
mod import;
mod model;
mod preview;
mod query;
mod song_origins;

pub use derived::{
    recount_works_and_artists, refresh_origin_search, refresh_songs_for_artist_id, refresh_songs_for_work_ids,
};
pub use edit::{
    create_artist, create_work, merge_artists, merge_works, update_artist, update_work, verify_artist, verify_work,
};
pub use error::OriginError;
pub use free_text::{
    FreeTextOriginPolicy, FreeTextResolution, FREE_TEXT_POLICY, clean_free_text_artist, clean_free_text_title,
    free_text_origin_lock_keys, match_free_text_origin_readonly, resolve_free_text_origin_tx,
};
pub use import::{import_work, link_external_artist, link_external_work, search_external, search_external_artists};
pub use preview::{preview_external_artist, preview_external_work};
pub use model::{
    CreateArtistInput, CreateWorkInput, ExternalArtistCandidate, ExternalArtistPreview, ExternalCreditPreview,
    ExternalEntryPreview, ExternalIdPreview, ExternalNamePreview, ExternalSearchCandidate, ExternalWorkChoice,
    ExternalWorkPreview, ExternalWorkPreviewResult, WorkImportResult, NameInput, OriginArtistBrief, OriginArtistDetail,
    OriginNameItem, OriginWorkBrief, OriginWorkDetail, UpdateArtistInput, UpdateWorkInput,
};
pub use query::{
    LocalizedName, build_artist_briefs, build_work_briefs, build_work_briefs_following_merges, get_artist_detail,
    get_work_detail, list_artists_for_contributor, list_songs_by_artist, list_songs_by_work, list_works_by_artist,
    list_works_for_contributor, resolve_canonical_artist_id, resolve_canonical_artist_id_conn,
    resolve_canonical_work_id, resolve_canonical_work_id_conn, resolve_display_name, search_artists, search_works,
};
pub use song_origins::{
    AffectedOrigins, apply_approved_song_origins_tx, canonicalize_song_origin_infos_tx, recount_cited_works_tx,
};

use crate::db::origin::{
    OriginArtist, OriginArtistDao, OriginArtistId, OriginWork, OriginWorkArtist, OriginWorkDao, OriginWorkId,
    STATUS_UNVERIFIED, STATUS_VERIFIED,
};
use itertools::Itertools;
use sqlx::PgTransaction;
use std::collections::HashSet;

// `source` of entry names, besides the provider ID for names an import brings. An entry's canonical name
// (`canonical_title` / `canonical_name`) is not repeated among its names.
/// A name a contributor gave when creating the entry.
const NAME_SOURCE_MANUAL: &str = "manual";
/// A name a contributor set when editing the entry.
const NAME_SOURCE_CONTRIBUTOR: &str = "contributor";
/// The canonical name of an entry merged into this one.
const NAME_SOURCE_MERGE: &str = "merge";
/// A Wikidata label added by enrichment.
pub(crate) const NAME_SOURCE_WIKIDATA: &str = "wikidata";
/// A name someone typed that an external entry later replaced as the canonical one.
const NAME_SOURCE_TYPED: &str = "typed";

pub const ORIGIN_MERGE_LOCK_KEY: i64 = 0x4857_4F52_4947_494Eu64 as i64;

fn ext_id_advisory_key(scope: &str, provider: &str, external_id: &str) -> i64 {
    let digest = openssl::sha::sha1(format!("origin_lock:{scope}:{provider}:{external_id}").as_bytes());
    let key = i64::from_be_bytes(digest[..8].try_into().unwrap());
    if key == ORIGIN_MERGE_LOCK_KEY {
        key ^ 1
    } else {
        key
    }
}

/// Normalizes an origin name/title for deterministic matching (full-width ASCII to ASCII,
/// collapsed whitespace, lowercased).
pub fn normalize_origin_key(raw: &str) -> String {
    let folded: String = raw
        .chars()
        .map(|c| match c {
            '\u{3000}' => ' ',
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            _ => c,
        })
        .collect();
    folded
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn truncate_chars(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        raw.to_string()
    } else {
        raw.chars().take(max_chars).collect()
    }
}

fn pick_unique_artist_id(candidates: &[OriginArtist]) -> Option<OriginArtistId> {
    if candidates.len() == 1 {
        return Some(candidates[0].id);
    }
    let mut verified = candidates.iter().filter(|a| a.status == STATUS_VERIFIED);
    match (verified.next(), verified.next()) {
        (Some(only), None) => Some(only.id),
        _ => None,
    }
}

fn pick_unique_work_id(candidates: &[OriginWork]) -> Option<OriginWorkId> {
    if candidates.len() == 1 {
        return Some(candidates[0].id);
    }
    let mut verified = candidates.iter().filter(|w| w.status == STATUS_VERIFIED);
    match (verified.next(), verified.next()) {
        (Some(only), None) => Some(only.id),
        _ => None,
    }
}

/// Links in the given order, the first being the main artist; repeats are dropped.
fn work_artist_links(work_id: OriginWorkId, artist_ids: &[OriginArtistId]) -> Vec<OriginWorkArtist> {
    artist_ids
        .iter()
        .copied()
        .unique()
        .enumerate()
        .map(|(idx, artist_id)| OriginWorkArtist {
            work_id,
            artist_id,
            sort_order: idx as i32,
        })
        .collect()
}

/// Deletes the unverified artists among `candidates` that no work, external ID or merged artist
/// refers to any more. Called after a change takes artists off a work, so a typed name that an
/// external entry replaced does not linger as an empty entry. The caller refreshes the search index.
async fn delete_orphan_artists_tx(tx: &mut PgTransaction<'_>, candidates: &[OriginArtistId]) -> anyhow::Result<()> {
    let mut ids: Vec<OriginArtistId> = candidates.iter().copied().unique().collect();
    if ids.is_empty() {
        return Ok(());
    }
    ids.sort_by_key(|id| id.0);
    OriginArtistDao::lock_by_ids(tx, &ids).await?;

    let linked: HashSet<OriginArtistId> = OriginWorkDao::list_artist_links_by_artist_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .map(|l| l.artist_id)
        .collect();
    let with_external: HashSet<OriginArtistId> = OriginArtistDao::list_external_ids_by_artist_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .map(|e| e.artist_id)
        .collect();
    let merge_targets: HashSet<OriginArtistId> = OriginArtistDao::list_by_merged_into_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .filter_map(|a| a.merged_into_id)
        .collect();
    let orphans: Vec<OriginArtistId> = OriginArtistDao::list_by_ids(&mut **tx, &ids)
        .await?
        .into_iter()
        .filter(|a| a.status == STATUS_UNVERIFIED)
        .map(|a| a.id)
        .filter(|id| !linked.contains(id) && !with_external.contains(id) && !merge_targets.contains(id))
        .collect();
    OriginArtistDao::delete_by_ids(tx, &orphans).await?;
    Ok(())
}
