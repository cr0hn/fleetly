// Scripted OpenAI-compatible chat server so omp turns are deterministic and free.
// Behaviour is chosen by markers in the latest non-tool message:
//   [[reply]]  call fleetly_reply with the task id found in the message, then say "done"
//   [[decline]] call fleetly_reply with status declined and a reason
//   [[send:ID]] call fleetly_send_message to session ID
//   [[bash]]   call omp's bash tool (it must still ask for approval)
//   [[plain]]  answer "PLAIN-ANSWER" without replying
//   [[slow]]   stream tokens for ~60 s (until the client disconnects)
//   [[mid]]    stream tokens for ~6 s
//   anything else answers "ok"
type Msg = { role: string; content?: unknown; tool_calls?: unknown };

const text = (c: unknown): string =>
  typeof c === "string" ? c : Array.isArray(c) ? c.map((p) => (p as { text?: string }).text ?? "").join("") : "";

export type FakeLlm = { url: string; requests: Msg[][]; stop(): void };

export function startFakeLlm(): FakeLlm {
  const requests: Msg[][] = [];
  const server = Bun.serve({
    port: 0,
    async fetch(req) {
      const path = new URL(req.url).pathname;
      if (path.endsWith("/models")) return Response.json({ data: [{ id: "fake-model", object: "model" }] });
      if (!path.endsWith("/chat/completions")) return new Response("not found", { status: 404 });
      const body = (await req.json()) as { messages: Msg[] };
      requests.push(body.messages);
      const msgs = body.messages;
      const last = msgs[msgs.length - 1];
      const lastUser = [...msgs].reverse().find((m) => m.role === "user");
      const prompt = text(lastUser?.content);
      const enc = new TextEncoder();
      const chunk = (delta: object, finish: string | null = null) =>
        enc.encode(
          `data: ${JSON.stringify({ id: "c1", object: "chat.completion.chunk", created: 1, model: "fake-model", choices: [{ index: 0, delta, finish_reason: finish }] })}\n\n`,
        );
      const stream = new ReadableStream({
        async start(ctrl) {
          ctrl.enqueue(chunk({ role: "assistant", content: "" }));
          if (last?.role === "tool") {
            ctrl.enqueue(chunk({ content: "done" }));
            ctrl.enqueue(chunk({}, "stop"));
          } else if (prompt.includes("[[reply]]") || prompt.includes("[[decline]]") || prompt.includes("[[bash]]") || /\[\[send:/.test(prompt)) {
            const id = /\(id ([^),\s]+)/.exec(prompt)?.[1] ?? "unknown";
            const to = /\[\[send:([^\]]+)\]\]/.exec(prompt)?.[1];
            const [name, args] = prompt.includes("[[bash]]")
              ? ["bash", { command: "echo fleetly-approval-check" }]
              : to
              ? ["fleetly_send_message", { to_session_id: to, text: "CHILD-TEXT" }]
              : prompt.includes("[[decline]]")
                ? ["fleetly_reply", { task_id: id, status: "declined", reason: "NOT-MY-JOB" }]
                : ["fleetly_reply", { task_id: id, text: "REPLY-TEXT" }];
            ctrl.enqueue(chunk({ tool_calls: [{ index: 0, id: "call_1", type: "function", function: { name, arguments: JSON.stringify(args) } }] }));
            ctrl.enqueue(chunk({}, "tool_calls"));
          } else if (prompt.includes("[[slow]]") || prompt.includes("[[mid]]")) {
            for (let i = 0; i < (prompt.includes("[[mid]]") ? 60 : 600); i++) {
              try {
                ctrl.enqueue(chunk({ content: `tok${i} ` }));
              } catch {
                return; // client went away (turn aborted)
              }
              await new Promise((r) => setTimeout(r, 100));
            }
            ctrl.enqueue(chunk({}, "stop"));
          } else {
            ctrl.enqueue(chunk({ content: prompt.includes("[[plain]]") ? "PLAIN-ANSWER" : "ok" }));
            ctrl.enqueue(chunk({}, "stop"));
          }
          ctrl.enqueue(enc.encode("data: [DONE]\n\n"));
          ctrl.close();
        },
      });
      return new Response(stream, { headers: { "content-type": "text/event-stream" } });
    },
  });
  return { url: `http://127.0.0.1:${server.port}/v1`, requests, stop: () => server.stop(true) };
}
