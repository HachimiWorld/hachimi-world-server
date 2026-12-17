-- Daily activity fact table for signed-in users (one row per user per Asia/Shanghai natural date).
-- Source of truth for DAU, WAU, MAU, retention, and client platform/version breakdowns.
-- No SQL foreign key to users (project convention).
CREATE TABLE user_daily_activity (
    activity_date  DATE        NOT NULL, -- Asia/Shanghai natural date (YYYY-MM-DD)
    user_id        BIGINT      NOT NULL, -- users.id (no SQL FK)
    did_play       BOOLEAN     NOT NULL DEFAULT FALSE, -- TRUE if the user played at least one song on this date
    platform       TEXT        NOT NULL DEFAULT 'other', -- closed set: android/ios/jvm/wasm/js/browser/other
    client_version TEXT,                 -- normalized major.minor (e.g. "1.9") for HachimiWorld-* UAs; NULL otherwise
    first_seen_at  TIMESTAMPTZ NOT NULL,
    last_seen_at   TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (activity_date, user_id)
);

CREATE INDEX idx_user_daily_activity_user_date
    ON user_daily_activity (user_id, activity_date DESC);

-- DERIVED DATA: Daily aggregated platform metrics per Asia/Shanghai natural date.
-- Every count and breakdown column is derived from source tables (user_daily_activity,
-- song_plays, users, songs, comments, moments) and can be recomputed idempotently at any time.
CREATE TABLE daily_metrics (
    metric_date        DATE        PRIMARY KEY, -- Asia/Shanghai natural date (YYYY-MM-DD)
    dau                BIGINT      NOT NULL, -- derived: distinct signed-in active users from user_daily_activity
    play_dau           BIGINT      NOT NULL, -- derived: distinct signed-in users who played a song from song_plays
    anonymous_play_dau BIGINT      NOT NULL, -- derived: distinct anonymous_uid from song_plays
    new_users          BIGINT      NOT NULL, -- derived: count of users created on metric_date
    total_plays        BIGINT      NOT NULL, -- derived: count of song_plays rows created on metric_date
    new_songs          BIGINT      NOT NULL, -- derived: count of songs created on metric_date
    new_comments       BIGINT      NOT NULL, -- derived: count of comments created on metric_date
    new_moments        BIGINT      NOT NULL, -- derived: count of moments created on metric_date
    platform_breakdown JSONB       NOT NULL DEFAULT '{}'::jsonb, -- derived: {"android": 120, ...} from user_daily_activity
    version_breakdown  JSONB       NOT NULL DEFAULT '{}'::jsonb, -- derived: {"android/1.9": 80, ...} from user_daily_activity
    computed_at        TIMESTAMPTZ NOT NULL  -- when this derived snapshot was last computed
);
