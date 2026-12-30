-- Other encodings of a song's audio, made from `songs.file_url`. Derived data: `songs.file_url` stays the
-- system of record. A row means that the file exists.
CREATE TABLE song_audio_variants
(
    song_id     BIGINT      NOT NULL REFERENCES songs (id) ON DELETE CASCADE,
    quality     TEXT        NOT NULL, -- 'high'; more may follow
    source_url  TEXT        NOT NULL, -- The songs.file_url it was made from; outdated if they differ
    file_url    TEXT        NOT NULL,
    size_bytes  BIGINT      NOT NULL,
    create_time TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (song_id, quality)
);

-- Files that are still to be made for song_audio_variants. Rows are written in the transaction that sets
-- the song's audio, and deleted in the one that writes the finished variant.
CREATE TABLE song_transcode_queue
(
    song_id        BIGINT      NOT NULL REFERENCES songs (id) ON DELETE CASCADE,
    quality        TEXT        NOT NULL,
    source_url     TEXT        NOT NULL,
    available_time TIMESTAMPTZ NOT NULL, -- Not worked on before this; pushed back while a worker has it and after a failure
    attempt_count  INT         NOT NULL,
    dead_time      TIMESTAMPTZ,          -- Given up after too many failures
    last_error     TEXT,
    create_time    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (song_id, quality)
);

CREATE INDEX idx_song_transcode_queue_pending ON song_transcode_queue (available_time) WHERE dead_time IS NULL;
