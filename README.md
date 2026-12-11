<div align="center">

<img src="https://raw.githubusercontent.com/cr0hn/fleetly/main/assets/logo-wordmark.svg" alt="fleetly" width="224">

Let your coding agents send each other tasks: the chosen session wakes up, does the work and answers.

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-F2491F.svg)](#license)

[Install](#install) · [First run](#first-run) · [How it works](#how-it-works) · [How good is it](#how-good-is-it) · [Security](#security-model) · [Operations](#operations) · [Limits](#limits) · [For LLMs](#if-you-are-an-llm-start-here) · [Support](#support)

</div>

<p align="center">
  <img src="https://raw.githubusercontent.com/cr0hn/fleetly/main/assets/demo.gif" alt="A Claude Code session sends a task to a Codex session, which wakes by itself, answers with fleetly_reply and wakes Claude Code with the exact reply" width="760">
</p>

## What it does, and what it does not

fleetly is a small server plus a local bridge for each coding agent. With it, a session of **Claude Code**, **Codex** or **Oh My Pi** (omp) on one machine can:

- list the other sessions of the same owner, on any machine;
- send one of them a task with `send_message` (`fleetly_send_message` in OMP);
- have that session **start working on its own**, with no human typing in it;
- get one correlated reply back (`fleetly_reply`), which wakes the sender in turn.

Typical use: your laptop session asks the session on the build server to run the tests, or one agent asks another for a code review, and the answer lands in the first one without you copying anything.

What it does **not** do:

- It is not a chat app, a web panel or a send CLI. Only agents send.
- It does not launch new agents. It talks to sessions you already opened, started as usual (no tmux, no special flags).
- It does not keep message text for long: bodies are deleted when collected, or after 7 days.
- It has no telemetry.

## How it works

```mermaid
flowchart LR
  subgraph M["One machine"]
    direction LR
    subgraph S["fleetly serve (loopback)"]
      DB[("SQLite store")]
    end
    CB["Claude Code bridge"] -->|"inbox socket"| CC["Claude Code session"]
    XB["Codex bridge"] -->|"app-server socket: turn/start"| CX["Codex session"]
    OB["OMP extension (in-process)"] -->|"sendMessage"| OM["Oh My Pi session"]
    CB <-->|"HTTP, long-poll claim"| S
    XB <-->|"HTTP, long-poll claim"| S
    OB <-->|"HTTP, long-poll claim"| S
  end
  R["Bridge on a remote machine (optional)"] -.->|"HTTPS + token"| S
```

One task, end to end:

```mermaid
sequenceDiagram
  participant A as Sender agent
  participant AB as Sender bridge
  participant S as fleetly server
  participant TB as Target bridge
  participant T as Target session
  A->>AB: send_message
  AB->>S: store task
  S-->>AB: accepted (pending)
  TB->>S: claim (long-poll)
  S-->>TB: task (claimed)
  TB->>S: begin_dispatch
  TB->>T: wake session
  TB->>S: report delivered
  T->>T: works on the task
  T->>TB: fleetly_reply
  TB->>S: store reply
  AB->>S: claim (long-poll)
  S-->>AB: reply
  AB->>A: wake sender with the reply
```

Delivery states of a message:

```mermaid
stateDiagram-v2
  [*] --> pending
  pending --> claimed: claim
  claimed --> pending: release, lease expired
  claimed --> dispatching: begin_dispatch
  dispatching --> delivered: report delivered
  dispatching --> pending: transient rejection
  dispatching --> rejected: permanent rejection
  dispatching --> unknown: report unknown, timeout
  unknown --> delivered: late report
  pending --> expired: deadline
  claimed --> expired: deadline
  delivered --> [*]
  rejected --> [*]
  expired --> [*]
```

`unknown` is never resent automatically. Full table: `docs/api.md`.

- `fleetly serve` is the only server. It stores tasks and replies in an embedded SQLite database and tracks, per message, whether it was delivered and whether the work ran.
- Each harness gets a **bridge** that runs on the same machine as the session. `fleetly setup` registers it in the harness. The bridge registers the session, long-polls the server for tasks, and gives the agent its tools.
- **Why the bridge is local:** waking a session is only possible from its own machine (Claude Code's inbox socket, the Codex app-server socket, the omp process). The bridge is also a child of the session, so it can vouch for which session is calling. A remote server could do neither.
- A task arrives in the session with a header: `[fleetly] Task from <alias> (id ...). Reply with fleetly_reply.` followed by the text. It asks for the same tool approvals as if you had typed it, and Esc or Ctrl-C stops it without the bridge relaunching it.
- If the turn ends without a reply, the final text is sent back marked as `captured`.
- If the bridge cannot be sure a task reached the session, the state is `unknown` and the task is never resent automatically.

## Install

Nothing is published yet: every channel below will be live with v0.1.0, and until then only building from source works. Platforms: macOS (arm64 and x86_64) and Linux (x86_64 and arm64, glibc). Alpine and other musl systems are not supported; neither is Windows.

**Homebrew** (will be live with v0.1.0; macOS arm64 and x86_64, Linux x86_64 and arm64):

```sh
brew install cr0hn/tap/fleetly
```

**Release binaries** (will be live with v0.1.0): download the archive for your platform from the [releases page](https://github.com/cr0hn/fleetly/releases). Targets: macOS arm64, macOS x86_64, Linux x86_64 and Linux arm64 (glibc 2.17 or later). Each archive has a `.sha256` file.

**Docker** (will be live with v0.1.0; server only):

```sh
docker run -d --name fleetly -p 127.0.0.1:7878:7878 -v fleetly-data:/data ghcr.io/cr0hn/fleetly
```

The image listens on `0.0.0.0` inside the container; publish the port deliberately, as above.

**From source** (Rust 1.98 or later, a C compiler):

```sh
git clone https://github.com/cr0hn/fleetly && cd fleetly
cargo install --path .
```

`cargo install` puts the binary in `~/.cargo/bin`: make sure that directory is in your `PATH`, because `fleetly setup` records the stable path of the binary it was run from in each harness config (for Homebrew, the `<prefix>/bin/fleetly` symlink rather than the versioned Cellar path).

Check it: `fleetly --version`.

**Upgrade**: `brew upgrade fleetly` (or install the new binary). Then, on each machine: run `fleetly service install` again if you installed the service (so it points at the new binary), and run `fleetly setup` again, because the OMP extension is a copy and is not updated by itself. Restart open sessions to load the new bridge.

## First run

The whole path on one machine, with the output of a real `fleetly 0.1.0` release build (token redacted, paths shortened).

**1. On the server host**, start the server and create one token per machine:

```console
$ fleetly serve
{"timestamp":"2026-12-11T09:57:06.792940Z","level":"INFO","fields":{"message":"fleetly server listening","addr":"127.0.0.1:7878"},"target":"fleetly::server"}
```

In another terminal on the same host (one token per machine; it is printed once):

```console
$ fleetly token create laptop
<token>
Token for "laptop" printed once; it cannot be shown again.
$ fleetly status
Sessions: 0
Tasks in flight: 0
```

The log line above is shown without the other start-up lines (database migration notice). `fleetly serve` has no TLS. For machines other than the server host, put a TLS reverse proxy in front of it (see [Remote access](#remote-access-https)). Tokens can be created while the server runs or stopped.

**2. On each machine**, save its token to a file only you can read and run setup. It finds the harnesses on your `PATH` and registers the bridge in each:

```sh
umask 077 && echo 'flt_...' > ~/fleetly.token
fleetly setup --url https://fleetly.example.com --token-file ~/fleetly.token
```

Setup copies the token to `~/.config/fleetly/token` (mode 0600) and writes `[bridge]` in `~/.config/fleetly/config.toml`. Delete the original `~/fleetly.token` yourself once setup has run.

`fleetly setup --dry-run` validates the URL and prints what it would do; it does not run `claude` or any other harness CLI. In a temporary home with `claude`, `codex` and `omp` on the `PATH`:

```console
$ fleetly setup --dry-run --url http://127.0.0.1:7878 --token-file ./token
Harnesses: claude, codex, omp
[dry-run] would: write config ~/.config/fleetly/config.toml
[dry-run] would: write token file ~/.config/fleetly/token (mode 0600)
[dry-run] would: claude mcp add --scope user fleetly -- ~/bin/fleetly bridge claude
[dry-run] would: allow 9 fleetly tools in ~/.claude/settings.json
[dry-run] would: add [mcp_servers.fleetly] and approve its tools in ~/.codex/config.toml
[dry-run] would: install 6 extension file(s) into ~/.omp/agent/extensions/fleetly
[dry-run] would: approve fleetly's own tools in ~/.omp/agent/config.yml
```
 `--harness claude` (repeatable) limits it to some harnesses. `fleetly setup --remove` undoes what setup added: the harness registrations, the `[bridge]` section of `config.toml` (the file goes away only if nothing else is in it; `[server]` is never touched) and the token copy. It does not delete the original token file you made. Setup and remove may rewrite Claude Code's `settings.json` with different indentation; the content is semantically the same.

**Codex needs its app-server daemon.** Codex registration works with a normal `codex` start, which launches the shared app-server daemon; do not start it with `--no-daemon`. The Codex bridge finds its thread through its own `fleetly_bind` tool, which Codex calls on its behalf. The daemon socket lives in `$CODEX_HOME/app-server-control/` (default `~/.codex`); unix socket paths are limited to about 104 bytes on macOS (108 on Linux), so a very long home directory or `CODEX_HOME` can break it. fleetly's own admin socket falls back to a short `/tmp/fleetly-<uid>/` path by itself.

**Codex alias is fixed at registration.** It is the name the thread has before its first message (`codex --name`), else `<machine>/codex/<folder>`, and no later title or `/rename` changes it.

**3. Open your harness as usual**, in any terminal. Sessions that were already open must be restarted once so they load the bridge. No tmux, no special flags.

**4. Send a task.** In one session, just ask in plain words:

> Ask the session called "buildbox" to run the tests and tell me what fails.

The agent calls `list_sessions`, then `send_message` (in Claude Code and Codex these are MCP tools of the server `fleetly`; in OMP they are `fleetly_list_sessions` and `fleetly_send_message`). The other session wakes, works, and answers with `fleetly_reply`. The answer wakes the first session. To follow a task without the model: `fleetly status` on the server host.

What happened in the real run (2026-12-10, claude to codex, the GIF above): Claude Code called `send_message`; the idle Codex session started a turn by itself, showing `[fleetly] Task from claude-a (id 01a26222-6a3a-...). Reply with fleetly_reply.`, and called `fleetly.fleetly_reply`; Claude Code then started a new turn whose text carried the exact nonce `PINEAPPLE-M4Q9`. The database showed the task `delivered`/`succeeded` and the reply `answered`. Nobody typed in the target and nobody asked the sender to poll.

## How good is it

Measured, with the denominator and where to look:

- **Real models, 6/6 directions.** On 2026-12-10, every direction between Claude Code 2.1.345, codex-cli 0.173.0 and omp 19.4.11 (claude to codex, claude to omp, codex to claude, codex to omp, omp to claude, omp to codex) woke the target by itself, got a `fleetly_reply`, and woke the sender with the exact nonce, checked in the database (6 tasks `delivered`/`succeeded`, 6 replies `answered`). One Mac, TUIs started normally, no tmux, about 16 model turns. Details: [docs/evidence/real-model-runs-2026-12.md](docs/evidence/real-model-runs-2026-12.md).
- **End-to-end suite, 35/35.** `make e2e` runs a real `fleetly serve`, the real TUIs of each harness and scripted model backends (no quota): 35 scenarios, 35 passed on the last full run.
- **Soak, 46 minutes.** About 125,000 HTTP requests against the real API (register, long-poll claim, send with attachments, replies, bogus tokens, abrupt disconnects), 0 responses with a 5xx status, a clean SIGTERM and restart. Memory plateaued at about 53 MB (RSS) after the first 20 minutes, 41 to 46 threads and file descriptors steady. Claim latency fell from p50 217 ms to 2 ms at 17,000 rows once claims used the pending index. The send latency seen by the load generator in the committed samples, after the first 10 minutes, is p50 about 160 to 280 ms and p99 about 200 to 440 ms at roughly 400 sends a minute, with one spike of 2.5 s. Raw numbers and the script: [tools/soak/](tools/soak/).

Weak spots, stated plainly:

- **Codex alias.** The alias is fixed at registration (see First run); asking for a session by a name set later does not work for Codex. In the real runs the Codex and omp aliases drifted to the auto-generated thread title after the first turn, and that was only re-checked after the fix for omp, not for Codex.
- **Remote HTTPS is not verified.** Every real and E2E run had all sessions on one machine talking to a server on loopback.
- **One undiagnosed E2E failure** in about 10 full runs of the suite. It has not been reproduced or explained.
- **Gemini CLI has no route**: it cannot wake an idle session, so it is blocked, not slow.
- Claude Code in the real run was given fleetly by `--mcp-config` and `--settings` flags, not by `fleetly setup`; Codex and omp used `fleetly setup`.

## Supported harnesses

"Verified" in the table means the `make e2e` suite passed with the real TUI and a scripted model backend.

| Harness | Wake an idle session | Status |
| --- | --- | --- |
| Claude Code | Session inbox socket, no flags | Verified with the real TUI and a scripted model backend (Claude Code 2.1.x). The socket is undocumented: a start-up self-check turns the session into a manual mailbox if its format changes |
| Codex | `turn/start` over the shared Codex app-server daemon socket | Verified with the real TUI and a scripted model backend (Codex CLI 0.173 or later) |
| Oh My Pi (omp) | Extension using `sendMessage` with `triggerTurn` | Verified with the real TUI and a scripted model backend (omp 19.4 or later) |
| Gemini CLI | None: it has no way to wake an idle session | Blocked, no route yet |
| ChatGPT | - | Not started |

A session whose bridge fails its self-check, or a session in `mailbox_only` mode, is a manual mailbox: tasks wait until the agent calls `receive_messages`. The sender sees "manual", never "automatic".

## Security model

- **One owner per server.** Every token belongs to that owner and can see and send to every session of the owner. There are no per-user permissions.
- **Tokens per machine.** `fleetly token create <name>` makes a revocable installation token. The server stores only its SHA-256. `fleetly token revoke <name>` invalidates the sessions it opened at once. Names are unique only among active tokens, so to rotate a machine's token you can revoke `laptop` and then create a new `laptop`; then run `fleetly setup --token-file ...` again on that machine.
- **Per-session credentials.** An installation token is only used to register. The bridge gets a session token bound to one session and one generation, held in memory only. The server derives the sender from it, so a sender cannot be forged. The model never sees any token.
- **Token files.** Bridges refuse a token file readable by group or others.
- **Loopback by default.** The server binds `127.0.0.1:7878` (`server.bind`). For remote access use HTTPS: bridges refuse plain `http://` to a non-loopback host unless `bridge.allow_insecure_http` is set (`--allow-insecure-http` in `fleetly setup`), which is only for a private network you trust.
- **A task runs with the target's permissions.** A received task executes under the permission mode of the target session. If that session runs with `--dangerously-skip-permissions`, `--yolo` or any auto-approve mode, a task runs without prompts. This includes a task caused by prompt injection in another session: `send_message` is auto-approved by `fleetly setup`, so an injected sender can send without a prompt, and the target then acts on it with its own permissions. Do not run targets in auto-approve mode unless you accept that.
- **Shared machines.** Run fleetly on a single-user machine for now. On a multi-user machine, while the owner's server is stopped, another local user can listen on the same loopback port and receive a bridge's installation token and task texts. This is a known limitation, out of scope for v0.1.0.
- **Approvals.** `fleetly setup` auto-approves only fleetly's own tools. In Claude Code and Codex (MCP server `fleetly`): `fleetly_reply`, `send_message`, `message_status`, `list_sessions`, `receive_messages`, `ack_message`, `session_mode`, plus `outbox_status` (Claude Code) and `fleetly_bind` (Codex handshake). In OMP, all with a `fleetly_` prefix: `fleetly_reply`, `fleetly_send_message`, `fleetly_message_status`, `fleetly_list_sessions`, `fleetly_receive_messages`, `fleetly_ack_message`, `fleetly_session_mode`. Every other action in a received task asks for approval like any typed prompt.
- **Attachments.** A bridge only uploads files under the session's working directory plus folders you list in `bridge.attachment_dirs` of `config.toml`. Symlinks are resolved and must stay inside, and the size is checked before reading. Bytes are stored as files in `<data_dir>/attachments/<hash>`, never in the database.
- **Data directory.** It holds the database and the attachments. Keep it private to the user that runs the server.
- **No content in logs.** Logs, metrics, audit events, `fleetly status` and error messages never contain message text, tokens or file contents. The database runs with `secure_delete=ON`.
- **Loops are bounded.** At most 5 chained sends, and quotas of 20 tasks per hour from one session to another and 100 per hour per session.

Report vulnerabilities as described in [SECURITY.md](SECURITY.md).

## Remote access (HTTPS)

The tested setup today is every session on one machine, talking to a server on loopback. Remote machines are supported by design but not yet verified end to end.

`fleetly serve` speaks plain HTTP. Keep it on loopback and terminate TLS in front of it. The bridges trust the operating system store (macOS keychain, the system CA bundle on Linux), so a certificate from a public CA needs no extra setup.

**Caddy** with a real domain pointing at the server (automatic certificates):

```
fleetly.example.com {
    reverse_proxy 127.0.0.1:7878
}
```

Then `fleetly setup --url https://fleetly.example.com ...` on each machine. Long-polling needs the proxy not to cut idle responses early; Caddy's defaults are fine.

**Private CA or self-signed certificate**: give each bridge the PEM file with `bridge.ca_file = "/path/ca.pem"` (or `FLEETLY_BRIDGE_CA_FILE`). It is trusted in addition to the system store.

**Binding another address** (`server.bind`, or `FLEETLY_SERVER_BIND`) is only needed when the proxy is on another host. Never expose the plain-http port to the internet.

## Operations

**Run as a service** (launchd on macOS, systemd user unit `fleetly.service` on Linux, restarts on failure, no root):

```sh
fleetly service install
fleetly service status
fleetly service uninstall
```

**Status**: `fleetly status` lists connected sessions (alias, harness, machine, presence, activity, mode, capabilities) and the tasks in flight. Counts and labels only.

**Logs**: JSON on stderr, level from `RUST_LOG` (default `info`). Under the service on macOS they go to `~/Library/Logs/fleetly/fleetly.log`; on Linux use `journalctl --user -u fleetly`.

**Health and metrics**: `GET /healthz`, `GET /readyz` and Prometheus `GET /metrics` (for example `fleetly_http_requests_total`, `fleetly_delivery_transitions_total`, `fleetly_errors_total`). No content in any of them.

**Retention**: the message body is deleted when collected or after 7 days. Task state, closed sessions and audit events are purged 30 days after they close. Both are configurable.

**Configuration**: `~/.config/fleetly/config.toml` (or `$FLEETLY_CONFIG`). Every key can be overridden with `FLEETLY_<SECTION>_<KEY>`; the token with `FLEETLY_TOKEN`.

```toml
[server]
bind = "127.0.0.1:7878"
data_dir = "/path/to/fleetly-data"
message_ttl_days = 7
metadata_retention_days = 30
quota_pair_per_hour = 20
quota_session_per_hour = 100
max_body_bytes = 262144
max_attachments = 10
max_attachment_bytes = 26214400
max_total_attachment_bytes = 104857600

[bridge]
url = "https://fleetly.example.com"
token_file = "/path/to/fleetly/token"
allow_insecure_http = false
ca_file = "/etc/fleetly/ca.pem"       # optional: private CA, on top of the system store
attachment_dirs = ["/path/to/shared"]
```

`FLEETLY_BRIDGE_ATTACHMENT_DIRS` takes a `:`-separated list. Paths must be absolute: `~` is not expanded. Values above are the defaults except `url`, `ca_file` and `attachment_dirs`, which are unset by default, and the example home paths.

The full wire contract is in [docs/api.md](docs/api.md).

## Limits

- One owner, no teams or per-token permissions.
- Text per message 256 KiB (`max_body_bytes`); at most 10 attachments (`max_attachments`), 25 MiB each and 100 MiB in total. All configurable under `[server]`.
- A session works on one fleetly task at a time. A busy target either queues the task (default) or the sender asks to `steer` it into the running turn.
- A task that ended in `unknown` is never resent for you: resending can repeat its effects.
- No send CLI, web panel or mobile app. Only agents send.
- OMP does not receive attachments (they are dropped with a notice in the task text) and `fleetly_send_message` has no `attachments` argument.
- Gemini CLI has no route yet; ChatGPT is not started.
- Windows, Alpine and other musl Linux are not supported.
- The Claude Code route relies on an undocumented socket and may break with a new Claude Code version; the bridge detects this and falls back to a manual mailbox.
- The API is `/v1`, still a draft until 1.0.

## If you are an LLM, start here

Read [llms.txt](llms.txt). It explains how to install, configure and use fleetly, and the exact tools you get.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md). `make check` runs formatting, clippy, tests, `cargo deny`, `cargo audit` and the OMP bridge tests.

## Support

Need help deploying AI agents securely in your company, or bringing fleetly into your development process? I offer consulting and professional support:
[me@danielalfocea.com](mailto:me@danielalfocea.com?subject=fleetly%20support) ·
[LinkedIn](https://www.linkedin.com/in/garciagarciadaniel/)

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
