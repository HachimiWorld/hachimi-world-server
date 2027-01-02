-- Step 2 (contract) of email_outbox multi-lane migration.
-- Every running server replica since 270102 explicitly writes `kind` and `dispatch_rank`,
-- so backfill remaining pre-rollout NULL rows and enforce NOT NULL without a DB-level DEFAULT.
UPDATE email_outbox
SET kind          = COALESCE(kind, 'transactional'),
    dispatch_rank = COALESCE(dispatch_rank, 10)
WHERE kind IS NULL
   OR dispatch_rank IS NULL;

ALTER TABLE email_outbox
    ALTER COLUMN kind SET NOT NULL,
    ALTER COLUMN dispatch_rank SET NOT NULL;

DROP INDEX idx_email_outbox_pending_rank;

CREATE INDEX idx_email_outbox_pending_rank
    ON email_outbox (dispatch_rank ASC, available_time ASC, id ASC)
    WHERE sent_time IS NULL AND dead_time IS NULL;
