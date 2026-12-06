//! Code behind the one-off `src/bin/mig_*` data migrations. It lives in the library only so integration
//! tests can drive it; it is not part of the routes → service → db layering and may query tables directly.

pub mod origin_backfill;
