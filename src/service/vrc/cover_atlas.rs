//! Pictures that show many covers at once, for worlds that put a cover on every song of a wall. VRChat
//! loads one picture every five seconds, so hundreds of single covers would take half an hour.
//!
//! `{storage}/vrc/v2/cover-atlas/{index}.jpg` is 2048 x 2048, the largest picture VRChat loads, and holds
//! 16 x 16 covers of 128 px. The cover of a song is on atlas `(id - 1) / 256` in cell `(id - 1) % 256`,
//! counted in rows from the top left. The cell of a song without a published cover is plain paper.
//! Published worlds rely on this layout.
//!
//! The atlases are derived from the covers under `vrc/v2/cover/`. An atlas is made again when its covers
//! differ from those of the rev stored for it.
//!
//! @since 261230

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::time::{Duration, Instant};

use anyhow::ensure;
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use image::imageops::{self, FilterType};
use image::{Rgb, RgbImage};
use redis::AsyncCommands;
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::db::song::SongId;
use crate::file_hosting::FileHost;
use crate::service::vrc::v2::cover_key;
use crate::web::state::AppState;

/// Hash `atlas -> rev` of the atlases under `vrc/v2/cover-atlas/`.
const ATLAS_REVS_KEY: &str = "vrc:v2:cover_atlas_revs";

const CELLS_PER_ROW: u32 = 16;
const CELL_PX: u32 = 128;
const CELLS: i64 = (CELLS_PER_ROW * CELLS_PER_ROW) as i64;
const PAPER: Rgb<u8> = Rgb([226, 203, 160]);
const JPEG_QUALITY: u8 = 88;
/// Part of every rev: change it to have all atlases made again.
const LOOK: &str = "1";

const DOWNLOAD_CONCURRENCY: usize = 16;
const ATLAS_TIMEOUT: Duration = Duration::from_secs(60);
/// One refresh starts new atlases for at most this long. What is missing is done by the next one.
const BUDGET: Duration = Duration::from_secs(60);

pub fn atlas_key(index: i64) -> String {
    format!("vrc/v2/cover-atlas/{index}.jpg")
}

fn atlas_of(id: i64) -> i64 {
    (id - 1) / CELLS
}

/// Changes with every cover on the atlas.
fn compute_atlas_rev<'a>(covers: impl IntoIterator<Item = (&'a i64, &'a String)>) -> String {
    let mut hash = Sha256::new();
    hash.update(LOOK);
    for (id, rev) in covers {
        hash.update(format!(";{id}:{rev}"));
    }
    hex::encode(&hash.finalize()[..4])
}

/// The rev of every atlas, by atlas number. Empty for one that does not exist yet.
pub async fn list_revs(state: &AppState) -> anyhow::Result<Vec<String>> {
    let revs = read_revs(state).await?;
    let count = revs.keys().max().map_or(0, |last| last + 1);
    Ok((0..count).map(|atlas| revs.get(&atlas).cloned().unwrap_or_default()).collect())
}

async fn read_revs(state: &AppState) -> anyhow::Result<HashMap<i64, String>> {
    Ok(state.redis_conn.clone().hgetall(ATLAS_REVS_KEY).await?)
}

/// Makes the atlases for the song ids `1..=last_id` whose covers have changed. `covers` are the revs of
/// the published covers by song id. An atlas that can't be made stays as it is until the next call.
pub async fn sync_atlases(state: &AppState, last_id: i64, covers: &BTreeMap<i64, String>) -> anyhow::Result<()> {
    if last_id < 1 {
        return Ok(());
    }
    let stored = read_revs(state).await?;
    let start = Instant::now();
    for atlas in 0..=atlas_of(last_id) {
        let on_atlas: BTreeMap<i64, String> = covers
            .range(atlas * CELLS + 1..=(atlas + 1) * CELLS)
            .map(|(id, rev)| (*id, rev.clone()))
            .collect();
        let old_rev = stored.get(&atlas);
        if old_rev == Some(&compute_atlas_rev(&on_atlas)) {
            continue;
        }
        if start.elapsed() > BUDGET {
            break;
        }
        let made = tokio::time::timeout(ATLAS_TIMEOUT, publish_atlas(state.file_host.as_ref(), atlas, on_atlas, old_rev))
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Timed out")));
        match made {
            Ok(rev) => {
                let _: () = state.redis_conn.clone().hset(ATLAS_REVS_KEY, atlas, rev).await?;
            }
            Err(err) => warn!(atlas, "Failed to make a VRC v2 cover atlas: {err:?}"),
        }
    }
    Ok(())
}

/// Returns the rev of what is on the atlas now. Covers that could not be loaded are not part of it, so
/// that the next call tries again.
async fn publish_atlas(
    host: &dyn FileHost,
    atlas: i64,
    mut covers: BTreeMap<i64, String>,
    old_rev: Option<&String>,
) -> anyhow::Result<String> {
    let wanted = covers.len();
    let ids: Vec<i64> = covers.keys().copied().collect();
    let loaded: Vec<(i64, Option<RgbImage>)> = stream::iter(ids)
        .map(|id| async move {
            let bytes = match host.download(&cover_key(SongId(id))).await {
                Ok(bytes) => bytes,
                Err(err) => {
                    warn!(song_id = id, "Failed to load a cover for a VRC v2 cover atlas: {err:?}");
                    return None;
                }
            };
            let cell = tokio::task::spawn_blocking(move || to_cell(&bytes)).await;
            let cell = cell.map_err(anyhow::Error::from).flatten();
            if let Err(err) = &cell {
                warn!(song_id = id, "Unreadable cover, its cell stays empty: {err:?}");
            }
            Some((id, cell.ok()))
        })
        .buffer_unordered(DOWNLOAD_CONCURRENCY)
        .filter_map(|x| async move { x })
        .collect()
        .await;
    // A few may be missing. Many mean that the storage has a problem: better keep the old atlas.
    let failed = wanted - loaded.len();
    ensure!(failed * 8 <= wanted, "{failed} of {wanted} covers could not be loaded");

    let cells: HashMap<i64, Option<RgbImage>> = loaded.into_iter().collect();
    covers.retain(|id, _| cells.contains_key(id));
    let rev = compute_atlas_rev(&covers);
    if old_rev != Some(&rev) {
        let jpeg = tokio::task::spawn_blocking(move || draw_atlas(&cells)).await??;
        let size = jpeg.len();
        host.upload(jpeg, &atlas_key(atlas)).await?;
        info!(atlas, covers = covers.len(), size, "Made a VRC v2 cover atlas");
    }
    Ok(rev)
}

/// The middle square of a cover.
fn to_cell(bytes: &[u8]) -> anyhow::Result<RgbImage> {
    let cover = image::load_from_memory(bytes)?;
    Ok(cover.resize_to_fill(CELL_PX, CELL_PX, FilterType::Lanczos3).into_rgb8())
}

fn draw_atlas(cells: &HashMap<i64, Option<RgbImage>>) -> anyhow::Result<Bytes> {
    let side = CELLS_PER_ROW * CELL_PX;
    let mut atlas = RgbImage::from_pixel(side, side, PAPER);
    for (id, cell) in cells {
        let Some(cell) = cell else { continue };
        let at = (id - 1) % CELLS;
        let (row, column) = (at / CELLS_PER_ROW as i64, at % CELLS_PER_ROW as i64);
        imageops::replace(&mut atlas, cell, column * CELL_PX as i64, row * CELL_PX as i64);
    }
    let mut out = Cursor::new(Vec::new());
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, JPEG_QUALITY).encode_image(&atlas)?;
    Ok(out.into_inner().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cover_is_in_the_cell_of_its_id() {
        let red = RgbImage::from_pixel(CELL_PX, CELL_PX, Rgb([200, 0, 0]));
        // First cell, last of the first row, first of the second row, last of all, all on the second atlas
        let ids = [257, 272, 273, 512];
        let cells = ids.iter().map(|id| (*id, Some(red.clone()))).chain([(258, None)]).collect();
        let atlas = image::load_from_memory(&draw_atlas(&cells).unwrap()).unwrap().into_rgb8();
        assert_eq!(atlas.dimensions(), (2048, 2048));
        let is_red = |column: u32, row: u32| {
            let p = atlas.get_pixel(column * CELL_PX + 64, row * CELL_PX + 64);
            p[0] > 180 && p[1] < 30
        };
        let red_cells: Vec<(u32, u32)> =
            (0..16).flat_map(|row| (0..16).map(move |column| (column, row))).filter(|(c, r)| is_red(*c, *r)).collect();
        assert_eq!(red_cells, [(0, 0), (15, 0), (0, 1), (15, 15)]);
        assert!(ids.iter().all(|id| atlas_of(*id) == 1));
        assert_eq!((atlas_of(1), atlas_of(256)), (0, 0));
    }

    #[test]
    fn a_wide_cover_is_cut_to_its_middle() {
        let mut wide = RgbImage::from_pixel(400, 200, Rgb([0, 0, 200]));
        imageops::replace(&mut wide, &RgbImage::from_pixel(200, 200, Rgb([0, 200, 0])), 100, 0);
        let mut png = Cursor::new(Vec::new());
        wide.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let cell = to_cell(png.get_ref()).unwrap();
        assert_eq!(cell.dimensions(), (128, 128));
        assert!(cell.get_pixel(4, 64)[1] > 150 && cell.get_pixel(123, 64)[1] > 150);
        assert!(to_cell(b"not a picture").is_err());
    }

    #[test]
    fn the_rev_changes_with_every_cover() {
        let rev = |covers: &[(i64, &str)]| {
            compute_atlas_rev(&covers.iter().map(|(id, rev)| (*id, rev.to_string())).collect::<BTreeMap<_, _>>())
        };
        let all = [rev(&[]), rev(&[(1, "a")]), rev(&[(1, "b")]), rev(&[(2, "a")]), rev(&[(1, "a"), (2, "a")])];
        assert_eq!(all.iter().collect::<std::collections::HashSet<_>>().len(), all.len());
        assert_eq!(rev(&[(1, "a")]), all[1]);
    }
}
