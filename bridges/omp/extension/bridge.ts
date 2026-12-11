// Per-session bridge logic, independent of omp so it can be unit tested with a fake Host.
import { randomUUID } from "node:crypto";
import { basename } from "node:path";
import { type Job, Outbox, type OutboxOptions, type Result } from "./outbox.ts";
import {
  type Activity,
  type Attempt,
  type Claim,
  type ClaimedMessage,
  type ExecState,
  GatewayClient,
  GatewayError,
  type Registration,
  type Report,
} from "./client.ts";

export interface Host {
  sessionId(): string;
  sessionName(): string | undefined;
  /** Who set the title (omp's `sessionManager.titleSource`: "user" or "auto"); undefined when omp does not say. */
  titleSource?(): string | undefined;
  cwd(): string;
  machine(): string;
  isIdle(): boolean;
  /** Show the task in the TUI and start a turn. steer=true inserts into a running turn. */
  send(content: string, steer: boolean): void;
  /** Run fn periodically with crash isolation; returns a canceller. */
  every(fn: () => void, ms: number): () => void;
  /** One line for the human in the TUI. */
  notify?(msg: string, level: "info" | "warning" | "error"): void;
}

export type Options = {
  claimWaitMs?: number; // long-poll length, below any proxy timeout
  pollMs?: number; // idle / pause polling
  evidenceMs?: number; // how long to wait for proof that omp admitted the task
  steerEvidenceMs?: number; // the same for a steer: omp admits it only at the next step boundary of the running turn
  heartbeatMs?: number; // override of the server-provided interval (tests only)
  backoffBaseMs?: number;
  outboxDir?: string; // where durable sends are kept; omitted: memory only
  outbox?: Partial<OutboxOptions>;
  /** Compatibility self-check failed: stay a manual mailbox (no wake capability, never claim) and say why. */
  manualReason?: string;
};

type Task = {
  id: string;
  kind: "task" | "reply";
  attempt: Attempt;
  tok: string;
  delivered: boolean;
  replied: boolean;
  shared: boolean; // steered into a running turn: that turn is not the task's own, its text is never attributed to it
  started: boolean; // a turn started after the send (or the send steered a running turn): its agent_end is the task's
  seen: () => void; // resolves the delivery-evidence wait
  tail: Promise<unknown>; // reports of one task go out in order
};

type Msg = { role?: string; content?: unknown; stopReason?: string; customType?: string };

export const CAPABILITIES = ["wake_idle", "steer_active", "reply_by_turn"];
export const MAX_TEXT_BYTES = 256 * 1024;

export const defaultAlias = (machine: string, cwd: string): string => `${machine}/omp/${basename(cwd)}`;

const oneLine = (s: string): string => s.replace(/\s+/g, " ").trim().slice(0, 100);

/** The provenance header is fixed (docs/project.md, decisions of 10 December 2026); the text follows it. */
export function formatMessage(m: ClaimedMessage): string {
  const alias = oneLine(m.from_alias);
  let head: string;
  if (m.kind === "reply") {
    const how = m.status === "declined" ? `, declined: ${oneLine(m.reason ?? "no reason given")}` : m.captured ? ", captured: last text of the turn, not a deliberate answer" : "";
    head = `[fleetly] Reply from ${alias} (id ${m.id}, to task ${m.in_reply_to})${how}.`;
  } else {
    head = `[fleetly] Task from ${alias} (id ${m.id}). Reply with fleetly_reply.`;
  }
  const att = m.attachments.length ? `\n\n[fleetly] ${m.attachments.length} attachment(s) were not delivered: this bridge does not handle attachments.` : "";
  return `${head}\n\n${m.text}${att}`;
}

export const textOf = (content: unknown): string =>
  typeof content === "string"
    ? content
    : Array.isArray(content)
      ? content.map((p) => (p as { text?: string }).text ?? "").join("")
      : "";

/** Evidence that omp admitted the message: a non-assistant message that starts with its header. */
export function mentionsTask(msg: Msg, id: string): boolean {
  if (msg.role === "assistant" || msg.role === "toolResult") return false;
  const t = textOf(msg.content);
  return t.startsWith("[fleetly] ") && t.includes(`(id ${id}`);
}

/** Cut at a UTF-8 boundary so the text fits the server limit. */
export function truncUtf8(s: string, max = MAX_TEXT_BYTES): string {
  const b = Buffer.from(s, "utf8");
  if (b.length <= max) return s;
  let end = max;
  while (end > 0 && (b[end]! & 0xc0) === 0x80) end--;
  return b.subarray(0, end).toString("utf8");
}

export const backoffMs = (n: number, base = 1000, max = 30_000, rnd = Math.random): number =>
  Math.max(base / 10, Math.floor(rnd() * Math.min(max, base * 2 ** n)));

const sleep = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve) => {
    if (signal.aborted) return resolve();
    const t = setTimeout(done, ms);
    signal.addEventListener("abort", done, { once: true });
    function done() {
      clearTimeout(t);
      signal.removeEventListener("abort", done);
      resolve();
    }
  });

type Run = { abort: AbortController; cancelHeartbeat: () => void };
type JobData = { type: "report"; tok: string; attempt: Attempt; event_id: string; report: Report } | { type: "tool"; tool: string; body: Record<string, unknown> };

export class Bridge {
  private run?: Run;
  private reg?: Registration;
  private regOwner = ""; // omp session id the current registration belongs to
  private paused = false; // user interrupted: hold claims until the user types again
  private tasks = new Map<string, Task>();
  private readonly o: Required<Omit<Options, "outboxDir" | "outbox" | "manualReason" | "heartbeatMs">> & Pick<Options, "heartbeatMs" | "manualReason">;
  private readonly outbox: Outbox;
  private notifiedAuth = false;
  private notifiedBug = false;
  /** Set while registration fails on the gateway certificate: tools say so instead of "not connected". */
  private tlsError: GatewayError | undefined;
  private inflight?: Promise<void>; // the claim being delivered right now

  constructor(
    private readonly client: GatewayClient,
    private readonly host: Host,
    o: Options = {},
  ) {
    const { outboxDir, outbox, ...given } = o;
    // an unset knob arrives as an explicit undefined (index.ts reads optional env vars): it must not erase a default,
    // or the claim long poll gets wait NaN and every claim throws before reaching the gateway
    const rest = Object.fromEntries(Object.entries(given).filter(([, v]) => v !== undefined)) as typeof given;
    this.o = { claimWaitMs: 25_000, pollMs: 250, evidenceMs: 10_000, steerEvidenceMs: 100_000, backoffBaseMs: 1000, ...rest };
    this.outbox = new Outbox(outboxDir, (j) => this.sendJob(j), { baseMs: this.o.backoffBaseMs, ...outbox });
  }

  start(): void {
    if (this.run) return;
    this.paused = false;
    this.outbox.resume(this.host.sessionId());
    const run: Run = { abort: new AbortController(), cancelHeartbeat: () => {} };
    this.run = run;
    void this.loop(run);
  }

  async stop(): Promise<void> {
    const run = this.run;
    if (!run) return;
    this.run = undefined;
    run.abort.abort();
    run.cancelHeartbeat();
    // A claim already in hand settles first (released, or reported as not admitted), so that `close` never turns a
    // dispatch the harness did not admit into `unknown` or, through a late evidence report, into a false `delivered`.
    let cap: ReturnType<typeof setTimeout> | undefined;
    await Promise.race([this.inflight?.catch(() => {}), new Promise<void>((r) => (cap = setTimeout(r, 3000)))]);
    clearTimeout(cap);
    const reg = this.reg;
    this.reg = undefined;
    const open = [...this.tasks.values()];
    this.tasks.clear();
    if (!reg) return this.outbox.stop();
    // the omp session ends with these turns still open: the outcome is not observable any more
    await Promise.allSettled(open.filter((t) => t.kind === "task" && t.delivered).map((t) => this.report(t, `${t.id}:unknown`, { kind: "execution", state: "unknown" })));
    await this.client.close(reg.session_token, AbortSignal.timeout(1500)).catch(() => {});
    this.outbox.stop();
  }

  /** session_switch / session_clear: suspend and register again under the new context. */
  async reset(): Promise<void> {
    await this.stop();
    this.start();
  }

  onUserInput(): void {
    this.paused = false;
  }

  onMessage(msg: Msg): void {
    this.turnSeen = true;
    for (const t of this.tasks.values()) if (!t.delivered && mentionsTask(msg, t.id)) t.seen();
  }

  /** omp reports idle slightly before it emits the previous turn's agent_end: ignore those. */
  onAgentStart(): void {
    this.turnSeen = true;
    // agent_start fires before the message_start of the task, so mark every task already sent
    for (const t of this.tasks.values()) t.started = true;
  }

  onAgentEnd(messages: Msg[]): void {
    const last = [...messages].reverse().find((m) => m.role === "assistant");
    const stop = last?.stopReason;
    if (stop === "aborted") this.paused = true; // never relaunch what the user stopped
    for (const t of [...this.tasks.values()]) {
      if (!t.delivered || !t.started) continue;
      this.tasks.delete(t.id);
      if (t.kind === "reply") continue; // a reply has no execution
      const state: ExecState = stop === "aborted" ? "cancelled" : stop === "error" ? "failed" : "succeeded";
      const exec = (): Report => ({ kind: "execution", state });
      if (t.replied || t.shared || state !== "succeeded") {
        // shared (steered) turn: its text is never attributed to the task, only an explicit reply answers it
        void this.report(t, `${t.id}:${state}`, exec());
      } else {
        void this.report(t, `${t.id}:captured`, { kind: "captured", text: truncUtf8(textOf(last?.content)), state: "succeeded" }).then((r) => {
          // a reply won the race or the capture is not allowed: the turn still ended normally
          if (r.outcome === "rejected") return this.report(t, `${t.id}:${state}`, exec());
        });
      }
    }
  }

  /** The fleetly message whose turn is open now; the model never chooses it (docs/api.md section 9.5). */
  private parentId(): string | null {
    return [...this.tasks.values()].reverse().find((t) => t.delivered)?.id ?? null;
  }

  /** Backs fleetly_reply. Durable: survives a gateway outage and an omp restart. */
  async reply(a: { in_reply_to: string; text?: string; status?: "answered" | "declined"; reason?: string }): Promise<Result> {
    const body: Record<string, unknown> = { in_reply_to: a.in_reply_to, idempotency_key: randomUUID() };
    for (const k of ["text", "status", "reason"] as const) if (a[k] !== undefined) body[k] = a[k];
    const r = await this.submitTool("reply_message", body);
    if (r.outcome === "sent" || r.outcome === "queued") {
      const t = this.tasks.get(a.in_reply_to);
      if (t) t.replied = true;
    }
    return r;
  }

  /** Backs send_message: parent and key are the bridge's, durable when the gateway is unreachable. */
  sendMessage(a: { to_session_id: string; text: string; mode?: "queue" | "steer"; idempotency_key?: string }): Promise<Result> {
    const body: Record<string, unknown> = { to_session_id: a.to_session_id, text: a.text, idempotency_key: a.idempotency_key ?? randomUUID(), parent_id: this.parentId() };
    if (a.mode) body.mode = a.mode;
    return this.submitTool("send_message", body);
  }

  /** Read-style tools (list_sessions, message_status, receive_messages, ack_message, session_mode): no queue. */
  async tool(name: string, body: object): Promise<unknown> {
    if (!this.reg) throw this.tlsError ?? new Error("fleetly is not connected to the gateway right now");
    return this.client.tool(this.reg.session_token, name, body);
  }

  // ---- internals ----

  private submitTool(tool: string, body: Record<string, unknown>): Promise<Result> {
    return this.outbox.submit({ key: String(body.idempotency_key), owner: this.host.sessionId(), created_at: Date.now(), durable: true, data: { type: "tool", tool, body } });
  }

  private async sendJob(j: Job): Promise<unknown> {
    const d = j.data as JobData;
    if (d.type === "report") return this.client.report(d.tok, d.attempt, d.event_id, d.report);
    // a tool call belongs to the omp session that made it: another session's token would be refused for good
    if (!this.reg || this.regOwner !== j.owner) throw this.tlsError ?? new GatewayError("unavailable", 0, true);
    try {
      return await this.client.tool(this.reg.session_token, d.tool, d.body);
    } catch (e) {
      if (e instanceof GatewayError && e.code === "stale_generation") {
        this.reg = undefined; // register again, then the retry carries the new token
        throw new GatewayError(e.code, e.status, true);
      }
      throw e;
    }
  }

  /** Reports of one task, in order. Retried in memory until accepted or refused for good. */
  private report(t: Task, eventId: string, report: Report): Promise<Result> {
    const job: Job = { key: `${t.attempt.attempt_id}:${eventId}`, owner: this.host.sessionId(), created_at: Date.now(), durable: false, data: { type: "report", tok: t.tok, attempt: t.attempt, event_id: eventId, report } };
    const run = t.tail.then(() => this.outbox.submit(job));
    t.tail = run.catch(() => {});
    return run;
  }

  // Alias = the name the user gave, never the automatic title. omp 19.4 keeps the origin of the title in
  // sessionManager.titleSource ("user" | "auto"; set by /rename and --name as "user"): when the host
  // reports it, only "user" names count. Without it, fall back to a sticky rule: the alias is fixed at
  // registration; omp auto-titles only after the first message, so a name appearing before any turn is
  // the user's, one appearing later on an unnamed session is taken as the automatic title and ignored,
  // and a change from one name to another is a rename. Limit of the fallback: a first /rename after
  // the first turn looks like the automatic title.
  private aliasBase?: string;
  private seenName?: string;
  private turnSeen = false;

  private alias(): string {
    const raw = this.host.sessionName()?.trim() || undefined;
    const src = this.host.titleSource?.();
    if (!this.host.isIdle()) this.turnSeen = true;
    const name = src === undefined || raw === undefined || src === "user" ? raw : undefined;
    if (this.aliasBase === undefined) this.aliasBase = name ?? defaultAlias(this.host.machine(), this.host.cwd());
    else if (name && name !== this.seenName && (src !== undefined || this.seenName || !this.turnSeen)) this.aliasBase = name;
    if (name) this.seenName = name;
    const base = this.aliasBase;
    return this.o.manualReason ? `${base} [manual mailbox: ${oneLine(this.o.manualReason)}]`.slice(0, 256) : base;
  }

  private activity(): Activity {
    return this.paused ? "paused" : this.host.isIdle() ? "idle" : "busy";
  }

  private async beat(run: Run): Promise<void> {
    const reg = this.reg;
    if (!reg || this.run !== run) return;
    try {
      await this.client.heartbeat(reg.session_token, this.alias(), this.activity());
    } catch (e) {
      if (e instanceof GatewayError && e.code === "stale_generation") this.reg = undefined;
    }
  }

  private async loop(run: Run): Promise<void> {
    let fails = 0;
    while (this.run === run) {
      try {
        if (!this.reg) await this.register(run);
        if (this.o.manualReason || this.paused || this.tasks.size > 0) {
          await sleep(this.o.pollMs, run.abort.signal);
          continue;
        }
        const claim = await this.client.claim(this.reg!.session_token, this.o.claimWaitMs, this.activity(), run.abort.signal);
        fails = 0;
        if (claim) await (this.inflight = this.deliver(claim, run));
      } catch (e) {
        if (this.run !== run) return;
        let wait = backoffMs(fails++, this.o.backoffBaseMs);
        if (!(e instanceof GatewayError) && !this.notifiedBug) {
          // not a gateway answer: a bug on this side would otherwise retry silently forever with no claim sent
          this.notifiedBug = true;
          this.host.notify?.(`fleetly: the bridge cannot poll for tasks: ${oneLine(String(e))}`, "error");
        }
        if (e instanceof GatewayError) {
          if (e.code === "stale_generation") this.reg = undefined;
          if (e.retryAfterMs) wait = e.retryAfterMs;
          if (e.code === "tls_error" && !this.tlsError) {
            this.host.notify?.(`fleetly: ${e.detail}`, "error");
          }
          this.tlsError = e.code === "tls_error" ? e : undefined;
          if (e.code === "unsupported_capability") wait = 5000; // the session is a manual mailbox now; look again later
          if (e.code === "unauthenticated" && !this.notifiedAuth) {
            this.notifiedAuth = true;
            this.host.notify?.("fleetly: the gateway refused the installation token; ask the operator for a new one", "error");
          }
        }
        await sleep(wait, run.abort.signal);
      }
    }
  }

  private async register(run: Run): Promise<void> {
    const owner = this.host.sessionId();
    const reg = await this.client.register({
      harness: "omp",
      machine: this.host.machine(),
      alias: this.alias(),
      external_id: owner,
      capabilities: this.o.manualReason ? [] : CAPABILITIES,
    });
    if (this.run !== run) {
      void this.client.close(reg.session_token).catch(() => {});
      throw new Error("stopped");
    }
    this.reg = reg;
    this.tlsError = undefined;
    this.regOwner = owner;
    run.cancelHeartbeat();
    run.cancelHeartbeat = this.host.every(() => void this.beat(run), this.o.heartbeatMs ?? reg.heartbeat_ms);
  }

  private async deliver(claim: Claim, run: Run): Promise<void> {
    const reg = this.reg!;
    const tok = reg.session_token;
    const a: Attempt = { attempt_id: claim.attempt.id, verifier: claim.attempt.verifier };
    const m = claim.message;
    const giveBack = (reason: string) => this.client.release(tok, a, reason).catch(() => {});
    const steer = m.mode === "steer" && !this.host.isIdle();

    // the heartbeat keeps the claim alive while omp finishes the turn it is in
    while (!steer && !this.host.isIdle()) {
      if (this.run !== run || this.paused) return void (await giveBack(this.paused ? "user_interrupt" : "stopped"));
      await sleep(this.o.pollMs, run.abort.signal);
    }
    if (this.run !== run || this.paused) return void (await giveBack(this.paused ? "user_interrupt" : "stopped"));

    // durable ack before touching the harness; without it, never send
    let begun: { repeated: boolean };
    try {
      begun = await this.client.beginDispatch(tok, a);
    } catch {
      return void (await giveBack("dispatch_not_acked"));
    }
    let seen!: () => void;
    const evidence = new Promise<void>((r) => (seen = r));
    const task: Task = {
      id: m.id, kind: m.kind, attempt: a, tok, delivered: false, replied: false, shared: steer, started: steer,
      seen: () => ((task.delivered = true), seen()), tail: Promise.resolve(),
    };
    if (begun.repeated) {
      // an earlier call already moved this attempt: the harness may have been invoked, never invoke it twice
      await this.report(task, `${m.id}:unknown`, { kind: "unknown" });
      return;
    }
    if (this.run !== run) {
      // shutting down: the harness was never invoked, so the message goes back to pending and is delivered after rebinding
      await this.report(task, `${m.id}:rejected`, { kind: "rejected", transient: true, reason: "bridge_stopped" });
      return;
    }
    this.tasks.set(task.id, task);
    try {
      this.host.send(formatMessage(m), steer);
    } catch {
      this.tasks.delete(task.id);
      await this.report(task, `${m.id}:rejected`, { kind: "rejected", transient: false, reason: "send_failed" });
      return;
    }
    const timeout = new AbortController();
    const stopped = new Promise<void>((r) => run.abort.signal.addEventListener("abort", () => r(), { once: true }));
    // a steer stays queued until the current model step ends; 100 s keeps it under the server's 120 s dispatch timeout
    await Promise.race([evidence, sleep(steer ? this.o.steerEvidenceMs : this.o.evidenceMs, timeout.signal), stopped]);
    timeout.abort();
    if (task.delivered) {
      await this.report(task, `${m.id}:delivered`, { kind: "delivered", turn: steer ? "shared" : "exclusive" });
      if (m.kind === "task") await this.report(task, `${m.id}:running`, { kind: "execution", state: "running" });
    } else {
      this.tasks.delete(task.id);
      await this.report(task, `${m.id}:unknown`, { kind: "unknown" });
    }
  }
}
