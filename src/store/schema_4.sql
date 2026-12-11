-- The decline reason of a reply is its own content; `reason` stays delivery bookkeeping
-- (release, rejection, expiry) so a claim release can never overwrite it.
ALTER TABLE messages ADD COLUMN decline_reason TEXT;
UPDATE messages SET decline_reason = reason, reason = NULL
    WHERE kind = 'reply' AND reply_status = 'declined';
