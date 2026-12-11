import { afterAll, expect, test } from "bun:test";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { configDir, configPath, loadConfig } from "../../extension/config.ts";

const dir = mkdtempSync(join(tmpdir(), "fleetly-cfg-"));
afterAll(() => rmSync(dir, { recursive: true, force: true }));
let n = 0;
/** A config.toml with a [bridge] table and a 0600 token file; returns the config path and the env that finds the token. */
function setup(bridge: string, tokenMode = 0o600, token = "flt_tok") {
  const d = join(dir, `c${++n}`);
  mkdirSync(d);
  const tf = join(d, "token");
  writeFileSync(tf, token + "\n");
  chmodSync(tf, tokenMode);
  const p = join(d, "config.toml");
  writeFileSync(p, `[server]\nbind = "127.0.0.1:1"\n\n[bridge]\n${bridge}\ntoken_file = "${tf}"\n`);
  return { p, tf, env: {} as Record<string, string> };
}

test("reads url and token file from the [bridge] table, ignoring the [server] table", () => {
  const c = setup('url = "https://gw.example.com"  # comment');
  expect(loadConfig(c.p, c.env)).toEqual({ url: "https://gw.example.com", token: "flt_tok" });
});

test("no config file and no env: inert (undefined), not an error", () => {
  expect(loadConfig(join(dir, "missing.toml"), {})).toBeUndefined();
  const c = setup("");
  expect(loadConfig(c.p, c.env)).toBeUndefined();
});

test("FLEETLY_* overrides beat the file, FLEETLY_TOKEN beats the token file", () => {
  const c = setup('url = "https://file.example.com"');
  const other = join(dir, "other-token");
  writeFileSync(other, "flt_other\n", { mode: 0o600 });
  expect(loadConfig(c.p, { FLEETLY_BRIDGE_URL: "https://env.example.com", FLEETLY_BRIDGE_TOKEN_FILE: other })).toEqual({ url: "https://env.example.com", token: "flt_other" });
  expect(loadConfig(c.p, { FLEETLY_TOKEN: " flt_direct " })?.token).toBe("flt_direct");
  expect(loadConfig(join(dir, "missing.toml"), { FLEETLY_BRIDGE_URL: "https://e.example.com", FLEETLY_TOKEN: "t" })?.url).toBe("https://e.example.com");
});

test("config path: FLEETLY_CONFIG, else XDG_CONFIG_HOME (absolute only), else ~/.config", () => {
  expect(configPath({ FLEETLY_CONFIG: "/x/c.toml" })).toBe("/x/c.toml");
  expect(configPath({ XDG_CONFIG_HOME: "/xdg" })).toBe("/xdg/fleetly/config.toml");
  expect(configDir({ XDG_CONFIG_HOME: "relative/dir" })).toMatch(/\.config\/fleetly$/); // relative values are ignored
  expect(configDir({})).toMatch(/\.config\/fleetly$/);
});

test("the default token file is <config dir>/token", () => {
  const x = join(dir, "xdg");
  mkdirSync(join(x, "fleetly"), { recursive: true });
  writeFileSync(join(x, "fleetly", "token"), "flt_default\n", { mode: 0o600 });
  expect(loadConfig(join(dir, "none.toml"), { XDG_CONFIG_HOME: x, FLEETLY_BRIDGE_URL: "https://g.example.com" })?.token).toBe("flt_default");
});

test("https is accepted anywhere; http only for loopback or allow_insecure_http (file or env)", () => {
  for (const u of ["http://127.0.0.1:7777", "http://127.8.9.1", "http://[::1]:7777", "http://localhost:1"]) {
    const c = setup(`url = "${u}"`);
    expect(loadConfig(c.p, c.env)?.url).toBe(u);
  }
  for (const u of ["http://192.168.1.5:7777", "http://100.64.0.1", "http://gw.example.com", "http://127.0.0.1.evil.com"]) {
    const c = setup(`url = "${u}"`);
    expect(() => loadConfig(c.p, c.env)).toThrow(/plain http/);
  }
  const ok = setup('url = "http://100.64.0.1:7878"\nallow_insecure_http = true');
  expect(loadConfig(ok.p, ok.env)?.url).toBe("http://100.64.0.1:7878");
  const bad = setup('url = "http://100.64.0.1:7878"\nallow_insecure_http = "true"');
  expect(() => loadConfig(bad.p, bad.env)).toThrow(/plain http/);
  expect(loadConfig(bad.p, { FLEETLY_BRIDGE_ALLOW_INSECURE_HTTP: "true" })?.url).toBe("http://100.64.0.1:7878");
  const ftp = setup('url = "ftp://x.example.com"');
  expect(() => loadConfig(ftp.p, ftp.env)).toThrow(/scheme/);
});

test("a token file readable by group or others is refused, and the error holds no secret", () => {
  for (const mode of [0o640, 0o604, 0o644]) {
    const c = setup('url = "https://gw.example.com"', mode, "flt_SECRET");
    expect(() => loadConfig(c.p, c.env)).toThrow(/readable by other users/);
    try {
      loadConfig(c.p, c.env);
    } catch (e) {
      expect(String((e as Error).message)).not.toContain("flt_SECRET");
    }
  }
});

test("missing or empty token file, and an invalid config file, give a readable error", () => {
  const c = setup('url = "https://gw.example.com"');
  rmSync(c.tf);
  expect(() => loadConfig(c.p, c.env)).toThrow(/cannot read token file/);
  const e = setup('url = "https://gw.example.com"', 0o600, "");
  expect(() => loadConfig(e.p, e.env)).toThrow(/empty/);
  const b = join(dir, "bad.toml");
  writeFileSync(b, "this is not toml\n");
  expect(() => loadConfig(b, {})).toThrow(/invalid fleetly config/);
});

test("arrays and inline tables in config.toml do not break the bridge", () => {
  const c = setup('url = "https://gw.example.com"\nattachment_dirs = ["/a", "/b"]\nextra = { k = [1, 2], n = { z = true } }');
  expect(loadConfig(c.p, c.env)?.url).toBe("https://gw.example.com");
});

const PEM = "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n";

test("ca_file: FLEETLY_BRIDGE_CA_FILE wins over [bridge].ca_file and the PEM text is returned", () => {
  const a = join(dir, "a.pem");
  const b = join(dir, "b.pem");
  writeFileSync(a, PEM + "A\n");
  writeFileSync(b, PEM + "B\n");
  const c = setup(`url = "https://gw.example.com"\nca_file = "${a}"`);
  expect(loadConfig(c.p, c.env)?.ca).toBe(PEM + "A\n");
  expect(loadConfig(c.p, { FLEETLY_BRIDGE_CA_FILE: b })?.ca).toBe(PEM + "B\n");
  expect(loadConfig(setup('url = "https://gw.example.com"').p, {})).not.toHaveProperty("ca");
});

test("ca_file: a missing file or one that is not a PEM certificate is refused with a readable reason", () => {
  const bad = join(dir, "bad.pem");
  writeFileSync(bad, "not a certificate");
  const c = setup('url = "https://gw.example.com"');
  expect(() => loadConfig(c.p, { FLEETLY_BRIDGE_CA_FILE: join(dir, "nope.pem") })).toThrow(/bridge\.ca_file: cannot read .*nope\.pem/);
  expect(() => loadConfig(c.p, { FLEETLY_BRIDGE_CA_FILE: bad })).toThrow(/bridge\.ca_file: .*bad\.pem is not a PEM certificate file/);
});
