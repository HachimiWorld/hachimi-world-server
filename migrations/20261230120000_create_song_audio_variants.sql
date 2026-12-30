-- Other encodings of a song's audio, made from `songs.file_url`. Derived data: `songs.file_url` stays the
-- system of record, and every row here can be made again from it. A row is also the job that makes its
-- file, written in the transaction that sets the song's audio.
-- Ready: file_url is not null. Pending: file_url and dead_time are both null.
CREATE TABLE song_audio_variants
(
    song_id        BIGINT      NOT NULL REFERENCES songs (id) ON DELETE CASCADE,
    quality        TEXT        NOT NULL, -- 'high'; more may follow
    source_url     TEXT        NOT NULL, -- The songs.file_url it is made from; outdated if they differ
    file_url       TEXT,
    size_bytes     BIGINT,
    available_time TIMESTAMPTZ NOT NULL, -- Not worked on before this; pushed back while a worker has it and after a failure
    attempt_count  INT         NOT NULL,
    dead_time      TIMESTAMPTZ,          -- Given up after too many failures
    last_error     TEXT,
    create_time    TIMESTAMPTZ NOT NULL,
    update_time    TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (song_id, quality)
);

CREATE INDEX idx_song_audio_variants_pending ON song_audio_variants (available_time) WHERE file_url IS NULL AND dead_time IS NULL;
