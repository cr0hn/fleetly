// Real wiring: omp TUI (isolated HOME, auto-discovered extension, config.toml + token file) <-> the REAL fleetly
// server (`fleetly serve` on an ephemeral port, temp data dir), scripted fake LLM. No quota is spent.
import { afterAll, beforeAll, expect, setDefaultTimeout, test } from "bun:test";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { hostname } from "node:os";
import { join } from "node:path";
import { startFakeLlm, type FakeLlm } from "../fake_llm.ts";
import { type Agent, Gateway, waitFor } from "../server.ts";
import { Rig } from "../tui.ts";

setDefaultTimeout(120_000); // a test timeout makes bun kill the spawned server, failing every later test
let llm: FakeLlm, gw: Gateway, rig: Rig, sender: Agent;
beforeAll(async () => {
  llm = startFakeLlm();
  gw = await Gateway.start();
  rig = new Rig(llm.url, gw);
  sender = await gw.agent("sender");
});
afterAll(async () => {
  const left = rig.cleanup();
  llm.stop();
  await gw.stop();
  expect([...left, ...gw.leftovers()]).toEqual([]); // every tmux socket, pid, server and temp dir is gone
});

const named = (alias: string | RegExp) => () => sender.sessionNamed(alias);
const defaultAlias = (dir: string) => `${hostname()}/omp/${dir}`;
const st = (id: string) => sender.status(id);
const hdr = (id: string) => `[fleetly] Task from sender (id ${id}). Reply with fleetly_reply.`;

let A: any;
test("auto-discovered extension registers through the shared config.toml and token file", async () => {
  rig.start("proj-a");
  A = await waitFor(named(defaultAlias("proj-a")), 40_000, "registration");
  expect(A).toMatchObject({ harness: "omp", machine: hostname(), activation: "automatic", mode: "accept" });
  expect(rig.screen("proj-a")).not.toMatch(/fleetly:/); // no startup notice when compatible
});

test("task shows its exact header in the TUI, a turn starts, the model's fleetly_reply reaches the server", async () => {
  const { message_id: id } = await sender.send(A.session_id, "SECRET-ONE [[reply]]");
  await rig.approve("proj-a"); // the task asks for the same approvals as typed input
  const s = await sender.until(id, (x) => x.reply && x.execution === "succeeded", 40_000, "reply and success");
  expect(s.reply).toMatchObject({ text: "REPLY-TEXT", captured: false, status: "answered" });
  expect(s.delivery).toBe("delivered");
  const screen = await rig.waitScreen("proj-a", /SECRET-ONE/);
  expect(screen).toContain(hdr(id).slice(0, 60)); // header text (the TUI may wrap the line)
  expect(llm.requests.at(-1)!.some((m) => JSON.stringify(m).includes(hdr(id)))).toBe(true); // the model saw it verbatim
  // message text and tokens never reach the argv of our own processes (tmux, omp, the server)
  const argv = Bun.spawnSync(["ps", "-axo", "args"]).stdout.toString().split("\n").filter((l) => l.includes(rig.sock) || l.includes(rig.root) || l.includes(gw.root)).join("\n");
  expect(argv).toContain("--approval-mode=always-ask"); // the filter does select our omp
  expect(argv).not.toContain("SECRET-ONE");
  expect(argv).not.toContain(gw.token);
});

test("fleetly_reply with status declined and a reason", async () => {
  const { message_id: id } = await sender.send(A.session_id, "refuse this [[decline]]");
  await rig.approve("proj-a");
  const s = await sender.until(id, (x) => x.reply, 40_000, "declined reply");
  expect(s.reply).toMatchObject({ status: "declined", reason: "NOT-MY-JOB" });
});

test("turn ending without reply: final text captured and marked captured", async () => {
  const { message_id: id } = await sender.send(A.session_id, "plain question [[plain]]");
  const s = await sender.until(id, (x) => x.reply, 40_000, "captured reply");
  expect(s.reply).toMatchObject({ text: "PLAIN-ANSWER", captured: true });
});

test("fleetly_send_message from the model: parent is set by the bridge (hop 2), the model cannot choose it", async () => {
  const target = await gw.agent("hop-target");
  const { message_id: id } = await sender.send(A.session_id, `delegate [[send:${target.id}]]`);
  await rig.approve("proj-a", "fleetly_send_message");
  const got = await waitFor(async () => (await target.inbox()).find((m) => m.text === "CHILD-TEXT"), 40_000, "child task");
  expect(got.depth).toBe(2);
  await sender.until(id, (x) => x.execution === "succeeded", 40_000, "parent turn ended");
});

test("getSessionName after /rename reaches the server as the alias", async () => {
  rig.type("proj-a", "/rename renamed-session");
  A = await waitFor(named("renamed-session"), 20_000, "alias after rename");
});

// Real-model run 2026-12-10: the reply to what omp sent only reached the model when it polled fleetly_receive_messages.
test("a reply to what the idle session sent wakes it by itself: a new turn and the model sees the reply", async () => {
  const target = await gw.agent("reply-target");
  rig.type("proj-a", `ask them [[send:${target.id}]]`);
  await rig.approve("proj-a", "fleetly_send_message");
  const child = await waitFor(async () => (await target.inbox()).find((m) => m.text === "CHILD-TEXT"), 40_000, "child task");
  await waitFor(async () => (await sender.sessionNamed("renamed-session"))?.activity === "idle", 15_000, "idle after the user's turn");
  const turns = llm.requests.length;
  await target.tool("ack_message", { message_id: child.id }); // a mailbox session picks the task up before answering
  await target.tool("reply_message", { in_reply_to: child.id, text: "THE-ANSWER", idempotency_key: crypto.randomUUID() });
  await rig.waitScreen("proj-a", /\[fleetly\] Reply from reply-target/, 30_000);
  await waitFor(() => llm.requests.length > turns && llm.requests.at(-1)!.some((m) => JSON.stringify(m).includes("THE-ANSWER")), 30_000, "model turn with the reply");
});

test("queue task waits for the user's running turn; steer task enters it as a shared turn and is never captured", async () => {
  rig.type("proj-a", "local work [[mid]]");
  await rig.waitScreen("proj-a", /Working/);
  await waitFor(async () => (await sender.sessionNamed("renamed-session"))?.activity === "busy", 10_000, "busy heartbeat"); // the heartbeat (500 ms) reports the turn; sending earlier races it
  const q = await sender.send(A.session_id, "queued one [[plain]]");
  await Bun.sleep(2500);
  const qs = await st(q.message_id);
  expect([qs.delivery, qs.wait_reason]).toEqual(["pending", "target_busy"]); // the server holds it until the session is idle
  expect(rig.screen("proj-a")).not.toContain("queued one");
  const done = await sender.until(q.message_id, (x) => x.reply, 60_000, "queued task after idle");
  expect(done.reply.text).toBe("PLAIN-ANSWER"); // its own turn, not the user's earlier one
  await rig.waitScreen("proj-a", /queued one/);

  rig.type("proj-a", "more local work [[mid]]");
  await rig.waitScreen("proj-a", /Working/);
  const s = await sender.send(A.session_id, "steered one [[plain]]", "steer");
  await sender.until(s.message_id, (x) => x.delivery === "delivered", 60_000, "steered delivery");
  await rig.waitScreen("proj-a", /steered one/);
  const fin = await sender.until(s.message_id, (x) => x.execution === "succeeded", 60_000, "shared turn ended");
  expect(fin.reply).toBeNull(); // the shared turn's text is never attributed to the steered task
});

test("Esc cancels the task (execution cancelled), the bridge never relaunches it and holds new work until the user types", async () => {
  const { message_id: id } = await sender.send(A.session_id, "long job [[slow]]");
  await sender.until(id, (x) => x.delivery === "delivered", 30_000, "delivered");
  await rig.waitScreen("proj-a", /Working/);
  rig.keys("proj-a", "Escape");
  await sender.until(id, (x) => x.execution === "cancelled", 20_000, "cancelled");
  await waitFor(async () => (await sender.sessionNamed("renamed-session"))?.activity === "paused", 15_000, "paused heartbeat");
  const turns = llm.requests.length;
  const next = await sender.send(A.session_id, "after abort [[plain]]");
  await Bun.sleep(4000);
  expect((await st(next.message_id)).delivery).toBe("pending"); // not even claimed
  expect(llm.requests.length).toBe(turns); // no model request was relaunched
  rig.type("proj-a", "I am back");
  await sender.until(next.message_id, (x) => x.reply, 40_000, "resumed after user input");
});

test("two sessions at once receive only their own tasks", async () => {
  rig.start("proj-b");
  rig.start("proj-c");
  const B = await waitFor(named(defaultAlias("proj-b")), 40_000, "B registration");
  const C = await waitFor(named(defaultAlias("proj-c")), 40_000, "C registration");
  const mb = await sender.send(B.session_id, "MARK-FOR-B [[plain]]");
  const mc = await sender.send(C.session_id, "MARK-FOR-C [[plain]]");
  await sender.until(mb.message_id, (x) => x.reply, 40_000, "B done");
  await sender.until(mc.message_id, (x) => x.reply, 40_000, "C done");
  await rig.waitScreen("proj-b", /MARK-FOR-B/);
  expect(rig.screen("proj-b")).not.toContain("MARK-FOR-C");
  await rig.waitScreen("proj-c", /MARK-FOR-C/);
  expect(rig.screen("proj-c")).not.toContain("MARK-FOR-B");
});

test("rebinding after an omp restart: the same omp session id gets the same fleetly session back, queue intact", async () => {
  const B = await sender.sessionNamed(defaultAlias("proj-b"));
  rig.kill("proj-b"); // the terminal is closed under omp
  const queued = await sender.send(B.session_id, "waits for the restart [[plain]]");
  rig.start("proj-b", {}, ["--continue"]); // same cwd, resume the same omp session
  const again = await waitFor(named(defaultAlias("proj-b")), 60_000, "re-registration");
  expect(again.session_id).toBe(B.session_id); // external_id = the omp session id
  const s = await sender.until(queued.message_id, (x) => x.reply, 60_000, "task queued during the restart");
  expect(s.reply.text).toBe("PLAIN-ANSWER");
}, 120_000);

test("starting a new session in the same TUI is a new fleetly session", async () => {
  const before = await sender.sessionNamed(defaultAlias("proj-c"));
  rig.type("proj-c", "/new");
  const after = await waitFor(async () => {
    const s = await sender.sessionNamed(defaultAlias("proj-c"));
    return s && s.session_id !== before.session_id ? s : false;
  }, 30_000, "new registration after /new");
  const m = await sender.send(after.session_id, "post-new [[plain]]");
  await sender.until(m.message_id, (x) => x.reply, 40_000, "task after /new");
});

test("outbox: a reply and a send made while the server is down are saved and arrive when it returns, once", async () => {
  const target = await gw.agent("outage-target");
  const { message_id: id } = await sender.send(A.session_id, "answer me later [[reply]]");
  await rig.waitScreen("proj-a", /Allow tool: fleetly_reply/);
  await gw.down(); // the approval dialog is open; the reply call will find no server
  await rig.approve("proj-a");
  const state = rig.outbox;
  await waitFor(() => existsSync(state) && readdirSync(state).length === 1, 20_000, "reply saved in the outbox");
  await rig.waitScreen("proj-a", /saved on this machine/i);
  rig.type("proj-a", `now send [[send:${target.id}]]`);
  await rig.approve("proj-a", "fleetly_send_message");
  await waitFor(() => readdirSync(state).length === 2, 20_000, "send saved in the outbox");
  // what is on disk is the call and nothing secret
  for (const f of readdirSync(state)) {
    const raw = readFileSync(join(state, f), "utf8");
    expect(raw).not.toMatch(/fl[tsv]_/);
    expect(raw).not.toContain(gw.token);
  }
  await gw.up();
  const s = await sender.until(id, (x) => x.reply?.text === "REPLY-TEXT", 60_000, "reply after the server returned");
  expect(s.reply.status).toBe("answered");
  await waitFor(async () => (await target.inbox()).filter((m) => m.text === "CHILD-TEXT").length === 1, 60_000, "send after the server returned");
  await waitFor(() => readdirSync(state).length === 0, 20_000, "outbox emptied");
  await Bun.sleep(1500);
  expect((await target.inbox()).filter((m) => m.text === "CHILD-TEXT").length).toBe(1);
}, 240_000);

test("no token and no message text in the server logs or the omp transcripts", async () => {
  const logs = gw.logs();
  expect(logs).not.toMatch(/fl[tsv]_[A-Za-z0-9_-]{43}/);
  for (const t of ["SECRET-ONE", "MARK-FOR-B", "REPLY-TEXT", "CHILD-TEXT", "PLAIN-ANSWER"]) expect(logs).not.toContain(t);
  const r = Bun.spawnSync(["grep", "-rlE", "fl[tsv]_[A-Za-z0-9_-]{43}", join(rig.root, "home", ".omp")]); // ~/.config/fleetly/token is where setup puts it
  expect(r.stdout.toString().trim()).toBe(""); // no credential in any omp session file or config
});

// The approval entries `fleetly setup` writes (`tools.approval.<name>: allow`) must really be honoured by omp, by
// exact tool name and still under --approval-mode=always-ask; anything else keeps asking. Real omp, no mocks.
test("tools.approval.<name>: allow lets a fleetly tool run unprompted while bash still asks", async () => {
  const target = await gw.agent("approval-target");
  rig.allow("fleetly_send_message", "send_message");
  rig.start("proj-appr");
  const me = await waitFor(named(defaultAlias("proj-appr")), 40_000, "registration");
  const { message_id: id } = await sender.send(me.session_id, `delegate [[send:${target.id}]]`);
  const got = await waitFor(async () => (await target.inbox()).find((m) => m.text === "CHILD-TEXT"), 40_000, "child task");
  expect(got.depth).toBe(2);
  expect(rig.screen("proj-appr")).not.toMatch(/Allow tool/); // fleetly_send_message ran without a dialog
  await sender.until(id, (x) => x.execution === "succeeded", 40_000, "turn ended"); // fleetly_reply is not approved: the turn still ends (captured)

  const b = await sender.send(me.session_id, "run a command [[bash]]");
  await rig.waitScreen("proj-appr", /Allow tool: bash/); // not in the list: the dialog appears
  rig.keys("proj-appr", "Escape");
  await sender.until(b.message_id, (x) => ["succeeded", "failed", "cancelled"].includes(x.execution), 40_000, "bash turn ended");
});
