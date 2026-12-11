-- Retention bookkeeping, and the partial indexes the sweeps and `claim_next` need
-- (EXPLAIN QUERY PLAN showed `SCAN messages` on every operation without them).

-- When a session was explicitly closed; NULL while open or after a takeover.
ALTER TABLE sessions ADD COLUMN closed_at INTEGER;
-- When the message reached a terminal state (or its body expired); drives metadata retention.
ALTER TABLE messages ADD COLUMN settled_at INTEGER;
UPDATE messages SET settled_at = COALESCE(body_deleted_at, accepted_at)
 WHERE delivery_state IN ('delivered', 'expired', 'rejected');

CREATE INDEX claims_by_expiry ON messages (claim_expires_at) WHERE delivery_state = 'claimed';
CREATE INDEX dispatches_by_expiry ON messages (claim_expires_at) WHERE delivery_state = 'dispatching';
CREATE INDEX busy_by_destination ON messages (to_session) WHERE delivery_state IN ('claimed', 'dispatching');
CREATE INDEX messages_by_settled ON messages (settled_at) WHERE settled_at IS NOT NULL;
CREATE INDEX messages_by_destination ON messages (to_session);
CREATE INDEX sessions_by_closed ON sessions (closed_at) WHERE closed_at IS NOT NULL;
CREATE INDEX audit_by_time ON audit_events (at);
-- Foreign-key checks when a replied-to task is deleted cannot use the partial
-- `one_reply_per_task`; without a plain index each purge would scan `messages`.
CREATE INDEX messages_by_parent ON messages (in_reply_to);
