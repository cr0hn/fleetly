//! End-to-end rig: the real `fleetly serve` (built binary, ephemeral port, temp data dir), real
//! Claude Code / Codex / OMP TUIs in tmux on private sockets with throw-away HOME, and one
//! scripted fake model backend per TUI (`fake.rs`), so a run spends no model quota.
//!
//! Nothing here touches the user's `~/.claude`, `~/.codex` or `~/.omp`: every harness gets its
//! own HOME. Cleanup (`World::finish`, also run by `Drop`): tmux server and socket file, the
//! Codex daemons, any process whose command line mentions the temp root, the temp root itself.
#![allow(dead_code)]

pub mod fake;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use fake::Fake;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

const FLEETLY_TOOLS: [&str; 9] = [
    "fleetly_reply",
    "send_message",
    "message_status",
    "list_sessions",
    "receive_messages",
    "ack_message",
    "session_mode",
    "outbox_status",
    "fleetly_bind",
];

pub const PATH: &str = "/opt/homebrew/bin:/usr/bin:/bin";

fn sh(cmd: &mut Command) -> String {
    let o = cmd.stdin(Stdio::null()).output().unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn tool_dir(bin: &str) -> String {
    which::which(bin)
        .unwrap_or_else(|_| panic!("{bin} not found in PATH"))
        .parent()
        .unwrap()
        .display()
        .to_string()
}

pub struct Stack {
    pub root: PathBuf,
    pub port: u16,
    pub config: PathBuf,
    pub data: PathBuf,
    token: String,
    child: Option<Child>,
    starts: u32,
    http: reqwest::Client,
    probe: Option<(String, String)>,
}

pub struct MsgRow {
    pub id: String,
    pub kind: String,
    pub from: String,
    pub to: String,
    pub delivery: String,
    pub execution: String,
    pub reason: Option<String>,
    pub body: Option<String>,
}

impl Stack {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn env(&self, c: &mut Command) {
        c.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.root)
            .env("FLEETLY_CONFIG", &self.config)
            .env("XDG_STATE_HOME", self.root.join("srvstate"))
            .env("RUST_LOG", "fleetly=debug,warn");
    }

    async fn new(root: &Path) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let config = root.join("config.toml");
        let tokfile = root.join("token");
        let data = root.join("data");
        std::fs::write(
            &config,
            format!(
                "[server]\nbind = \"127.0.0.1:{port}\"\ndata_dir = \"{}\"\n\n[bridge]\nurl = \"http://127.0.0.1:{port}\"\ntoken_file = \"{}\"\n",
                data.display(),
                tokfile.display()
            ),
        )
        .unwrap();
        let mut s = Self {
            root: root.to_owned(),
            port,
            config,
            data,
            token: String::new(),
            child: None,
            starts: 0,
            http: reqwest::Client::new(),
            probe: None,
        };
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetly"));
        s.env(&mut c);
        s.token = sh(c.args(["token", "create", "e2e"])).trim().to_owned();
        assert!(
            s.token.starts_with("flt_") || !s.token.is_empty(),
            "token create failed"
        );
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tokfile)
                .unwrap();
            writeln!(f, "{}", s.token).unwrap();
        }
        s.up().await;
        let v = s
            .call("register", &s.token.clone(), json!({"harness": "omp", "machine": "probe", "alias": "probe", "external_id": "probe", "capabilities": []}))
            .await;
        s.probe = Some((
            v["session_id"].as_str().unwrap().to_owned(),
            v["session_token"].as_str().unwrap().to_owned(),
        ));
        s
    }

    pub async fn up(&mut self) {
        self.starts += 1;
        let log =
            std::fs::File::create(self.root.join(format!("server-{}.log", self.starts))).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_fleetly"));
        self.env(&mut c);
        self.child = Some(
            c.arg("serve")
                .stdout(Stdio::null())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        let end = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(r) = self
                .http
                .get(format!("{}/healthz", self.url()))
                .send()
                .await
                && r.status().is_success()
            {
                return;
            }
            assert!(Instant::now() < end, "server never became healthy");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// SIGKILL of our own child: a crash, the hardest restart.
    pub fn crash(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn logs(&self) -> String {
        (1..=self.starts)
            .filter_map(|i| std::fs::read_to_string(self.root.join(format!("server-{i}.log"))).ok())
            .collect()
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    async fn call(&self, path: &str, tok: &str, body: Value) -> Value {
        let r = self
            .http
            .post(format!("{}/v1/{path}", self.url()))
            .bearer_auth(tok)
            .json(&body)
            .send()
            .await
            .unwrap();
        let t = r.text().await.unwrap();
        serde_json::from_str(&t).unwrap_or(Value::Null)
    }

    /// `list_sessions` through a plain probe session (the harness sessions are real TUIs).
    pub async fn sessions(&self, harness: &str) -> Vec<Value> {
        let tok = self.probe.clone().unwrap().1;
        let v = self
            .call(
                "tools/list_sessions",
                &tok,
                json!({"harness": harness, "limit": 200}),
            )
            .await;
        v["sessions"].as_array().cloned().unwrap_or_default()
    }

    pub fn rows(&self) -> Vec<MsgRow> {
        let Ok(c) = Connection::open_with_flags(
            self.data.join("fleetly.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        ) else {
            return vec![];
        };
        let mut st = c
            .prepare("SELECT id, kind, from_session, to_session, delivery_state, execution_state, reason, body FROM messages ORDER BY seq")
            .unwrap();
        st.query_map([], |r| {
            Ok(MsgRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                from: r.get(2)?,
                to: r.get(3)?,
                delivery: r.get(4)?,
                execution: r.get(5)?,
                reason: r.get(6)?,
                body: r.get(7)?,
            })
        })
        .unwrap()
        .filter_map(Result::ok)
        .collect()
    }

    pub fn tasks_from(&self, sender: &str) -> Vec<MsgRow> {
        self.rows()
            .into_iter()
            .filter(|m| m.kind == "task" && m.from == sender)
            .collect()
    }

    pub fn reply_to(&self, task: &str) -> Option<MsgRow> {
        let c = Connection::open_with_flags(
            self.data.join("fleetly.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()?;
        let id: String = c
            .query_row(
                "SELECT id FROM messages WHERE kind = 'reply' AND in_reply_to = ?1",
                [task],
                |r| r.get(0),
            )
            .ok()?;
        self.rows().into_iter().find(|m| m.id == id)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum H {
    Claude,
    Codex,
    Omp,
}

impl H {
    pub fn name(self) -> &'static str {
        match self {
            H::Claude => "claude",
            H::Codex => "codex",
            H::Omp => "omp",
        }
    }
}

pub struct Tui {
    pub h: H,
    pub session: String,
    pub dir: PathBuf,
    pub fake: Fake,
    pub id: String,
    pub alias: String,
    home: PathBuf,
    codex_home: Option<PathBuf>,
}

pub struct World {
    pub stack: Stack,
    pub sock: String,
    pub root: PathBuf,
    tuis: Vec<(String, PathBuf, Option<PathBuf>)>,
    pids: Vec<u32>,
    socket_file: Option<String>,
    n: u32,
    done: bool,
}

const CLAUDE_KEY: &str = "sk-ant-api03-fakefakefakefakefakefake1234";

impl World {
    pub async fn new(label: &str) -> Self {
        let root = tempfile::Builder::new()
            .prefix("fle2e")
            .tempdir_in("/tmp")
            .unwrap()
            .keep()
            .canonicalize()
            .unwrap();
        let stack = Stack::new(&root).await;
        Self {
            stack,
            sock: format!("fle2e-{label}-{}", std::process::id()),
            root,
            tuis: vec![],
            pids: vec![],
            socket_file: None,
            n: 0,
            done: false,
        }
    }

    fn tmux(&self, args: &[&str]) -> String {
        sh(Command::new("tmux")
            .args(["-L", &self.sock, "-f", "/dev/null"])
            .args(args))
    }

    pub fn pane(&self, t: &Tui) -> String {
        self.tmux(&["capture-pane", "-p", "-t", &t.session])
    }

    pub fn keys(&self, t: &Tui, k: &[&str]) {
        let mut a = vec!["send-keys", "-t", &t.session];
        a.extend(k);
        self.tmux(&a);
    }

    pub fn type_line(&self, t: &Tui, text: &str) {
        self.tmux(&["send-keys", "-t", &t.session, "-l", text]);
        std::thread::sleep(Duration::from_millis(300));
        self.keys(t, &["Enter"]);
    }

    /// Poll `cond` every 250 ms. Nobody answers approval prompts here: after `fleetly setup`
    /// fleetly's own tools must run unprompted, so an OMP "Allow tool:" dialog fails the test.
    pub async fn wait(&self, tuis: &[&Tui], secs: u64, what: &str, cond: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        loop {
            if cond() {
                return;
            }
            for t in tuis {
                if t.h == H::Omp {
                    let pane = self.pane(t);
                    assert!(
                        !pane.lines().any(|l| l.contains("Allow tool:")
                            && FLEETLY_TOOLS.iter().any(|t| l.contains(t))),
                        "unexpected approval prompt for a fleetly tool:\n{pane}"
                    );
                }
            }
            if Instant::now() > end {
                let panes: String = tuis
                    .iter()
                    .map(|t| {
                        format!(
                            "--- {} {} ---\n{}\nmodel requests: {:#?}\n",
                            t.h.name(),
                            t.session,
                            self.pane(t),
                            t.fake
                                .recs()
                                .iter()
                                .map(|r| (
                                    r.text.chars().take(300).collect::<String>(),
                                    r.tool_results
                                        .iter()
                                        .map(|x| x.chars().take(300).collect::<String>())
                                        .collect::<Vec<_>>()
                                ))
                                .collect::<Vec<_>>()
                        )
                    })
                    .collect();
                panic!(
                    "timeout ({secs}s) waiting for {what}\n{panes}\nserver rows: {:?}",
                    self.stack
                        .rows()
                        .iter()
                        .map(|m| (&m.kind, &m.delivery, &m.execution, &m.reason))
                        .collect::<Vec<_>>()
                );
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// What a user does after installing: `fleetly setup` for this harness, in its own HOME. The
    /// bridge config (URL, token), the registration and the approvals all come from setup.
    fn install(&self, h: H, home: &Path, path_dir: &str) {
        let o = Command::new(env!("CARGO_BIN_EXE_fleetly"))
            .args([
                "setup",
                "--harness",
                h.name(),
                "--url",
                &self.stack.url(),
                "--token-file",
            ])
            .arg(self.root.join("token"))
            .env_clear()
            .env("HOME", home)
            .env("PATH", format!("{path_dir}:{PATH}"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "fleetly setup --harness {}: {}{}",
            h.name(),
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
    }

    /// Start one TUI of harness `h` against its own fake backend and wait until its bridge has
    /// registered a new idle session. `dirname` is the folder name: OMP and Codex derive the alias
    /// from it, so the same `dirname` under a different `label` gives a same-alias decoy.
    pub async fn tui(&mut self, h: H, label: &str, dirname: &str) -> Tui {
        self.n += 1;
        let base = self.root.join(format!("{label}{}", self.n));
        let dir = base.join(dirname);
        let home = base.join("home");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let dir = dir.canonicalize().unwrap();
        let fake = Fake::start().await;
        let session = format!("{label}{}", self.n);
        let known: Vec<String> = self
            .stack
            .sessions(h.name())
            .await
            .iter()
            .map(|s| s["session_id"].as_str().unwrap().to_owned())
            .collect();
        let mut codex_home = None;
        let cmd = match h {
            H::Claude => {
                let name = format!("{dirname}-session");
                std::fs::write(home.join(".claude.json"), json!({"hasCompletedOnboarding": true, "customApiKeyResponses": {"approved": [&CLAUDE_KEY[CLAUDE_KEY.len() - 20..]], "rejected": []}, "projects": {dir.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
                self.install(h, &home, &tool_dir("claude"));
                // Flags kept: --name gives the session the alias the tests look for; --permission-mode default
                // because Claude Code's own default is now auto mode, which classifies tool calls with the real
                // model and would run the shell scenario unprompted. ENABLE_TOOL_SEARCH=false keeps the fake
                // backend's tool list complete from the first request.
                format!(
                    "env -i HOME={} PATH={}:{PATH} TERM=xterm-256color ANTHROPIC_BASE_URL={} ANTHROPIC_API_KEY={CLAUDE_KEY} ENABLE_TOOL_SEARCH=false claude --name {name} --permission-mode default",
                    home.display(),
                    tool_dir("claude"),
                    fake.url
                )
            }
            H::Codex => {
                // The default location, so neither the bridge nor the TUI needs CODEX_HOME.
                let ch = home.join(".codex");
                std::fs::create_dir_all(&ch).unwrap();
                let codex = tool_dir("codex");
                std::fs::write(ch.join("config.toml"), format!(
                    "model = \"fake-model\"\nmodel_provider = \"fake\"\ncheck_for_update_on_startup = false\n\n[model_providers.fake]\nname = \"Fake\"\nbase_url = \"{}/v1\"\nenv_key = \"FAKE_KEY\"\nwire_api = \"responses\"\nsupports_websockets = false\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                    fake.url, dir.display())).unwrap();
                self.install(h, &home, &codex);
                sh(Command::new("env").args([
                    "-i",
                    &format!("HOME={}", home.display()),
                    &format!("CODEX_HOME={}", ch.display()),
                    &format!("PATH={codex}:{PATH}"),
                    "FAKE_KEY=x",
                    "codex",
                    "app-server",
                    "daemon",
                    "start",
                ]));
                codex_home = Some(ch.clone());
                format!(
                    "env -i HOME={} PATH={codex}:{PATH} TERM=xterm-256color FAKE_KEY=x codex",
                    home.display()
                )
            }
            H::Omp => {
                let agent = home.join(".omp/agent");
                std::fs::create_dir_all(&agent).unwrap();
                std::fs::write(agent.join("models.yml"), format!("providers:\n  fake:\n    baseUrl: {}/v1\n    apiKey: FAKE_KEY\n    api: openai-completions\n    models:\n      - id: fake-model\n        name: Fake\n        reasoning: false\n        input: [text]\n        contextWindow: 100000\n        maxTokens: 4096\n", fake.url)).unwrap();
                std::fs::write(agent.join("config.yml"), "setupVersion: 3\ntools:\n  approvalMode: always-ask\nmodelRoles:\n  default: fake/fake-model\n  smol: fake/fake-model\n  tiny: fake/fake-model\n").unwrap();
                let omp = which::which("omp").expect("omp not found");
                self.install(h, &home, &tool_dir("omp"));
                // A user start: no FLEETLY_* tuning (claim wait and heartbeat are the product defaults). The only
                // test-only bit is FAKE_KEY, the key the fake provider in models.yml reads; the model and the always-ask
                // approval mode come from config.yml like a user's own settings (no CLI flags).
                format!(
                    "env -i HOME={} PATH={}:{PATH} TERM=xterm-256color FAKE_KEY=x {}",
                    home.display(),
                    omp.parent().unwrap().display(),
                    omp.display()
                )
            }
        };
        self.tuis
            .push((session.clone(), base.clone(), codex_home.clone()));
        let o = Command::new("tmux")
            .args([
                "-L",
                &self.sock,
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                &session,
                "-x",
                "150",
                "-y",
                "45",
                "-c",
            ])
            .arg(&dir)
            .arg(&cmd)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "tmux: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        if self.socket_file.is_none() {
            self.socket_file = Some(
                self.tmux(&["display-message", "-p", "#{socket_path}"])
                    .trim()
                    .to_owned(),
            );
        }
        if let Ok(p) = self
            .tmux(&["display-message", "-p", "-t", &session, "#{pane_pid}"])
            .trim()
            .parse()
        {
            self.pids.push(p);
        }
        let mut t = Tui {
            h,
            session,
            dir,
            fake,
            id: String::new(),
            alias: String::new(),
            home,
            codex_home,
        };
        // Claude may still show a one-off dialog in a clean HOME: accept what the user would.
        let end = Instant::now() + Duration::from_secs(75);
        let found = loop {
            let all = self.stack.sessions(h.name()).await;
            if let Some(s) = all.iter().find(|s| {
                !known.contains(&s["session_id"].as_str().unwrap().to_owned())
                    && s["presence"] == "online"
                    && s["activity"] == "idle"
            }) {
                break s.clone();
            }
            let pane = self.pane(&t);
            if pane.contains("Yes, I trust this folder") {
                self.keys(&t, &["Down"]);
                tokio::time::sleep(Duration::from_millis(500)).await;
                self.keys(&t, &["Enter"]);
            }
            assert!(
                Instant::now() < end,
                "{} TUI never registered idle. Pane:\n{pane}\nsessions: {all:?}",
                h.name()
            );
            tokio::time::sleep(Duration::from_millis(500)).await;
        };
        t.id = found["session_id"].as_str().unwrap().to_owned();
        t.alias = found["alias"].as_str().unwrap_or("").to_owned();
        t
    }

    /// Kill everything this world started and return what is still around (empty = clean).
    pub fn finish(&mut self) -> Vec<String> {
        if self.done {
            return vec![];
        }
        self.done = true;
        let mut left = vec![];
        // Debug aid: keep server logs, bridge state and harness homes of the run.
        if let Some(d) = std::env::var_os("FLEETLY_E2E_DUMP") {
            let to = Path::new(&d).join(&self.sock);
            sh(Command::new("cp").arg("-R").arg(&self.root).arg(&to));
        }
        for (_, _, ch) in &self.tuis {
            if let Some(ch) = ch {
                sh(Command::new("env").args([
                    "-i",
                    &format!("CODEX_HOME={}", ch.display()),
                    &format!("HOME={}", self.root.display()),
                    &format!("PATH={}:{PATH}", tool_dir("codex")),
                    "codex",
                    "app-server",
                    "daemon",
                    "stop",
                ]));
            }
        }
        // Exit gracefully first so harnesses flush, then drop the whole tmux server.
        self.tmux(&["kill-server"]);
        self.stack.crash();
        std::thread::sleep(Duration::from_millis(800));
        // The unique dir name, not the path: omp children see /tmp/..., the root is /private/tmp/...
        let me = self
            .root
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        for _ in 0..3 {
            for line in sh(Command::new("ps").args(["-axo", "pid=,command="])).lines() {
                let l = line.trim_start();
                if let Some((pid, cmd)) = l.split_once(' ')
                    && (cmd.contains(&me) || cmd.contains(&self.sock))
                    && !cmd.starts_with("ps ")
                {
                    sh(Command::new("kill").arg(pid));
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        for line in sh(Command::new("ps").args(["-axo", "pid=,command="])).lines() {
            if (line.contains(&me) || line.contains(&self.sock))
                && !line.trim_start().contains(" ps ")
                && !line.contains("-axo")
            {
                left.push(format!("process {line}"));
            }
        }
        if let Some(s) = &self.socket_file {
            let _ = std::fs::remove_file(s);
            if Path::new(s).exists() {
                left.push(format!("socket {s}"));
            }
        }
        // A harness shutting down can still recreate its own dir: retry until it stays gone.
        for _ in 0..8 {
            let _ = std::fs::remove_dir_all(&self.root);
            if !self.root.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        std::thread::sleep(Duration::from_secs(2)); // omp recreates `home/agent` while it exits
        let _ = std::fs::remove_dir_all(&self.root);
        if self.root.exists() {
            left.push(format!("dir {}", self.root.display()));
        }
        left
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let p = e.path();
        let t = to.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &t);
        } else {
            std::fs::copy(&p, &t).unwrap();
        }
    }
}

const WAIT: u64 = 120;

/// Type a send into the sender TUI; returns the new task id once the server has it.
pub async fn send(w: &World, s: &Tui, t: &Tui, mode: &str, body: &str) -> String {
    let before = w.stack.tasks_from(&s.id).len();
    w.type_line(s, &format!("go [[send:{}:{mode}:{body}]]", t.id));
    w.wait(&[s, t], WAIT, "the task reaches the server", || {
        w.stack.tasks_from(&s.id).len() > before
    })
    .await;
    w.stack.tasks_from(&s.id)[before].id.clone()
}

pub fn row(w: &World, id: &str) -> MsgRow {
    w.stack.rows().into_iter().find(|m| m.id == id).unwrap()
}

pub fn clean(mut w: World, secrets: &[&str]) {
    let logs = w.stack.logs();
    for s in secrets.iter().chain([&w.stack.token()]) {
        assert!(!logs.contains(s), "{s:?} leaked into the server logs");
    }
    let left = w.finish();
    assert!(left.is_empty(), "cleanup left {left:?}");
}

pub async fn local_busy(w: &World, t: &Tui) {
    w.type_line(t, "local work {{long}}");
    w.wait(&[t], WAIT, "the user's own turn", || {
        t.fake.count_text("local work") == 1
    })
    .await;
    for _ in 0..60 {
        let s = w.stack.sessions(t.h.name()).await;
        if s.iter()
            .any(|x| x["session_id"] == t.id.as_str() && x["activity"] == "busy")
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    panic!("the server never saw {} busy", t.session);
}
