-- Whether an account ever had an address that was shown to be its owner's
-- and was changed since: the new one may not be verified yet.
ALTER TABLE users ADD COLUMN had_verified_email INTEGER NOT NULL DEFAULT 0;

-- Deliveries for accounts that have enough of them under way are passed
-- over, without reading each.
DROP INDEX webhook_deliveries_due;
CREATE INDEX webhook_deliveries_due ON webhook_deliveries (next_attempt_at, hook_id) WHERE status = 'pending';
