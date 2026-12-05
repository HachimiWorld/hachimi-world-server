-- Origin artists (SSOT internal ID; external IDs stored in origin_artist_external_ids)
CREATE TABLE origin_artists (
    id                 BIGINT PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    canonical_name     TEXT        NOT NULL,
    normalized_name    TEXT        NOT NULL,
    default_locale     TEXT,
    avatar_url         TEXT,
    avatar_license     TEXT,
    avatar_attribution TEXT,
    status             SMALLINT    NOT NULL, -- 0=unverified, 1=verified, 2=merged
    merged_into_id     BIGINT,
    song_count         BIGINT      NOT NULL, -- derived: non-hidden published derivative songs count
    created_via        TEXT        NOT NULL, -- how it was first created: import / manual / legacy_fallback / backfill; never updated
    create_time        TIMESTAMPTZ NOT NULL,
    update_time        TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_origin_artists_status ON origin_artists (status);
CREATE INDEX idx_origin_artists_normalized_name ON origin_artists (normalized_name);
CREATE INDEX idx_origin_artists_merged_into_id ON origin_artists (merged_into_id);
CREATE INDEX idx_origin_artists_song_count ON origin_artists (song_count DESC);

-- Origin artist localized names and aliases
CREATE TABLE origin_artist_names (
    id              BIGINT PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    artist_id       BIGINT  NOT NULL,
    locale          TEXT,
    name            TEXT    NOT NULL,
    normalized_name TEXT    NOT NULL,
    is_primary      BOOLEAN NOT NULL,
    source          TEXT    NOT NULL
);

CREATE INDEX idx_origin_artist_names_artist_id ON origin_artist_names (artist_id);
CREATE INDEX idx_origin_artist_names_normalized_name ON origin_artist_names (normalized_name);
CREATE UNIQUE INDEX idx_origin_artist_primary_locale
    ON origin_artist_names (artist_id, locale)
    WHERE is_primary = TRUE AND locale IS NOT NULL;
CREATE UNIQUE INDEX idx_origin_artist_names_unique
    ON origin_artist_names (artist_id, COALESCE(locale, ''), name);

-- Origin artist external IDs (deduplication on import)
CREATE TABLE origin_artist_external_ids (
    artist_id   BIGINT NOT NULL,
    provider    TEXT   NOT NULL,
    external_id TEXT   NOT NULL,
    PRIMARY KEY (provider, external_id)
);

CREATE INDEX idx_origin_artist_ext_artist_id ON origin_artist_external_ids (artist_id);

-- Origin works (Work granularity; SSOT internal ID)
CREATE TABLE origin_works (
    id               BIGINT PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    canonical_title  TEXT        NOT NULL,
    normalized_title TEXT        NOT NULL,
    default_locale   TEXT,
    release_year     SMALLINT,
    reference_url    TEXT,
    status           SMALLINT    NOT NULL, -- 0=unverified, 1=verified, 2=merged
    merged_into_id   BIGINT,
    song_count       BIGINT      NOT NULL, -- derived: non-hidden published derivative songs count
    created_via      TEXT        NOT NULL, -- how it was first created: import / manual / legacy_fallback / backfill; never updated
    create_time      TIMESTAMPTZ NOT NULL,
    update_time      TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_origin_works_status ON origin_works (status);
CREATE INDEX idx_origin_works_normalized_title ON origin_works (normalized_title);
CREATE INDEX idx_origin_works_merged_into_id ON origin_works (merged_into_id);
CREATE INDEX idx_origin_works_song_count ON origin_works (song_count DESC);

-- Origin work localized titles and aliases
CREATE TABLE origin_work_names (
    id              BIGINT PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    work_id         BIGINT  NOT NULL,
    locale          TEXT,
    name            TEXT    NOT NULL,
    normalized_name TEXT    NOT NULL,
    is_primary      BOOLEAN NOT NULL,
    source          TEXT    NOT NULL
);

CREATE INDEX idx_origin_work_names_work_id ON origin_work_names (work_id);
CREATE INDEX idx_origin_work_names_normalized_name ON origin_work_names (normalized_name);
CREATE UNIQUE INDEX idx_origin_work_primary_locale
    ON origin_work_names (work_id, locale)
    WHERE is_primary = TRUE AND locale IS NOT NULL;
CREATE UNIQUE INDEX idx_origin_work_names_unique
    ON origin_work_names (work_id, COALESCE(locale, ''), name);

-- Origin work <-> artist many-to-many
CREATE TABLE origin_work_artists (
    work_id    BIGINT NOT NULL,
    artist_id  BIGINT NOT NULL,
    sort_order INT    NOT NULL,
    PRIMARY KEY (work_id, artist_id)
);

CREATE INDEX idx_origin_work_artists_artist_id ON origin_work_artists (artist_id);

-- Origin work external IDs (deduplication on import)
CREATE TABLE origin_work_external_ids (
    work_id     BIGINT NOT NULL,
    provider    TEXT   NOT NULL,
    external_id TEXT   NOT NULL,
    PRIMARY KEY (provider, external_id)
);

CREATE INDEX idx_origin_work_ext_work_id ON origin_work_external_ids (work_id);

-- Incremental association on existing song_origin_info (no SQL FK)
ALTER TABLE song_origin_info ADD COLUMN origin_work_id BIGINT;
CREATE INDEX idx_song_origin_info_work_id ON song_origin_info (origin_work_id);
