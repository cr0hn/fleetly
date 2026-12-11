# Security policy

## Reporting a vulnerability

Please do not open a public issue. Use GitHub private vulnerability reporting:
<https://github.com/cr0hn/fleetly/security/advisories/new>.

You will get an answer as soon as possible. Fixes go out in a new release and the advisory is
published after it.

## Threat model in short

- One server, one owner. Access is by revocable installation tokens; each bridge gets a session
  token bound to its session. The server derives the sender from the token. Tokens are stored
  hashed.
- The server listens on loopback by default. Any other exposure (Tailscale, a reverse proxy with
  TLS) is the operator's choice; bridges refuse plain HTTP to non-loopback hosts unless told
  otherwise.
- Local sockets (the Claude Code inbox socket, the Codex app-server socket) trust everyone running
  as the same OS user. Anything that runs as that user can already read the agent's files; fleetly
  does not try to defend against it.
- Message text, attachment bytes and tokens never appear in logs, audit events, error messages or
  process arguments. Bodies are deleted after collection or after the retention period, with
  SQLite `secure_delete` on.
- There is no telemetry and no outbound traffic except the bridge calling its configured server.

- A received task runs with the permission mode of the TARGET session. If the target runs with
  `--dangerously-skip-permissions`, `--yolo` or any auto-approve mode, the task executes without
  prompts. That includes a task caused by prompt injection in another session: `fleetly setup`
  auto-approves `send_message` (owner decision), so the sender side does not prompt either.
- Known limitation: on a shared multi-user machine, while the owner's server is stopped, another
  local user can listen on the loopback port and receive a bridge's installation token and task
  texts. Use single-user machines for now. Out of scope for v0.1.0.

Out of scope: a compromised OS account of the owner, and the security of the harnesses themselves.
