-- Track fine-grained playback sources (namespaced channel.scene + compact JSONB context).
-- Existing rows stay NULL to distinguish pre-feature history; no extra indexes added yet.
ALTER TABLE song_plays
    ADD COLUMN source_type TEXT,
    ADD COLUMN source_extra JSONB;
