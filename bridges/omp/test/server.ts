// The real fleetly server: `target/debug/fleetly serve` on an ephemeral port, with a temp data dir, a temp
// config.toml and an installation token made with `fleetly token create`. No hand-written gateway.
// The binary is copied first so a concurrent `cargo build` in the repo cannot change it mid-run.
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

export const REPO = resolve(import.meta.dir, "../../..");
export const FLEETLY = process.env.FLEETLY_BIN || join(REPO, "target/debug/fleetly");

export async function waitFor<T>(fn: () => T | undefined | false | Promise<T | undefined | false>, ms = 15000, what: string | (() => string) = "condition"): Promise<T> {
  const end = Date.now() + ms;
  for (;;) {
    const v = await fn();
    if (v) return v;
    if (Date.now() > end) throw new Error(`timeout waiting for ${typeof what === "function" ? what() : what}`);
    await Bun.sleep(50);
  }
}

async function freePort(): Promise<number> {
  const s = Bun.serve({ port: 0, fetch: () => new Response("") });
  const p = s.port!;
  await s.stop(true);
  return p;
}

export class Gateway {
  readonly root = mkdtempSync(join(tmpdir(), "fleetly-gw-"));
  readonly bin = join(this.root, "fleetly");
  readonly config = join(this.root, "config.toml");
  readonly tokenFile = join(this.root, "token");
  readonly stateDir = join(this.root, "state");
  port = 0;
  token = "";
  private proc?: ReturnType<typeof Bun.spawn>;
  private starts = 0;

  get url() {
    return `http://127.0.0.1:${this.port}`;
  }

  static async start(): Promise<Gateway> {
    if (!existsSync(FLEETLY)) throw new Error(`${FLEETLY} is missing: run cargo build at the repo root`);
    const g = new Gateway();
    copyFileSync(FLEETLY, g.bin);
    g.port = await freePort();
    writeFileSync(
      g.config,
      `[server]\nbind = "127.0.0.1:${g.port}"\ndata_dir = "${join(g.root, "data")}"\n\n[bridge]\nurl = "${g.url}"\ntoken_file = "${g.tokenFile}"\n`,
    );
    mkdirSync(g.stateDir, { recursive: true });
    const r = Bun.spawnSync([g.bin, "token", "create", "omp-test"], { env: g.env(), stdout: "pipe", stderr: "pipe" });
    if (r.exitCode !== 0) throw new Error(`token create failed: ${r.stderr}`);
    g.token = r.stdout.toString().trim();
    writeFileSync(g.tokenFile, g.token + "\n", { mode: 0o600 });
    await g.up();
    return g;
  }

  /** Environment for the server and for every omp started against it: same config.toml, nothing from the user's home. */
  env(): Record<string, string> {
    return { PATH: "/usr/bin:/bin", HOME: this.root, FLEETLY_CONFIG: this.config, FLEETLY_STATE_DIR: this.stateDir, RUST_LOG: process.env.FLEETLY_TEST_RUST_LOG ?? "warn" };
  }

  async up(): Promise<void> {
    this.proc = Bun.spawn([this.bin, "serve"], { env: this.env(), stdout: "ignore", stderr: Bun.file(join(this.root, `server-${++this.starts}.log`)) });
    await waitFor(async () => (await fetch(`${this.url}/healthz`).then((r) => r.ok).catch(() => false)), 15000, "server healthy");
  }

  /** SIGTERM to our own child: graceful, releases the data dir lock so `up()` can start it again. */
  async down(): Promise<void> {
    const p = this.proc;
    if (!p) return;
    this.proc = undefined;
    p.kill("SIGTERM");
    await Promise.race([p.exited, Bun.sleep(8000)]);
    if (p.exitCode === null) p.kill("SIGKILL");
    await p.exited;
  }

  async stop(): Promise<void> {
    await this.down();
    // debugging aid: keep the server logs of this run when asked
    const keep = process.env.FLEETLY_TEST_KEEP_LOGS;
    if (keep) for (let i = 1; i <= this.starts; i++) copyFileSync(join(this.root, `server-${i}.log`), join(keep, `server-${i}.log`));
    rmSync(this.root, { recursive: true, force: true });
  }

  leftovers(): string[] {
    return existsSync(this.root) ? [`dir ${this.root}`] : [];
  }

  /** The text of the server logs, to prove no message content or token reaches them. */
  logs(): string {
    let s = "";
    for (let i = 1; i <= this.starts; i++) s += readFileSync(join(this.root, `server-${i}.log`), "utf8");
    return s;
  }

  /** A plain agent session, the way another harness's bridge would act: sender of tasks, reader of replies. */
  async agent(alias: string): Promise<Agent> {
    const a = new Agent(this, alias);
    await a.register();
    return a;
  }
}

export class Agent {
  token = "";
  id = "";
  constructor(readonly gw: Gateway, readonly alias: string) {}

  async register() {
    const r = await this.raw("register", { harness: "test", machine: "m", alias: this.alias, external_id: `${this.alias}-${Math.random()}`, capabilities: [] }, this.gw.token);
    this.token = r.session_token;
    this.id = r.session_id;
  }

  async raw(path: string, body: object, bearer = this.token): Promise<any> {
    const res = await fetch(`${this.gw.url}/v1/${path}`, { method: "POST", headers: { authorization: `Bearer ${bearer}`, "content-type": "application/json" }, body: JSON.stringify(body) });
    if (res.status === 204) return undefined;
    const j: any = await res.json();
    if (!res.ok) throw Object.assign(new Error(`${path}: ${j.error?.code}`), { code: j.error?.code, status: res.status });
    return j;
  }
  tool = (name: string, body: object) => this.raw(`tools/${name}`, body);

  send(to: string, text: string, mode: "queue" | "steer" = "queue") {
    return this.tool("send_message", { to_session_id: to, text, mode, idempotency_key: crypto.randomUUID() }) as Promise<{ message_id: string }>;
  }
  status = (id: string) => this.tool("message_status", { message_id: id });
  inbox = async (): Promise<any[]> => (await this.tool("receive_messages", { limit: 50 })).messages;
  sessions = async (): Promise<any[]> => (await this.tool("list_sessions", { harness: "omp", limit: 200 })).sessions;
  /** The omp session whose alias matches, online. */
  async sessionNamed(alias: string | RegExp): Promise<any | undefined> {
    return (await this.sessions()).find((s) => s.presence === "online" && (typeof alias === "string" ? s.alias === alias : alias.test(s.alias)));
  }
  /** Poll message_status until pred holds. */
  async until(id: string, pred: (s: any) => boolean, ms = 30000, what = "status"): Promise<any> {
    let last: any;
    return waitFor(async () => (pred((last = await this.status(id))) ? last : false), ms, () => `${what} (last ${JSON.stringify(last && { d: last.delivery, e: last.execution, r: last.reason })})`);
  }
}
