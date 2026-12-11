import { Bridge, type Host, type Options } from "../extension/bridge.ts";
import { GatewayClient } from "../extension/client.ts";
import { type Gateway } from "./server.ts";

export class FakeHost implements Host {
  idle = true;
  name: string | undefined;
  sent: { content: string; steer: boolean }[] = [];
  beats: (() => void)[] = [];
  beatMs: number[] = [];
  notes: string[] = [];
  constructor(public id = "ext-1", public dir = "/work/proj") {}
  sessionId = () => this.id;
  sessionName = () => this.name;
  source: string | undefined;
  titleSource = () => this.source;
  cwd = () => this.dir;
  machine = () => "mac";
  isIdle = () => this.idle;
  send = (content: string, steer: boolean) => void this.sent.push({ content, steer });
  every = (fn: () => void, ms: number) => (this.beats.push(fn), this.beatMs.push(ms), () => {});
  notify = (m: string) => void this.notes.push(m);
}

export const FAST: Options = { claimWaitMs: 200, pollMs: 15, evidenceMs: 300, backoffBaseMs: 20, heartbeatMs: 60_000 };

export function mk(gw: Gateway, host = new FakeHost(), o: Options = {}) {
  // every request the bridge makes, so a test can prove what it did NOT ask for (the server would refuse some of it anyway)
  const calls: { path: string; body: any }[] = [];
  const spy = ((url: string, init: RequestInit) => {
    calls.push({ path: new URL(url).pathname.replace(/^\/v1\//, ""), body: JSON.parse(String(init.body ?? "{}")) });
    return fetch(url, init);
  }) as unknown as typeof fetch;
  const bridge = new Bridge(new GatewayClient({ url: gw.url, token: gw.token }, spy), host, { ...FAST, ...o });
  // emulate omp admitting the message: message_start for the last sent one
  const admit = () => bridge.onMessage({ role: "custom", content: host.sent[host.sent.length - 1]!.content });
  return { bridge, host, admit, calls };
}
