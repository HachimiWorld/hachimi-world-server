-- Shared email subscription preferences (#1771 community activity notifications & #1569 recall campaigns).
-- Mandatory security and core transactional emails (verification codes, email change alerts, review outcomes)
-- are never gated by this table. Absence of a row means enabled = TRUE (default opt-in).
-- No SQL foreign key to users (project convention).
CREATE TABLE user_email_preferences
(
    user_id    BIGINT      NOT NULL,
    category   TEXT        NOT NULL, -- 'comment' | 'reply' | 'mention' | 'like' | 'follow' | 'campaign'
    enabled    BOOLEAN     NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (user_id, category)
);

-- Append-only event log of email preference state transitions.
-- `attribution` is an opaque envelope supplied by the upstream caller (e.g. when minting an
-- unsubscribe link) and recorded verbatim without this module interpreting its business meaning.
CREATE TABLE email_preference_events
(
    id          BIGINT      GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    user_id     BIGINT      NOT NULL,
    category    TEXT        NOT NULL,
    enabled     BOOLEAN     NOT NULL,
    via         TEXT        NOT NULL, -- 'in_app' | 'web_page' | 'one_click_post'
    attribution TEXT,
    create_time TIMESTAMPTZ NOT NULL
);

CREATE INDEX idx_email_preference_events_user_time
    ON email_preference_events (user_id, create_time DESC, id DESC);

CREATE INDEX idx_email_preference_events_attribution_time
    ON email_preference_events (attribution, create_time DESC, id DESC)
    WHERE attribution IS NOT NULL;

-- Address-level suppression list keyed by SHA-256 hex of lower(btrim(email)) so raw email PII is not duplicated.
-- Hard bounces (e.g. SMTP 550 user unknown) are recorded immediately without retrying, protecting shared MTA IP reputation.
CREATE TABLE email_address_suppressions
(
    email_sha256        TEXT        PRIMARY KEY,
    reason              TEXT        NOT NULL, -- 'hard_bounce' | 'spam_complaint' | 'disposable_blocked'
    last_smtp_code      INT,
    last_error          TEXT,
    first_suppressed_at TIMESTAMPTZ NOT NULL,
    updated_at          TIMESTAMPTZ NOT NULL
);

-- Incremental upgrade to email_outbox for multi-lane priority scheduling, optional HTML body,
-- validated RFC 8058 List-Unsubscribe URL, and structured bounce classification.
ALTER TABLE email_outbox
    ADD COLUMN kind                 TEXT     NOT NULL DEFAULT 'transactional',
    ADD COLUMN priority             SMALLINT NOT NULL DEFAULT 10,
    ADD COLUMN html_body            TEXT,
    ADD COLUMN list_unsubscribe_url TEXT,
    ADD COLUMN error_kind           TEXT;

CREATE INDEX idx_email_outbox_pending_priority
    ON email_outbox (priority ASC, available_time ASC, id ASC)
    WHERE sent_time IS NULL AND dead_time IS NULL;
