-- Inline @mention spans owned by each comment / moment aggregate (Source of Truth):
-- [{ "uid": <user_id>, "offset": <utf16_offset>, "length": <utf16_length> }], sorted by offset.
ALTER TABLE comments
    ADD COLUMN mentions JSONB NOT NULL DEFAULT '[]'::jsonb;

ALTER TABLE moments
    ADD COLUMN mentions JSONB NOT NULL DEFAULT '[]'::jsonb;

-- Derived inbox projection of @mentions that notify `target_uid` (excludes self-mentions,
-- duplicate mentions of the same user in one source, and comment mentions of `reply_to_uid`).
-- `is_visible` is derived from the source row's `is_hidden` / `delete_time` and updated in the
-- same transaction whenever source visibility changes.
CREATE TABLE received_mentions
(
    id          BIGINT PRIMARY KEY GENERATED ALWAYS AS IDENTITY,
    target_uid  BIGINT      NOT NULL,
    actor_uid   BIGINT      NOT NULL,
    source_type TEXT        NOT NULL, -- 'comment' | 'moment'
    source_id   BIGINT      NOT NULL,
    is_visible  BOOLEAN     NOT NULL, -- derived from source visibility
    create_time TIMESTAMPTZ NOT NULL,
    UNIQUE (source_type, source_id, target_uid)
);

CREATE INDEX idx_received_mentions_target_visible
    ON received_mentions (target_uid, create_time DESC, id DESC)
    WHERE is_visible;
