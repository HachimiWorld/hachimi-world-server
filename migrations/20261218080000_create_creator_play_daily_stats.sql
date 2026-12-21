-- Targeted indexes on `song_plays` for creator analytics real-time queries (today's plays,
-- 7d/30d distinct listener counts, and source-attributed entity breakdowns).
CREATE INDEX idx_song_plays_song_time
    ON song_plays (song_id, create_time DESC);

-- Partial index covering only rows with source_type populated (0 bytes for pre-#1466 NULL history).
CREATE INDEX idx_song_plays_song_source_time
    ON song_plays (song_id, source_type, create_time DESC)
    WHERE source_type IS NOT NULL;

-- DERIVED DATA: Ledger of Asia/Shanghai natural dates whose per-song daily play stats have been
-- materialized into `song_play_daily_stats` and `song_play_daily_source_stats`.
-- Enables exact hot/cold hybrid queries with zero gaps and zero double-counting even before
-- historical backfill completes or across maintenance windows.
CREATE TABLE song_play_daily_rollup_dates (
    stat_date    DATE        PRIMARY KEY, -- Asia/Shanghai natural date (YYYY-MM-DD)
    rolled_up_at TIMESTAMPTZ NOT NULL
);

-- DERIVED DATA: Per-song daily playback totals and trigger split in Asia/Shanghai (UTC+8).
-- Every counter is derived from `song_plays` and can be recomputed idempotently at any time.
-- No SQL foreign key to `songs` (project convention).
CREATE TABLE song_play_daily_stats (
    stat_date       DATE        NOT NULL, -- Asia/Shanghai natural date (YYYY-MM-DD)
    song_id         BIGINT      NOT NULL, -- songs.id (no SQL FK)
    total_plays     BIGINT      NOT NULL DEFAULT 0, -- derived: total song_plays rows
    signed_plays    BIGINT      NOT NULL DEFAULT 0, -- derived: rows with user_id IS NOT NULL
    anonymous_plays BIGINT      NOT NULL DEFAULT 0, -- derived: rows with user_id IS NULL AND anonymous_uid IS NOT NULL
    manual_plays    BIGINT      NOT NULL DEFAULT 0, -- derived: source_extra->>'trigger' = 'manual'
    auto_plays      BIGINT      NOT NULL DEFAULT 0, -- derived: source_extra->>'trigger' = 'auto'
    computed_at     TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (song_id, stat_date)
);

CREATE INDEX idx_song_play_daily_stats_date
    ON song_play_daily_stats (stat_date);

-- DERIVED DATA: Per-song daily playback counts broken down by raw `source_type`.
-- Legacy rows with `song_plays.source_type IS NULL` are stored under `'__legacy__'` so raw history
-- is never mutated; presentation/channel aggregation maps `'__legacy__'` cleanly into `app`.
-- Completely recomputable from `song_plays` at any time. No SQL foreign keys.
CREATE TABLE song_play_daily_source_stats (
    stat_date   DATE        NOT NULL, -- Asia/Shanghai natural date (YYYY-MM-DD)
    song_id     BIGINT      NOT NULL, -- songs.id (no SQL FK)
    source_type TEXT        NOT NULL, -- e.g. 'app.home.recommend', 'web_preview.song_page', '__legacy__'
    play_count  BIGINT      NOT NULL DEFAULT 0,
    computed_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (song_id, stat_date, source_type)
);

CREATE INDEX idx_song_play_daily_source_stats_date
    ON song_play_daily_source_stats (stat_date);
