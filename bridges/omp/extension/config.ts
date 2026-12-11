// Reads the same operator configuration as the Rust side (src/config.rs): the [bridge] table of
// config.toml, FLEETLY_* overrides and the separate 0600 token file.
import { readFileSync, statSync } from "node:fs";
import { homedir } from "node:os";
import { isAbsolute, join } from "node:path";

type Env = Record<string, string | undefined>;
/** `ca`: PEM text of the extra CA (bridge.ca_file) that the gateway's certificate may chain to. */
export type Config = { url: string; token: string; ca?: string };

/** $XDG_CONFIG_HOME/fleetly (absolute values only, as in the XDG spec), else ~/.config/fleetly. */
export function configDir(env: Env = process.env): string {
  const x = env.XDG_CONFIG_HOME;
  return join(x && isAbsolute(x) ? x : join(homedir(), ".config"), "fleetly");
}

/** $FLEETLY_CONFIG, else <config dir>/config.toml. */
export function configPath(env: Env = process.env): string {
  return env.FLEETLY_CONFIG || join(configDir(env), "config.toml");
}

/** 127.0.0.0/8, ::1 and localhost: traffic that never leaves the machine. */
export function isLoopback(hostname: string): boolean {
  const h = hostname.replace(/^\[|\]$/g, "").toLowerCase();
  return h === "::1" || h === "localhost" || /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(h);
}

/** Token file refused when group or others can read it (same rule as read_token_file in Rust). */
export function readTokenFile(path: string): string {
  let mode: number;
  try {
    mode = statSync(path).mode & 0o777;
  } catch {
    throw new Error(`cannot read token file ${path}: set FLEETLY_TOKEN or bridge.token_file`);
  }
  if (mode & 0o077) {
    throw new Error(`token file ${path} is readable by other users (mode ${mode.toString(8)}): run chmod 600 ${path}`);
  }
  const t = readFileSync(path, "utf8").trim();
  if (!t) throw new Error(`token file ${path} is empty`);
  return t;
}

/** The PEM of bridge.ca_file; a wrong file is reported here, not as a connection failure later. */
export function readCaFile(path: string): string {
  let pem: string;
  try {
    pem = readFileSync(path, "utf8");
  } catch (e) {
    throw new Error(`bridge.ca_file: cannot read ${path} (${(e as NodeJS.ErrnoException).code ?? "error"})`);
  }
  if (!pem.includes("-----BEGIN CERTIFICATE-----")) throw new Error(`bridge.ca_file: ${path} is not a PEM certificate file`);
  return pem;
}

/**
 * undefined when no gateway url is configured (the extension stays inert and silent);
 * throws with a readable reason when the configuration is invalid or insecure.
 */
export function loadConfig(path = configPath(), env: Env = process.env): Config | undefined {
  let bridge: Record<string, unknown> = {};
  try {
    const t = (Bun.TOML.parse(readFileSync(path, "utf8")) as Record<string, unknown>).bridge;
    bridge = t && typeof t === "object" && !Array.isArray(t) ? (t as Record<string, unknown>) : {};
  } catch (e) {
    if ((e as NodeJS.ErrnoException).code !== "ENOENT") throw new Error(`invalid fleetly config ${path}: ${(e as Error).message}`);
  }
  const url = env.FLEETLY_BRIDGE_URL ?? (typeof bridge.url === "string" ? bridge.url : undefined);
  if (!url) return undefined;
  const allowEnv = env.FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP;
  const allow = allowEnv !== undefined ? allowEnv === "true" : bridge.allow_insecure_http === true;
  let u: URL;
  try {
    u = new URL(url);
  } catch {
    throw new Error(`invalid gateway url ${JSON.stringify(url)}`);
  }
  if (u.protocol === "http:") {
    if (!allow && !isLoopback(u.hostname)) {
      throw new Error(
        `refusing to send the bearer token over plain http to ${u.hostname}: use https, or set bridge.allow_insecure_http = true ` +
          `(FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP=true) if the network is private, for example Tailscale`,
      );
    }
  } else if (u.protocol !== "https:") {
    throw new Error(`unsupported url scheme ${u.protocol} in ${JSON.stringify(url)}: use https`);
  }
  const fromEnv = env.FLEETLY_TOKEN?.trim();
  const tokenFile = env.FLEETLY_BRIDGE_TOKEN_FILE ?? (typeof bridge.token_file === "string" ? bridge.token_file : join(configDir(env), "token"));
  const token = fromEnv || readTokenFile(tokenFile);
  const caFile = env.FLEETLY_BRIDGE_CA_FILE ?? (typeof bridge.ca_file === "string" ? bridge.ca_file : undefined);
  return caFile ? { url, token, ca: readCaFile(caFile) } : { url, token };
}
