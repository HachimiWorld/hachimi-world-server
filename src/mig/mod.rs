//! Code behind the one-off `src/bin/mig_*` data migrations. It lives in the library only so integration
//! tests can drive it; it is not part of the routes → service → db layering and may query tables directly.

pub mod origin_backfill;
pub mod song_cover_jpeg_backfill;
pub mod daily_activity_backfill;
pub mod creator_play_stats_backfill;
pub mod song_audio_variant_backfill;
