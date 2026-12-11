import { expect, test } from "bun:test";
import { GatewayClient, GatewayError } from "../../extension/client.ts";

type Seen = { url: string; auth: string | null; body: any };
function client(respond: (n: number) => Response) {
  const seen: Seen[] = [];
  const f = (async (url: string, init: RequestInit) => {
    seen.push({ url, auth: new Headers(init.headers).get("authorization"), body: JSON.parse(String(init.body)) });
    return respond(seen.length);
  }) as unknown as typeof fetch;
  return { c: new GatewayClient({ url: "http://gw.test/", token: "flt_install" }, f), seen };
}

test("register uses the installation token, everything else the session token, on /v1 paths", async () => {
  const { c, seen } = client(() => Response.json({ session_token: "fls_s", lease_expires_at: 1, repeated: false }));
  await c.register({ harness: "omp", machine: "m", alias: "a", external_id: "e", capabilities: [] });
  await c.heartbeat("fls_s", "a", "idle");
  await c.beginDispatch("fls_s", { attempt_id: "x", verifier: "flv_v" });
  await c.report("fls_s", { attempt_id: "x", verifier: "flv_v" }, "ev1", { kind: "delivered", turn: "exclusive" });
  await c.tool("fls_s", "send_message", { text: "t" });
  expect(seen.map((s) => [s.url, s.auth])).toEqual([
    ["http://gw.test/v1/register", "Bearer flt_install"],
    ["http://gw.test/v1/heartbeat", "Bearer fls_s"],
    ["http://gw.test/v1/begin_dispatch", "Bearer fls_s"],
    ["http://gw.test/v1/report", "Bearer fls_s"],
    ["http://gw.test/v1/tools/send_message", "Bearer fls_s"],
  ]);
  // no session id or generation travels in a body: the token carries them
  expect(seen[1]!.body).toEqual({ alias: "a", activity: "idle" });
  expect(seen[3]!.body).toEqual({ attempt_id: "x", verifier: "flv_v", event_id: "ev1", kind: "delivered", turn: "exclusive" });
});

test("claim resolves undefined on 204", async () => {
  const { c } = client(() => new Response(null, { status: 204 }));
  expect(await c.claim("fls_s", 50, "idle", new AbortController().signal)).toBeUndefined();
});

test("error envelope: code, retryable, retry_after_ms and message are kept", async () => {
  const { c } = client(() => Response.json({ error: { code: "quota_exceeded", message: "20 tasks per hour", retryable: true, retry_after_ms: 412000, request_id: "r" } }, { status: 429 }));
  const e = (await c.heartbeat("fls_s", "a", "idle").catch((x) => x)) as GatewayError;
  expect(e).toBeInstanceOf(GatewayError);
  expect([e.code, e.status, e.retryable, e.retryAfterMs]).toEqual(["quota_exceeded", 429, true, 412000]);
});

test("a non-retryable code and an unknown code follow the retryable flag or the status", async () => {
  const a = client(() => Response.json({ error: { code: "stale_claim", retryable: false } }, { status: 409 }));
  expect(((await a.c.release("t", { attempt_id: "1", verifier: "v" }, "r").catch((x) => x)) as GatewayError).retryable).toBe(false);
  const b = client(() => Response.json({ error: { code: "brand_new_code" } }, { status: 503 }));
  expect(((await b.c.heartbeat("t", "a", "idle").catch((x) => x)) as GatewayError).retryable).toBe(true);
  const d = client(() => new Response("<html>", { status: 404 }));
  const e = (await d.c.tool("t", "nope", {}).catch((x) => x)) as GatewayError;
  expect([e.code, e.retryable]).toEqual(["unknown", false]);
});

test("a network failure is a synthesized retryable `unavailable`", async () => {
  const c = new GatewayClient({ url: "http://127.0.0.1:1", token: "t" });
  const e = (await c.heartbeat("t", "a", "idle").catch((x) => x)) as GatewayError;
  expect([e.code, e.status, e.retryable]).toEqual(["unavailable", 0, true]);
});
