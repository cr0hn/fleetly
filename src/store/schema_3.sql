-- Contract alignment (docs/api.md section 15): installations, session credentials,
-- attempt verifiers, staged attachments, quotas and attempt event dedupe.

CREATE TABLE installations (
    id         TEXT PRIMARY KEY,
    name       TEXT NOT NULL UNIQUE,
    -- SHA-256 hex of the token; the token itself is never stored.
    token_hash TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL,
    revoked_at INTEGER
) STRICT;

-- Sessions written before installations existed keep a NULL installation and cannot
-- be reached by any token.
ALTER TABLE sessions ADD COLUMN installation_id TEXT REFERENCES installations (id);
ALTER TABLE sessions ADD COLUMN external_id TEXT;
-- Comma-separated capability labels.
ALTER TABLE sessions ADD COLUMN capabilities TEXT NOT NULL DEFAULT '';
ALTER TABLE sessions ADD COLUMN activity TEXT NOT NULL DEFAULT 'unknown'
    CHECK (activity IN ('idle', 'busy', 'awaiting_approval', 'paused', 'unknown'));
ALTER TABLE sessions ADD COLUMN mode TEXT NOT NULL DEFAULT 'accept'
    CHECK (mode IN ('accept', 'mailbox_only', 'closed'));
ALTER TABLE sessions ADD COLUMN last_seen_at INTEGER;
UPDATE sessions SET mode = 'mailbox_only' WHERE manual_mailbox = 1;
ALTER TABLE sessions DROP COLUMN manual_mailbox;
CREATE UNIQUE INDEX sessions_by_external ON sessions (installation_id, harness, external_id);
CREATE INDEX sessions_by_lease ON sessions (lease_expires_at) WHERE closed_at IS NULL;

-- One row per token ever issued for a session; the generation decides whether it is current.
CREATE TABLE session_tokens (
    token_hash TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    generation INTEGER NOT NULL
) STRICT;
CREATE INDEX session_tokens_by_session ON session_tokens (session_id);

ALTER TABLE messages ADD COLUMN parent_id TEXT;
ALTER TABLE messages ADD COLUMN attempt_id TEXT;
-- SHA-256 hex of the attempt verifier.
ALTER TABLE messages ADD COLUMN verifier_hash TEXT;
ALTER TABLE messages ADD COLUMN turn TEXT CHECK (turn IN ('exclusive', 'shared'));
ALTER TABLE messages ADD COLUMN captured INTEGER NOT NULL DEFAULT 0 CHECK (captured IN (0, 1));
ALTER TABLE messages ADD COLUMN transient_rejections INTEGER NOT NULL DEFAULT 0;
-- Replies only; `reason` carries the decline reason.
ALTER TABLE messages ADD COLUMN reply_status TEXT CHECK (reply_status IN ('answered', 'declined'));
CREATE UNIQUE INDEX messages_by_attempt ON messages (attempt_id) WHERE attempt_id IS NOT NULL;
CREATE INDEX tasks_by_sender ON messages (from_session, accepted_at) WHERE kind = 'task';
CREATE INDEX tasks_by_pair ON messages (from_session, to_session, accepted_at) WHERE kind = 'task';

CREATE TABLE attempt_events (
    attempt_id TEXT NOT NULL,
    event_id   TEXT NOT NULL,
    message_id TEXT NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    -- The original response, replayed with `repeated`.
    response   TEXT NOT NULL,
    PRIMARY KEY (attempt_id, event_id)
) STRICT;
CREATE INDEX attempt_events_by_message ON attempt_events (message_id);

-- Attachments are uploaded first (staged, owned by the uploader) and referenced later.
CREATE TABLE attachments_new (
    id                TEXT PRIMARY KEY,
    message_id        TEXT REFERENCES messages (id) ON DELETE CASCADE,
    uploaded_by       TEXT REFERENCES sessions (id) ON DELETE CASCADE,
    name              TEXT NOT NULL,
    position          INTEGER NOT NULL DEFAULT 0,
    sha256            TEXT NOT NULL,
    size              INTEGER NOT NULL,
    media_type        TEXT NOT NULL,
    staged_expires_at INTEGER,
    -- Set when the bytes are no longer kept; downloads then answer `expired`.
    deleted_at        INTEGER
) STRICT;
INSERT INTO attachments_new (id, message_id, name, sha256, size, media_type)
    SELECT lower(hex(randomblob(16))), message_id, 'attachment', sha256, size, media_type
    FROM attachments ORDER BY id;
DROP TABLE attachments;
ALTER TABLE attachments_new RENAME TO attachments;
CREATE INDEX attachments_by_message ON attachments (message_id);
CREATE INDEX attachments_by_hash ON attachments (sha256);
CREATE INDEX attachments_staged ON attachments (staged_expires_at) WHERE message_id IS NULL;
CREATE INDEX attachments_live ON attachments (message_id) WHERE deleted_at IS NULL AND message_id IS NOT NULL;
CREATE INDEX attachments_by_uploader ON attachments (uploaded_by) WHERE message_id IS NULL;
