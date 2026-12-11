// Start-up compatibility self-check: the omp version and the extension API this bridge calls.
// It costs no model usage. A failure keeps the session a manual mailbox with the reason visible;
// the bridge never delivers blindly.
import { execFileSync } from "node:child_process";

/** Oldest omp this bridge was tested against. */
export const MIN_OMP = [19, 4, 0] as const;

export function parseVersion(s: string): number[] | undefined {
  const m = /(\d+)\.(\d+)\.(\d+)/.exec(s);
  return m ? [Number(m[1]), Number(m[2]), Number(m[3])] : undefined;
}

export const atLeast = (v: number[], min: readonly number[]): boolean => {
  for (let i = 0; i < 3; i++) if (v[i]! !== min[i]!) return v[i]! > min[i]!;
  return true;
};

let cached: string | undefined;
/** `omp --version` of the running binary (process.execPath is omp itself inside the TUI). */
export function ompVersion(exec = process.execPath): string {
  if (cached === undefined) {
    try {
      cached = execFileSync(exec, ["--version"], { timeout: 3000, encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim();
    } catch {
      cached = "";
    }
  }
  return cached;
}

const fn = (o: unknown, k: string) => typeof (o as Record<string, unknown> | undefined)?.[k] === "function";

/** undefined when compatible, else the reason. */
export function checkCompat(pi: unknown, version: string): string | undefined {
  const v = parseVersion(version);
  if (!v) return "cannot read the omp version";
  if (!atLeast(v, MIN_OMP)) return `omp ${v.join(".")} is older than ${MIN_OMP.join(".")}`;
  for (const k of ["on", "registerTool", "sendMessage", "getSessionName"]) if (!fn(pi, k)) return `omp extension API lacks pi.${k}`;
  if (!fn((pi as { zod?: unknown }).zod, "object")) return "omp extension API lacks pi.zod";
  return undefined;
}

/** Same for the per-session context omp hands to handlers. */
export function checkContext(ctx: unknown): string | undefined {
  for (const k of ["isIdle", "setInterval", "clearTimer"]) if (!fn(ctx, k)) return `omp session context lacks ${k}`;
  if (!fn((ctx as { sessionManager?: unknown }).sessionManager, "getSessionId")) return "omp session context lacks sessionManager.getSessionId";
  if (!fn((ctx as { ui?: unknown }).ui, "notify")) return "omp session context lacks ui.notify";
  return undefined;
}
