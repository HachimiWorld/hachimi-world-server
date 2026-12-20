-- Track fine-grained user registration attribution (namespaced channel.scene + compact JSONB context).
-- Existing rows stay NULL to distinguish pre-feature accounts; malformed client fields are pruned rather than rejecting signup.
ALTER TABLE users
    ADD COLUMN register_source TEXT,
    ADD COLUMN register_source_extra JSONB;
