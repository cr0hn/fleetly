import { expect, test } from "bun:test";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import extension from "../../extension/index.ts";

// A normally started omp mounts "discoverable" extension tools behind bash and never sends their schema to the
// model, so every fleetly tool must be registered as "essential".
test("every fleetly tool is registered as essential, so a normally started omp offers it to the model", () => {
  const dir = mkdtempSync(join(tmpdir(), "fleetly-tools-"));
  const saved = { cfg: process.env.FLEETLY_CONFIG, tok: process.env.FLEETLY_TOKEN };
  try {
    writeFileSync(join(dir, "config.toml"), '[bridge]\nurl = "http://127.0.0.1:1"\n');
    process.env.FLEETLY_CONFIG = join(dir, "config.toml");
    process.env.FLEETLY_TOKEN = "flt_test";
    const defs: any[] = [];
    const z: any = new Proxy(() => z, { get: () => z, apply: () => z });
    extension({ on() {}, registerTool: (d: any) => defs.push(d), sendMessage() {}, getSessionName() {}, zod: z });
    expect(defs.map((d) => d.name)).toContain("fleetly_reply");
    expect(defs.map((d) => d.name)).toContain("fleetly_send_message");
    for (const d of defs) expect([d.name, d.loadMode]).toEqual([d.name, "essential"]);
  } finally {
    for (const [k, v] of [["FLEETLY_CONFIG", saved.cfg], ["FLEETLY_TOKEN", saved.tok]] as const)
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    rmSync(dir, { recursive: true, force: true });
  }
});
