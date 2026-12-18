//! Method 1 VRChat cover materialization: R2 in-bucket `CopyObject` from
//! `images/cover/{sha1}.webp.jpg` to fixed slot paths under `vrc/{world}/...`.
//!
//! Pairs with the Cloudflare Cache Rule (`storage.hachimi.world/vrc/*` -> Bypass cache)
//! so `VRCImageDownloader` receives `HTTP 200 image/jpeg` directly from R2 with zero
//! redirects, zero transcoding, and zero image traffic traversing the origin server.
//!
//! @since 261217

use futures::stream::{self, StreamExt};
use tracing::warn;

use crate::file_hosting::FileHost;
use crate::service::upload::derived_jpeg_key;
use crate::service::vrc::{VrcChannel, VrcWorld};

pub const VRC_COVER_CONTENT_TYPE: &str = "image/jpeg";
pub const VRC_COVER_CACHE_CONTROL: &str = "no-store";
pub const METRIC_VRC_COVER_COPY_TOTAL: &str = "vrc_cover_copy_total";

const COVER_COPY_CONCURRENCY: usize = 8;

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
/// Fault-isolated: failures are logged and counted via Prometheus metrics so a single missing
/// legacy cover never aborts a channel refresh or random roll.
pub async fn copy_slot_cover(
    file_host: &dyn FileHost,
    world: VrcWorld,
    kind: &'static str,
    cover_url: &str,
    dest_key: &str,
) {
    let Some(primary_key) = file_host.key_from_public_url(cover_url) else {
        metrics::counter!(
            METRIC_VRC_COVER_COPY_TOTAL,
            "world" => world.as_str(),
            "kind" => kind,
            "outcome" => "skipped_no_key",
        )
        .increment(1);
        return;
    };

    // Defense-in-depth: never copy objects outside `images/cover/` (e.g. secret sitemap prefixes)
    // into publicly readable `vrc/` paths.
    if !primary_key.starts_with("images/cover/") || primary_key.contains("..") {
        warn!(
            world = world.as_str(),
            kind,
            primary_key = %primary_key,
            "Refusing to copy non-cover R2 object into VRChat slot"
        );
        metrics::counter!(
            METRIC_VRC_COVER_COPY_TOTAL,
            "world" => world.as_str(),
            "kind" => kind,
            "outcome" => "skipped_disallowed_prefix",
        )
        .increment(1);
        return;
    }

    let source_key = derived_jpeg_key(&primary_key);
    match file_host
        .copy_with_metadata(
            &source_key,
            dest_key,
            VRC_COVER_CONTENT_TYPE,
            VRC_COVER_CACHE_CONTROL,
        )
        .await
    {
        Ok(()) => {
            metrics::counter!(
                METRIC_VRC_COVER_COPY_TOTAL,
                "world" => world.as_str(),
                "kind" => kind,
                "outcome" => "ok",
            )
            .increment(1);
        }
        Err(err) => {
            warn!(
                world = world.as_str(),
                kind,
                source_key = %source_key,
                dest_key = %dest_key,
                error = ?err,
                "Failed to copy derived JPEG cover to VRChat R2 slot"
            );
            metrics::counter!(
                METRIC_VRC_COVER_COPY_TOTAL,
                "world" => world.as_str(),
                "kind" => kind,
                "outcome" => "error",
            )
            .increment(1);
        }
    }
}

/// Materializes a batch of `(cover_url, dest_key)` entries with bounded concurrency before a
/// Redis bank pointer flip so clients never observe a new `list_rev` pointing at an old image.
pub async fn copy_slot_covers_batch(
    file_host: &dyn FileHost,
    world: VrcWorld,
    kind: &'static str,
    items: Vec<(String, String)>,
) {
    stream::iter(items)
        .for_each_concurrent(COVER_COPY_CONCURRENCY, |(cover_url, dest_key)| async move {
            copy_slot_cover(file_host, world, kind, &cover_url, &dest_key).await;
        })
        .await;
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

        copy_slot_cover(
            &mock,
            VrcWorld::VinylLounge,
            "random",
            "https://storage.hachimi.world/images/cover/abc.webp",
            "vrc/vinyl_lounge/random/slot-3.jpg",
        )
        .await;
    }

    #[tokio::test]
    async fn copy_slot_cover_skips_non_hosted_urls_without_copying() {
        let mut mock = MockFileHost::new();
        mock.expect_key_from_public_url().returning(|_| None);
        mock.expect_copy_with_metadata().times(0);

        copy_slot_cover(
            &mock,
            VrcWorld::VinylLounge,
            "channel",
            "https://external.example.com/pic.jpg",
            "vrc/vinyl_lounge/channel/hot/slot-0.jpg",
        )
        .await;
    }

    #[tokio::test]
    async fn copy_slot_cover_refuses_keys_outside_images_cover_prefix() {
        let mut mock = MockFileHost::new();
        mock.expect_key_from_public_url()
            .returning(|_| Some("sitemap/secret-token/index.xml".to_string()));
        mock.expect_copy_with_metadata().times(0);

        copy_slot_cover(
            &mock,
            VrcWorld::VinylLounge,
            "channel",
            "https://storage.hachimi.world/sitemap/secret-token/index.xml",
            "vrc/vinyl_lounge/channel/hot/slot-0.jpg",
        )
        .await;
    }
}
