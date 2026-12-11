# Design plan: Agents Gateway

Status: proposal for review, 9 December 2026. It complements [project.md](project.md); it does not describe software that is already implemented. The hypotheses that depend on each harness will be validated before the adapter architecture is fixed.

## Intended result

From a Codex, Claude Code or Oh My Pi session, locate a session by machine, harness and name; send it a task; make it start working automatically; and retrieve its reply. Communication in both directions between the three harnesses must be possible. If the session is busy, the task is delivered during the work when that is allowed; otherwise it is proposed to wait for the next available moment. Each session keeps its permissions.

First, one user and several machines, with the option of installing the server on an own machine or on a VPS. ChatGPT and Gemini are later stages. The gateway is Rust and uses established libraries; the integration with a harness may require a component in its native language or interface if that preserves the usual experience.

## 1. Check feasibility before building

The priority is to demonstrate the most uncertain capability: sending an instruction to **an already open interactive session**, idle or working, and observing its reply in that same session. A resumed process or a parallel session does not demonstrate this requirement.

For each priority harness:

1. Record version, operating system, run mode, stable identifier, name, directory, and the documented extension, event and control mechanisms.
2. Test registration at start-up, discovery and disappearance after closing; record whether registration can be done with an already open session.
3. Send an instruction while it waits; confirm that it runs in the right process and context and that the user sees it.
4. Repeat during an active turn; determine whether it is inserted, deferred or rejected, and how it affects the current task.
5. Capture the correct reply and correlate it with the task without confusing it with user interventions or other tasks.
6. Repeat with pending approvals, disconnection and restart; check permissions and the usual experience.
7. If that is not possible, test an adapter that starts or manages the session and check with the user that the experience is acceptable. If that is not viable either, mark the capability as blocked and report it; do not simulate it with a mailbox.

### New local evidence (2026-12-09)

- `python3 probes/codex/session_probe.py`: on Codex 0.173.0, creation, listing and download of an isolated thread; experimental queue query and rejection of `steer` when idle. It does not prove the TUI, Desktop or a real turn.
- `cargo test --manifest-path probes/claude/Cargo.toml`: `rmcp` 3.13.0 transmits the Channels capability and notification to a simulated client on MCP 2025-11-25; it does not prove the TUI or a real Claude account.
- `python3 probes/omp/probe_extension.py`, `python3 probes/omp/probe_mcp.py` and `python3 probes/omp/probe_wake.py`: on an isolated OMP 19.4.5, the extension receives a synthetic MCP notification and triggers `turn_start`; the turn ends with the expected error without credentials. It does not prove the TUI, a useful reply or remote HTTP.

This evidence does not complete any route between two harnesses.

### Additional real evidence

The real-model tests of the first probing phase verified a real isolated Codex turn; Claude Code 2.1.341 received an event through Channels and returned an exact reply correlated by tool in a prepared TUI; OMP 19.4.5 received an MCP notification and started an RPC turn that produced a real reply. In addition, a later test verified the real route Codex → local MCP → Claude → local MCP → Codex through a temporary SQLite. It does not prove the other directions, previously open unprepared sessions, the busy case, recovery, HTTP or OAuth.

The `CLAUDE_CODE_SESSION_ID` of the MCP process is not proof of continuity: the documentation says it can be kept after `/clear` when the session changes. Invalidate and revalidate the binding on context changes; investigate hooks and protected IPC without assuming that a non-blocking signal is atomic. See [variables](https://code.claude.com/docs/en/env-vars) and [hooks](https://code.claude.com/docs/en/hooks).

### Routes worth testing

These are documented capabilities. **No row yet proves an end-to-end test.** Distinguish an open unprepared session, an open one with the integration enabled and one started by the adapter. Record CLI, TUI and desktop application separately.

| Client | First test | Limit and alternative |
| --- | --- | --- |
| Codex | In an open session, test [`codex queue`](https://developers.openai.com/codex/cli/reference) with the exact UUID and synthetic text. Look for the thread in `thread/loaded/list` of the same [app-server](https://developers.openai.com/codex/app-server) and observe the start and end of the turn. | The queue accepts text and the command can exit successfully even if the resume with `--resume` fails. Omit that option in the open-session test. If the interface does not share a server, test the TUI with `codex --remote unix://` and the adapter on the same protected socket. Verify who handles the approvals. Do not extrapolate the result to Desktop: a separate app-server may not be the owner and may get an active-writer error. |
| Claude Code | Test [Channels](https://code.claude.com/docs/en/channels) in the TUI with a local stdio MCP server started by Claude. The bridge receives from the gateway, emits `notifications/claude/channel` and offers a reply tool bound to the task. | According to the [Channels reference](https://code.claude.com/docs/en/channels-reference), in the research phase a custom channel requires development enabling and interactive confirmation at start-up. Check authentication, organization policy and the list of supported channels. Do not count on adding it at runtime or on distributing that exception as the usual configuration. Claude MCP v2 does not register channels that negotiate 2026-07-28: test revision 2025-11-25 only in the local bridge. Events while busy are grouped into the next turn; stdio provides no processing ACK. A cloud or SDK session is evaluated separately. |
| Oh My Pi | Use an [extension](https://github.com/can1357/oh-my-pi/blob/main/docs/extensions.md) in the TUI. Test a visible `pi.sendMessage` with `triggerTurn: true` when idle, `deliverAs: "steer"` during a turn and `"followUp"` to wait for the next one. Keep agent attribution. | Verify `session_start`, `session_switch`, context reset and reply events. A `message_end` notification may precede another tool call. The MCP host can share processes and fan out between sessions: the notice must exclude sensitive text and require an authenticated claim bound to the recipient. Do not automatically forward the last output. [RPC over stdio](https://github.com/can1357/oh-my-pi/blob/main/docs/rpc.md) is an alternative for managed sessions. |

In Codex, test `turn/start` without overriding configuration and `turn/steer` with `expectedTurnId` on an accessible thread. If the turn changes, observe the state again before deciding. The second method adds input to the existing turn and does not produce a new `turn/started`. Record `threadId`, `turnId` and the state of `turn/completed` only in the adapter. Use a single send route per attempt. Avoid real text in process arguments, shell history and diagnostics.

For each test, open two sessions with the same alias and a different ephemeral datum in each context. Send by ID a request that requires the chosen session's datum without including it in the request. Check the identity of the process or engine, the thread, appearance in the interface, absence of activity in the other session, permissions, manual interruption and reply at the origin. Repeat with a harmless action that requires confirmation and deny it. If the user stops a turn, the bridge must not reactivate it on its own. An interface that only shows the acknowledgement of the reply tool is documented as such.

Deliverable per test — version and system, surface and start mode, prior preparation, method, opaque test ID, input and start signals, mode when busy, reply method, result and limitations. Classify as **verified**, **blocked** or **untested**. Keep synthetic evidence without transcripts or secrets.

## 2. Components and limits

```text
  Session A                                 Session B
      | MCP or local extension                  | MCP or local extension
  bridge A ---- outgoing requests --------> gateway <---- bridge B
                                              |
  remote MCP client ---- HTTPS /mcp ----------+
                                              |
                          authorization, registry and mailboxes
                                              |
                                SQLite and separate audit log
```

- **Central server in Rust.** It exposes MCP Streamable HTTP for tools and a private adapter API over HTTPS. Both routes share authorization, storage and transition rules. It does not require the models' credentials.
- **Local bridge.** It binds each call to its session, renews presence, asks for work, delivers it and reports evidence. It can be one process per session or a local service with channels isolated per session. Claude Channels requires the local stdio end. An OMP extension can delegate transport to the Rust binary through protected IPC. No client machine needs to open ports to the Internet.
- **Reception.** An outgoing request with a bounded wait per session returns a claim or expires without work. Query the durable queue on entry and after each notice or timeout. Register the interest before the last query to avoid losing a notice between querying and waiting. Cancel on close, reconnect with bounded, randomized exponential backoff, use a deadline shorter than the proxy's and keep the heartbeats independent. Do not hold SQLite transactions during the wait or during execution.
- **Deployment.** One instance with local disk and SQLite for several client machines. Listen on loopback by default. For remote access, authenticated HTTPS even on a private network, with explicit interfaces and proxy. On a VPS, limit the public routes and keep administration outside them.

### Proposed persistence and recovery

Use [WAL](https://sqlite.org/wal.html) on local disk, `synchronous=FULL` and foreign keys active on every connection. Verify at runtime the SQLite version, including the one linked by Rust, with the fix for the WAL reset bug (3.51.3 or later, or a patched branch). Limit the wait for a writer, watch growth and checkpoints, and fail without confirming on a full disk or commit error. Use the [online backup API](https://www.sqlite.org/backup.html) for consistent copies. When restoring an old copy, freeze dispatch, invalidate leases and revoked credentials, purge what has expired and reconcile the pending ones with the adapters. The copy may predate a real send.

| Record | Required constraint or index |
| --- | --- |
| Sessions and presence | Opaque ID, installation, external link, generation and expiry. Only one valid owner. |
| Tasks and replies | ID, origin, target, type, reference to the task, sequence per target, states and expiry. Indexes for pending per target and for cleanup by date. One final reply per task in v1. |
| Temporary content | Text separate from the state, with collection date and expiry. Cleanup can delete the text without losing the state. |
| Attempts | ID, task, generation, expiry, token verifier and phase. A single open attempt per task. |
| Idempotency | Unique key per authenticated origin and operation, reference to the result and protected fingerprint of the normalized target and request. Exclude audit fingerprints. |

Write the state changes and the minimal audit event in the same transaction through a separate table. If events are exported, use their ID to deduplicate them. First test whether a maintained library allows these transactions and constraints. Avoid a second queue with independent confirmations.

The [MCP revision 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http) removes protocol sessions and confines the SSE stream to a single request. Check the version of each request and the consistency of headers and body through the SDK. Test the [revision 2025-11-25](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) separately when a client needs it. In both, the identity and persistence of the product session correspond to the gateway's registry. Closing the MCP connection does not cancel a confirmed task.

## 3. Identity, presence and selection

Proposed model: `principal → installation → harness → session`. Each entity has an ID generated by the gateway. An authorized adapter binds its installation and the sessions it controls; machine name, harness and visible name are declared, editable metadata, not proof of identity. Additionally store an external identifier when the harness offers one, without confusing it with the gateway ID.

Credentials are bound to the principal and to the scope of installation or session; never authorize an operation just because the client supplies an ID. A registration has a renewable lease and shows the last known contact. The absence of heartbeats implies unknown or offline presence depending on evidence, not proof that the session is closed. Reconnecting and updating records must be idempotent; an old process must not be able to displace the new one by accident. Proposal: exclusive ownership through a lease and a monotonic generation; operations require the current generation. When the harness does not check it, document the window in which two adapters could act at the same time.

`list_sessions` paginates and filters by machine, harness, name, state and capabilities. Resolve a target by ID; if a search by name returns several candidates, ask for a choice without silently selecting one.

### Binding the call to its origin

An OAuth credential shared by several windows identifies the user. To attribute a call to a session, the bridge exchanges its installation credential for a short credential bound to that session and generation. The bridge supplies it outside the arguments visible to the model. If the remote client only vouches for the user, offer it a principal mailbox and show its origin as such. Do not allow it to choose someone else's session as the sender or to compete with an adapter for its queue.

Separate presence (`online`, `unknown`, `offline`), activity (`idle`, `busy`, `awaiting_approval`, `paused`, `unknown`) and capabilities (`wake_idle`, `steer_active`, `queue_next`, `observe_start`, `reply_explicit`, `reply_by_turn`). Publish the mode and version together with the verified capabilities. When the session changes, a branch is created or the context is cleared, suspend reception and validate the binding again. Never move the queue to another context because the alias, PID or directory match. An explicit close blocks dispatch until the session's continuity is verified.

## 4. Contract of a task

### What can be guaranteed

1. **Durable acceptance.** In one transaction, validate authorization and quota, reserve the idempotency key, write the content, the `pending` state and the event. Reply after the commit. Repeating the same request returns the original ID even if the HTTP response was lost. The same key with a different body or target produces a conflict. The sender must keep the key before the first send and reuse it after a lost connection.
2. **Offer to the adapter.** While the message remains valid and authorized, it can be offered several times until the adapter obtains permission to dispatch. If the target never returns, it can expire without a single offer.
3. **Delivery to the harness and execution.** The gateway and the harness do not share a transaction. After an uncertain dispatch, zero or one execution may have occurred, and even duplicates if a resend is forced. The design prioritizes avoiding repeated effects and makes the uncertainty visible.

### Protocol between gateway and adapter

| Delivery state | Event and allowed transition |
| --- | --- |
| `pending` | Atomically claim the first eligible one by target sequence. Move to `claimed` with attempt, token, generation and deadline. Cancelling or expiring before claiming is terminal. |
| `claimed` | Revalidate session, authorization, activity, deadline and holder. If availability is missing, release to `pending`. If the lease expires without starting dispatch, return to `pending` only if the message is still valid. |
| `dispatching` | The adapter must receive the acknowledgement of the durable change to this state **before** invoking the harness. Validate the local binding again and make a single invocation per attempt. On an unambiguous rejection without admission, return to the queue if transient or end as `rejected`. |
| `delivered` | There is evidence of admission by the harness. Sending bytes over stdio is not enough. Later proof of start or reply can also establish delivery. |
| `unknown` | The acknowledgement was lost, the deadline ran out after dispatch was authorized, or evidence is missing. Block automatic resends. Reconcile with an unambiguous receipt or event of the attempt. Only return to the queue if it is established that it was not admitted and the previous sender can no longer act. |

Condition each transition on the previous state, generation and attempt. Repeating an acknowledgement already applied returns the same result. An old attempt never modifies the new one. If the response to the dispatch start was lost, query the state without invoking the harness again. If the network is lost after executing, retry only the result report with its key. Without recoverable evidence, show the uncertainty and offer the user a new explicit request with a warning about possible repeated effects.

**Independent execution.** Start at `unobserved`. Mark `running` only with evidence, allow `awaiting_approval` and a return to `running`, and distinguish `succeeded`, `failed`, `cancelled` and `unknown`. The end can be observed directly without having observed the start. Cancellation before dispatch invalidates the lease atomically. Afterwards, only record a cancellation request when the client allows stopping that isolated work. Do not interrupt a shared turn or declare cancellation by timeout.

### Busy state and return

- Initial proposal of one active remote task per target, compatible with the user's local activity. If there is an active local turn and the integration supports insertion, deliver during that turn and record the mode. Without that capability, wait in the gateway for the next opportunity. A native queue already accepted is not fed again. With a pending approval, a pause or unknown activity, wait without changing policies.
- Prefer `reply_message` with a reference to the task. The server checks that the target session has that task open and derives the reverse direction. Alternatively, capture the final result only when the adapter proves an exclusive relationship between task and turn. If mixed with another request, require an explicit reply. Do not copy transcripts or attribute the last text by temporal proximity.
- The first final reply is stored together with the link to the task in one transaction. If there is also proof of the end, close the execution in that transaction. A reply may precede the end and a turn may end without a reply. Show both pieces of data separately. The reply has its own ID and mailbox, and can be queried from the origin even if the MCP connection has changed. By default, it does not trigger another turn. Work in the reverse direction is new tasks.

### Proposed expiry

Count seven 24-hour days from the commit of each text, with the server's UTC clock. Apply `now >= expires_at` when reading, claiming and authorizing dispatch, even if physical cleanup is delayed. A reply created on day six keeps its own seven days. The admission acknowledgement collects the task and an explicit acknowledgement from the origin collects the reply. Querying the state or losing an HTTP response is not equivalent to that acknowledgement.

Proposal pending validation — delete the body when collection is confirmed or on expiry, whichever comes first. Keep the minimal state while there is pending work or replies, and the deduplication keys at least for the original validity and the active work. Publish the safe retry limit. A task not dispatched becomes `expired`. If it could already have been dispatched, remove the text without cancelling or requeuing, keep the reference for a late result and show the last evidence. Copies, local history and native queues need their own retention policy.

## 5. Security and privacy

- OAuth/OIDC conforming to the protocol and to each client's real capabilities: protected resource discovery, 401 challenge, validation of issuer, audience, expiry and permissions, PKCE and tests of compatible client registration; evaluate an existing provider before building own infrastructure. For adapters and the CLI, evaluate separate, revocable, least-privilege credentials. Verify ChatGPT in its corresponding stage. Do not store the model providers' credentials in the gateway.
- TLS for remote access, validation of `Origin`, request limits, timeouts and headers; trust `X-Forwarded-*` only from configured proxies. Registration, listening, reading and sending operations require explicit authorization.
- An incoming message is an instruction from another agent and is presented with its provenance; it does not change permissions or bypass the harness's approvals. Limit who can send to which sessions. Deny unauthorized targets by default and check permissions when queuing as well as when dispatching and reading. Revoking an installation cuts its waits and future claims. External effects already started cannot be withdrawn. Limit size, pending items and rate per origin and target, and delegation depth when the chain is verifiable. Apply the quotas also to new requests without a reference to the previous task.
- Minimal audit: time, operation, principal, origin/target/message IDs and result; not content, request bodies, tokens or errors that reproduce them. Also verify HTTP logs, traces, metrics and proxy. Metadata has limited retention and access. The history and logs of each harness, extension, provider, proxy or backup may contain messages: the guarantee of an audit log without content only covers the components configured and verified for it.
- Temporary persistence without mandatory encryption is authorized in v1. Consider encryption at rest as an improvement, but do not promise secure physical deletion: WAL, backups and snapshots can retain data.

## 6. Proposed API

Proposal of v1 contracts. The server derives origin, holder, dates and authorized generation from the authenticated connection and its registration. The model does not receive credentials or lease tokens.

| MCP tool | Main arguments | Result |
| --- | --- | --- |
| `list_sessions` | Optional filters for machine, harness, alias, state, capability and cursor | Authorized candidates with ID, presence, activity, mode, capabilities and next cursor. |
| `send_message` | `to_session_id`, `text`, `idempotency_key` | `message_id`, `accepted_at`, `expires_at`, `delivery`, `execution` and the reason for waiting if applicable. |
| `message_status` | `message_id` | States, last evidence, reason, `reply_id` and reply text still available to the authorized origin. |
| `reply_message` | `in_reply_to`, `text`, `idempotency_key` | Reply ID and expiry. Only the task's recipient can reply. |
| `receive_messages`, `ack_message` | Cursor and limit for reading, ID for acknowledgement | Own replies and messages of manual mailboxes. Idempotent collection acknowledgement. It does not expose tasks reserved for adapters. |

**Adapter API.** Under `/v1`, propose `register`, `heartbeat`, `close`, `claim`, `renew`, `release`, `begin_dispatch` and `report`. Registration returns ID, generation and deadline. Claiming returns message, attempt, token and expiry. The attempt's mutations check those attributes. After admission, the execution events use the current binding, a reference to the attempt and a unique event ID. Reconciling an earlier generation requires validating continuity and evidence without restoring its permissions.

**Errors.** Return a stable code, a retry indication, a suggested wait if applicable and an opaque diagnostic ID. Distinguish `unavailable_or_forbidden` for objects that are not visible, `unsupported_capability`, `idempotency_conflict`, `stale_claim`, `expired`, `payload_too_large`, `quota_exceeded` and `storage_unavailable`. A registered target with verified activation but disconnected admits queuing. One without activation capability does not silently accept automatic tasks. Uncertainty after dispatch is a queryable state. Do not retry it as a transport error.

Sending does not block until a reply is obtained. Queries are bounded and do not hold claims of other messages. Version the schemas, reject unexpected control fields and test compatibility with each client.

## 7. Rust libraries and organization

Evaluate `rmcp` for MCP, `tokio` for concurrency, `axum`/`tower` for HTTP, `sqlx` or `rusqlite` for SQLite, `serde`/`schemars` for data and `tracing` for observability. For authorization use a provider and proven libraries; do not implement own OAuth or cryptography. Review versions, licenses, advisories and compatibility before pinning them. `cargo fmt`, `clippy`, tests, `cargo-audit` and `cargo-deny` in CI.

Exclude the `rmcp` versions from 3.0.0 up to but not including 3.6.0 because of [GHSA-4432-vg92-fqh6](https://github.com/modelcontextprotocol/rust-sdk/security/advisories/GHSA-4432-vg92-fqh6). Validate authentication and size before processing MCP. Test that a sequence of nonexistent tool names does not cause unbounded memory growth. Check the advisories again when pinning dependencies.

Separate modules by responsibility: domain and contracts, storage, authentication and authorization, MCP/HTTP, registry, dispatcher and adapters. Avoid a plugin architecture or a distributed database until there is a proven case that needs them.

## 8. Phases and acceptance gates

1. **Feasibility matrix.** Test the three harnesses according to §1 and document by which method each type of session is activated. Explicit block if the required experience cannot be satisfied.
2. **Contracts and storage.** Define schemas, transitions, idempotency, retention and limits; implement and test persistence with recovery, without a specific transport.
3. **Server and authentication.** MCP endpoint, registration and discovery, access control, minimal audit and local/VPS deployments. Real interoperability tests.
4. **Adapters.** Progressively integrate the three harnesses based on the matrix; tests between pairs, with idle and busy sessions, preserving permissions and the usage experience.
5. **Robustness and performance.** Restarts at each transition, duplicates, revocation, expiry, quota abuse, network failures and absence of content in logs. Reproducible benchmarks before fixing quantitative targets.
6. **ChatGPT and Gemini.** Research and verify authentication, registration and reception mode; document whether they can act autonomously and any client limitation.

Minimum acceptance: the routes between pairs of Codex, Claude Code and OMP start work in the selected session and produce a correlated reply; recovery after a crash, no impersonation, expiry, limits and absence of content in the audit log are verified. Cases that cannot demonstrate real activation are reported as pending, not as completed.

### Tests that decide acceptance

| Scenario | Evidence required |
| --- | --- |
| Codex → Claude Code, Codex → OMP, Claude Code → Codex, Claude Code → OMP, OMP → Codex and OMP → Claude Code | Run each direction idle and busy, including different machines. Check target, activation, recovered reply, permissions and delivery mode. A reply coming back does not prove the reverse direction as a new task. |
| The process dies before the commit, after the commit or when the send acknowledgement is lost | Zero false acceptances and a single ID when repeating with the same key. Two concurrent requests with that key and different content produce a conflict. |
| Two adapters claim at the same time, the network drops or the owner is replaced | A single valid claimant. Before dispatch the offer is recovered. After authorizing it, the uncertain state prevents repeating the action. A late acknowledgement does not overwrite a terminal state. |
| The user types, switches thread, denies an approval or stops the turn | No send to another context, hidden resumption, permission escalation or return of another task's text. |
| The origin disconnects, the final acknowledgement is lost or a late reply arrives | A single final reply, recoverable on reconnect. Test just before, at and after the expiry of each text with a controlled clock and cleanup stopped. |
| Access is revoked, the quota runs out or the disk fills | Other people's objects are not leaked and lost messages are not confirmed. Verify memory limits and recover the service after freeing resources. |
| Decoy text and token in valid and invalid requests, errors and retries | Search for both in the audit log, proxy, traces, metrics, adapter output and failure reports. Restore a test copy and verify that it does not revive deliveries or expired content. |

## 9. Pending decisions

Exact scope of "usual experience"; final behavior if the harness does not admit delivery during a turn; handling of sessions without an adapter or without a connection; deletion after collection and rules for work in progress on expiry; order between Gemini and ChatGPT; initial operating systems and deployment; identity provider, name and license. The waiting fallback and the start of expiry are proposals, not decisions attributed to the user.

## Starting sources

- [Official MCP SDK for Rust](https://github.com/modelcontextprotocol/rust-sdk)
- [MCP Streamable HTTP transport](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)
- [MCP in Claude Code](https://code.claude.com/docs/en/mcp)
- [Codex app-server: sessions and turns](https://developers.openai.com/codex/app-server)
- [Oh My Pi: extensions](https://github.com/can1357/oh-my-pi/blob/main/docs/extensions.md)
- [MCP authorization](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization)
- [Oh My Pi: RPC mode](https://github.com/can1357/oh-my-pi/blob/main/docs/rpc.md)
