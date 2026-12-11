// fleetly bridge for Oh My Pi. Install: copy or symlink this directory to
// ~/.omp/agent/extensions/fleetly (omp auto-discovers it, no flags needed).
// Configuration: the [bridge] table of ~/.config/fleetly/config.toml, shared with the Rust side.
import { hostname } from "node:os";
import { Bridge, type Host } from "./bridge.ts";
import { GatewayClient } from "./client.ts";
import { checkCompat, checkContext, ompVersion } from "./compat.ts";
import { loadConfig } from "./config.ts";
import { outboxDir, type Result } from "./outbox.ts";

const json = (v: unknown) => ({ content: [{ type: "text", text: JSON.stringify(v) }], details: v });

/** What the model sees for a send or a reply: the answer, or a plain statement of what happened. */
function shown(r: Result, queuedNote: string) {
  if (r.outcome === "sent") return json(r.value);
  if (r.outcome === "queued") return json({ queued: true, note: queuedNote });
  if (r.outcome === "rejected") throw new Error(r.error.message);
  throw new Error("the request expired before the gateway accepted it");
}

export default function (pi: any) {
  let cfg;
  try {
    cfg = loadConfig();
  } catch (e) {
    pi.on("session_start", (_e: unknown, ctx: any) => ctx.ui.notify(`fleetly: ${(e as Error).message}`, "error"));
    return;
  }
  if (!cfg) return; // not configured: stay inert and silent

  const client = new GatewayClient(cfg);
  const reason = checkCompat(pi, ompVersion()); // a failure leaves a manual mailbox, never blind delivery
  // test-only knobs: shorten the long poll and heartbeat so the integration test runs fast
  const claimWaitMs = Number(process.env.FLEETLY_CLAIM_WAIT_MS) || undefined;
  const heartbeatMs = Number(process.env.FLEETLY_HEARTBEAT_MS) || undefined;
  let bridge: Bridge | undefined; // per session: lives in this factory's closure
  let ctx: any;

  const host: Host = {
    sessionId: () => ctx.sessionManager.getSessionId(),
    sessionName: () => pi.getSessionName?.() || undefined,
    titleSource: () => (typeof ctx?.sessionManager?.titleSource === "string" ? ctx.sessionManager.titleSource : undefined),
    cwd: () => ctx.cwd,
    machine: () => hostname(),
    isIdle: () => (typeof ctx.isIdle === "function" ? ctx.isIdle() : false),
    send: (content, steer) =>
      pi.sendMessage(
        { customType: "fleetly.task", content, display: true, attribution: "agent" },
        steer ? { triggerTurn: true, deliverAs: "steer" } : { triggerTurn: true },
      ),
    every: (fn, ms) => {
      if (typeof ctx.setInterval !== "function" || typeof ctx.clearTimer !== "function") {
        const t = setInterval(fn, ms); // the compatibility check already flagged this session as a manual mailbox
        return () => clearInterval(t);
      }
      const t = ctx.setInterval(fn, ms);
      return () => ctx.clearTimer(t);
    },
    notify: (m, l) => ctx.ui.notify(m, l),
  };

  if (typeof pi.registerTool !== "function" || !pi.zod) {
    if (typeof pi.on === "function") pi.on("session_start", (_e: unknown, c: any) => c.ui?.notify?.(`fleetly: manual mailbox, ${reason}`, "warning"));
    return;
  }
  const z = pi.zod;
  const live = () => {
    if (!bridge) throw new Error("fleetly is not active in this session");
    return bridge;
  };
  const tool = (name: string, description: string, parameters: unknown, run: (b: Bridge, p: any) => Promise<unknown>) =>
    pi.registerTool({
      name,
      label: name,
      description,
      parameters,
      // OMP defaults extension tools to "discoverable": mounted behind bash, schema never sent to the model.
      loadMode: "essential",
      async execute(_id: string, params: unknown) {
        return await run(live(), params);
      },
    });

  tool(
    "fleetly_reply",
    "Answer a fleetly task, the message that starts with '[fleetly] Task from'. task_id is the id in its header. " +
      "To refuse, set status to declined and give a reason. One reply per task.",
    z.object({
      task_id: z.string(),
      text: z.string().optional(),
      status: z.enum(["answered", "declined"]).optional(),
      reason: z.string().optional(),
    }),
    async (b, { task_id, ...rest }) => shown(await b.reply({ in_reply_to: task_id, ...rest }), "the gateway is unreachable; the reply is saved on this machine and will be sent when it returns. Do not send it again."),
  );
  tool(
    "fleetly_send_message",
    "Send a task to another agent session (see fleetly_list_sessions). mode queue waits for the target to be idle, steer inserts into its running turn.",
    z.object({ to_session_id: z.string(), text: z.string().min(1), mode: z.enum(["queue", "steer"]).optional(), idempotency_key: z.string().min(1).max(128).optional() }),
    async (b, p) => shown(await b.sendMessage(p), "the gateway is unreachable; the message is saved on this machine and will be sent when it returns. Do not send it again."),
  );
  tool(
    "fleetly_list_sessions",
    "List the agent sessions you can send tasks to.",
    z.object({
      machine: z.string().optional(),
      harness: z.string().optional(),
      alias: z.string().optional(),
      presence: z.enum(["online", "unknown", "offline"]).optional(),
      capability: z.enum(["wake_idle", "steer_active", "reply_by_turn"]).optional(),
      cursor: z.string().optional(),
      limit: z.number().int().min(1).max(200).optional(),
    }),
    async (b, p) => json(await b.tool("list_sessions", p)),
  );
  tool("fleetly_message_status", "Delivery, execution and reply of a message you sent.", z.object({ message_id: z.string() }), async (b, p) => json(await b.tool("message_status", p)));
  tool("fleetly_receive_messages", "Read your fleetly mailbox (replies, and tasks while the session mode is not accept).", z.object({ limit: z.number().int().min(1).max(50).optional() }), async (b, p) => json(await b.tool("receive_messages", p)));
  tool("fleetly_ack_message", "Confirm you picked up a message from fleetly_receive_messages; its text is then deleted.", z.object({ message_id: z.string() }), async (b, p) => json(await b.tool("ack_message", p)));
  tool(
    "fleetly_session_mode",
    "Choose what this session accepts: accept (tasks start turns), mailbox_only (tasks wait in fleetly_receive_messages) or closed (no tasks).",
    z.object({ mode: z.enum(["accept", "mailbox_only", "closed"]) }),
    async (b, p) => json(await b.tool("session_mode", p)),
  );

  pi.on("session_start", (_e: unknown, c: any) => {
    ctx = c;
    if (c.agent?.kind !== "main") return; // subagents never register
    const why = reason ?? checkContext(c);
    if (why) c.ui.notify(`fleetly: manual mailbox, ${why}`, "warning");
    bridge = new Bridge(client, host, { claimWaitMs, heartbeatMs, outboxDir: outboxDir(), manualReason: why });
    try {
      bridge.start();
    } catch (e) {
      c.ui.notify(`fleetly: cannot start: ${(e as Error).message}`, "error");
    }
  });
  const reset = async (_e: unknown, c: any) => {
    ctx = c;
    await bridge?.reset();
  };
  pi.on("session_switch", reset);
  pi.on("session_clear", reset);
  pi.on("session_shutdown", async () => {
    await bridge?.stop();
  });
  pi.on("input", (_e: unknown, c: any) => {
    ctx = c;
    bridge?.onUserInput();
  });
  pi.on("message_start", (e: any) => bridge?.onMessage(e.message));
  pi.on("agent_start", () => bridge?.onAgentStart());
  pi.on("agent_end", (e: any, c: any) => {
    ctx = c;
    bridge?.onAgentEnd(e.messages);
  });
}
