-- How an origin entry was first created: 'import', 'manual', 'legacy_fallback' or 'backfill'.
-- NULL only for rows created before this column existed. Never updated after insert.
ALTER TABLE origin_works ADD COLUMN created_via TEXT;
ALTER TABLE origin_artists ADD COLUMN created_via TEXT;
