// A real local TLS server whose certificate comes from a test CA made with openssl: proves Bun's
// fetch honors `tls: { ca }` and that a certificate failure reaches the agent as such.
import { afterAll, beforeAll, expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Bridge } from "../../extension/bridge.ts";
import { GatewayClient, GatewayError } from "../../extension/client.ts";
import { loadConfig } from "../../extension/config.ts";
import { FAST, FakeHost } from "../helpers.ts";

const dir = mkdtempSync(join(tmpdir(), "fleetly-tls-"));
let server: ReturnType<typeof Bun.serve>;
let url: string;
let ca: string;

function openssl(...args: string[]) {
  const r = Bun.spawnSync(["openssl", ...args], { cwd: dir, stdout: "ignore", stderr: "pipe" });
  if (r.exitCode !== 0) throw new Error(`openssl ${args[0]} failed: ${r.stderr.toString()}`);
}

beforeAll(() => {
  openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-days", "2", "-subj", "/CN=fleetly test CA", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=keyCertSign");
  openssl("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "leaf.key", "-out", "leaf.csr", "-subj", "/CN=localhost");
  writeFileSync(join(dir, "ext.cnf"), "subjectAltName=IP:127.0.0.1\n");
  openssl("x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem", "-days", "2", "-extfile", "ext.cnf");
  ca = readFileSync(join(dir, "ca.pem"), "utf8");
  server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    tls: { cert: readFileSync(join(dir, "leaf.pem")), key: readFileSync(join(dir, "leaf.key")) },
    fetch: () => Response.json({ session_id: "s", generation: 1, session_token: "fls_x", activation: "automatic", lease_ms: 1, lease_expires_at: 1, heartbeat_ms: 60000 }),
  });
  url = `https://127.0.0.1:${server.port}`;
});
afterAll(() => {
  server.stop(true);
  rmSync(dir, { recursive: true, force: true });
});

const reg = { harness: "omp" as const, machine: "m", alias: "a", external_id: "e", capabilities: [] };

test("with the configured CA the TLS gateway is reached; without it the failure is a non-retryable tls_error naming ca_file", async () => {
  const cfg = loadConfig(join(dir, "none.toml"), { FLEETLY_BRIDGE_URL: url, FLEETLY_TOKEN: "t", FLEETLY_BRIDGE_CA_FILE: join(dir, "ca.pem") })!;
  expect(cfg.ca).toBe(ca);
  expect((await new GatewayClient(cfg).register(reg)).session_token).toBe("fls_x");
  const e = (await new GatewayClient({ url, token: "t" }).register(reg).catch((x) => x)) as GatewayError;
  expect(e).toBeInstanceOf(GatewayError);
  expect([e.code, e.retryable]).toEqual(["tls_error", false]);
  expect(e.message).toContain("bridge.ca_file");
});

test("a certificate failure is what the agent's tools report, not a generic 'not connected'", async () => {
  const host = new FakeHost("ext-tls", "/work/tls");
  const bridge = new Bridge(new GatewayClient({ url, token: "t" }), host, { ...FAST, outboxDir: join(dir, "outbox") });
  bridge.start();
  try {
    const end = Date.now() + 10_000;
    let msg = "";
    while (!msg.includes("bridge.ca_file") && Date.now() < end) {
      msg = await bridge.tool("list_sessions", {}).then(() => "", (e: Error) => e.message);
      await Bun.sleep(30);
    }
    expect(msg).toContain("bridge.ca_file");
    expect(host.notes.some((n) => n.includes("bridge.ca_file"))).toBe(true);
  } finally {
    await bridge.stop();
  }
});
