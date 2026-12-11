// Retry queue for calls that must not be lost. A job is retried with bounded exponential backoff and jitter
// until the gateway accepts it, answers with a permanent error, or the job is older than the ttl.
// Durable jobs (send_message, reply_message: they carry an idempotency key) are also written as one 0600 JSON
// file each, so they survive an omp restart; the file holds only the tool name, its body and the owner's omp
// session id. Non-durable jobs (attempt reports: they need the verifier and the session token, which are
// never written to disk) are retried in memory only.
import { chmodSync, mkdirSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { homedir } from "node:os";
import { join } from "node:path";
import { GatewayError } from "./client.ts";

export type Job = {
  key: string; // unique per call: the idempotency key for tools, attempt+event for reports
  owner: string; // omp session id: only that session's bridge may resend it
  created_at: number;
  durable: boolean;
  data: Record<string, unknown>; // opaque to the outbox; the sender interprets it
};
export type Result =
  | { outcome: "sent"; value: unknown }
  | { outcome: "queued" }
  | { outcome: "rejected"; error: GatewayError }
  | { outcome: "expired" };

export type OutboxOptions = { baseMs: number; maxMs: number; ttlMs: number };
export const DEFAULT_OUTBOX: OutboxOptions = { baseMs: 1000, maxMs: 300_000, ttlMs: 7 * 24 * 3600 * 1000 };

/** $FLEETLY_STATE_DIR, else ~/.local/state/fleetly/omp-outbox. */
export const outboxDir = (env: Record<string, string | undefined> = process.env): string =>
  join(env.FLEETLY_STATE_DIR || join(homedir(), ".local", "state", "fleetly"), "omp-outbox");

const jitterBackoff = (n: number, base: number, max: number): number =>
  Math.max(base / 10, Math.floor(Math.random() * Math.min(max, base * 2 ** n)));

export class Outbox {
  private timers = new Map<string, Timer>();
  private stopped = false;
  private readonly o: OutboxOptions;

  constructor(
    private readonly dir: string | undefined, // undefined: nothing is persisted
    private readonly send: (j: Job) => Promise<unknown>,
    o: Partial<OutboxOptions> = {},
    private readonly now: () => number = Date.now,
  ) {
    this.o = { ...DEFAULT_OUTBOX, ...o };
  }

  private fileKey = (j: Job) => createHash("sha256").update(`${j.owner}\0${j.key}`).digest("hex").slice(0, 32);
  private file = (k: string) => join(this.dir!, `${k}.json`);

  /** Persist if durable, try once now, and keep retrying in the background when the failure is retryable. */
  async submit(j: Job): Promise<Result> {
    this.stopped = false;
    if (this.dir && j.durable) this.write(this.fileKey(j), j);
    return this.attempt(j, 0);
  }

  /** Pick up durable jobs left by a previous run (or a crashed omp) for this omp session and retry them. */
  resume(owner: string): void {
    this.stopped = false;
    if (!this.dir) return;
    let names: string[] = [];
    try {
      names = readdirSync(this.dir).filter((n) => n.endsWith(".json"));
    } catch {
      return;
    }
    for (const n of names) {
      const k = n.slice(0, -5);
      if (this.timers.has(k)) continue;
      try {
        const j = JSON.parse(readFileSync(join(this.dir, n), "utf8")) as Job;
        if (typeof j?.key !== "string" || typeof j.owner !== "string" || !j.data) throw new Error("malformed");
        if (j.owner !== owner) continue; // another session's: its own bridge sends it
        this.schedule(j, 0, 0);
      } catch {
        rmSync(join(this.dir, n), { force: true }); // unreadable entry can never be sent
      }
    }
  }

  /** Cancel timers; durable files stay on disk for the next resume(). */
  stop(): void {
    this.stopped = true;
    for (const t of this.timers.values()) clearTimeout(t);
    this.timers.clear();
  }

  private write(k: string, j: Job): void {
    mkdirSync(this.dir!, { recursive: true, mode: 0o700 });
    const tmp = `${this.file(k)}.tmp`;
    writeFileSync(tmp, JSON.stringify(j), { mode: 0o600 });
    chmodSync(tmp, 0o600);
    renameSync(tmp, this.file(k));
  }

  private drop(j: Job): void {
    if (this.dir && j.durable) rmSync(this.file(this.fileKey(j)), { force: true });
  }

  private async attempt(j: Job, n: number): Promise<Result> {
    if (this.now() - j.created_at >= this.o.ttlMs) return this.drop(j), { outcome: "expired" };
    try {
      const value = await this.send(j);
      this.drop(j);
      return { outcome: "sent", value };
    } catch (e) {
      const err = e instanceof GatewayError ? e : new GatewayError("unavailable", 0, true);
      if (!err.retryable) return this.drop(j), { outcome: "rejected", error: err };
      this.schedule(j, n + 1, err.retryAfterMs ?? jitterBackoff(n, this.o.baseMs, this.o.maxMs));
      return { outcome: "queued" };
    }
  }

  private schedule(j: Job, n: number, wait: number): void {
    if (this.stopped) return;
    const k = this.fileKey(j);
    const t = setTimeout(() => {
      this.timers.delete(k);
      void this.attempt(j, n);
    }, wait);
    t.unref?.();
    this.timers.set(k, t);
  }
}
