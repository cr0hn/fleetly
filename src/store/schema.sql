CREATE TABLE sessions (
    id               TEXT PRIMARY KEY,
    alias            TEXT,
    harness          TEXT NOT NULL,
    machine          TEXT NOT NULL,
    -- Monotonic owner generation; bumped each time a new owner takes the session.
    generation       INTEGER NOT NULL,
    lease_expires_at INTEGER NOT NULL,
    -- 1 when activation is not verified: the session is a manual mailbox.
    manual_mailbox   INTEGER NOT NULL CHECK (manual_mailbox IN (0, 1)),
    created_at       INTEGER NOT NULL
) STRICT;

CREATE TABLE messages (
    seq              INTEGER PRIMARY KEY AUTOINCREMENT,
    id               TEXT NOT NULL UNIQUE,
    kind             TEXT NOT NULL CHECK (kind IN ('task', 'reply')),
    from_session     TEXT NOT NULL REFERENCES sessions (id),
    to_session       TEXT NOT NULL REFERENCES sessions (id),
    in_reply_to      TEXT REFERENCES messages (id),
    depth            INTEGER NOT NULL CHECK (depth >= 1),
    mode             TEXT NOT NULL CHECK (mode IN ('queue', 'steer')),
    idempotency_key  TEXT NOT NULL,
    request_hash     TEXT NOT NULL,
    delivery_state   TEXT NOT NULL CHECK (delivery_state IN
        ('pending', 'claimed', 'dispatching', 'delivered', 'unknown', 'expired', 'rejected')),
    execution_state  TEXT NOT NULL DEFAULT 'unobserved' CHECK (execution_state IN
        ('unobserved', 'running', 'awaiting_approval', 'succeeded', 'failed', 'cancelled', 'unknown')),
    attempt          INTEGER NOT NULL DEFAULT 0,
    attempt_generation INTEGER,
    claim_expires_at INTEGER,
    reason           TEXT,
    accepted_at      INTEGER NOT NULL,
    expires_at       INTEGER NOT NULL,
    -- Temporary content: NULL once picked up or expired; the row and its state stay.
    body             TEXT,
    body_deleted_at  INTEGER,
    body_deleted_reason TEXT CHECK (body_deleted_reason IN ('picked_up', 'expired')),
    UNIQUE (from_session, kind, idempotency_key),
    CHECK ((kind = 'reply') = (in_reply_to IS NOT NULL))
) STRICT;

-- One final reply per task in v1.
CREATE UNIQUE INDEX one_reply_per_task ON messages (in_reply_to) WHERE kind = 'reply';
CREATE INDEX pending_by_destination ON messages (to_session, seq) WHERE delivery_state = 'pending';
CREATE INDEX by_expiry ON messages (expires_at) WHERE body IS NOT NULL OR delivery_state IN ('pending', 'claimed');

-- Only the reference, hash, size and type live here; bytes are in <data_dir>/attachments/<sha256>.
CREATE TABLE attachments (
    id         INTEGER PRIMARY KEY,
    message_id TEXT NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    sha256     TEXT NOT NULL,
    size       INTEGER NOT NULL,
    media_type TEXT NOT NULL
) STRICT;
CREATE INDEX attachments_by_message ON attachments (message_id);
CREATE INDEX attachments_by_hash ON attachments (sha256);

-- Metadata only: never message content, tokens or request bodies.
CREATE TABLE audit_events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    at         INTEGER NOT NULL,
    operation  TEXT NOT NULL,
    principal  TEXT,
    message_id TEXT,
    target     TEXT,
    result     TEXT NOT NULL
) STRICT;
