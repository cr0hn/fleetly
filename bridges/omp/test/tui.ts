// Drives real omp TUIs inside tmux on a private socket, with an isolated HOME and agent dir.
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { type Gateway } from "./server.ts";

const run = (args: string[]) => Bun.spawnSync(args, { stdout: "pipe", stderr: "pipe" });

export class Rig {
  readonly root = mkdtempSync(join(tmpdir(), "fleetly-omp-it-"));
  readonly sock = `fleetly-it-${process.pid}`;
  private pids: number[] = [];
  private sockPath = "";
  readonly omp = Bun.which("omp") ?? "";

  constructor(private llmUrl: string, private gw: Gateway) {
    if (!this.omp) throw new Error("omp not found in PATH");
    // The user's install path: `fleetly setup` copies its embedded extension into ~/.omp/agent/extensions/fleetly and
    // writes ~/.config/fleetly/config.toml and token. Nothing below points omp or the extension elsewhere.
    const home = join(this.root, "home");
    mkdirSync(home, { recursive: true });
    const r = Bun.spawnSync([gw.bin, "setup", "--harness", "omp", "--url", gw.url, "--token-file", gw.tokenFile], {
      env: { HOME: home, PATH: `${resolve(this.omp, "..")}:/usr/bin:/bin` },
      stdout: "pipe",
      stderr: "pipe",
    });
    if (r.exitCode !== 0) throw new Error(`fleetly setup failed: ${r.stderr}`);
    const agent = join(home, ".omp", "agent");
    if (!existsSync(join(agent, "extensions", "fleetly", "index.ts"))) throw new Error("fleetly setup did not install the omp extension");
    writeFileSync(
      join(agent, "models.yml"),
      `providers:\n  fake:\n    baseUrl: ${this.llmUrl}\n    apiKey: FAKE_KEY\n    api: openai-completions\n    models:\n      - id: fake-model\n        name: Fake\n        reasoning: false\n        input: [text]\n        contextWindow: 100000\n        maxTokens: 4096\n`,
    );
    // setup's `tools.approval` entries are dropped on purpose: these tests drive the approval dialog by hand, and
    // `allow()` puts them back for the test that checks them
    writeFileSync(join(agent, "config.yml"), "setupVersion: 3\nmodelRoles:\n  default: fake/fake-model\n  smol: fake/fake-model\n  tiny: fake/fake-model\n");
  }

  /** Where the extension keeps durable sends for a user: ~/.local/state/fleetly/omp-outbox. */
  get outbox(): string {
    return join(this.root, "home", ".local", "state", "fleetly", "omp-outbox");
  }

  /** Approve these tools by name the way `fleetly setup` does: `tools.approval.<tool>: allow` in the agent config. */
  allow(...tools: string[]) {
    const f = join(this.root, "home", ".omp", "agent", "config.yml");
    const cur = readFileSync(f, "utf8");
    writeFileSync(f, `${cur}tools:\n  approval:\n${tools.map((t) => `    ${t}: allow\n`).join("")}`);
  }

  /** Start omp in a new tmux session named `name`, cwd basename = name. */
  start(name: string, env: Record<string, string> = {}, args: string[] = []): string {
    const cwd = join(this.root, name);
    mkdirSync(cwd, { recursive: true });
    // Started the way a user starts omp after `fleetly setup`: plain `omp` in a terminal, no fleetly variables, no
    // test-only knobs (an unset knob is exactly what hid a NaN claim timeout), only the approval mode the user had.
    const e = {
      HOME: join(this.root, "home"),
      PATH: `${resolve(this.omp, "..")}:/usr/bin:/bin`,
      TERM: "xterm-256color",
      FAKE_KEY: "x",
      FLEETLY_HEARTBEAT_MS: "500", // presence only: busy/paused must show within the waits below
      ...env,
    };
    const envArgs = Object.entries(e).map(([k, v]) => `${k}=${v}`);
    const r = run([
      "tmux", "-L", this.sock, "-f", "/dev/null", "new-session", "-d", "-s", name, "-x", "130", "-y", "45", "-c", cwd,
      "env", "-i", ...envArgs, this.omp, "--approval-mode=always-ask", ...args,
    ]);
    if (r.exitCode !== 0) throw new Error(`tmux failed: ${r.stderr}`);
    const pid = Number(run(["tmux", "-L", this.sock, "display-message", "-p", "-t", name, "#{pane_pid}"]).stdout.toString().trim());
    this.pids.push(pid);
    this.sockPath ||= run(["tmux", "-L", this.sock, "display-message", "-p", "#{socket_path}"]).stdout.toString().trim();
    return cwd;
  }

  /** Close the tmux session (SIGHUP to omp, like a closed terminal) so the same cwd can be started again. */
  kill(name: string) {
    run(["tmux", "-L", this.sock, "kill-session", "-t", name]);
  }
  dir(name: string): string {
    return join(this.root, name);
  }

  keys(name: string, ...k: string[]) {
    run(["tmux", "-L", this.sock, "send-keys", "-t", name, ...k]);
  }
  /** Type literal text then Enter. */
  type(name: string, text: string) {
    run(["tmux", "-L", this.sock, "send-keys", "-t", name, "-l", text]);
    Bun.sleepSync(150);
    this.keys(name, "Enter");
  }
  screen(name: string): string {
    return run(["tmux", "-L", this.sock, "capture-pane", "-p", "-t", name]).stdout.toString();
  }
  /** Approve the pending tool prompt (same dialog the user would see). */
  async approve(name: string, tool = "fleetly_reply") {
    const prompt = new RegExp(`Allow tool: ${tool}`);
    await this.waitScreen(name, prompt);
    for (let i = 0; i < 10 && prompt.test(this.screen(name)); i++) {
      await Bun.sleep(500); // the dialog ignores keys for a moment after it opens
      this.keys(name, "Enter");
      await Bun.sleep(500);
    }
  }
  alive(name: string): boolean {
    return run(["tmux", "-L", this.sock, "has-session", "-t", name]).exitCode === 0;
  }
  async waitScreen(name: string, re: RegExp, ms = 15000): Promise<string> {
    const end = Date.now() + ms;
    for (;;) {
      const s = this.screen(name);
      if (re.test(s)) return s;
      if (Date.now() > end) throw new Error(`screen ${name} never matched ${re}:\n${s}`);
      await Bun.sleep(100);
    }
  }

  /** Kill our tmux server and every omp it started, remove the socket and temp dir. Returns leftovers (empty = clean). */
  cleanup(): string[] {
    run(["tmux", "-L", this.sock, "kill-server"]);
    Bun.sleepSync(300);
    const left: string[] = [];
    const alive = (pid: number) => {
      try {
        process.kill(pid, 0);
        return true;
      } catch {
        return false;
      }
    };
    for (const pid of this.pids) {
      for (let i = 0; i < 50 && alive(pid); i++) Bun.sleepSync(100);
      if (alive(pid)) process.kill(pid, "SIGKILL"); // only our own recorded pane PIDs
      Bun.sleepSync(200);
      if (alive(pid)) left.push(`pid ${pid}`);
    }
    if (this.sockPath) {
      rmSync(this.sockPath, { force: true });
      if (existsSync(this.sockPath)) left.push(`socket ${this.sockPath}`);
    }
    rmSync(this.root, { recursive: true, force: true });
    if (existsSync(this.root)) left.push(`dir ${this.root}`);
    return left;
  }
}
