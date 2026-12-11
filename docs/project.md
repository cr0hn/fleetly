# Agents Gateway: initial definition

Status: working draft, 9 December 2026. Updated with the user's decisions. This document defines the product. The [design plan](design-plan.md) develops the proposed contracts, limits and tests. The integrations are pending validation.

## Vision

A central server, written in Rust and reachable over the network, makes it possible to locate agent sessions in different harnesses, send them messages or tasks, and query their replies. It must work across machines and be able to connect to MCP clients such as Codex, Claude Code and ChatGPT, according to the real capabilities of each one.

Example: from Codex, ask the Claude Code session "Pepe" to review a piece of work; check its status and receive its reply. The gateway does not need access to the model providers' credentials to carry messages.

## Confirmed decisions

- Personal use from several machines and services.
- An open, waiting target session must start working automatically: this is a core requirement, not an optional improvement. If a harness does not allow it yet, the gateway must say so and must not present simple delivery to a mailbox as automatic execution.
- Initial priority: Codex, Claude Code and OMP (Oh My Pi). ChatGPT afterwards; Gemini is also within the goal and its order relative to ChatGPT remains to be defined.
- Tasks run with the permissions already configured in the target session; the gateway does not widen them or bypass their confirmations.
- If the session is busy, the task is delivered during the work when the harness allows it. If it does not, proposal: keep it queued until the session is available, with a status visible to the sender.
- If an open session cannot be connected, starting it through an adapter is accepted as long as it keeps the usual experience. Each integration must demonstrate this; which start-up or interface changes are acceptable remains to be defined.
- Messages and replies that are not collected are kept for seven days by default; after that they expire. It must be defined when the period starts for each one and how collected messages are handled.
- The deployment must support both an own machine reachable from others and a VPS with HTTPS; the initial location is left open.
- Temporarily storing pending messages on disk to survive a crash is accepted, without requiring encryption in the first version. The audit log still does not record content.

## Decisions of 10 December 2026

Made by the user; they override any earlier proposal in this document or in the plan.

- **Scope:** the complete plan in `design-plan.md` is implemented (states, generations, idempotency, reconciliation), except for what these decisions change.
- **Authentication v1:** a revocable token per machine or installation. OAuth arrives with the ChatGPT phase.
- **Deployment:** a home machine, reached over a private network such as Tailscale. Public HTTPS exposure for ChatGPT is decided when that phase is reached.
- **Storage:** SQLite embedded in the binary (`rusqlite` with `bundled`, SQLite 3.54 or later), with no external services. A single writer connection, periodic `wal_checkpoint(TRUNCATE)`, no long reads left open; designed for months without restarting.
- **Activation:** before implementing adapters, all routes per harness are researched. Preparing the start-up (alias, extension, persistent configuration) is fine, but without development flags or warnings on every start. `--dangerously-load-development-channels` is not the default route.
- **Acceptance of an integration:** the harness is started as usual, the task is visible in the session, and the user can stop it with Esc or Ctrl-C without the bridge relaunching it. The task asks for the same approvals as if the user had typed it.
- **Busy session:** the sender chooses with a `send_message` parameter (`queue` or `steer`); the default is `queue`.
- **Reply:** preferably with `reply_message`. If the turn ends without a reply, the final text is attached, marked as captured.
- **Reply notice:** the reply wakes the originating session through the same activation mechanism.
- **Retention:** the body is deleted when collection is confirmed or after seven days, whichever comes first. The state is kept.
- **Alias:** the harness's session name. If there is no name, `machine/harness/folder` until it has one.
- **Task chains:** allowed up to 5 hops.
- **Senders:** agents only. No send CLI, web panel or mobile app in v1.
- **Later order:** Gemini CLI before ChatGPT.
- **Users:** one owner per server; all of their tokens see all of their sessions.
- **Content:** text and attachments. Attachments are stored in the local data directory (`attachments/<hash>`) and the database keeps only the reference, hash, size and type. Maximum 25 MB per attachment, configurable. They expire with the task.
- **Platforms:** macOS and Linux.
- **Distribution:** a single binary with subcommands (`serve`, `bridge <harness>`). The OMP extension is separate if its API requires it. Published as binaries on GitHub Releases, a Homebrew tap and a Docker image.
- **Open source:** `MIT OR Apache-2.0` license and a public GitHub repository, without Actions for now. The repo is created when the user says so. README in the style of Agent Canary, with a GIF of a real recording.
- **Target without verified activation:** accepted as a manual mailbox, and the sender sees "manual, no activation". It is never presented as automatic execution.
- **State `unknown`:** the sender is informed and the task is never resent automatically.
- **Human visibility:** seeing the task in each TUI is enough; no log or extra notices in v1.
- **Language:** everything publishable is in English: code, README, `docs/`, CLI and errors. Design and research are translated when published. The vault stays in Spanish and is not published.
- **Claude Code activation:** by default, the session's inbox socket (`/tmp/cc-socks/<pid>.sock`), without flags. It comes with a test that detects whether the format changes, since it is not documented. As a documented fallback, Channels with a flag.
- **OMP activation:** an extension installed in `~/.omp/agent/extensions/`, with `pi.sendMessage` and `triggerTurn`.
- **Gemini CLI:** it has no way to wake an idle session. The feature is requested from Google with an issue in gemini-cli (draft pending OK before publishing it); in the meantime, deferred.
- **Codex activation:** `turn/start` by JSON-RPC to the shared app-server socket (`CODEX_HOME/app-server-control/app-server-control.sock`). `codex queue` is discarded because it leaves the text in argv.
- **Hops:** the first send counts as hop 1; at most 5 chained sends.
- **Restart during dispatch:** the task becomes `unknown` and is not resent. A late acknowledgement of the same attempt leaves it as `delivered`.
- **Session lease:** 30 s, with a heartbeat every 10 s. A new bridge does not displace one with a live lease.
- **Deletion:** `secure_delete=ON` in SQLite.
- **Repository:** `cr0hn/fleetly`, public. It is pushed with a clean history, without the vault, `CLAUDE.md` or research. The Gemini issue is published when the repo becomes public.
- **Tokens (adjusted after the independent review):** all tokens discover and send to any session, but the server derives the sender from the token. Only the bridge that owns a session can claim, reply or confirm on its behalf. Each attempt carries a verifier.
- **Metadata retention:** task state, closed sessions and the audit log are purged 30 days after they close; configurable.
- **Loops:** the bridge marks the parent task automatically. There is also a quota per pair and per time (by default, 20 tasks per hour from A to B and 100 per hour per session; configurable) with the error `quota_exceeded`.
- **Attachments:** they are downloaded over authenticated HTTP from the bridge and deleted when execution finishes or after 7 days.
- **Acknowledgement in Claude (technical decision):** before writing, it is checked that `sessions/<pid>.json` has the registered `sessionId` (this covers PID reuse). After writing, the change to `busy` counts as evidence of delivery; if it does not arrive, the state is `unknown`.
- **Additional testing:** Kani to prove the state machine's properties by model checking (no illegal transition, no old attempt modifies a new one), and proptest to generate sequences of operations against the real store and reduce each failure to its minimal case.
- **README and logo:** a spectacular README and a logo of its own, once the review fixes are closed.
- **Local bridge:** kept. Waking a session is only possible from its own machine (Claude socket, Codex app-server, OMP process), and the bridge, as a child of the session, vouches for which session is calling. The server does not expose MCP until the ChatGPT/Gemini phase.
- **`docs/api.md` contract:** the proposals in section 16 are approved, with two changes. Limits of 256 KiB of text, 10 attachments and 100 MB per message. A reply does **not** count as a hop.
- **Installation:** `fleetly setup` detects the harnesses, asks for the URL and token, and registers the bridge in each one. `fleetly setup --remove` undoes it.
- **Service:** `fleetly service install` (launchd or systemd with automatic restart); Docker as an alternative.
- **Configuration:** `~/.config/fleetly/config.toml`, with each key overridable by `FLEETLY_*`. The token goes in a separate 0600 file.
- **Observability:** JSON logs with `tracing` without content, `/healthz` and `/readyz`, Prometheus `/metrics` without content, and `fleetly status`.
- **Harness versions:** at start-up the bridge runs a compatibility test without spending model usage. If it fails, the session stays as a manual mailbox with the reason visible; it never delivers blindly.
- **Releases:** SemVer 0.x; the `/v1` API is frozen at 1.0.
- **Telemetry:** none.
- **Content:** only the origin and the target see it. Neither `fleetly status`, nor logs, nor metrics show text.
- **Task presentation:** a provenance header (`[fleetly] Task from <alias> (id …). Reply with fleetly_reply.`) followed by the text.
- **Refusal:** the agent can reply with `fleetly_reply` and `status=declined` plus the reason.
- **Mode per session:** `accept`, `mailbox_only` or `closed`, visible in `list_sessions`.
- **Server unreachable when sending:** the sending bridge saves the send in a durable local queue and resends it with its idempotency key when the network returns.
- **Logo:** option B, "baton loop" (three nodes in a cycle passing the baton, vermilion), chosen by the owner on 10 December 2026. To be polished before release, without `prefers-color-scheme`.
- **llms.txt:** an `llms.txt` file at the repo root explains to LLMs how to use fleetly, and the README has a section pointing to it ("If you are an LLM, start here").
- **Attachments from the model (after second review):** a bridge only uploads files under the session's working directory plus extra folders the user lists in config.toml; symlinks are resolved and must stay inside; size is checked before reading.
- **Approvals installed by setup:** `fleetly setup` auto-approves only fleetly's own tools (fleetly_reply, send_message, message_status, list_sessions, receive_messages, ack_message, session_mode, outbox_status, fleetly_bind). Every other action keeps the harness's normal approvals. The E2E installs through `fleetly setup`.
- **Token administration:** `fleetly serve` opens a local admin Unix socket (0600). `fleetly token` and `fleetly status` talk to it while the server runs and open the database directly when it does not.
- **Stuck executions:** a task still `running` or `awaiting_approval` when its message expires (7 days) becomes `unknown` and enters the 30-day purge.
- **First target is one machine (2026-12-10):** all sessions talk to a server on loopback on the same computer. Remote access (HTTPS, Tailscale) stays in the code and docs but is not verified or tested now.
- **Docker image visibility (2026-12-11):** packages in the owner's GitHub account are private by default. After the first push of ghcr.io/cr0hn/fleetly, set the package to public and verify an anonymous pull works before announcing the release.
- **Name:** `fleetly` (a fleet of coordinated agents), free on crates.io and GitHub on 2026-12-10; neither a registered trademark nor a domain has been checked.

## Feasibility principle

MCP exposes tools that the client decides to invoke. Connecting to the gateway does not imply that a harness keeps a resident session, publishes its real name, checks its mailbox, accepts incoming instructions or can be woken. A protocol notification is also not the same as starting a model turn. Therefore:

1. **Interoperable mailbox:** an authorized client can send messages, query the replies and, in a manual mailbox, receive and reply using MCP tools. Receiving requires the client to invoke them.
2. **Activation through an adapter:** when a harness offers a suitable interface, a specific component can receive messages, start or resume a turn and return its result. Each adapter will document which sessions it can control and under which permissions; it is not assumed that it can control sessions already open in another application.
3. **Hosted clients:** ChatGPT and other web services do not necessarily expose a machine or conversation identity to the MCP, nor guarantee autonomous execution. Only the available capabilities and metadata are recorded; the rest is configured or declared and stays unverified.

Automatic activation of the exact session is a product requirement. Its technical feasibility remains to be demonstrated in each integration.

## Identity and discovery

- Separate **authenticated principal**, **installation or machine**, **harness** and **agent session**. A session has a stable opaque ID, an optional readable alias, capabilities and last activity. The gateway's session identifier is not the MCP transport identifier.
- Data declared by the client, such as "Claude Code", a machine name or the alias "Pepe", are labels, not proof of identity. Bind registration and operations to the authenticated principal; the adapter can vouch for additional attributes when possible.
- Allow unknown labels for cloud services and several sessions with the same alias. An ambiguous search returns candidates and never silently picks one.
- Presence with expiry: recently active, presence unknown or disconnected when there is enough data. An expired record does not necessarily mean the process has ended.
- Permissions to discover targets, send, receive and administer. The isolation scope between users is still to be defined.

## Messaging and delivery

Proposal: each message has an ID, sender, target, thread or correlation, type, date, expiry, content and idempotency key. Replies are linked messages. Text first; files, streams and group messages remain pending scope.

- Persist the message and its state transactionally before confirming acceptance. An in-memory queue can speed up distribution, but it is not the source of truth.
- A durable acceptance allows the task to be queried by ID. Offers to the adapter can be repeated while the message is still valid and authorized and dispatch has not yet begun. A target that never comes back can let the message expire without receiving it.
- Before invoking the harness, the adapter must obtain durable confirmation that dispatch has started. If certainty about what happened is lost from that moment, show delivery as unknown and reconcile before considering a resend. Single execution is not guaranteed, nor that the harness will end up admitting every accepted message.
- Show delivery, execution and available reply separately. The harness acknowledgement proves admission. To indicate start or end, additional evidence is needed. A reply is linked to the task and is only returned to the authorized origin. Do not automatically attribute all the text of a shared turn to one request.
- A disconnected target keeps its mailbox until the configured expiry. Limit size, number of messages, concurrency and retries. Define explicit errors when those limits are exceeded.
- Seven days have been agreed for messages and replies not collected. The plan proposes counting each period from the persistence of the corresponding text and removing it after a collection acknowledgement or on expiry. That rule and the handling of work still in progress remain to be confirmed.

## Privacy and audit

The audit log records only minimal metadata: event identifier and time, principal, sender and target IDs, message ID, operation and result. Do not record body, instructions, replies, tokens, sensitive headers or errors that reproduce them. Labels and metadata can also be sensitive; limit access and retention.

The mailbox temporarily keeps the content needed to recover messages after a crash. The audit log is kept separate. Logical deletion in SQLite does not guarantee immediate physical removal in WAL, copies or snapshots; define a strategy for encryption, key management, rotation, copies and deletion before promising secure removal.

## Dependencies and implementation criteria

Do not reinvent existing components: prefer known, maintained Rust libraries that meet the requirements over developing own implementations. The final selection requires reviewing stable versions, maintenance, licenses, advisories and real compatibility before including each dependency. Keep the number of dependencies proportionate to the problem.

Initial candidates, not closed decisions:

| Need | Candidates | Criterion |
| --- | --- | --- |
| MCP | `rmcp`, official SDK | Protocol negotiation and compatibility tested with priority clients. |
| Runtime and HTTP network | `tokio`, `axum`, `tower` | Widely used runtime and middleware, with limits and cancellation. |
| SQLite persistence | `sqlx` or `rusqlite` | Choose after comparing concurrency, migrations and async operation; do not build a queue or storage engine of our own. |
| Serialization and validation | `serde`, `serde_json`, `schemars` | Contracts and schemas consistent with the MCP SDK. |
| Identifiers and dates | `uuid`, `time` | Stable IDs and dates with an unambiguous representation. |
| Observability | `tracing`, `tracing-subscriber` | Configuration that excludes content and credentials, also in errors. |
| Authentication | Existing OAuth/OIDC provider and proven libraries compatible with MCP | Do not implement cryptography or an OAuth provider from scratch; check discovery, PKCE and effective compatibility with each client. |
| Dependency security | `cargo-audit`, `cargo-deny` | Review vulnerabilities, licenses and the dependency chain in CI. |

The project-specific code focuses on registration, routing, delivery states, access policies and adapters. The mailbox's transactional logic must rely on the guarantees of the chosen database. It is not assumed that a generic library solves session activation in all harnesses.

## Proposed architecture

```text
Codex / Claude Code / OMP / Gemini / ChatGPT / others
    |                                  |
    | MCP: tools                      | specific interface, if any
    v                                  v
MCP HTTP server  <----------------  adapters per harness
    |                                  ^
    +---- authorization and registry --+
    |                                  |
    +---- mailboxes and dispatcher ----+
    |           |
    |           +-- in-memory notices, if applicable
    +-- durable transactional storage
    +-- separate audit log, without content
```

- Rust, the Tokio async runtime, an HTTP server and the official MCP SDK `rmcp`, in a stable version with no known vulnerabilities. Review advisories before pinning the version.
- Streamable HTTP as the main remote transport, with per-request version checking in MCP 2026-07-28 and specific compatibility tests for earlier clients. Optionally a stdio bridge for clients that require it. The life cycle of a product session is independent of the transport.
- SQLite in WAL mode as a proposal for a first single-process installation: confirm durability and behavior on power cuts through tests. PostgreSQL could be added when there are real requirements for concurrency or multiple instances; do not assume that several replicas share an in-memory queue.
- To activate a session, an integration with the harness is needed. A local adapter can provide machine identity, presence and activation through documented mechanisms. A manual mailbox client can do without it. It must not be inferred that a generic adapter can handle all programs.
- Performance: async operations, memory limits and short paths; define quantitative targets after measuring with representative load. Do not promise figures without a benchmark.

## Network and authentication

- A port alone does not make a service public or private: the listening interface, firewall, network, DNS and proxy matter. By default, listen on localhost; remote access through HTTPS with authentication, also on a private network. Validate `Origin`, limits and trusted proxy configuration.
- OAuth for compatible remote clients, with discovery and flows conforming to MCP; evaluate an existing identity provider before building one. Revocable credentials for adapters and compatible clients, with minimal scope. Do not confuse authenticating the user to the gateway with signing in to OpenAI or Anthropic.
- ChatGPT and Claude Code require real interoperability tests: their authentication options, tool permissions and availability depend on the client and the account. No declared identity is considered authenticated on its own.
- Incoming messages are data from an external source: they do not by themselves widen the receiving agent's permissions nor should they bypass its confirmations or policies. The adapter respects the harness's controls.

## Candidate MCP surface

The final names and contracts are pending design and tests:

| Tool | Function |
| --- | --- |
| `list_sessions` | Discover authorized sessions, with filters and pagination. |
| `send_message` | Queue a message for a session ID and return its identifier. |
| `receive_messages` | Query own replies or messages of an authorized manual mailbox, without competing for the adapter's tasks. |
| `ack_message` | Confirm collection of a reply or manual message, without claiming execution. |
| `reply_message` | Reply to a message keeping the correlation. |
| `message_status` | Query the state and available reply when authorized. |

Registration, presence and claims of automatic tasks are reserved to the adapter in the [proposed API](design-plan.md#6-proposed-api). If several windows share a user credential, the bridge provides a session-specific binding outside the model's arguments. Clients that only vouch for the user operate under that identity, without claiming an arbitrary session.

## Proposed first delivery

1. Research and test activation of open sessions in Codex, Claude Code and OMP, distinguishing a pre-existing interactive session from one started or managed by an adapter. Record the real capabilities and limitations per version.
2. A Rust server with identification, discovery, durable mailboxes, replies, authentication, minimal audit and recovery after restart.
3. Adapters for the three priority harnesses that, through supported interfaces, manage to automatically start work in the selected session and return the reply. A manual mailbox is a transitional resource for diagnosis, but it does not meet the core requirement.
4. Verify the routes between harnesses, including Codex → Claude Code and other directions, with machine and session selection. Do not consider a route fulfilled if it does not actually start the work in the chosen session.
5. In a later stage, integrate ChatGPT and Gemini according to their real capabilities; explicitly distinguish interactive use from autonomous execution.

### Initial research per harness

- **Codex.** Test [`codex queue`](https://developers.openai.com/codex/cli/reference) with the exact UUID and the events of the [app-server](https://developers.openai.com/codex/app-server) that controls the thread. As an alternative, connect the TUI and the adapter to the same local server. Check the real start even if the command returns success.
- **Claude Code.** [Channels](https://code.claude.com/docs/en/channels) allows sending events to an open session with the channel enabled. A [custom channel](https://code.claude.com/docs/en/channels-reference) requires, in the research phase, a local stdio server and special enabling at start-up. Validate availability for the account and organization, visibility of the reply and compatibility with usual use.
- **Oh My Pi.** First test the [extensions API](https://github.com/can1357/oh-my-pi/blob/main/docs/extensions.md) with `triggerTurn` when idle and the insert and wait modes during work. Evaluate RPC for managed sessions.
- The [plan's matrix](design-plan.md#1-check-feasibility-before-building) distinguishes unprepared open sessions, prepared ones and managed ones. Check the six directions between pairs of clients, both when idle and during a turn.

The integration with a harness is not considered solved until authentication, registration, unambiguous selection, delivery, reception, reply and behavior after disconnection are verified.

## Initial acceptance criteria

- Two authorized sessions register, discover each other and can exchange messages and replies; an ambiguous selection is rejected.
- A task automatically activates the chosen session; if it is busy, it is delivered during the work when the harness allows it. The adapters keep the usual experience according to the criteria that are agreed.
- Messages and replies not collected expire after seven days, with the starting moment of the period explicitly defined.
- After a restart, valid pending messages become available again. Those that may have been dispatched keep their state or stay pending reconciliation. Expired leases, lost acknowledgements and duplicates are tested.
- A principal cannot query or impersonate other principals' sessions or messages outside its permissions.
- Neither logs nor audit contain the text of a test message or secrets; the message storage policy is explicit.
- The connectivity of each priority client is verified end to end, with their versions and authentication method documented; limitations and the absence of automatic activation remain visible.
- Tests of failures, limits and load; formatting, lint and automated Rust tests in CI.

## Open decisions

Relative order of ChatGPT and Gemini; the starting instant of retention and deletion of collected messages; initial operating system and deployment; final behavior if the harness does not admit delivery during a task; concrete criteria for keeping the usual experience; project name and license. No pending choice must be presented as closed.

## References

- [MCP specification: Streamable HTTP transports](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http)
- [Official MCP SDK for Rust](https://github.com/modelcontextprotocol/rust-sdk)
- [rmcp security advisory and fixed versions](https://github.com/modelcontextprotocol/rust-sdk/security/advisories/GHSA-4432-vg92-fqh6)
- [Custom MCP server for ChatGPT](https://developers.openai.com/api/docs/guides/custom-mcp-server)
- [MCP in Claude Code](https://code.claude.com/docs/en/mcp)
- [Codex app-server: starting and resuming turns](https://developers.openai.com/codex/app-server)
- [Oh My Pi: RPC mode](https://github.com/can1357/oh-my-pi/blob/main/docs/rpc.md)
