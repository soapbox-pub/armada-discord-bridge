-- The community keys a bridge last started with, sealed as its invite is. A start
-- re-reads the invite, and a link revoked since (CORD-05 §2), expired, or gone from
-- its relays left a working member unable to start again: revoking a link stops new
-- joins through it and removes nobody.

ALTER TABLE bridges ADD COLUMN IF NOT EXISTS membership_sealed bytea;
