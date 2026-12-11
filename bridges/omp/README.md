# fleetly bridge for Oh My Pi (omp)

A TypeScript extension that lets a running omp TUI session receive tasks from other agents through a fleetly gateway, show them in the session, and send the answer back. One bridge per session, no flags at startup.

## Install

```sh
cp -R extension ~/.omp/agent/extensions/fleetly     # omp auto-discovers it, nothing else to enable
```

Configuration is the same as for the Rust side (`fleetly setup` writes it): the `[bridge]` table of `~/.config/fleetly/config.toml` and the 0600 token file.

```toml
[bridge]
url = "https://gateway.example.com"
token_file = "~/.config/fleetly/token"   # default: <config dir>/token; the installation token from `fleetly token create`
# allow_insecure_http = true             # only for a private network you trust (e.g. Tailscale)
# ca_file = "/path/to/ca.pem"            # extra CA for a gateway behind a private CA (env FLEETLY_BRIDGE_CA_FILE)
```

- Config path: `$FLEETLY_CONFIG`, else `$XDG_CONFIG_HOME/fleetly/config.toml`, else `~/.config/fleetly/config.toml`. Overrides: `FLEETLY_BRIDGE_URL`, `FLEETLY_BRIDGE_TOKEN_FILE`, `FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP`, and `FLEETLY_TOKEN` for the token itself.
- `https://` always; plain `http://` only for loopback or with `allow_insecure_http`. A token file readable by group or others is refused. Either problem shows one error at session start.
- No gateway url: the extension stays inert and silent.
- Restart omp sessions that were open before installing; extensions load at startup.

## What it does

The wire contract is `docs/api.md`; this file only says what the extension does with it.

Per main session (subagents never register):

1. `session_start`: a compatibility self-check (omp >= 19.4.0 and the extension API calls used here; no model usage). On failure the session registers with no capabilities, so it is a manual mailbox: it never claims, the reason is shown in the TUI and appended to the alias, and the mailbox tools still work.
2. `register` with the installation token, `external_id` = the omp session id (so a restarted omp session rebinds to the same fleetly session), alias = session name (`/rename`), else `machine/omp/<cwd basename>`. Capabilities `wake_idle`, `steer_active`, `reply_by_turn`. The returned per-session token lives in memory only; heartbeat (server-provided interval, 10 s) refreshes alias and activity and renews claims.
3. A long-poll `claim` loop. Errors back off with jitter, honouring `retry_after_ms`; `stale_generation` registers again; `session_lease_held` waits for the old lease.
4. On a claim: wait for idle (steer goes straight in), `begin_dispatch`, and only then `pi.sendMessage(..., {triggerTurn: true})`. A task shows as `[fleetly] Task from <alias> (id <message_id>). Reply with fleetly_reply.` followed by the text. Evidence that omp admitted it (its `message_start`) reports `delivered` with `turn: exclusive` (`shared` for steer into a running turn) and `execution running`; no evidence within 10 s reports `unknown` and it is never re-sent.
5. The model answers with `fleetly_reply` (`task_id`, `text`, or `status: declined` plus `reason`). If the turn ends without a reply, the final text is reported `captured` (exclusive turns only; a steered, shared turn is never captured). Turn end reports `execution succeeded`, `failed` (model error) or `cancelled` (Esc). A reply to a task also wakes its sender: it arrives as `[fleetly] Reply from <alias> (id ..., to task ...)`.
6. Tools for the model: `fleetly_reply`, `fleetly_send_message`, `fleetly_list_sessions`, `fleetly_message_status`, `fleetly_receive_messages`, `fleetly_ack_message`, `fleetly_session_mode` (`accept`, `mailbox_only`, `closed`); the `fleetly_` prefix keeps them apart from another extension's tools, which OMP does not namespace. The bridge adds `parent_id` (the fleetly message whose turn is open, never chosen by the model) and the idempotency key.
7. `session_switch` / `session_clear` (`/new`, `/clear`, resume): `close`, then register again. `session_shutdown`: open tasks report `execution unknown` and the session is closed.

One task is active per session at a time. The task asks for the same tool approvals as typed input; in `always-ask` mode the `fleetly_reply` call itself prompts once.

### Interrupts

After a turn ends with `stopReason: aborted` (Esc), the bridge holds back: it does not claim new work and releases a claim it was holding, until the user submits input again. Heartbeats report `activity: paused`. The task is reported `execution cancelled` and is never relaunched. In omp 19.4.10 a single Ctrl-C does not interrupt a running turn; a double Ctrl-C exits omp, which closes the session.

### Durability

Message text travels only in HTTP bodies, never in argv or logs. `fleetly_send_message` and `fleetly_reply` carry an idempotency key and go through a retry queue: if the gateway is unreachable the call is saved as a `0600` JSON file under `$FLEETLY_STATE_DIR` (default `~/.local/state/fleetly/omp-outbox`; just the tool name, its body and the omp session id, never a token) and resent with backoff (capped at 5 minutes) until accepted, refused for good, or 7 days pass. It survives omp restarts and is resent only by the same omp session. Attempt reports (they need the verifier and the session token, which are never written to disk) are retried in memory only.

## Tests

```sh
cargo build                          # repo root: the tests run the real target/debug/fleetly
bun test test/unit                   # client/config/outbox/compat logic; the bridge against the real server with a fake omp host
bun test test/integration --timeout 240000   # real omp TUI in tmux + real `fleetly serve` + scripted fake LLM
```

The server is the real binary (copied first, so a concurrent build cannot change it) on an ephemeral port with a temp data dir and a temp `config.toml`; the installation token comes from `fleetly token create`. The integration test copies the extension into a temporary `~/.omp/agent/extensions`, points omp at a fake OpenAI-compatible provider (no model usage, no credentials) and removes its tmux server, processes, server and temp dirs at the end. Needs `omp`, `tmux` and `bun` in PATH.

## Known limits

- Attachments are not handled: a message that carries some is delivered with a line saying so. `fleetly_send_message` and `fleetly_reply` have no attachment argument.
- `execution awaiting_approval` is not reported (omp exposes no event for the approval prompt); the session reports `busy`.
- A `fleetly_send_message` saved in the outbox returns no `message_id` to the model (it only learns it was queued).
- Capture attributes the final text to the task only when a turn started after the task was sent.
- `FLEETLY_CLAIM_WAIT_MS` and `FLEETLY_HEARTBEAT_MS` exist only to speed up tests.
