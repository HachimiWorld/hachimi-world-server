-- Optional structured public package metadata (JSON object, e.g. bundle_id, short_version,
-- min_os_version, privacy usage descriptions, entitlements). Only non-sensitive values safe to
-- expose on public /version/* endpoints belong here. Nullable for full compatibility.
ALTER TABLE version ADD COLUMN public_metadata JSONB DEFAULT NULL;
