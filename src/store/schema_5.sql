-- The expiry sweep looks for work still open past its deadline on every write; without
-- this index that is a full scan of `messages`.
CREATE INDEX stuck_by_expiry ON messages (expires_at)
    WHERE execution_state IN ('running', 'awaiting_approval');

-- A revoked installation keeps its row (sessions and audit refer to it) but frees its
-- name, so a token can be rotated under the same name. Only active names are unique.
-- Rebuild (SQLite cannot drop the column constraint); `open` runs migrations with
-- foreign keys off and the migration checks them afterwards.
CREATE TABLE installations_new (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER
) STRICT;
INSERT INTO installations_new SELECT id, name, token_hash, created_at, revoked_at FROM installations;
DROP TABLE installations;
ALTER TABLE installations_new RENAME TO installations;
CREATE UNIQUE INDEX installations_active_name ON installations (name) WHERE revoked_at IS NULL;
