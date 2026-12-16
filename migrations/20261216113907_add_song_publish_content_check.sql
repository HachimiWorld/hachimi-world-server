-- Async machine content-check state and optimistic snapshot revision on song_publishing_review.
ALTER TABLE song_publishing_review
    ADD COLUMN revision     INT NOT NULL DEFAULT 1,
    ADD COLUMN check_status TEXT, -- NULL (legacy) | pending | passed | flagged | failed | skipped
    ADD COLUMN check_data   JSONB;

CREATE INDEX idx_song_publishing_review_display_id_status
    ON song_publishing_review (song_display_id, status, type);

CREATE INDEX idx_song_publishing_review_check_pending
    ON song_publishing_review (id)
    WHERE status = 0 AND check_status = 'pending';
