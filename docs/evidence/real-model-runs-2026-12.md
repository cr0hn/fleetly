# Real-model cross-harness runs, 2026-12-10

## Run 4 (commit bcb3463): Codex alias fix confirmed, claude -> codex verified from the literal name, real demo recorded

Setup as in Run 2/3: snapshot `fleetly` from bcb3463, own port and data dir, Codex isolated with `CODEX_HOME` (installed with `fleetly setup`, temp HOME only for the token copy), Claude with the owner's login and only `--mcp-config <tmp>/mcp.json --strict-mcp-config --settings <tmp>/settings.json` in a new temp dir; real directories `claude-a` and `codex-a` under a short path. Both TUIs ran side by side in one tmux window (private socket) recorded with asciinema 3.2.1. Versions: Claude Code 2.1.345 (Opus 5.5), codex-cli 0.173.0 (GPT-6.2-Sol), asciinema 3.2.1, agg 1.9.0.

- **Alias recheck: fixed.** After one warm-up turn (`WARM-C1`; the auto title became `Reply with WARM-C1`), `fleetly status` showed the alias `<host>/codex/codex-a` right after the turn and again more than 13 minutes later, idle. It never changed to the title (Run 3 saw the drift within minutes).
- **claude -> codex addressing `codex-a` by name: verified.** Prompt typed in Claude: "Ask codex-a, through fleetly, to reply with the word PINEAPPLE-R2D5. Don't poll for it: just tell me what it answers when it replies."
  - Claude: `list_sessions(alias="codex-a")` returned the one session, then `send_message`; no polling call followed in that turn (transcript: `ToolSearch`, `list_sessions`, `send_message`, then a text reply).
  - Target woke by itself: Codex TUI showed `[fleetly] Task from claude-a (id 01a264ac-c9f3-...). Reply with the word PINEAPPLE-R2D5.` and called `fleetly.fleetly_reply`.
  - Correlated reply: the reply id `01a264ac-d669-...` is "to your task 01a264ac-c9f3-..." (shown in Claude).
  - Sender woke without polling: Claude started a new turn `Another Claude session sent a message: [fleetly] Reply from <host>/codex/codex-a ... PINEAPPLE-R2D5` and answered `codex-a replied: PINEAPPLE-R2D5`. The wake turn made no fleetly tool call.
- A first attempt (nonce `PINEAPPLE-Q7X3`, prompt without "don't poll") also worked end to end, but Claude, fast and eager, polled with `receive_messages`/`message_status` in its own turn, so it does not show the wake of the sender. It is not the recorded one (not kept).
- Observations, not fixed: (1) a killed session stays listed as `unknown` (same alias) for 15+ minutes; after a Claude restart two sessions `claude-a` were listed, the target `codex-a` stayed unique. (2) A brief `Sessions: 0` from `fleetly status` right after both TUIs started, then both showed up. (3) `fleetly status` logged once `admin socket: connection from another user refused`. (4) The wake text is long (peer-message warning added by Claude Code) and takes most of the Claude pane.
- Demo: `assets/demo.cast` (asciinema v3, 120x34, 2 s idle limit at record time) and `assets/demo.gif` (agg, github-light, font 16, 1.3x, 1.5 s idle limit, about 25 s, 0.4 MB); `assets/demo-poster.png` is the last frame of the GIF. The Remotion recreation (`video/`) was removed. The recording shows the machine hostname inside Claude's own output.
- Quota used: Codex 2 turns (warm-up, task) + 1 (first attempt) = 3; Claude 4 (one accidental, typed a command into the prompt; the first attempt; the recorded ask and the wake). About 7 to 8 model turns.
- Cleanup: server, bridges, Claude and Codex (TUI and daemon) stopped by their own PIDs; tmux servers `-L flreal` and `-L flrec` killed and sockets removed; temp dir and symlink removed; the Claude transcript folder for the temp dir deleted; the `~/.claude.json` trust entry for the temp work dir removed. `~/.claude/settings.json` and `~/.codex/config.toml` sha256 unchanged.

## Run 3 (alias recheck, commit dca513b): incomplete, alias fix not confirmed for Codex

Setup as in Run 2 (snapshot `fleetly` from dca513b, own port and data dir, temp HOME for Codex and omp installed with `fleetly setup`, Claude with the owner's login and flags only, directories named `claude-a`, `codex-a`, `omp-a`). Versions: Claude Code 2.1.345 (Opus 5.5), codex-cli 0.173.0 (isolated daemon 0.177.1, GPT-6.2-Sol), omp 19.4.11 (GLM-5.4).

- Warm-up (2 model turns, one each in Codex and omp, synthetic words `WARM-C1`, `WARM-O1`): right after the turns `fleetly status` showed `codex/codex-a` and `omp/omp-a`.
- Some time later (minutes, idle) `fleetly status` showed the Codex session alias as `Reply with WARM-C1`, the auto thread title. The omp alias stayed `<host>/omp/omp-a`. So the stability fix holds for omp in this check, but **Codex alias drift is still present** (the title arrives after the turn, so an immediate check passes and a later one fails).
- claude -> codex and codex -> omp: **not run**. The termrec MCP server stopped answering (`recording_start`, `recording_status`, `window_capture` and `terminal_read` each hung for the 1800 s tool limit, about 2.5 h lost), so the TUIs could not be driven. Screen permission was granted (`screen_permission` returned `granted: true`); the failure is in termrec itself, not in a missing permission. `screencapture -v -l` produced no file either.
- Demo GIF `assets/demo.gif`: **not produced** (no recording was made).
- Quota used: 2 model turns.
- Cleanup: serve, bridges, Claude, Codex (TUI and daemon), omp (TUI and daemons) and the temp shells stopped by their own PIDs; temp dir and `/private/tmp/flr3` removed; the `~/.claude.json` trust entry for the temp work dir removed; no Claude transcript folder existed (no Claude turn). `~/.claude/settings.json` and `~/.codex/config.toml` sha256 unchanged.

## Run 2: all 6 directions verified (commit 1764c62)

Setup: snapshot `fleetly` built from 1764c62, `fleetly serve` on loopback (own data dir, own port), one installation token, three new sessions `claude-a`, `codex-a`, `omp-a` in their own temp working dirs. Surface: interactive TUI in a real terminal window (termrec), default start (plain `codex`, plain `omp`, `claude --name claude-a`; no tmux). Codex and omp ran with a temp HOME (and `PI_CODING_AGENT_DIR` for omp), installed with `fleetly setup --harness codex --harness omp`; only Codex `auth.json` and omp `agent.db` were copied. Claude Code used the owner's real login but fleetly was passed only by flags (`--mcp-config ... --strict-mcp-config --settings ...` with the same allow list `fleetly setup` writes), in a new temp dir.
Versions: Claude Code 2.1.345 (Opus 5.5), codex-cli 0.173.0 (isolated daemon auto-installed 0.176.0, model GPT-6.2-Sol), omp 19.4.11 (GLM-5.4). Prompts: natural, synthetic, one nonce each; nothing typed in a target; no one asked to poll.

| Direction | Result | Target woke itself | Reply correlated (DB) | Sender woken by reply, exact nonce |
| --- | --- | --- | --- | --- |
| codex -> claude | verified | Yes, `Another Claude session sent a message: [fleetly] Task from ...` | task `delivered/succeeded`; reply `in_reply_to`=task, `reply_status=answered`, `delivered` | Yes, Codex turn `[fleetly] Reply from claude-a ... PINEAPPLE-X7K2` |
| claude -> codex | verified (alias caveat) | Yes, `[fleetly] Task from claude-a (id ...)` header in Codex TUI | same pattern, `answered` | Yes, Claude new turn with `PINEAPPLE-M4Q9` |
| claude -> omp | verified | Yes, `fleetly.task` block in omp TUI | same pattern, `answered` | Yes, `PINEAPPLE-R5T8` |
| omp -> claude | verified | Yes | same pattern, `answered` | Yes, omp new turn from `[fleetly] Reply from claude-a ... PINEAPPLE-V3H6` |
| codex -> omp | verified (alias caveat) | Yes | same pattern, `answered` | Yes, `PINEAPPLE-D8W1` |
| omp -> codex | verified (alias caveat) | Yes | same pattern, `answered` | Yes, `PINEAPPLE-K9L2` |

DB at the end: 6 tasks `delivery_state=delivered, execution_state=succeeded` and 6 replies (`delivered`, `reply_status=answered`, `in_reply_to` set); server log: no warnings or errors apart from the startup note that the new data dir permissions were tightened. In every direction the target's reply was a `fleetly_reply` call and the sender's follow-up was a turn started by the reply notification, not by receive polling. In codex -> claude and codex -> omp Codex also called `message_status` in its own turn before the reply arrived; the reply itself still arrived as a separate self-started turn.

Fixes confirmed: omp now claims by itself (claude -> omp, codex -> omp, and omp-received tasks all started without the model polling); a bare name resolved while unique (`omp-a` in claude -> omp); the Codex long-socket case did not come up.

### Findings still open

1. Alias drift (Codex and omp). Both harnesses' alias changes to the auto thread title after the first turn: Codex became `Ask claude-a for PINEAPPLE-X7K2`, omp became `PINE: Ask claude-a for PINEAPPLE-V3H6 reply`. Asking for `codex-a` or (later) `omp-a` gave an empty `list_sessions(alias=...)` / HTTP 404. claude -> codex stopped to ask the user which session (Claude's own question, the user picked the only Codex session); codex -> omp and omp -> codex used the only session of that harness by themselves. The "verified (alias caveat)" rows were therefore completed against the only session of the harness, not against the literal name. Suspects: alias update from the thread/session title in `src/bridge/codex/bridge.rs` and `alias()` in `bridges/omp/extension/bridge.ts`. Directory-name aliases do not survive the first titled turn.
2. Codex bridge does not receive `CODEX_HOME`: Codex does not forward it to the MCP server env, so the bridge looked in `$HOME/.codex` and the first attempt failed with `this bridge is not bound to a Codex thread yet: no handshake ... (codex socket i/o ...)`. Any setup that relies on `CODEX_HOME` (isolation, non-default home) breaks silently; the run worked after making `$HOME/.codex` the real Codex home. Suspect: socket path resolution in `src/bridge/codex/` (uses HOME, not CODEX_HOME). One failed Codex turn was spent on this.
3. After running the bridge under `HOME=<temp>`, Codex only works once the daemon `packages/.../current` symlink points inside the new home (test artifact of moving the dir; not a product bug).

### Approval prompts seen

None for fleetly tools in any TUI. Claude Code asked once for folder trust of the new temp dir (answered Yes; this wrote a project entry to `~/.claude.json`, see below). Claude also showed its own multiple-choice question (not a permission prompt) when `codex-a` did not exist. omp showed its first-run setup wizard (accepted defaults). No other prompt.

### Evidence excerpts

- Codex TUI: `[fleetly] Task from claude-a (id 01a26222-6a3a-...). Reply with fleetly_reply.` then `Called fleetly.fleetly_reply`.
- Claude TUI: `[fleetly] Reply from Warning-RansomWare-detected.local/omp/omp-a (id ...) to your task ... PINEAPPLE-R5T8` as a new turn.
- omp TUI: `fleetly.task` block, `fleetly_reply` call, later `[fleetly] Reply from claude-a ... PINEAPPLE-V3H6` as a new turn.

### Quota used

About 16 model turns (6 directions at 2 to 3 turns each plus one failed Codex bind attempt and Claude's extra clarification turn).

### Cleanup and isolation

Sessions closed, server and Codex daemons stopped by their own PIDs, temp dirs and symlink removed, the new Claude transcript folder deleted. `~/.claude/settings.json` and `~/.codex/config.toml` unchanged (sha256 and mtime). `~/.claude.json` changed: Claude Code wrote a trust entry for the temp dir (and other live Claude sessions on this Mac also write to it); the entry was not removed.

---

## Run 1 (superseded by Run 2): first real-model cross-harness run, 2026-12-10

Setup: snapshot `fleetly 0.1.0` server on loopback (own data dir, own port), one installation token, three new sessions
(`claude-a`, `codex-a`, `omp-a`) each in its own temp working dir and its own temp HOME, installed with `fleetly setup`
exactly as a user would. Surface: interactive TUI in a real terminal window (termrec), default start (no tmux, no flags except
`claude --name claude-a`; omp with `--approval-mode=always-ask`). Real models: Claude Code (Opus 5.5, Max), Codex (GPT-6.1 Terra low), omp (GLM-5.4).
Versions: Claude Code 2.1.341, codex-cli 0.173.0 (isolated daemon auto-installed 0.175.0), omp 19.4.10. Prompts were natural, synthetic, one nonce each.
Real `~/.claude`, `~/.codex`, `~/.omp` were not used (checked unchanged afterwards).

## Result per direction

| Direction | Result | Evidence |
| --- | --- | --- |
| claude -> codex | not run (blocked) | Claude TUI could not authenticate: see "Claude auth" below |
| codex -> claude | blocked (wake verified, no model) | The task woke the idle Claude session by itself (screen: `Another Claude session sent a message: [fleetly] Task from <codex alias> ... Reply with fleetly_reply.`), DB: `delivered`/`succeeded` (execution `running` -> `succeeded` in attempt_events) but the model call failed with `OAuth token revoked`, so no reply, no `in_reply_to` row |
| claude -> omp | not run (blocked) | same Claude auth block |
| omp -> claude | not run (blocked) | same Claude auth block |
| codex -> omp | failed | Codex sent the task (`message_status` accepted); row stayed `delivery_state=pending, execution_state=unobserved, attempt=0` for 10+ minutes while omp-a showed `online idle [wake_idle]`; omp never started a turn |
| omp -> codex | verified (see caveat) | omp called `fleetly_send_message`; Codex TUI started a turn by itself showing `[fleetly] Task from <omp alias> (id ...c10150). Reply with fleetly_reply.`, called `fleetly.fleetly_reply`; DB: task `delivered/succeeded`, reply row `in_reply_to=c10150`, `reply_status=answered`, `delivered`; omp displayed `The session replied with exactly: PINEAPPLE-O2C3` |

Caveat for omp -> codex: omp obtained the reply by calling `fleetly_receive_messages` and `fleetly_ack_message` in its own turn (audit events 20-25: `begin_dispatch`, `report_delivered`, `report_execution`, `accept_reply`, `ack_message`). A reply that wakes an idle omp session on its own was not observed. Combined with the codex -> omp failure, the omp bridge never claimed anything by itself in this run.

## Failures and diagnoses

1. Claude auth (blocked, not a fleetly bug). On this Mac Claude Code keeps its login in the keychain. `~/.claude/.credentials.json` is a stale file (Nov 25, expired, ~15 days). Copying it into a temp config makes every turn fail with `OAuth token revoked - Please run /login`. No other auth material was tried, nothing was refreshed or changed in the real config.
2. Codex bridge `this bridge is not bound to a Codex thread yet`. First Codex start used `HOME=<long scratch path>`; the control socket path `<HOME>/.codex/app-server-control/app-server-control.sock` exceeds the 104-byte unix socket limit (`AF_UNIX path too long` reproduced by hand), so the bridge never connected to the daemon (`lsof` of the bridge showed no connection) and the session never appeared in `fleetly status`. Documented limit (README Codex section), but the failure is silent: the bridge neither registers nor logs a reason, and the model only sees "not bound". Suspect: `src/bridge/codex/bridge.rs:407` `bind_loop` swallows `codex()` connect errors, and `src/bridge/codex/rpc.rs:80` `UnixStream::connect`. Re-run with a short HOME symlink (`/private/tmp/fx`) worked.
3. Codex alias drift. The Codex session registered as `<host>/codex/codex-a` and, after its first turn, its alias became the thread title (`Ask Claude-a for reply`). Likewise omp's alias is `<host>/omp/omp-a`, so asking for "omp-a" / "codex-a" matches nothing exactly (omp's model flagged it and picked the only Codex session). README says Codex/OMP derive the alias from the directory name. Suspects: alias derivation in `src/bridge/codex/bridge.rs` (thread name) and `bridges/omp/extension/bridge.ts` `alias()`.
4. omp never claims (codex -> omp). The extension loaded (session registered, heartbeats, `wake_idle`), no extension errors in omp logs, but no claim ever reached the server for omp-a until the model itself polled. Not diagnosed further (no model-free repro done). Suspect: the claim loop in `bridges/omp/extension/bridge.ts:297` (`loop`: `manualReason || paused || tasks.size > 0` all skip claiming; `paused` is described as "user interrupted"). The server log has no claim lines at all, also for Claude, so server logging cannot tell a quiet poll from no poll.

## Approval prompts

None appeared in any of the three TUIs for fleetly tools (setup auto-approval worked: `fleetly.*` calls in Codex ran without prompt, `fleetly_*` in omp ran without prompt). No other prompt appeared.

## Quota used

About 7 model turns: Codex 3 (first failed bind attempt, 2 real), omp 1 plus its follow-up, Claude 2 failed (auth).
