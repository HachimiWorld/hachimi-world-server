//! Method 1 VRChat cover materialization: R2 in-bucket `CopyObject` from
//! `images/cover/{sha1}.webp.jpg` to fixed slot paths under `vrc/{world}/...`.
//!
//! Pairs with the Cloudflare Cache Rule (`storage.hachimi.world/vrc/*` -> Bypass cache)
//! so `VRCImageDownloader` receives `HTTP 200 image/jpeg` directly from R2 with zero
//! redirects, zero transcoding, and zero image traffic traversing the origin server.
//!
//! @since 261217

use std::time::Duration;

use futures::stream::{self, StreamExt};
use tracing::warn;

use crate::file_hosting::FileHost;
use crate::service::upload::derived_jpeg_key;
use crate::service::vrc::{VrcChannel, VrcWorld};

pub const VRC_COVER_CONTENT_TYPE: &str = "image/jpeg";
pub const VRC_COVER_CACHE_CONTROL: &str = "no-store";
pub const METRIC_VRC_COVER_COPY_TOTAL: &str = "vrc_cover_copy_total";

const COVER_COPY_CONCURRENCY: usize = 8;
const PER_OBJECT_COPY_TIMEOUT_SECS: u64 = 5;

/// Result of attempting to materialize a song's derived JPEG cover into its fixed R2 slot key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoverCopyStatus {
    /// Derived JPEG was successfully copied into the fixed slot key.
    Copied,
    /// Song has no cover URL configured (`cover_rev` is empty); no image copy needed.
    NoCover,
    /// Cover URL could not be safely copied (external/disallowed prefix, R2 error, or timeout).
    Failed,
}

impl CoverCopyStatus {
    pub const fn is_ok(self) -> bool {
        matches!(self, Self::Copied | Self::NoCover)
    }
}

pub fn channel_cover_key(world: VrcWorld, channel: VrcChannel, slot: usize) -> String {
    format!(
        "vrc/{}/channel/{}/slot-{}.jpg",
        world.as_str(),
        channel.as_str(),
        slot
    )
}

pub fn random_cover_key(world: VrcWorld, slot: usize) -> String {
    format!("vrc/{}/random/slot-{}.jpg", world.as_str(), slot)
}

pub fn queue_cover_key(world: VrcWorld, room: usize, slot: usize) -> String {
    format!(
        "vrc/{}/queue/room-{}/slot-{}.jpg",
        world.as_str(),
        room,
        slot
    )
}

/// Copies a song's derived JPEG cover (`{primary_key}.jpg`) into its fixed VRChat R2 slot path.
///
/// Returns [CoverCopyStatus] so callers never flip Redis pointers onto a slot whose cover failed
/// to materialize (avoiding mismatched new title + stale artwork).
pub async fn copy_slot_cover(
    file_host: &dyn FileHost,
    world: VrcWorld,
    kind: &'static str,
    cover_url: &str,
    dest_key: &str,
) -> CoverCopyStatus {
    copy_cover(file_host, world.as_str(), kind, cover_url, dest_key, VRC_COVER_CACHE_CONTROL).await
}

/// Copies a song's derived JPEG cover to `dest_key`. `world` and `kind` are metrics labels.
pub async fn copy_cover(
    file_host: &dyn FileHost,
    world: &'static str,
    kind: &'static str,
    cover_url: &str,
    dest_key: &str,
    cache_control: &str,
) -> CoverCopyStatus {
    if cover_url.trim().is_empty() {
        return CoverCopyStatus::NoCover;
    }

    let Some(primary_key) = file_host.key_from_public_url(cover_url) else {
        metrics::counter!(
            METRIC_VRC_COVER_COPY_TOTAL,
            "world" => world,
            "kind" => kind,
            "outcome" => "skipped_no_key",
        )
        .increment(1);
        return CoverCopyStatus::Failed;
    };

    // Defense-in-depth: never copy objects outside `images/cover/` (e.g. secret sitemap prefixes)
    // into publicly readable `vrc/` paths.
    if !primary_key.starts_with("images/cover/") || primary_key.contains("..") {
        warn!(
            world = world,
            kind,
            primary_key = %primary_key,
            "Refusing to copy non-cover R2 object into VRChat slot"
        );
        metrics::counter!(
            METRIC_VRC_COVER_COPY_TOTAL,
            "world" => world,
            "kind" => kind,
            "outcome" => "skipped_disallowed_prefix",
        )
        .increment(1);
        return CoverCopyStatus::Failed;
    }

    let source_key = derived_jpeg_key(&primary_key);
    let copy_fut = file_host.copy_with_metadata(
        &source_key,
        dest_key,
        VRC_COVER_CONTENT_TYPE,
        cache_control,
    );

    match tokio::time::timeout(Duration::from_secs(PER_OBJECT_COPY_TIMEOUT_SECS), copy_fut).await {
        Ok(Ok(())) => {
            metrics::counter!(
                METRIC_VRC_COVER_COPY_TOTAL,
                "world" => world,
                "kind" => kind,
                "outcome" => "ok",
            )
            .increment(1);
            CoverCopyStatus::Copied
        }
        Ok(Err(err)) => {
            warn!(
                world = world,
                kind,
                source_key = %source_key,
                dest_key = %dest_key,
                error = ?err,
                "Failed to copy derived JPEG cover to VRChat R2 slot"
            );
            metrics::counter!(
                METRIC_VRC_COVER_COPY_TOTAL,
                "world" => world,
                "kind" => kind,
                "outcome" => "error",
            )
            .increment(1);
            CoverCopyStatus::Failed
        }
        Err(_) => {
            warn!(
                world = world,
                kind,
                source_key = %source_key,
                dest_key = %dest_key,
                "Timed out copying derived JPEG cover to VRChat R2 slot"
            );
            metrics::counter!(
                METRIC_VRC_COVER_COPY_TOTAL,
                "world" => world,
                "kind" => kind,
                "outcome" => "timeout",
            )
            .increment(1);
            CoverCopyStatus::Failed
        }
    }
}

/// Materializes a batch of `(cover_url, dest_key)` entries with bounded concurrency and an overall
/// deadline (keeping well inside `RedLock`'s 30s TTL). Returns one [CoverCopyStatus] per input
/// item in original order.
pub async fn copy_slot_covers_batch(
    file_host: &dyn FileHost,
    world: VrcWorld,
    kind: &'static str,
    items: Vec<(String, String)>,
    batch_timeout_secs: u64,
) -> Vec<CoverCopyStatus> {
    let count = items.len();
    let batch_fut = stream::iter(items)
        .map(|(cover_url, dest_key)| async move {
            copy_slot_cover(file_host, world, kind, &cover_url, &dest_key).await
        })
        .buffered(COVER_COPY_CONCURRENCY)
        .collect::<Vec<_>>();

    match tokio::time::timeout(Duration::from_secs(batch_timeout_secs.max(1)), batch_fut).await {
        Ok(statuses) => statuses,
        Err(_) => {
            warn!(
                world = world.as_str(),
                kind,
                count,
                batch_timeout_secs,
                "Timed out waiting for VRChat cover copy batch"
            );
            metrics::counter!(
                METRIC_VRC_COVER_COPY_TOTAL,
                "world" => world.as_str(),
                "kind" => kind,
                "outcome" => "timeout",
            )
            .increment(count as u64);
            vec![CoverCopyStatus::Failed; count]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_hosting::MockFileHost;

    #[test]
    fn fixed_r2_keys_match_contract() {
        assert_eq!(
            channel_cover_key(VrcWorld::VinylLounge, VrcChannel::Hot, 25),
            "vrc/vinyl_lounge/channel/hot/slot-25.jpg"
        );
        assert_eq!(
            random_cover_key(VrcWorld::VinylLounge, 7),
            "vrc/vinyl_lounge/random/slot-7.jpg"
        );
        assert_eq!(
            queue_cover_key(VrcWorld::VinylLounge, 12, 1),
            "vrc/vinyl_lounge/queue/room-12/slot-1.jpg"
        );
    }

    #[tokio::test]
    async fn copy_slot_cover_uses_derived_jpeg_and_no_store_headers() {
        let mut mock = MockFileHost::new();
        mock.expect_key_from_public_url()
            .withf(|u| u == "https://storage.hachimi.world/images/cover/abc.webp")
            .returning(|_| Some("images/cover/abc.webp".to_string()));
        mock.expect_copy_with_metadata()
            .withf(|src, dst, ct, cc| {
                src == "images/cover/abc.webp.jpg"
                    && dst == "vrc/vinyl_lounge/random/slot-3.jpg"
                    && ct == "image/jpeg"
                    && cc == "no-store"
            })
            .times(1)
            .returning(|_, _, _, _| Box::pin(async { Ok(()) }));

        let status = copy_slot_cover(
            &mock,
            VrcWorld::VinylLounge,
            "random",
            "https://storage.hachimi.world/images/cover/abc.webp",
            "vrc/vinyl_lounge/random/slot-3.jpg",
        )
        .await;
        assert_eq!(status, CoverCopyStatus::Copied);
    }

    #[tokio::test]
    async fn copy_slot_cover_handles_empty_external_disallowed_and_error() {
        let mut mock = MockFileHost::new();
        mock.expect_key_from_public_url().returning(|u| {
            if u.contains("sitemap") {
                Some("sitemap/secret-token/index.xml".to_string())
            } else if u.contains("broken") {
                Some("images/cover/broken.webp".to_string())
            } else {
                None
            }
        });
        mock.expect_copy_with_metadata()
            .times(1)
            .returning(|_, _, _, _| Box::pin(async { Err(anyhow::anyhow!("R2 503")) }));

        assert_eq!(
            copy_slot_cover(&mock, VrcWorld::VinylLounge, "channel", "  ", "dst").await,
            CoverCopyStatus::NoCover
        );
        assert_eq!(
            copy_slot_cover(
                &mock,
                VrcWorld::VinylLounge,
                "channel",
                "https://external.example.com/pic.jpg",
                "dst"
            )
            .await,
            CoverCopyStatus::Failed
        );
        assert_eq!(
            copy_slot_cover(
                &mock,
                VrcWorld::VinylLounge,
                "channel",
                "https://storage.hachimi.world/sitemap/secret-token/index.xml",
                "dst"
            )
            .await,
            CoverCopyStatus::Failed
        );
        assert_eq!(
            copy_slot_cover(
                &mock,
                VrcWorld::VinylLounge,
                "channel",
                "https://storage.hachimi.world/images/cover/broken.webp",
                "dst"
            )
            .await,
            CoverCopyStatus::Failed
        );
    }
}
