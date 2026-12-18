-- Step 2 of `creators` table materialization (requires Step 1 binary on all running instances):
-- 1) Make `jmid_prefix` nullable so legacy random-JMID uploaders can be materialized in `creators`.
-- 2) Add derived creator statistics columns (recomputable from `songs` and `song_plays`).
-- 3) Upgrade `idx_creators_user_id` to a unique index so `ON CONFLICT (user_id)` upserts work.
--
-- Data backfill is kept out of this DDL migration on purpose; run
-- `mig_261218_backfill_creators_stats` (dry run by default, `--apply` to persist) after deploy.

ALTER TABLE creators
    ALTER COLUMN jmid_prefix DROP NOT NULL;

ALTER TABLE creators
    ADD COLUMN public_song_count   INT         NOT NULL DEFAULT 0, -- derived: COUNT(*) of public non-hidden songs
    ADD COLUMN total_play_count    BIGINT      NOT NULL DEFAULT 0, -- derived: COUNT(*) of song_plays across public non-hidden songs
    ADD COLUMN first_release_time  TIMESTAMPTZ,                    -- derived: MIN(release_time) across public non-hidden songs
    ADD COLUMN latest_release_time TIMESTAMPTZ,                    -- derived: MAX(release_time) across public non-hidden songs
    ADD COLUMN stats_updated_at    TIMESTAMPTZ;                    -- when derived stats were last computed

DROP INDEX IF EXISTS idx_creators_user_id;
CREATE UNIQUE INDEX idx_creators_user_id ON creators (user_id);
