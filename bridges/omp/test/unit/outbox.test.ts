import { afterAll, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { GatewayError } from "../../extension/client.ts";
import { type Job, Outbox } from "../../extension/outbox.ts";
import { waitFor } from "../server.ts";

const root = mkdtempSync(join(tmpdir(), "fleetly-outbox-"));
afterAll(() => rmSync(root, { recursive: true, force: true }));
let n = 0;
const dirOf = () => join(root, `d${++n}`);
const job = (key = "k1", over: Partial<Job> = {}): Job => ({ key, owner: "omp-1", created_at: Date.now(), durable: true, data: { tool: "reply_message", body: { text: "answer" } }, ...over });
const files = (d: string) => (existsSync(d) ? readdirSync(d) : []);
const down = () => new GatewayError("unavailable", 0, true);

test("retries a retryable failure many times until accepted, then removes the file; the value is returned once sent", async () => {
  const d = dirOf();
  let calls = 0;
  const ob = new Outbox(d, async () => {
    if (++calls <= 6) throw down();
    return "ok";
  }, { baseMs: 5, maxMs: 20 });
  expect((await ob.submit(job())).outcome).toBe("queued");
  expect(files(d).length).toBe(1);
  await waitFor(() => calls === 7 && files(d).length === 0, 5000, "accepted after 6 failures");
  ob.stop();
  const direct = new Outbox(undefined, async () => 42);
  expect(await direct.submit(job())).toEqual({ outcome: "sent", value: 42 });
});

test("a durable file is 0600 in a 0700 dir and holds only key, owner, time and the call", async () => {
  const d = dirOf();
  const ob = new Outbox(d, async () => { throw down(); }, { baseMs: 3_600_000 });
  await ob.submit(job());
  ob.stop();
  const f = join(d, files(d)[0]!);
  expect(statSync(f).mode & 0o777).toBe(0o600);
  expect(statSync(d).mode & 0o777).toBe(0o700);
  expect(Object.keys(JSON.parse(readFileSync(f, "utf8"))).sort()).toEqual(["created_at", "data", "durable", "key", "owner"]);
});

test("a non-durable job (an attempt report) is retried in memory and never written to disk", async () => {
  const d = dirOf();
  let calls = 0;
  const ob = new Outbox(d, async () => { if (++calls < 3) throw down(); }, { baseMs: 5, maxMs: 10 });
  expect((await ob.submit(job("r", { durable: false }))).outcome).toBe("queued");
  expect(files(d)).toEqual([]);
  await waitFor(() => calls === 3, 3000, "retried");
  ob.stop();
});

test("a permanent error drops the job and hands the error back", async () => {
  const d = dirOf();
  const ob = new Outbox(d, async () => { throw new GatewayError("already_replied", 409, false); }, { baseMs: 5 });
  const r = await ob.submit(job());
  expect(r.outcome === "rejected" && r.error.code).toBe("already_replied");
  expect(files(d)).toEqual([]);
});

test("retry_after_ms from the server wins over the backoff", async () => {
  let calls = 0;
  const ob = new Outbox(undefined, async () => { if (++calls === 1) throw new GatewayError("quota_exceeded", 429, true, 60); }, { baseMs: 3_600_000 });
  await ob.submit(job());
  await waitFor(() => calls === 2, 2000, "retry after 60 ms");
  ob.stop();
});

test("a job older than the expiry is dropped, not retried", async () => {
  const d = dirOf();
  let calls = 0;
  const ob = new Outbox(d, async () => { calls++; throw down(); }, { baseMs: 5, maxMs: 10, ttlMs: 150 });
  await ob.submit(job());
  await waitFor(() => files(d).length === 0, 3000, "expired file removed");
  const seen = calls;
  await Bun.sleep(100);
  expect(calls).toBe(seen);
  ob.stop();
});

test("a new process resumes its own session's jobs, leaves other sessions' alone, and discards a corrupt file", async () => {
  const d = dirOf();
  const first = new Outbox(d, async () => { throw down(); }, { baseMs: 3_600_000 });
  await first.submit(job("mine"));
  await first.submit(job("theirs", { owner: "omp-2" }));
  first.stop();
  await Bun.write(join(d, "junk.json"), "{not json");
  const got: string[] = [];
  const up = new Outbox(d, async (j) => void got.push(j.key), { baseMs: 5 });
  up.resume("omp-1");
  await waitFor(() => got.length === 1 && files(d).length === 1, 3000, "resumed");
  expect(got).toEqual(["mine"]);
  up.stop();
});
