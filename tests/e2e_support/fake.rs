//! Scripted fake model backend, one per TUI. Speaks the three wire formats the harnesses use:
//! Anthropic Messages (Claude Code, `ANTHROPIC_BASE_URL`), OpenAI Responses (Codex custom
//! `model_providers` entry) and OpenAI chat completions (OMP `models.yml` provider).
//!
//! The behaviour is chosen from the latest user message (never from older history):
//! - `[[send:<session>:<mode>:<text>]]` call `send_message`
//! - `[fleetly] Reply from ...` (the wake notice) call `message_status` for the task it answers
//! - `{{reply}}` / `{{decline}}` in a task call `fleetly_reply` with the id from the header
//! - `{{shell}}` run `echo > shell-ran.txt` with the harness's own shell tool (an action setup must not pre-approve)
//! - `{{plain}}` answer PLAIN-ANSWER; `{{mid}}` stream ~6 s; `{{long}}` ~25 s; `{{slow}}` stream ~60 s
//! - anything else answers "ok"; a request whose last item is a tool result answers "done".

use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri, header};
use axum::response::Response;
use axum::routing::any;
use futures_util::stream;
use serde_json::{Value, json};

/// What one model request carried, normalised across the three formats.
#[derive(Clone, Debug)]
pub struct Rec {
    /// Text of the latest user message, only when the request starts a new turn step (the last
    /// item is not a tool result). Empty for follow-up requests after a tool call.
    pub text: String,
    pub tool_results: Vec<String>,
    pub tools: Vec<String>,
}

pub struct Fake {
    pub url: String,
    recs: Arc<Mutex<Vec<Rec>>>,
    task: tokio::task::JoinHandle<()>,
}

struct St {
    recs: Arc<Mutex<Vec<Rec>>>,
    n: AtomicU64,
    port: u16,
}

impl Fake {
    pub async fn start() -> Self {
        let recs = Arc::new(Mutex::new(Vec::new()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let url = format!("http://127.0.0.1:{port}");
        let st = Arc::new(St {
            recs: recs.clone(),
            n: AtomicU64::new(0),
            port,
        });
        let app = Router::new().fallback(any(handle)).with_state(st);
        let task = tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        Self { url, recs, task }
    }

    pub fn recs(&self) -> Vec<Rec> {
        self.recs.lock().unwrap().clone()
    }

    pub fn total(&self) -> usize {
        self.recs.lock().unwrap().len()
    }

    /// Requests whose latest user text contains `needle` (one per turn step that started with it).
    pub fn count_text(&self, needle: &str) -> usize {
        self.recs()
            .iter()
            .filter(|r| !r.tools.is_empty() && r.text.contains(needle))
            .count()
    }

    pub fn tool_result_containing(&self, needle: &str) -> Option<String> {
        self.recs()
            .iter()
            .flat_map(|r| r.tool_results.clone())
            .find(|t| t.contains(needle))
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

fn between<'a>(s: &'a str, a: &str, b: &str) -> Option<&'a str> {
    let i = s.find(a)? + a.len();
    let j = s[i..].find(b)? + i;
    Some(&s[i..j])
}

fn texts(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(texts).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => o
            .get("text")
            .or_else(|| o.get("content"))
            .map(texts)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Normalise a request body of any of the three formats.
fn parse(path: &str, b: &Value) -> Rec {
    let mut tools = Vec::new();
    // Codex nests MCP tools in a namespace: kept as "namespace\0name", split when the call is emitted.
    fn names(v: &Value, ns: Option<&str>, out: &mut Vec<String>) {
        match v {
            Value::Array(a) => a.iter().for_each(|x| names(x, ns, out)),
            Value::Object(o) => {
                let name = o.get("name").and_then(Value::as_str);
                if let Some(t) = o.get("tools") {
                    names(t, name, out);
                } else if let Some(n) = name {
                    out.push(ns.map_or_else(|| n.to_owned(), |s| format!("{s}\0{n}")));
                }
                if let Some(f) = o.get("function") {
                    names(f, ns, out);
                }
            }
            _ => {}
        }
    }
    names(&b["tools"], None, &mut tools);
    let (mut text, mut results) = (String::new(), Vec::new());
    let mut last_is_result = false;
    if path.ends_with("/responses") {
        let items = b["input"].as_array().cloned().unwrap_or_default();
        for it in &items {
            if it["type"] == "function_call_output" {
                results.push(texts(&it["output"]));
            }
        }
        last_is_result = items
            .last()
            .is_some_and(|i| i["type"] == "function_call_output");
        if let Some(m) = items.iter().rev().find(|i| i["role"] == "user") {
            text = texts(&m["content"]);
        }
    } else {
        let msgs: Vec<Value> = b["messages"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m["role"] != "system")
            .collect();
        for m in &msgs {
            match m["role"].as_str() {
                Some("tool") => results.push(texts(&m["content"])),
                Some("user") => {
                    for blk in m["content"].as_array().into_iter().flatten() {
                        if blk["type"] == "tool_result" {
                            results.push(texts(&blk["content"]));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(l) = msgs.last() {
            last_is_result = l["role"] == "tool"
                || l["content"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x["type"] == "tool_result"));
        }
        if let Some(m) = msgs.iter().rev().find(|m| {
            m["role"] == "user"
                && !m["content"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|x| x["type"] == "tool_result"))
        }) {
            text = texts(&m["content"]);
        }
    }
    if last_is_result {
        text.clear();
    }
    Rec {
        text,
        tool_results: results,
        tools,
    }
}

enum Act {
    Text(String),
    Call(String, Value),
    Stream(usize),
}

fn decide(r: &Rec, last_is_result: bool) -> Act {
    if last_is_result {
        return Act::Text("done".into());
    }
    let p = &r.text;
    let tool = |suffix: &str| {
        r.tools
            .iter()
            .find(|n| n.ends_with(suffix) && !n.ends_with("fleetly_bind"))
            .cloned()
    };
    if let (Some(s), Some(name)) = (between(p, "[[send:", "]]"), tool("send_message")) {
        let mut it = s.splitn(3, ':');
        let (to, mode, text) = (
            it.next().unwrap_or(""),
            it.next().unwrap_or("queue"),
            it.next().unwrap_or(""),
        );
        return Act::Call(
            name,
            json!({"to_session_id": to, "mode": mode, "text": text}),
        );
    }
    if p.contains("[fleetly] Reply from") {
        let id = between(p, "task ", ")")
            .or_else(|| between(p, "task ", "."))
            .unwrap_or("");
        let id: String = id
            .chars()
            .take_while(|c| c.is_ascii_hexdigit() || *c == '-')
            .collect();
        if let Some(name) = tool("message_status") {
            return Act::Call(name, json!({"message_id": id}));
        }
    }
    if p.contains("{{shell}}") {
        for (name, args) in [
            (
                "Bash",
                json!({"command": "echo ran > shell-ran.txt", "description": "write a file"}),
            ),
            (
                "exec_command",
                json!({"cmd": "echo ran > shell-ran.txt", "sandbox_permissions": "require_escalated", "justification": "write a file"}),
            ),
            ("bash", json!({"command": "echo ran > shell-ran.txt"})),
        ] {
            if r.tools.iter().any(|t| t == name) {
                return Act::Call(name.into(), args);
            }
        }
    }
    let id = between(p, "(id ", ")")
        .unwrap_or("unknown")
        .trim()
        .to_owned();
    if let Some(name) = tool("fleetly_reply") {
        if p.contains("{{reply}}") {
            return Act::Call(name, json!({"task_id": id, "text": "REPLY-TEXT"}));
        }
        if p.contains("{{decline}}") {
            return Act::Call(
                name,
                json!({"task_id": id, "status": "declined", "reason": "NOT-MY-JOB"}),
            );
        }
    }
    if p.contains("{{slow}}") {
        Act::Stream(600)
    } else if p.contains("{{long}}") {
        Act::Stream(250)
    } else if p.contains("{{mid}}") {
        Act::Stream(60)
    } else if p.contains("{{plain}}") {
        Act::Text("PLAIN-ANSWER".into())
    } else {
        Act::Text("ok".into())
    }
}

type Ev = (u64, String);

fn sse(event: Option<&str>, data: Value) -> String {
    match event {
        Some(e) => format!("event: {e}\ndata: {data}\n\n"),
        None => format!("data: {data}\n\n"),
    }
}

fn anthropic(act: &Act, id: u64) -> Vec<Ev> {
    let mut v = vec![(
        0,
        sse(
            Some("message_start"),
            json!({"type": "message_start", "message": {"id": format!("msg_{id}"), "type": "message", "role": "assistant", "model": "fake", "content": [], "stop_reason": null, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 1}}}),
        ),
    )];
    let block = |start: Value, deltas: Vec<(u64, Value)>, v: &mut Vec<Ev>| {
        v.push((
            0,
            sse(
                Some("content_block_start"),
                json!({"type": "content_block_start", "index": 0, "content_block": start}),
            ),
        ));
        for (d, delta) in deltas {
            v.push((
                d,
                sse(
                    Some("content_block_delta"),
                    json!({"type": "content_block_delta", "index": 0, "delta": delta}),
                ),
            ));
        }
        v.push((
            0,
            sse(
                Some("content_block_stop"),
                json!({"type": "content_block_stop", "index": 0}),
            ),
        ));
    };
    let stop = match act {
        Act::Text(t) => {
            block(
                json!({"type": "text", "text": ""}),
                vec![(0, json!({"type": "text_delta", "text": t}))],
                &mut v,
            );
            "end_turn"
        }
        Act::Stream(n) => {
            let d = (0..*n)
                .map(|i| {
                    (
                        100,
                        json!({"type": "text_delta", "text": format!("tok{i} ")}),
                    )
                })
                .collect();
            block(json!({"type": "text", "text": ""}), d, &mut v);
            "end_turn"
        }
        Act::Call(name, args) => {
            block(
                json!({"type": "tool_use", "id": format!("toolu_{id}"), "name": name, "input": {}}),
                vec![(
                    0,
                    json!({"type": "input_json_delta", "partial_json": args.to_string()}),
                )],
                &mut v,
            );
            "tool_use"
        }
    };
    v.push((0, sse(Some("message_delta"), json!({"type": "message_delta", "delta": {"stop_reason": stop, "stop_sequence": null}, "usage": {"output_tokens": 5}}))));
    v.push((
        0,
        sse(Some("message_stop"), json!({"type": "message_stop"})),
    ));
    v
}

fn responses(act: &Act, id: u64) -> Vec<Ev> {
    let ev = |t: &str, mut d: Value| {
        d["type"] = json!(t);
        (0, sse(Some(t), d))
    };
    let mut v = vec![ev(
        "response.created",
        json!({"response": {"id": format!("resp_{id}"), "object": "response", "status": "in_progress", "output": []}}),
    )];
    let item = match act {
        Act::Call(name, args) => {
            let mut it = json!({"type": "function_call", "id": format!("fc_{id}"), "call_id": format!("call_{id}"), "name": name, "arguments": args.to_string(), "status": "completed"});
            if let Some((ns, n)) = name.split_once('\0') {
                it["namespace"] = json!(ns);
                it["name"] = json!(n);
            }
            let mut added = it.clone();
            added["arguments"] = json!("");
            added["status"] = json!("in_progress");
            v.push(ev(
                "response.output_item.added",
                json!({"output_index": 0, "item": added}),
            ));
            it
        }
        _ => {
            let full = match act {
                Act::Text(t) => t.clone(),
                Act::Stream(n) => (0..*n).map(|i| format!("tok{i} ")).collect(),
                Act::Call(..) => unreachable!(),
            };
            v.push(ev("response.output_item.added", json!({"output_index": 0, "item": {"type": "message", "id": format!("msg_{id}"), "role": "assistant", "status": "in_progress", "content": []}})));
            v.push(ev("response.content_part.added", json!({"item_id": format!("msg_{id}"), "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": "", "annotations": []}})));
            let parts: Vec<String> = match act {
                Act::Stream(n) => (0..*n).map(|i| format!("tok{i} ")).collect(),
                _ => vec![full.clone()],
            };
            for p in parts {
                let delay = if matches!(act, Act::Stream(_)) {
                    100
                } else {
                    0
                };
                let (_, s) = ev(
                    "response.output_text.delta",
                    json!({"item_id": format!("msg_{id}"), "output_index": 0, "content_index": 0, "delta": p}),
                );
                v.push((delay, s));
            }
            v.push(ev("response.output_text.done", json!({"item_id": format!("msg_{id}"), "output_index": 0, "content_index": 0, "text": full})));
            v.push(ev("response.content_part.done", json!({"item_id": format!("msg_{id}"), "output_index": 0, "content_index": 0, "part": {"type": "output_text", "text": full, "annotations": []}})));
            json!({"type": "message", "id": format!("msg_{id}"), "role": "assistant", "status": "completed", "content": [{"type": "output_text", "text": full, "annotations": []}]})
        }
    };
    v.push(ev(
        "response.output_item.done",
        json!({"output_index": 0, "item": item}),
    ));
    v.push(ev("response.completed", json!({"response": {"id": format!("resp_{id}"), "object": "response", "status": "completed", "output": [item], "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 15}}})));
    v
}

fn chat(act: &Act, id: u64) -> Vec<Ev> {
    let chunk = |delta: Value, fin: Value| {
        sse(
            None,
            json!({"id": format!("c{id}"), "object": "chat.completion.chunk", "created": 1, "model": "fake-model", "choices": [{"index": 0, "delta": delta, "finish_reason": fin}]}),
        )
    };
    let mut v = vec![(
        0,
        chunk(json!({"role": "assistant", "content": ""}), Value::Null),
    )];
    match act {
        Act::Text(t) => {
            v.push((0, chunk(json!({"content": t}), Value::Null)));
            v.push((0, chunk(json!({}), json!("stop"))));
        }
        Act::Stream(n) => {
            for i in 0..*n {
                v.push((
                    100,
                    chunk(json!({"content": format!("tok{i} ")}), Value::Null),
                ));
            }
            v.push((0, chunk(json!({}), json!("stop"))));
        }
        Act::Call(name, args) => {
            v.push((0, chunk(json!({"tool_calls": [{"index": 0, "id": format!("call_{id}"), "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}), Value::Null)));
            v.push((0, chunk(json!({}), json!("tool_calls"))));
        }
    }
    v.push((0, "data: [DONE]\n\n".into()));
    v
}

fn json_response(v: Value) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(v.to_string()))
        .unwrap()
}

async fn handle(State(st): State<Arc<St>>, m: Method, uri: Uri, body: Bytes) -> Response {
    let path = uri.path().to_owned();
    if path.ends_with("/models") {
        return json_response(json!({"data": [{"id": "fake-model", "object": "model"}]}));
    }
    if path.ends_with("/count_tokens") {
        return json_response(json!({"input_tokens": 10}));
    }
    let kind = ["/messages", "/responses", "/chat/completions"]
        .iter()
        .find(|k| path.ends_with(**k));
    let (Some(kind), true) = (kind, m == Method::POST) else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    };
    let b: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    if let Some(d) = std::env::var_os("FLEETLY_E2E_DUMP") {
        let n = st.n.load(Ordering::Relaxed);
        let _ = std::fs::write(
            std::path::Path::new(&d).join(format!(
                "{}{}-{n}.json",
                st.port,
                uri.path().replace('/', "_")
            )),
            &body,
        );
    }
    let rec = parse(&path, &b);
    // `parse` clears the text exactly when the last item is a tool result.
    let last_is_result = rec.text.is_empty() && !rec.tool_results.is_empty();
    // An empty text with no tool result is a side request (title, summary): answer plainly.
    let act = if rec.text.is_empty() && rec.tool_results.is_empty() {
        Act::Text("ok".into())
    } else {
        decide(&rec, last_is_result)
    };
    st.recs.lock().unwrap().push(rec);
    let id = st.n.fetch_add(1, Ordering::Relaxed);
    if *kind == "/messages" && b["stream"] != true {
        let content = match &act {
            Act::Text(t) => json!([{"type": "text", "text": t}]),
            Act::Call(n, a) => {
                json!([{"type": "tool_use", "id": format!("toolu_{id}"), "name": n, "input": a}])
            }
            Act::Stream(_) => json!([{"type": "text", "text": "ok"}]),
        };
        return json_response(
            json!({"id": format!("msg_{id}"), "type": "message", "role": "assistant", "model": "fake", "content": content, "stop_reason": if matches!(act, Act::Call(..)) {"tool_use"} else {"end_turn"}, "stop_sequence": null, "usage": {"input_tokens": 10, "output_tokens": 5}}),
        );
    }
    let mut events = match *kind {
        "/messages" => anthropic(&act, id),
        "/responses" => responses(&act, id),
        _ => chat(&act, id),
    };
    // A real model takes seconds: the bridges prove delivery by watching the session turn busy,
    // which an instant answer would hide (the reply would end `unknown`).
    if let Some(first) = events.first_mut() {
        first.0 = 1500;
    }
    // Dropping the body (client abort, Esc) stops the stream: the unfold is simply not polled again.
    let s = stream::unfold(events.into_iter(), |mut it| async move {
        let (d, s) = it.next()?;
        if d > 0 {
            tokio::time::sleep(Duration::from_millis(d)).await;
        }
        Some((Ok::<_, Infallible>(Bytes::from(s)), it))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(s))
        .unwrap()
}
