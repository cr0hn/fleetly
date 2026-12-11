# fleetly API contract

Contract version: **1.0.0-draft** (path prefix `/v1`). Status: draft for owner review, 2026-12-10.

This document is the single source of truth for the fleetly server, its bridges (`fleetly bridge claude`, `fleetly bridge codex`, the OMP extension) and the tools that agents see. Where the server, a bridge or a test fixture disagrees with this document, the code is wrong. Section 15 maps the agent-facing tool names of each bridge to this contract.

Items marked **Proposed** were not fixed by the owner's decisions and were chosen while writing this contract. They are kept minimal and are listed again in section 16 for review.

## 1. Model in one page

- One server, one owner. Every **installation token** belongs to that owner and can discover and send to every session.
- A **bridge** runs next to one harness session (Claude Code, Codex, OMP). It registers the session with its installation token and receives a **session token** bound to that session and its current **generation**. Every call the bridge makes on behalf of the session, including the tool calls of the agent, uses the session token. The server derives the sender from it.
- Only the bridge that owns a session (current generation) can claim, dispatch, report, reply or acknowledge for it.
- A **message** is a `task` (from one session to another) or a `reply` (the single final answer to a task, sent back to the task's sender).
- A message has a **delivery** state (did it reach the harness?) and, for tasks, an independent **execution** state (did the work run and finish?).
- Each claim of a message is an **attempt** with an opaque id and a secret **verifier**. Every attempt mutation must present both.
- The server never resends a message whose delivery is `unknown`.

## 2. Conventions

- Transport: HTTP/1.1 or HTTP/2. In v1 the server is reached over Tailscale or loopback. **Proposed:** bridges refuse a plain `http://` URL unless the host is loopback, in `100.64.0.0/10` (Tailscale) or ends in `.ts.net`; anything else must be `https://`.
- Every endpoint except attachment upload and download takes and returns `application/json` in UTF-8. All adapter and tool calls are `POST`. **Proposed:** keep the RPC style the bridges already use instead of REST resources.
- Unknown request fields are rejected with `invalid_request`. Unknown response fields must be ignored by clients.
- Timestamps are integers: Unix milliseconds, UTC, server clock. A deadline `t` has passed when `now >= t`.
- Identifiers (`session_id`, `message_id`, `attachment_id`, `attempt_id`) are opaque strings (UUIDv7 today). Clients must not parse them.
- An empty successful answer is `204 No Content`. Only `claim` uses it (no work).
- Every response carries a `request_id` header (`Fleetly-Request-Id`) for diagnostics. It contains no content.
- Message text, attachment bytes and tokens never appear in logs, audit events, error messages or process arguments, on the server or in bridges.

## 3. Authentication

### 3.1 Installation tokens

- One revocable token per machine or installation (owner decision). Format: `flt_` followed by 43 base64url characters (32 random bytes).
- The server stores only `SHA-256(token)` and a human name. **Proposed:** tokens are managed with `fleetly token create <name>` (prints the token once), `fleetly token list` and `fleetly token revoke <name>`, run on the server host against the data directory. There is no HTTP endpoint to mint tokens.
- Sent as `Authorization: Bearer flt_...`. Accepted only by `POST /v1/register`.
- Revoking an installation token invalidates every session token issued under it immediately; its sessions become `closed`.
- Bridges read the token from their config file or the `FLEETLY_TOKEN` environment variable. **Proposed:** bridges refuse a config file readable by group or others (mode wider than `0600`).
- **Bridge TLS.** A bridge verifies the gateway certificate with the operating system trust store (macOS keychain, Linux system store); `SSL_CERT_FILE` is not honoured on macOS. For a private CA or a self-signed gateway certificate, set `bridge.ca_file` in `config.toml` (or `FLEETLY_BRIDGE_CA_FILE`) to a PEM file with the CA certificate; it is trusted in addition to the system store. A certificate or connection failure is reported as client-side error `tls_error` (certificate or handshake failure) or `unavailable` ("cannot connect"), both with status 0 and retryable, and logged by the bridge; it is never reported as an unregistered session.

### 3.2 Session tokens

- Returned by `register`. Format: `fls_` followed by 43 base64url characters. Bound to one `(session_id, generation)`. Stored as `SHA-256(token)`.
- Sent as `Authorization: Bearer fls_...` on every other endpoint.
- Valid while its generation is current. After a newer `register` of the same session, `close`, or revocation of the installation token, it fails with `stale_generation`, with one exception: it still authenticates `POST /v1/report` for attempts claimed under that same generation (late evidence, section 7.4).
- Session tokens have no other expiry.

### 3.3 Keeping credentials out of the model

- The model never sees an installation token, a session token, a verifier, a generation or an attempt id. None of them is a tool argument (section 12).
- The bridge holds the session token in process memory only and injects it in the HTTP header when it forwards a tool call. It never writes it to disk, argv, logs or the harness transcript.
- The bridge also injects `parent_id` (section 9.5) and converts attachment paths into attachment ids. The model cannot set either.

## 4. Identity

### 4.1 Entities

| Entity | Identified by | Notes |
| --- | --- | --- |
| Owner | implicit | One per server. |
| Installation | installation token | A machine or service. Owns the sessions it registers. |
| Session | `session_id` (server-generated, stable) | One harness session. |
| Generation | integer, starts at 1 | Monotonic per session; bumped by every successful `register` of an existing session. |
| External id | `external_id` (harness-provided) | Claude `sessionId`, Codex thread id, OMP session id. A label, never proof of identity. |

### 4.2 Registration and rebinding

The registration key is `(installation, harness, external_id)`.

| Situation at `register` | Result |
| --- | --- |
| No session with that key | New `session_id`, generation 1. |
| Session exists, lease expired or session `closed` | Same `session_id`, generation + 1, new session token. Previous tokens stop working (except report-only, section 3.2). Open attempts of the previous generation are invalidated: `claimed` goes back to `pending`, `dispatching` becomes `unknown`. Pending messages stay with the session. |
| Session exists and its lease is live | `session_lease_held`, `retryable: true`, `retry_after_ms` = remaining lease. A new bridge never displaces one with a live lease (owner decision). |

This is how a harness restart keeps its identity: a resumed Claude session, a reattached Codex thread or a reopened OMP session reports the same `external_id` and gets the same `session_id` back, with its queue and its pending replies.

A new `external_id` (Claude `/clear`, OMP `/new`, a new Codex thread) is a new session. The bridge closes the old one. Messages are never moved between sessions because alias, PID or directory match.

### 4.3 Alias

The alias is the harness session name. Without a name the bridge sends `<machine>/<harness>/<cwd basename>` until it has one (owner decision). The Codex bridge fixes the alias when it first reads the thread and never follows later titles or renames. Aliases are labels: several sessions may share one. A destination is a `session_id`; `send_message` also accepts the alias of an open session, whole or its last `/` segment (`codex-a` for `host/codex/codex-a`), when exactly one open session matches. An unknown name is treated as an unavailable session id, and several matches are an error that lists the candidates: use the `session_id` then.

### 4.4 Presence, activity, activation, capabilities

| Field | Values | Source |
| --- | --- | --- |
| `presence` | `online` (lease live), `unknown` (lease expired without `close`), `offline` (closed) | Server |
| `activity` | `idle`, `busy`, `awaiting_approval`, `paused`, `unknown` | Bridge, in `heartbeat` and `claim` |
| `activation` | `automatic` (session declared `wake_idle`), `manual` (it did not) | Server, from capabilities |
| `capabilities` | `wake_idle`, `steer_active`, `reply_by_turn` | Bridge, at `register` |

Capability meaning: `wake_idle` the bridge can start a turn in an idle session; `steer_active` it can insert a message into a running turn; `reply_by_turn` it can capture the final text of a turn it started. Unknown capability strings are ignored. `paused` means the user stopped a fleetly turn (Esc, Ctrl-C) and the bridge will not deliver until the user acts again.

## 5. Limits, quotas and defaults

All values are server configuration; these are the defaults.

| Limit | Default | Error | Source |
| --- | --- | --- | --- |
| Session lease | 30 s | | Owner decision |
| Heartbeat interval | 10 s | | Owner decision |
| Claim lease | 30 s, renewed by `heartbeat` | | **Proposed** (same as session lease) |
| Dispatch timeout (`dispatching` without report) | 120 s, then `unknown` | | **Proposed** (store default) |
| Claim long-poll `wait_ms` | 0 to 30 000, default 25 000 | `invalid_request` | **Proposed** |
| Message body lifetime | 7 days from acceptance | `expired` | Owner decision |
| Attachment lifetime | until execution ends, at most 7 days | `expired` | Owner decision |
| Metadata retention | 30 days after a message, session or audit event closes | | Owner decision |
| Delegation depth | 5 hops | `delegation_too_deep` | Owner decision |
| Tasks per hour from A to B | 20 | `quota_exceeded` | Owner decision |
| Tasks per hour per session | 100 (tasks sent by that session) | `quota_exceeded` | Owner decision; "sent by" is **Proposed** |
| Text per message | 256 KiB of UTF-8 | `payload_too_large` | **Proposed** |
| JSON request body | 1 MiB | `payload_too_large` | **Proposed** |
| Attachment size | 25 MB | `payload_too_large` | Owner decision |
| Attachments per message | 10 | `payload_too_large` | **Proposed** |
| Attachment total per message | 100 MB | `payload_too_large` | **Proposed** |
| Unreferenced upload lifetime | 1 hour | | **Proposed** |
| Transient rejections per message | 5, then `rejected` (`reason: "too_many_attempts"`) | | **Proposed** |
| `list_sessions` page | default 50, max 200 | `invalid_request` | **Proposed** |
| `receive_messages` page | default 10, max 50 | `invalid_request` | **Proposed** |

Quotas use a sliding one-hour window over accepted tasks. Replies and idempotent replays do not count. `quota_exceeded` carries `retry_after_ms`: the time until the oldest task in the window leaves it.

## 6. Error model

Every error response has this body:

```json
{
  "error": {
    "code": "quota_exceeded",
    "message": "20 tasks per hour to this session",
    "retryable": true,
    "retry_after_ms": 412000,
    "request_id": "0193b6f2-..."
  }
}
```

`code` is stable and is the only field clients branch on. `message` is for humans and never contains message text, tokens or headers. `retry_after_ms` is present only when useful. `retryable: true` means the same request may be sent again unchanged (with the same idempotency key) after `retry_after_ms` or a backoff.

| Code | HTTP | Retryable | Meaning | Client action |
| --- | --- | --- | --- | --- |
| `invalid_request` | 400 | no | Malformed JSON, missing field, unknown field, bad value. | Fix the request. |
| `unauthenticated` | 401 | no | Missing, malformed or revoked token. | Stop; operator must fix the token. |
| `unavailable_or_forbidden` | 404 | no | Object does not exist, was purged, or the caller may not see it. The two cases are not distinguished. | Do not retry. |
| `stale_generation` | 409 | no | The session token's generation is no longer current, or the session was closed. | Bridge registers again. |
| `stale_claim` | 409 | no | Attempt id or verifier is not the current attempt of the message (released, lease expired, re-claimed, invalidated). | Drop the attempt; never invoke the harness for it. |
| `session_lease_held` | 409 | yes | Another bridge holds a live lease on this session. | Retry `register` after `retry_after_ms`. |
| `invalid_state` | 409 | no | Transition not allowed from the current state (includes `captured` after a shared turn). | Read status; do not retry. |
| `already_replied` | 409 | no | The task already has its final reply. | Do not retry. |
| `idempotency_conflict` | 409 | no | Same idempotency key, different request. | Use a new key for a new request. |
| `expired` | 410 | no | The message or attachment passed its deadline. | Do not retry. |
| `payload_too_large` | 413 | no | A limit in section 5 was exceeded. | Shrink the request. |
| `unsupported_capability` | 422 | no | Target cannot do what was asked (`steer` to a session without `steer_active`; `claim` on a manual session). | Change the request. |
| `delegation_too_deep` | 422 | no | The new task would be hop 6 or deeper. | Do not delegate further. |
| `quota_exceeded` | 429 | yes | A quota in section 5 was hit. | Retry after `retry_after_ms`. |
| `internal_error` | 500 | yes | Unexpected server fault. | Retry with backoff. |
| `storage_unavailable` | 503 | yes | Database or disk unavailable. | Retry with backoff. |

Clients synthesize `unavailable` (retryable, HTTP status 0) for network failures and timeouts; the server never sends it. A client that receives an unknown code follows `retryable`.

Uncertainty after dispatch is a state (`unknown`), never an error. Clients must not turn it into a transport retry.

## 7. Adapter endpoints (bridges only)

All paths are under `/v1`. "Session token" means the caller's current-generation session token unless stated.

### 7.1 `POST /v1/register`

Auth: installation token.

Request:

```json
{
  "harness": "claude",
  "machine": "studio",
  "alias": "Pepe",
  "external_id": "6f1c...",
  "capabilities": ["wake_idle", "reply_by_turn"]
}
```

| Field | Type | Rules |
| --- | --- | --- |
| `harness` | string | `claude`, `codex`, `omp` or another lowercase label, 1 to 32 chars. |
| `machine` | string | 1 to 128 chars. |
| `alias` | string | 1 to 256 chars. |
| `external_id` | string | 1 to 256 chars. |
| `capabilities` | string[] | Section 4.4. |

Response `200`:

```json
{
  "session_id": "0193...",
  "generation": 3,
  "session_token": "fls_...",
  "activation": "automatic",
  "lease_expires_at": 1765360000000,
  "lease_ms": 30000,
  "heartbeat_ms": 10000
}
```

Idempotency: keyed by `(installation, harness, external_id)` as in section 4.2. Calling `register` again while holding a live lease returns `session_lease_held`; a bridge that already has a valid token keeps using it.

Effects: section 4.2. Errors: `invalid_request`, `unauthenticated`, `session_lease_held`, `storage_unavailable`.

### 7.2 `POST /v1/heartbeat`

Auth: session token. Send every `heartbeat_ms`.

Request: `{"alias": "Pepe", "activity": "idle"}` (both required).

Response `200`: `{"lease_expires_at": 1765360030000, "heartbeat_ms": 10000}`.

Effects: extends the session lease and the lease of every `claimed` attempt of the current generation to `now + lease`. Updates alias and activity. **Proposed:** heartbeat replaces the separate `renew` endpoint, so there is a single keep-alive call. No delivery transition.

Errors: `invalid_request`, `unauthenticated`, `stale_generation`.

### 7.3 `POST /v1/close`

Auth: session token. Request: `{}`. Response `204`.

Effects: session `presence` becomes `offline`; its lease ends now. `claimed` attempts go back to `pending`; `dispatching` attempts become `unknown`. Messages stay queued for the session until they expire; a later `register` with the same `external_id` reopens it (section 4.2). Repeating `close` with the same token returns `stale_generation`, which the bridge ignores.

Errors: `unauthenticated`, `stale_generation`.

### 7.4 Attempts

A successful `claim` creates an attempt:

- `attempt_id`: opaque string, unique per claim.
- `verifier`: `flv_` followed by 43 base64url characters, returned once, stored by the server as `SHA-256(verifier)`.
- The attempt belongs to the claiming generation.

Every attempt endpoint takes `attempt_id` and `verifier` in the body and fails with `stale_claim` if they do not match the message's current attempt. `release` and `begin_dispatch` also require the session token of the current generation and a live session lease. `report` accepts the session token of the attempt's own generation even after it was superseded, so that a late acknowledgement of the same attempt (for example after a server restart turned `dispatching` into `unknown`) can still record `delivered` (owner decision). A newer attempt is never modified by an older one.

### 7.5 `POST /v1/claim`

Auth: session token.

Request: `{"wait_ms": 25000, "activity": "idle"}`. `activity` is optional and, when present, updates the session like a heartbeat.

Eligibility, evaluated atomically, oldest first by acceptance sequence:

- The message is addressed to this session, `delivery = pending`, not expired.
- The session has `activation: automatic`. A manual session gets `unsupported_capability`.
- `mode: queue` messages (all replies are `queue`) are eligible only when `activity` is `idle` and no other message of this session is `claimed` or `dispatching`.
- `mode: steer` tasks are eligible when `activity` is `idle` or `busy`.
- Nothing is eligible while `activity` is `awaiting_approval`, `paused` or `unknown`.

The server holds the request up to `wait_ms` and answers `204` if nothing became eligible. At most one message per call.

Response `200`:

```json
{
  "message": {
    "id": "0193...",
    "kind": "task",
    "from_session_id": "0193...",
    "from_alias": "codex-main",
    "in_reply_to": null,
    "captured": false,
    "mode": "queue",
    "depth": 1,
    "text": "Review the diff in ...",
    "attachments": [
      {"id": "0193...", "name": "diff.patch", "media_type": "text/x-diff", "size": 1834, "sha256": "ab12..."}
    ],
    "accepted_at": 1765359000000,
    "expires_at": 1765963800000
  },
  "attempt": {
    "id": "0193...",
    "verifier": "flv_...",
    "expires_at": 1765360030000
  }
}
```

For `kind: "reply"`, `in_reply_to` is the task id, `captured` says whether it came from a captured turn, and `mode` is `queue`. Delivering a reply into the sender's session is how a reply wakes its sender (owner decision).

Effects: `pending -> claimed`. Errors: `invalid_request`, `unauthenticated`, `stale_generation`, `unsupported_capability`.

### 7.6 `POST /v1/release`

Auth: session token. Request: `{"attempt_id": "...", "verifier": "flv_...", "reason": "busy"}`. `reason` is a short machine label (max 64 chars), stored as metadata.

Response `200`: `{"delivery": "pending", "repeated": false}`.

Effects: `claimed -> pending`. Repeating it returns `repeated: true`. Errors: `stale_claim`, `stale_generation`, `invalid_state`.

### 7.7 `POST /v1/begin_dispatch`

Auth: session token. Request: `{"attempt_id": "...", "verifier": "flv_..."}`.

Response `200`: `{"delivery": "dispatching", "repeated": false, "dispatch_deadline": 1765360120000}`.

Effects: `claimed -> dispatching`. The bridge invokes the harness **only after** this returns `repeated: false`, and exactly once per attempt. If the response was lost, the bridge repeats the call; `repeated: true` means it must not invoke the harness again and must report what it knows instead. Rejected with `expired` if the message passed its deadline.

Errors: `stale_claim`, `stale_generation`, `invalid_state`, `expired`.

### 7.8 `POST /v1/report`

Auth: session token of the attempt's generation (section 7.4).

Common fields: `attempt_id`, `verifier`, `event_id` (string, 1 to 128 chars, unique per attempt), `kind`.

Idempotency: the server records `(attempt_id, event_id)`. Repeating a recorded event returns the original response with `repeated: true` and changes nothing, even if later events were applied. A bridge that lost the answer repeats the same `event_id`.

| `kind` | Extra fields | Effect | Allowed from |
| --- | --- | --- | --- |
| `delivered` | `turn`: `"exclusive"` or `"shared"` | `delivery -> delivered`. Body deleted. `turn` recorded. | `dispatching`, `unknown` |
| `rejected` | `transient`: bool, `reason`: string | `transient: true` -> `pending`; else `rejected`. | `dispatching` |
| `unknown` | none | `delivery -> unknown`. | `dispatching` |
| `execution` | `state`: `running`, `awaiting_approval`, `succeeded`, `failed`, `cancelled`, `unknown` | Execution transition (section 8.2). If delivery is `dispatching` or `unknown`, it also becomes `delivered` (evidence of admission). | delivery `dispatching`, `unknown`, `delivered` |
| `captured` | `text`: string, `state`: `succeeded` or `failed` | Creates the task's reply with `captured: true` and closes execution with `state`, in one transaction (section 9.2). | delivery `delivered` with `turn: exclusive` |

`turn` is `exclusive` when the bridge started a new turn for this message alone (wake from idle, including a `steer` message delivered to an idle session). It is `shared` when the message was inserted into a turn that was already running.

Execution reports apply to tasks only; for a reply only `delivered`, `rejected` and `unknown` are valid.

Response `200`: `{"delivery": "delivered", "execution": "running", "repeated": false}` (`execution` is `null` for replies). For `captured` the response also has `reply_id`.

Errors: `invalid_request`, `stale_claim`, `stale_generation`, `invalid_state`, `already_replied`, `payload_too_large`.

### 7.9 What counts as delivery evidence

`delivered` needs evidence that the harness admitted the message. Writing bytes to a pipe or socket is not enough. Per bridge:

| Bridge | Evidence for `delivered` | Otherwise |
| --- | --- | --- |
| Claude Code (inbox socket) | Before writing: `sessions/<pid>.json` holds the registered `sessionId` (guards PID reuse). After writing: the session leaves `idle` within the evidence window (10 s, `FLEETLY_EVIDENCE_WAIT_MS`). `turn: exclusive`. A failed socket write is `unknown`, never retried. | `unknown` (owner decision). |
| Codex (app-server) | `turn/start` accepted: `exclusive`. `turn/steer` accepted for the active turn: `shared`. A message id already in the thread history counts as delivered, `shared` (never captured). | Unambiguous JSON-RPC refusal: `rejected`; lost answer: `unknown`. |
| OMP (extension) | The task message appears in the session transcript. `triggerTurn` from idle: `exclusive`; `deliverAs: "steer"` into a running turn: `shared`. | `unknown`. |

## 8. State machines

### 8.1 Delivery

States: `pending`, `claimed`, `dispatching`, `delivered`, `unknown`, `expired`, `rejected`. Terminal: `delivered`, `expired`, `rejected`. `unknown` is not terminal but is never retried automatically (owner decision).

| From | To | Trigger | Who |
| --- | --- | --- | --- |
| (none) | `pending` | `send_message`, `reply_message`, `captured` report accepted | Sender bridge / recipient bridge |
| `pending` | `claimed` | `claim` | Recipient bridge |
| `pending` | `delivered` | `ack_message` (manual-session task, or any reply) | Recipient agent through its bridge |
| `pending` | `expired` | `now >= expires_at` | Server |
| `claimed` | `pending` | `release`; claim lease expired; `close`; newer `register` of the session | Bridge / server |
| `claimed` | `dispatching` | `begin_dispatch` | Bridge |
| `claimed` | `expired` | `now >= expires_at` | Server |
| `dispatching` | `delivered` | `report delivered`; `report execution`; `reply_message` for this task | Bridge |
| `dispatching` | `pending` | `report rejected` with `transient: true` (below the transient-rejection limit) | Bridge |
| `dispatching` | `rejected` | `report rejected` with `transient: false`; transient-rejection limit reached | Bridge / server |
| `dispatching` | `unknown` | `report unknown`; dispatch timeout; server restart; `close`; newer `register` | Bridge / server |
| `unknown` | `delivered` | Late `report delivered`, `report execution` or `reply_message` of the same task (same attempt for reports) | Bridge |

Every transition is a conditional update on the previous state, the attempt and its generation. Repeating an applied transition returns the same state with `repeated: true`. `ack_message` on a `delivered` message is a no-op.

### 8.2 Execution (tasks only)

States: `unobserved` (initial), `running`, `awaiting_approval`, `succeeded`, `failed`, `cancelled`, `unknown`. Terminal: `succeeded`, `failed`, `cancelled`.

| From | To | Evidence | Who |
| --- | --- | --- | --- |
| `unobserved` | `running` | Turn started for the task | Bridge (`report execution`) |
| `unobserved`, `running`, `awaiting_approval`, `unknown` | `succeeded` | Turn ended normally | Bridge (`report execution` or `captured`) |
| `unobserved`, `running`, `awaiting_approval`, `unknown` | `failed` | Turn ended with an error | Bridge |
| `unobserved`, `running`, `awaiting_approval`, `unknown` | `cancelled` | The user stopped the turn (Esc, Ctrl-C) | Bridge |
| `unobserved`, `running` | `awaiting_approval` | Harness waits for a user approval (the approval prompt may be the first evidence observed) | Bridge |
| `awaiting_approval` | `running` | Approval answered | Bridge |
| `unobserved`, `running`, `awaiting_approval` | `unknown` | Bridge lost track (session gone, turn outcome unreadable) | Bridge |

There is no `aborted` state: a user stop is `cancelled`. A turn that ends without `reply_message` and without capture is not a cancellation: the bridge reports `succeeded`, `failed` or `unknown` from what it observed. Nothing moves back to `unobserved`. The end may be observed without the start. A timeout never produces `cancelled`. There is no sender-side cancel in v1.

`reply_message` does not change execution: a reply may come before the turn ends, and a turn may end without a reply. Both are shown separately.

## 9. Replies, capture and chains

### 9.1 Explicit reply (preferred)

The agent that received a task answers with the `reply_message` tool (section 12). The server accepts it only if the caller's session is the task's recipient and the task delivery is `dispatching`, `unknown` or `delivered`. Any generation of the recipient session may reply, so a reply survives a harness restart. One reply per task: a second one fails with `already_replied`.

### 9.2 Captured reply (fallback)

If a turn ends without `reply_message`, the bridge reports `captured` with the final assistant text of that turn. Rules:

- Allowed only when delivery was reported with `turn: exclusive` and the session declared `reply_by_turn`. A message steered into a running, shared turn is never captured (`invalid_state`); the bridge reports only `execution`.
- The reply carries `captured: true` everywhere it is shown, so the sender knows it is the turn's last text and not a deliberate answer.
- If the text exceeds the text limit, the bridge truncates it at a UTF-8 boundary before reporting.
- If a reply already exists, `captured` fails with `already_replied` and the bridge reports `execution` instead.

Without `reply_message`, a Claude turn is closed by reading the session transcript from the offset taken before the write: a `user` transcript entry whose text starts with `[Request interrupted by user` (Esc, Ctrl-C; the same words inside task text do not count) means `execution cancelled` and the bridge pauses (`activity: paused`) until the user acts again; delivery itself is only reported as `delivered` when the transcript contains the fleetly header with this message id; a readable transcript without the marker means `succeeded`; an unreadable one means `unknown`. The marker is polled for about 1.5 s after the session goes idle because it can land late. Codex reports `cancelled` from an interrupted turn status; OMP from `stopReason: aborted`. The bridge never relaunches a cancelled task.

### 9.3 Reply delivery wakes the sender

A reply is a message to the task's sender session. If that session has `activation: automatic`, its bridge claims and delivers the reply like a task (`queue` mode), which starts a turn in the sender (owner decision). If it is `manual`, the agent reads it with `receive_messages`. Either path removes the body: delivery evidence or `ack_message`.

### 9.4 Status visibility

`message_status` is visible to the task's sender session and recipient session only. The reply text is visible to the sender until it is picked up or expires.

### 9.5 Delegation chains

- Every task has `depth`. A task sent with no parent is hop 1. A task with a parent has `depth = parent.depth + 1`. Depth 6 fails with `delegation_too_deep` (owner decision: at most 5 chained sends).
- The parent is set by the bridge, never by the model (owner decision). When the agent calls `send_message`, the bridge adds `parent_id` = the fleetly message (task or reply) it most recently delivered to this session whose turn is still open, or omits it when the turn was started by the user. **Proposed:** a reply can be a parent, so a send triggered by a reply counts as one more hop; two agents bouncing work between them hit the limit after five sends.
- The server accepts `parent_id` only if that message was addressed to the sender session; otherwise `unavailable_or_forbidden`.
- Quotas (section 5) apply in addition to depth.

## 10. Attachments

### 10.1 Upload

`POST /v1/attachments?name=<url-encoded file name>`

Auth: session token. Body: the raw bytes. Headers: `Content-Type` (media type, default `application/octet-stream`), `Content-Length` (required).

Response `201`:

```json
{"attachment_id": "0193...", "name": "diff.patch", "media_type": "text/x-diff", "size": 1834, "sha256": "ab12...", "expires_at": 1765362600000}
```

The upload is staged and owned by the uploading session. It must be referenced by a `send_message` or `reply_message` of the same session before `expires_at` (1 hour, **Proposed**) or it is deleted. Bytes live in `<data_dir>/attachments/<sha256>`; the database keeps only reference, hash, size, media type and name (owner decision).

Errors: `invalid_request` (no `Content-Length`, empty name), `payload_too_large`, `stale_generation`, `storage_unavailable`.

### 10.2 Download

`GET /v1/attachments/{attachment_id}`

Auth: current session token of the recipient session of a message that references the attachment. Response `200` with the raw bytes, `Content-Type`, `Content-Length`. The bridge verifies `sha256` from the claim before using the file.

Errors: `unavailable_or_forbidden`, `expired`, `stale_generation`.

The bridge downloads after `claim` and before `begin_dispatch`, stores the files in a private temporary directory and passes their local paths to the harness. It deletes its local copies when it reports a terminal execution state or the attachment expires. **Proposed** for the bridge side.

### 10.3 Deletion

- Task attachments are deleted when execution reaches a terminal state, or 7 days after acceptance, whichever comes first (owner decision). They are not deleted at `delivered`.
- Reply attachments and manual-session task attachments are deleted at pickup (`delivered` evidence or `ack_message`) or at 7 days. **Proposed:** there is no execution for these, so pickup ends them.
- Deleted attachments return `expired` on download.

## 11. Retention

- Text body: deleted at pickup (`delivered` or `ack_message`) or at `expires_at` (7 days), whichever first (owner decision). The state stays.
- Attachments: section 10.3.
- Metadata: a message closes when its delivery is `expired` or `rejected`, when its execution is terminal, when it is a reply that was picked up, or at `expires_at`. Message rows (including idempotency keys), closed sessions and audit events are purged 30 days after they close (owner decision). A session closes at `close` or when its lease expired more than 30 days ago with no open messages.
- Reading status never counts as pickup.
- SQLite runs with `secure_delete=ON` (owner decision).

## 12. Agent tool surface (MCP)

In v1 these tools are exposed to agents by their bridge (Claude and Codex: the bridge's stdio MCP server; OMP: tools registered by the extension). The bridge forwards each call to `POST /v1/tools/<name>` with the session token and returns the JSON response as the tool result. **Proposed:** a server-hosted MCP endpoint waits for the ChatGPT phase, since v1 senders are agents behind bridges only.

Model-visible arguments are exactly the schemas below. Hidden fields the bridge adds on the HTTP call are listed per tool. Errors are returned to the model as the error body of section 6.

### 12.1 `list_sessions`

Discover sessions. Every token sees every session of the owner. Closed sessions are excluded unless `presence: "offline"` is requested.

```json
{
  "type": "object",
  "additionalProperties": false,
  "properties": {
    "machine": {"type": "string"},
    "harness": {"type": "string"},
    "alias": {"type": "string", "description": "Case-insensitive substring of the alias."},
    "presence": {"type": "string", "enum": ["online", "unknown", "offline"]},
    "capability": {"type": "string", "enum": ["wake_idle", "steer_active", "reply_by_turn"]},
    "cursor": {"type": "string"},
    "limit": {"type": "integer", "minimum": 1, "maximum": 200, "default": 50}
  }
}
```

Result:

```json
{
  "sessions": [
    {
      "session_id": "0193...",
      "alias": "Pepe",
      "harness": "claude",
      "machine": "studio",
      "presence": "online",
      "activity": "idle",
      "activation": "automatic",
      "mode": "accept",
      "capabilities": ["wake_idle", "reply_by_turn"],
      "last_seen_at": 1765360000000,
      "is_self": false
    }
  ],
  "next_cursor": null
}
```

`mode` is the owner-chosen session mode (`accept`, `mailbox_only` or `closed`, section 12.7). An alias filter matching several sessions returns all of them; the agent chooses by `session_id`. The server never picks one.

### 12.2 `send_message`

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["to_session_id", "text"],
  "properties": {
    "to_session_id": {"type": "string"},
    "text": {"type": "string", "minLength": 1},
    "mode": {"type": "string", "enum": ["queue", "steer"], "default": "queue",
             "description": "If the target is busy: queue waits for it to be idle, steer inserts into the running turn."},
    "idempotency_key": {"type": "string", "minLength": 1, "maxLength": 128,
                        "description": "Reuse the same key to retry safely after a lost answer."},
    "attachments": {"type": "array", "maxItems": 10,
                    "items": {"type": "object", "additionalProperties": false, "required": ["path"],
                              "properties": {"path": {"type": "string", "description": "Local file path."}}}}
  }
}
```

Hidden fields on `POST /v1/tools/send_message`: `parent_id` (string or null), `attachment_ids` (string[], replacing `attachments` after upload), `idempotency_key` (the bridge generates a UUIDv7 when the model omits it and reuses it for its own transport retries).

Server rules: the sender is the session of the token. Validation, quota and idempotency reservation, body, attachments references and the `pending` state are written in one transaction before answering. Same `(sender session, idempotency_key)` with the same request returns the original result with `duplicate: true`; with a different target, mode, parent, text or attachments it fails with `idempotency_conflict`. `steer` to a target without `steer_active` fails with `unsupported_capability`. A target with `activation: manual` accepts the task as a mailbox item and the result says so; it is never presented as automatic execution (owner decision). An offline target with automatic activation accepts the task and it waits, also when its session is `closed` (explicit `close` or idle close): a closed session can rebind and keeps its queue (section 4.2), and the result and `message_status` show `wait_reason: target_offline`. A target that can never return (its installation was revoked, or it was purged) fails with `unavailable_or_forbidden`, like an unknown one.

Result:

```json
{
  "message_id": "0193...",
  "accepted_at": 1765359000000,
  "expires_at": 1765963800000,
  "delivery": "pending",
  "execution": "unobserved",
  "activation": "automatic",
  "wait_reason": "target_busy",
  "depth": 1,
  "duplicate": false
}
```

`wait_reason`: `null`, `target_offline` (presence not `online`), `target_busy` (activity not `idle` for a `queue` task), or `manual_pickup` (manual target). **Proposed.**

Errors: `invalid_request`, `unavailable_or_forbidden`, `unsupported_capability`, `idempotency_conflict`, `delegation_too_deep`, `quota_exceeded`, `payload_too_large`, `expired` (an attachment), `stale_generation`.

### 12.3 `message_status`

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["message_id"],
  "properties": {"message_id": {"type": "string"}}
}
```

Result:

```json
{
  "message_id": "0193...",
  "kind": "task",
  "from_session_id": "0193...",
  "to_session_id": "0193...",
  "mode": "queue",
  "depth": 1,
  "accepted_at": 1765359000000,
  "expires_at": 1765963800000,
  "delivery": "unknown",
  "execution": "unobserved",
  "activation": "automatic",
  "wait_reason": null,
  "reason": "dispatch_timeout",
  "reply": {
    "reply_id": "0193...",
    "captured": false,
    "text": "Done. Two issues ...",
    "attachments": [],
    "accepted_at": 1765359900000,
    "expires_at": 1765964700000,
    "picked_up": false
  }
}
```

`reply` is `null` until a reply exists. `reply.text` is `null` after pickup or expiry, and is returned only to the task's sender. `reason` is the last machine reason recorded (`release`/`rejected` reason, `dispatch_timeout`, `server_restart`, `session_closed`, `too_many_attempts`) or `null`. When `delivery` is `unknown`, the agent is told the work may or may not have run; resending is a new task with a new key and may repeat effects.

Errors: `unavailable_or_forbidden`, `stale_generation`.

### 12.4 `reply_message`

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["in_reply_to", "text"],
  "properties": {
    "in_reply_to": {"type": "string", "description": "The task id from the fleetly task header."},
    "text": {"type": "string", "minLength": 1, "description": "Required unless status is declined."},
    "status": {"type": "string", "enum": ["answered", "declined"], "default": "answered"},
    "reason": {"type": "string", "description": "Why the task is declined. Required with declined, refused with answered."},
    "idempotency_key": {"type": "string", "minLength": 1, "maxLength": 128},
    "attachments": {"type": "array", "maxItems": 10,
                    "items": {"type": "object", "additionalProperties": false, "required": ["path"],
                              "properties": {"path": {"type": "string"}}}}
  }
}
```

(`required` is `["in_reply_to"]` in the HTTP body; `text` or a declined `reason` is checked by the server.) `declined` is the recipient's explicit refusal: the reply is stored with `status: declined` and the `reason`, and the sender sees both in `message_status` and in the reply it receives. The model never sees `reply_message` under that name: it calls `fleetly_reply` (section 15), and the bridge generates the `idempotency_key` (the model does not choose it).

Hidden fields: `attachment_ids`, generated `idempotency_key`. Rules: section 9.1. A reply to a task in `dispatching` or `unknown` also moves it to `delivered`.

Result: `{"reply_id": "0193...", "accepted_at": 1765359900000, "expires_at": 1765964700000, "duplicate": false}`.

Errors: `invalid_request`, `unavailable_or_forbidden`, `invalid_state` (task still `pending`/`claimed`, or `rejected`), `expired`, `already_replied`, `idempotency_conflict`, `payload_too_large`, `stale_generation`.

Bridge-only extra tool (Claude): `outbox_status` takes no arguments and returns `{"sends": [{"idempotency_key", "to_session_id", "state", "attempts", "error", "message_id"}]}`, the sends kept locally while the gateway was unreachable. It never calls the gateway.

### 12.5 `receive_messages`

Read the caller's mailbox: replies addressed to its session, plus tasks if its activation is `manual`. Messages being claimed by the bridge (`claimed`, `dispatching`) are not listed, so this never competes with the bridge. Reading does not change state.

```json
{
  "type": "object",
  "additionalProperties": false,
  "properties": {"limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10}}
}
```

Result: `{"messages": [ {"id", "kind", "from_session_id", "from_alias", "in_reply_to", "captured", "depth", "text", "attachments", "accepted_at", "expires_at"} ]}`, oldest first, same field types as the `claim` message object. Attachments are fetched by the bridge (section 10.2) and shown to the agent as local paths.

Errors: `invalid_request`, `stale_generation`.

### 12.6 `ack_message`

Confirm pickup of a message returned by `receive_messages`. Deletes its body (and attachments, section 10.3). Says nothing about execution.

```json
{
  "type": "object",
  "additionalProperties": false,
  "required": ["message_id"],
  "properties": {"message_id": {"type": "string"}}
}
```

Result: `{"message_id": "0193...", "delivery": "delivered"}`. Idempotent: acknowledging a delivered message returns the same result.

Errors: `unavailable_or_forbidden` (not addressed to the caller, or a task of an automatic session), `expired`, `invalid_state` (currently `claimed` or `dispatching`), `stale_generation`.

### 12.7 `session_mode`

Choose what the caller's session accepts (owner decision: mode per session). `list_sessions` shows it as `mode`.

```json
{"type": "object", "additionalProperties": false, "required": ["mode"],
 "properties": {"mode": {"type": "string", "enum": ["accept", "mailbox_only", "closed"]}}}
```

`accept`: tasks wake the session (if it declared `wake_idle`). `mailbox_only`: tasks wait for `receive_messages` and the session is shown as manual. `closed`: new tasks to this session are refused. Result: `{"mode": "mailbox_only"}`. Errors: `invalid_request`, `stale_generation`.

## 13. Versioning

- The major version is in the path (`/v1`). This document carries a semantic version; the server reports it in the `Fleetly-Api-Version` response header. **Proposed.**
- Compatible within `/v1` (minor version): new endpoints, new optional request fields, new response fields, new error codes, new `reason` and `wait_reason` values, new capability strings. Clients ignore unknown response fields, treat unknown error codes by `retryable`, and the server ignores unknown capability strings.
- Breaking (new major, new path prefix): removing or renaming a field or endpoint, changing a type, adding a delivery or execution state, changing a transition, making an optional request field required, changing an error code's meaning.
- **Proposed:** the server serves the previous major version for at least one minor release after a new one ships. Until 1.0.0 is published with the first release, this draft may change without a version bump.

## 14. End-to-end example (Codex asks Claude to review)

1. Both bridges `register` and `heartbeat`. Codex agent calls `list_sessions(alias: "Pepe")`, gets one Claude session.
2. Codex agent calls `send_message(to_session_id, text, mode: "queue")`. Its bridge adds `parent_id: null` and a key; the server writes task T (`pending`, depth 1).
3. Claude bridge `claim`s T while idle, downloads attachments, `begin_dispatch`, checks `sessions/<pid>.json`, writes to the inbox socket, sees the session go busy, reports `delivered` (`exclusive`) and `execution running`.
4. Claude agent calls `reply_message(in_reply_to: T)`. The server stores reply R to the Codex session. When the turn ends the bridge reports `execution succeeded`; T's attachments are deleted.
5. Codex bridge `claim`s R when Codex is idle and starts a turn with it (`turn/start`), reports `delivered`. R's body is deleted. Sends made during that turn carry `parent_id: R` and depth 2.

## 15. Agent-facing tool names per bridge

All bridges name the answer tool `fleetly_reply` (a task header says `Reply with fleetly_reply`); it maps to `POST /v1/tools/reply_message`. The other tools keep the names of section 12, except in OMP (see the table).

| Bridge | Tools | Notes |
| --- | --- | --- |
| Claude | `fleetly_reply`, `send_message`, `list_sessions`, `message_status`, `receive_messages`, `ack_message`, `session_mode`, `outbox_status` | `fleetly_reply` takes `task_id` (sent as `in_reply_to`), `text`, `status`, `reason`, `attachments`. `session_mode` also returns the bridge `compatibility` check. |
| Codex | `fleetly_reply`, `send_message`, `list_sessions`, `message_status`, `receive_messages`, `ack_message`, `session_mode`, `fleetly_bind` | `fleetly_reply` takes `task_id`, `text`, `status`, `reason` (no attachments). `fleetly_bind` is an internal handshake, see below. |
| OMP | `fleetly_reply`, `fleetly_send_message`, `fleetly_list_sessions`, `fleetly_message_status`, `fleetly_receive_messages`, `fleetly_ack_message`, `fleetly_session_mode` | OMP does not namespace extension tools, so every OMP tool carries the `fleetly_` prefix (`fleetly setup` approves them by that name; a bare `send_message` would also approve another extension's). Each maps to the gateway tool of section 12 without the prefix. `fleetly_reply` takes `task_id` (sent as `in_reply_to`), `text`, `status`, `reason`. |

Codex thread identification. The app-server daemon starts one private stdio MCP process per thread, with no thread id in argv or environment, and adds `_meta.threadId` to every `tools/call`. The bridge finds its own thread by asking the daemon to call `fleetly_bind` with a private nonce on each loaded thread; only the process of the right thread receives the call, a wrong nonce is refused, and the first valid call binds the thread once. After that every tool call must carry that exact `_meta.threadId`: another thread is refused with `this bridge serves another Codex thread`, and a call without a thread id with `cannot tell which Codex thread is calling: refusing`. The credential of one thread is never used for a call that comes from another.

## 16. Proposed items for owner review

1. Token management via `fleetly token create|list|revoke` subcommands (3.1).
2. Bridges refuse `http://` outside loopback and Tailscale; config files must be `0600` (2, 3.1).
3. RPC-style `POST` endpoints, as the bridges already use (2).
4. `heartbeat` renews claims and replaces `renew` (7.2).
5. Claim lease 30 s, dispatch timeout 120 s, long poll up to 30 s (5).
6. Limits: 256 KiB text, 1 MiB JSON, 10 attachments and 100 MB per message, 1-hour staged uploads, 5 transient rejections, page sizes (5).
7. Per-session quota counts tasks sent by the session (5).
8. A reply can be a chain parent, so reply-triggered sends add a hop (9.5).
9. Reply and manual-mailbox attachments are deleted at pickup (10.3); bridge deletes local copies at execution end (10.2).
10. `wait_reason` values (12.2).
11. Agent tools are served by bridges; a server-hosted MCP endpoint waits for the ChatGPT phase (12).
12. `Fleetly-Api-Version` header and one-release overlap between major versions (13).
