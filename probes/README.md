# Initial feasibility probes

Checked on 2026-12-09, macOS arm64; Codex CLI 0.173.0, Claude Code 2.1.339 and Oh My Pi 19.4.5. The versions are observations from this machine, not guarantees for later versions.

## Run

```sh
cargo test --manifest-path probes/rust-mcp/Cargo.toml
python3 probes/protocol_probe.py
python3 -m unittest discover -s probes -p 'test_*.py' -v
```

The probe starts its own processes with a temporary HOME and temporary configuration directories; it does not use existing sessions and does not request model responses. Codex receives `initialize`, `initialized` and `thread/loaded/list`; OMP receives `get_state` with a model selected only to start up. The test suppresses protocol output that could contain local details. Requires `codex` and `omp` installed in PATH. SQLite uses a temporary database.

## Observed results

**Update:** later probes exist with real sessions and models; they are not part of the public repository. The table below describes only these original probes.

| Experiment | Result | What it does not demonstrate |
| --- | --- | --- |
| Rust SDK `rmcp` 3.13.0: in-memory client-server negotiation | Passes with Tokio and duplex transport | It does not prove HTTP, OAuth, compatibility with real clients or the security of the dependencies. |
| Codex app-server: initialization and listing of loaded threads | Passes in an isolated process | Access to the open desktop session, nor sending jobs or execution. |
| OMP RPC: `ready` and `get_state` | Passes with an ephemeral session and no model call | Delivery to the TUI, nor automatic activation or reply. |
| SQLite: commit, reopen, request uniqueness and conditional transition | Passes | Power loss, volume loss, the Rust implementation, nor real concurrency. |
| Claude Channels | Untested | There is no local channel installed and no test session started. The documentation describes a specific MCP integration, not a guarantee that the installed version supports any channel without configuration. |
| ChatGPT and Gemini | Untested | Neither compatibility nor automatic activation. |

Codex must keep stdin open until it receives each response: sending all the requests and closing immediately produced only the response to `initialize`, so the probe keeps the process connected. OMP without configuration or a selected model does not start; explicitly selecting an existing model allows checking RPC without credentials or sending a prompt.

## Next battery needed

In sessions **created for testing**, with isolated configuration and synthetic messages, run the six routes Codex↔Claude, Codex↔OMP and Claude↔OMP. For each direction: waiting session, busy session, two sessions with the same alias, correlated reply, disconnection and restart, permissions and denied approval. Record version, interface type, configuration, startup evidence, result and limitations, without storing prompts or secrets. An accepted queue does not prove that the recipient worked. A session created or resumed separately does not prove control of the original interactive session.

- Codex: test `codex queue` and, if applicable, the same app-server as the TUI; the success of `--resume` must be verified separately. [Reference](https://developers.openai.com/codex/cli/reference), [app-server](https://developers.openai.com/codex/app-server).
- Claude Code: test a stdio MCP channel with the `claude/channel` capability and `notifications/claude/channel`; verify the requirements and enablement of own channels in the version and account. [Reference](https://code.claude.com/docs/en/channels-reference).
- Oh My Pi: load an extension in the TUI, test `triggerTurn` and `steer` in isolated turns and measure correlation. [Extensions](https://github.com/can1357/oh-my-pi/blob/main/docs/extensions.md).

These tests have not been run end to end. See also the detailed matrix and acceptance criteria in [design-plan.md](../docs/design-plan.md).
