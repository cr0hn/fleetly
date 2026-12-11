//! Runs the built binary for `setup`, `service` and `token` inside a sandbox: HOME and the
//! XDG variables point to a temp dir and PATH holds only fake harness CLIs that record
//! their arguments. Nothing here can reach the real HOME, ~/.claude, ~/.codex, ~/.omp or
//! LaunchAgents.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const EXE: &str = env!("CARGO_BIN_EXE_fleetly");

struct Sandbox {
    root: tempfile::TempDir,
}

impl Sandbox {
    fn new(fakes: &[&str]) -> Self {
        let s = Sandbox {
            root: tempfile::tempdir().unwrap(),
        };
        for d in ["home", "bin", "calls"] {
            std::fs::create_dir(s.root.path().join(d)).unwrap();
        }
        let stateful = |name: &str, body: &str| {
            let script = format!(
                "#!/bin/sh\necho \"$*\" >> \"$FAKE_DIR/{name}.log\"\n\
                 read s < \"$FAKE_DIR/{name}.state\" 2>/dev/null\n{body}\n"
            );
            s.fake(name, &script);
        };
        for f in fakes {
            match *f {
                "claude" => stateful(
                    "claude",
                    "case \"$1 $2\" in\n\"mcp get\") [ \"$s\" = on ] && read a < \"$FAKE_DIR/claude.args\" && echo \"$a\";;\n\
                     \"mcp add\") echo on > \"$FAKE_DIR/claude.state\"; echo \"$*\" > \"$FAKE_DIR/claude.args\";;\n\
                     \"mcp remove\") echo off > \"$FAKE_DIR/claude.state\";;\nesac",
                ),
                "launchctl" => stateful(
                    "launchctl",
                    "case \"$1\" in\nprint) [ \"$s\" = on ];;\n\
                     bootstrap) echo on > \"$FAKE_DIR/launchctl.state\";;\n\
                     bootout) echo off > \"$FAKE_DIR/launchctl.state\";;\nesac",
                ),
                "systemctl" => stateful(
                    "systemctl",
                    "case \"$2\" in\nis-active) [ \"$s\" = on ] && echo active || echo inactive;;\n\
                     enable) echo on > \"$FAKE_DIR/systemctl.state\";;\n\
                     disable) echo off > \"$FAKE_DIR/systemctl.state\";;\nesac",
                ),
                "id" => s.fake("id", "#!/bin/sh\necho 501\n"),
                other => s.fake(other, "#!/bin/sh\nexit 0\n"),
            }
        }
        s
    }

    fn fake(&self, name: &str, script: &str) {
        let p = self.root.path().join("bin").join(name);
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn calls(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("calls").join(format!("{name}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        self.run_exe(Path::new(EXE), args, env)
    }

    fn run_exe(&self, exe: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(exe);
        c.args(args)
            .env_clear()
            .env("HOME", self.home())
            .env("PATH", self.root.path().join("bin"))
            .env("FAKE_DIR", self.root.path().join("calls"));
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    }

    /// Every path under HOME, relative to it.
    fn tree(&self) -> BTreeSet<String> {
        fn walk(dir: &Path, base: &Path, out: &mut BTreeSet<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                out.insert(e.path().strip_prefix(base).unwrap().display().to_string());
                if e.path().is_dir() {
                    walk(&e.path(), base, out);
                }
            }
        }
        let mut out = BTreeSet::new();
        walk(&self.home(), &self.home(), &mut out);
        out
    }
}

fn ok(o: &Output) -> String {
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(
        o.status.success(),
        "failed: {out}\n{}",
        String::from_utf8_lossy(&o.stderr)
    );
    out
}

fn fail(o: &Output) -> String {
    assert!(
        !o.status.success(),
        "unexpectedly succeeded: {}",
        String::from_utf8_lossy(&o.stdout)
    );
    String::from_utf8_lossy(&o.stderr).into_owned()
}

const SETUP: [&str; 3] = ["setup", "--url", "https://gw.example.com"];
const TOKEN: [(&str, &str); 1] = [("FLEETLY_TOKEN", "flt_sandbox_secret")];
const USER_CODEX: &str = "# my codex\nmodel = \"x\"\n\n[mcp_servers.other]\ncommand = \"o\"\n";

#[test]
fn setup_registers_everywhere_is_idempotent_and_remove_leaves_nothing() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    std::fs::create_dir(sb.home().join(".codex")).unwrap();
    std::fs::write(sb.home().join(".codex/config.toml"), USER_CODEX).unwrap();
    let before = sb.tree();

    ok(&sb.run(&SETUP, &TOKEN));
    let exe = std::fs::canonicalize(EXE).unwrap();
    let add = format!(
        "mcp add --scope user fleetly -- {} bridge claude",
        exe.display()
    );
    assert!(
        sb.calls("claude").contains(&add),
        "{:?}",
        sb.calls("claude")
    );

    let codex = std::fs::read_to_string(sb.home().join(".codex/config.toml")).unwrap();
    assert!(
        codex.starts_with(USER_CODEX),
        "user content preserved verbatim:\n{codex}"
    );
    let doc: toml::Table = codex.parse().unwrap();
    assert_eq!(
        doc["mcp_servers"]["fleetly"]["args"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(doc["mcp_servers"]["other"]["command"].as_str(), Some("o"));

    assert!(
        sb.home()
            .join(".omp/agent/extensions/fleetly/index.ts")
            .is_file()
    );
    let cfg = std::fs::read_to_string(sb.home().join(".config/fleetly/config.toml")).unwrap();
    assert!(cfg.contains("https://gw.example.com"));
    assert!(
        !cfg.contains("flt_sandbox_secret"),
        "the token never goes in config.toml"
    );
    let tok = sb.home().join(".config/fleetly/token");
    assert_eq!(
        std::fs::metadata(&tok).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::read_to_string(&tok).unwrap().trim(),
        "flt_sandbox_secret"
    );
    assert!(
        sb.calls("claude")
            .iter()
            .all(|l| !l.contains("flt_sandbox_secret")),
        "token in argv"
    );

    // Idempotent: a second run changes nothing and does not add twice.
    let snapshot = (sb.tree(), codex.clone(), cfg.clone());
    ok(&sb.run(&SETUP, &TOKEN));
    assert_eq!(snapshot, (sb.tree(), codex, cfg));
    assert_eq!(
        sb.calls("claude")
            .iter()
            .filter(|l| l.starts_with("mcp add"))
            .count(),
        1
    );

    ok(&sb.run(&["setup", "--remove"], &[]));
    assert!(
        sb.calls("claude")
            .contains(&"mcp remove --scope user fleetly".to_owned())
    );
    assert_eq!(
        std::fs::read_to_string(sb.home().join(".codex/config.toml")).unwrap(),
        USER_CODEX
    );
    assert_eq!(
        sb.tree(),
        before,
        "remove must leave exactly what was there before"
    );
    // And removing again is a no-op.
    ok(&sb.run(&["setup", "--remove"], &[]));
    assert_eq!(
        sb.calls("claude")
            .iter()
            .filter(|l| l.starts_with("mcp remove"))
            .count(),
        1
    );
}

const TOOLS: [&str; 9] = [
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

const OMP_TOOLS: [&str; 7] = [
    "fleetly_reply",
    "fleetly_send_message",
    "fleetly_message_status",
    "fleetly_list_sessions",
    "fleetly_receive_messages",
    "fleetly_ack_message",
    "fleetly_session_mode",
];

fn read(sb: &Sandbox, rel: &str) -> String {
    std::fs::read_to_string(sb.home().join(rel)).unwrap()
}

fn write(sb: &Sandbox, rel: &str, text: &str) {
    let p = sb.home().join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

#[test]
fn setup_approves_only_fleetlys_own_tools_in_each_harness() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    ok(&sb.run(&SETUP, &TOKEN));

    let settings: serde_json::Value =
        serde_json::from_str(&read(&sb, ".claude/settings.json")).unwrap();
    let allow: Vec<&str> = settings["permissions"]["allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    let want: Vec<String> = TOOLS.iter().map(|t| format!("mcp__fleetly__{t}")).collect();
    assert_eq!(allow, want.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(!read(&sb, ".claude/settings.json").contains("defaultMode"));
    assert!(
        !sb.home().join(".claude.json").exists(),
        "~/.claude.json is the CLI's, never ours"
    );

    let codex = read(&sb, ".codex/config.toml");
    let doc: toml::Table = codex.parse().unwrap();
    let srv = doc["mcp_servers"]["fleetly"].as_table().unwrap();
    assert!(
        !srv.contains_key("default_tools_approval_mode"),
        "no server-wide switch"
    );
    let tools = srv["tools"].as_table().unwrap();
    assert_eq!(tools.len(), TOOLS.len());
    for t in TOOLS {
        assert_eq!(tools[t]["approval_mode"].as_str(), Some("approve"), "{t}");
    }
    assert!(
        !codex.contains("approval_policy"),
        "no global approval policy"
    );

    let omp = read(&sb, ".omp/agent/config.yml");
    assert_eq!(omp.lines().next(), Some("tools:"));
    for t in OMP_TOOLS {
        assert!(omp.contains(&format!("    {t}: allow\n")), "{t}\n{omp}");
    }
    // OMP does not namespace extension tools: a bare name would approve another extension's tool.
    assert_eq!(omp.matches(": allow").count(), OMP_TOOLS.len(), "{omp}");
    assert!(OMP_TOOLS.iter().all(|t| t.starts_with("fleetly_")));
    assert!(!omp.contains("approvalMode") && !omp.contains("yolo"));
}

#[test]
fn remove_restores_user_files_byte_for_byte_and_keeps_preexisting_dirs() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    let claude = "{\n  \"model\": \"opus\",\n  \"permissions\": {\n    \"allow\": [\n      \"Bash(ls)\",\n      \"mcp__fleetly__send_message\"\n    ],\n    \"deny\": [\n      \"Bash(rm *)\"\n    ]\n  },\n  \"theme\": \"light\"\n}\n";
    let omp = "modelRoles:\n  default: a/b\ntools:\n  approvalMode: always-ask\n  approval:\n    bash: prompt\nretry:\n  max: 3\n";
    write(&sb, ".claude/settings.json", claude);
    write(&sb, ".codex/config.toml", USER_CODEX);
    write(&sb, ".omp/agent/config.yml", omp);
    std::fs::create_dir_all(sb.home().join(".omp/agent/extensions")).unwrap();
    let before = sb.tree();

    ok(&sb.run(&SETUP, &TOKEN));
    let now = read(&sb, ".claude/settings.json");
    assert!(now.find("\"model\"").unwrap() < now.find("\"permissions\"").unwrap());
    assert!(
        now.find("\"permissions\"").unwrap() < now.find("\"theme\"").unwrap(),
        "key order kept"
    );
    assert_eq!(
        now.matches("mcp__fleetly__send_message").count(),
        1,
        "no duplicate entry"
    );
    let o = read(&sb, ".omp/agent/config.yml");
    assert!(o.contains("  approvalMode: always-ask\n") && o.contains("    bash: prompt\n"));

    ok(&sb.run(&SETUP, &TOKEN));
    assert_eq!(read(&sb, ".claude/settings.json"), now, "idempotent");
    assert_eq!(read(&sb, ".omp/agent/config.yml"), o, "idempotent");

    ok(&sb.run(&["setup", "--remove"], &[]));
    // The one entry the user already had stays: setup did not add it.
    let kept = claude;
    assert_eq!(read(&sb, ".claude/settings.json"), kept);
    assert_eq!(read(&sb, ".codex/config.toml"), USER_CODEX);
    assert_eq!(read(&sb, ".omp/agent/config.yml"), omp);
    assert_eq!(sb.tree(), before, "{:?}", sb.tree());
    assert!(
        sb.home().join(".omp/agent/extensions").is_dir(),
        "pre-existing empty dir kept"
    );
}

#[test]
fn conflicts_are_reported_and_nothing_is_written_without_force() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    let theirs = "[mcp_servers.fleetly]\ncommand = \"/their/own\"\n";
    write(&sb, ".codex/config.toml", theirs);
    let before = sb.tree();
    let err = fail(&sb.run(&SETUP, &TOKEN));
    assert!(
        err.contains("[mcp_servers.fleetly]") && err.contains("--force"),
        "{err}"
    );
    assert_eq!(read(&sb, ".codex/config.toml"), theirs);
    assert_eq!(
        sb.tree(),
        before,
        "a conflict in one harness must stop all writes"
    );
    assert!(sb.calls("claude").iter().all(|l| !l.starts_with("mcp add")));

    // --force replaces it; --remove puts the user's entry back.
    ok(&sb.run(&[SETUP.as_slice(), &["--force"]].concat(), &TOKEN));
    assert!(read(&sb, ".codex/config.toml").contains("bridge"));
    ok(&sb.run(&["setup", "--remove"], &[]));
    assert_eq!(read(&sb, ".codex/config.toml").trim(), theirs.trim());
}

#[test]
fn other_conflicts_claude_registration_and_omp_policy() {
    let sb = Sandbox::new(&["claude", "omp"]);
    std::fs::write(sb.root.path().join("calls/claude.state"), "on\n").unwrap();
    std::fs::write(
        sb.root.path().join("calls/claude.args"),
        "mcp add fleetly -- /their/own\n",
    )
    .unwrap();
    let err = fail(&sb.run(&SETUP, &TOKEN));
    assert!(err.contains("claude") && err.contains("--force"), "{err}");
    assert!(sb.tree().is_empty());

    let sb = Sandbox::new(&["omp"]);
    let cfg = "tools:\n  approval:\n    fleetly_reply: prompt\n";
    write(&sb, ".omp/agent/config.yml", cfg);
    let err = fail(&sb.run(&SETUP, &TOKEN));
    assert!(
        err.contains("fleetly_reply") && err.contains("--force"),
        "{err}"
    );
    assert_eq!(read(&sb, ".omp/agent/config.yml"), cfg);
    ok(&sb.run(&[SETUP.as_slice(), &["--force"]].concat(), &TOKEN));
    assert!(read(&sb, ".omp/agent/config.yml").contains("fleetly_reply: allow"));
    ok(&sb.run(&["setup", "--remove"], &[]));
    assert_eq!(
        read(&sb, ".omp/agent/config.yml"),
        cfg,
        "the user's policy comes back"
    );
}

#[test]
fn harness_config_dirs_from_the_environment_are_honoured() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    let r = sb.root.path();
    let (c, x, o) = (r.join("c"), r.join("x"), r.join("o"));
    let env = [
        ("FLEETLY_TOKEN", "t"),
        ("CLAUDE_CONFIG_DIR", c.to_str().unwrap()),
        ("CODEX_HOME", x.to_str().unwrap()),
        ("PI_CODING_AGENT_DIR", o.to_str().unwrap()),
    ];
    ok(&sb.run(&SETUP, &env));
    assert!(c.join("settings.json").is_file() && x.join("config.toml").is_file());
    assert!(o.join("config.yml").is_file() && o.join("extensions/fleetly/index.ts").is_file());
    ok(&sb.run(&["setup", "--remove"], &env));
    assert!(
        !c.exists() && !x.exists() && !o.exists(),
        "dirs setup created are removed"
    );
}

#[test]
fn remove_deletes_a_codex_config_that_setup_created() {
    let sb = Sandbox::new(&["codex"]);
    ok(&sb.run(
        &[SETUP.as_slice(), &["--harness", "codex"]].concat(),
        &TOKEN,
    ));
    assert!(sb.home().join(".codex/config.toml").is_file());
    ok(&sb.run(&["setup", "--remove", "--harness", "codex"], &[]));
    assert!(!sb.home().join(".codex/config.toml").exists());
}

#[test]
fn harness_filter_only_touches_that_harness() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    ok(&sb.run(&[SETUP.as_slice(), &["--harness", "omp"]].concat(), &TOKEN));
    assert!(
        sb.home()
            .join(".omp/agent/extensions/fleetly/index.ts")
            .is_file()
    );
    assert!(sb.calls("claude").is_empty());
    assert!(!sb.home().join(".codex").exists());
    // Removing one harness keeps the shared config.
    ok(&sb.run(&["setup", "--remove", "--harness", "omp"], &[]));
    assert!(sb.home().join(".config/fleetly/config.toml").is_file());
}

#[test]
fn dry_run_changes_nothing() {
    let sb = Sandbox::new(&["claude", "codex", "omp"]);
    let before = sb.tree();
    let out = ok(&sb.run(&[SETUP.as_slice(), &["--dry-run"]].concat(), &TOKEN));
    assert!(out.contains("[dry-run] would: claude mcp add --scope user fleetly"));
    assert_eq!(sb.tree(), before);
    assert!(
        sb.calls("claude").is_empty(),
        "dry-run must not run claude at all (it writes files on any call): {:?}",
        sb.calls("claude")
    );
    ok(&sb.run(&SETUP, &TOKEN));
    // What the real `claude mcp add` leaves; dry-run reads it instead of running claude.
    write(
        &sb,
        ".claude.json",
        "{\"mcpServers\":{\"fleetly\":{\"command\":\"x\"}}}",
    );
    let after = sb.tree();
    let calls = sb.calls("claude").len();
    let out = ok(&sb.run(&["setup", "--remove", "--dry-run"], &[]));
    assert_eq!(sb.calls("claude").len(), calls, "dry-run ran claude");
    assert!(out.contains("[dry-run] would: claude mcp remove"));
    assert_eq!(sb.tree(), after);
}

#[test]
fn setup_refuses_insecure_url_unless_allowed() {
    let sb = Sandbox::new(&["omp"]);
    let args = ["setup", "--url", "http://mac.tailnet.ts.net:7878"];
    assert!(fail(&sb.run(&args, &TOKEN)).contains("plain http"));
    assert!(sb.tree().is_empty(), "nothing written on refusal");
    ok(&sb.run(
        &[args.as_slice(), &["--allow-insecure-http"]].concat(),
        &TOKEN,
    ));
    ok(&sb.run(&["setup", "--url", "http://127.0.0.1:7878"], &TOKEN));
}

#[test]
fn setup_without_harness_or_token_fails_clearly() {
    let sb = Sandbox::new(&[]);
    assert!(fail(&sb.run(&SETUP, &TOKEN)).contains("no supported harness"));
    let sb = Sandbox::new(&["omp"]);
    assert!(fail(&sb.run(&SETUP, &[])).contains("required"));
    assert!(sb.tree().is_empty());
}

#[test]
fn setup_honours_xdg_config_home_and_token_file_flag() {
    let sb = Sandbox::new(&["omp"]);
    let xdg = sb.root.path().join("xdg");
    let src = sb.root.path().join("src-token");
    std::fs::write(&src, "flt_from_file\n").unwrap();
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o600)).unwrap();
    let xdg_s = xdg.to_str().unwrap();
    ok(&sb.run(
        &[SETUP.as_slice(), &["--token-file", src.to_str().unwrap()]].concat(),
        &[("XDG_CONFIG_HOME", xdg_s)],
    ));
    assert!(xdg.join("fleetly/config.toml").is_file());
    assert_eq!(
        std::fs::read_to_string(xdg.join("fleetly/token"))
            .unwrap()
            .trim(),
        "flt_from_file"
    );
}

#[test]
fn service_install_status_uninstall() {
    let sb = Sandbox::new(&["launchctl", "systemctl", "id"]);
    let before = sb.tree();
    assert!(ok(&sb.run(&["service", "status"], &[])).contains("not installed"));
    let out = ok(&sb.run(&["service", "install"], &[]));
    let exe = std::fs::canonicalize(EXE).unwrap();
    if cfg!(target_os = "macos") {
        let plist = sb
            .home()
            .join("Library/LaunchAgents/dev.fleetly.serve.plist");
        let xml = std::fs::read_to_string(&plist).unwrap();
        assert!(xml.contains(&format!("<string>{}</string>", exe.display())));
        assert!(xml.contains("<string>serve</string>") && xml.contains("<key>KeepAlive</key>"));
        assert!(
            sb.calls("launchctl")
                .iter()
                .any(|l| l.starts_with("bootstrap gui/501 "))
        );
        assert!(sb.home().join("Library/Logs/fleetly").is_dir());
        assert!(out.contains("fleetly.log"));
        assert!(ok(&sb.run(&["service", "status"], &[])).contains("loaded"));
        ok(&sb.run(&["service", "uninstall"], &[]));
        assert!(!plist.exists());
        assert!(
            sb.calls("launchctl")
                .iter()
                .any(|l| l == "bootout gui/501/dev.fleetly.serve")
        );
        // The log directory is kept on purpose: logs are the user's to delete.
        std::fs::remove_dir_all(sb.home().join("Library/Logs")).unwrap();
        std::fs::remove_dir(sb.home().join("Library/LaunchAgents")).unwrap();
        std::fs::remove_dir(sb.home().join("Library")).unwrap();
    } else {
        let unit = sb.home().join(".config/systemd/user/fleetly.service");
        let text = std::fs::read_to_string(&unit).unwrap();
        assert!(text.contains(&format!("ExecStart=\"{}\" serve", exe.display())));
        assert!(text.contains("Restart=on-failure"));
        assert!(
            sb.calls("systemctl")
                .contains(&"--user enable --now fleetly.service".to_owned())
        );
        assert!(ok(&sb.run(&["service", "status"], &[])).contains("active"));
        ok(&sb.run(&["service", "uninstall"], &[]));
        assert!(!unit.exists());
        std::fs::remove_dir_all(sb.home().join(".config")).unwrap();
    }
    assert_eq!(sb.tree(), before);
    assert!(ok(&sb.run(&["service", "uninstall"], &[])).contains("not installed"));
}

#[test]
fn token_create_list_revoke_roundtrip() {
    let sb = Sandbox::new(&[]);
    let data = sb.root.path().join("data");
    let env = [("FLEETLY_SERVER_DATA_DIR", data.to_str().unwrap())];
    let token = ok(&sb.run(&["token", "create", "laptop"], &env));
    assert!(token.trim().starts_with("flt_"), "{token}");
    assert!(fail(&sb.run(&["token", "create", "laptop"], &env)).contains("already exists"));
    let list = ok(&sb.run(&["token", "list"], &env));
    assert!(list.contains("laptop") && list.contains("active") && !list.contains(token.trim()));
    ok(&sb.run(&["token", "revoke", "laptop"], &env));
    assert!(ok(&sb.run(&["token", "list"], &env)).contains("revoked"));
    assert!(
        fail(&sb.run(&["token", "revoke", "nobody"], &env))
            .contains("no installation named nobody")
    );
}

#[test]
fn dry_run_validates_the_url_and_never_runs_claude() {
    let sb = Sandbox::new(&["claude", "omp"]);
    let args = [
        "setup",
        "--dry-run",
        "--url",
        "http://mac.tailnet.ts.net:7878",
    ];
    assert!(fail(&sb.run(&args, &TOKEN)).contains("plain http"));
    let args = ["setup", "--dry-run", "--url", "ftp://gw.example.com"];
    fail(&sb.run(&args, &TOKEN));
    assert!(sb.calls("claude").is_empty());
    assert!(sb.tree().is_empty());
    // A registration that exists is seen by reading ~/.claude.json, still without running claude.
    write(
        &sb,
        ".claude.json",
        "{\"mcpServers\":{\"fleetly\":{\"command\":\"/their/own\"}}}",
    );
    let err = fail(&sb.run(&[SETUP.as_slice(), &["--dry-run"]].concat(), &TOKEN));
    assert!(err.contains("claude") && err.contains("--force"), "{err}");
    assert!(sb.calls("claude").is_empty());
}

/// Copies the binary into `<root>/Cellar/fleetly/<ver>/bin` and links `<root>/bin/fleetly` to it.
fn brew_install(root: &Path, ver: &str) -> PathBuf {
    let real = root.join(format!("Cellar/fleetly/{ver}/bin/fleetly"));
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::copy(EXE, &real).unwrap();
    std::fs::create_dir_all(root.join("bin")).unwrap();
    let link = root.join("bin/fleetly");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&real, &link).unwrap();
    link
}

#[test]
fn homebrew_install_records_the_stable_link_and_upgrade_needs_no_force() {
    let sb = Sandbox::new(&["codex"]);
    let brew = sb
        .root
        .path()
        .join("brew")
        .canonicalize()
        .unwrap_or_else(|_| {
            std::fs::create_dir(sb.root.path().join("brew")).unwrap();
            sb.root.path().join("brew").canonicalize().unwrap()
        });
    let link = brew_install(&brew, "1.0");
    let setup = [SETUP.as_slice(), &["--harness", "codex"]].concat();
    ok(&sb.run_exe(&link, &setup, &TOKEN));
    let cfg = read(&sb, ".codex/config.toml");
    assert!(cfg.contains(link.to_str().unwrap()), "{cfg}");
    assert!(!cfg.contains("Cellar"), "{cfg}");

    // Invoked by its versioned path, setup still records the link.
    let versioned = brew.join("Cellar/fleetly/1.0/bin/fleetly");
    ok(&sb.run_exe(&versioned, &setup, &TOKEN));
    assert!(!read(&sb, ".codex/config.toml").contains("Cellar"));

    // An entry an older setup recorded with a path that upgrade deleted: ours, so no --force.
    let dead = brew.join("Cellar/fleetly/0.9/bin/fleetly");
    write(
        &sb,
        ".codex/config.toml",
        &cfg.replace(link.to_str().unwrap(), dead.to_str().unwrap()),
    );
    ok(&sb.run_exe(&link, &setup, &TOKEN));
    let cfg = read(&sb, ".codex/config.toml");
    assert!(
        cfg.contains(link.to_str().unwrap()) && !cfg.contains("0.9"),
        "{cfg}"
    );

    // --force over our own entry must not remember it: --remove never brings a dead entry back.
    write(
        &sb,
        ".codex/config.toml",
        &cfg.replace(link.to_str().unwrap(), "/dead/fleetly"),
    );
    ok(&sb.run_exe(&link, &[setup.as_slice(), &["--force"]].concat(), &TOKEN));
    ok(&sb.run(&["setup", "--remove", "--harness", "codex"], &[]));
    assert!(
        !sb.home().join(".codex/config.toml").exists()
            || !read(&sb, ".codex/config.toml").contains("fleetly")
    );
}

#[test]
fn versioned_homebrew_path_without_a_link_is_refused() {
    let sb = Sandbox::new(&["codex"]);
    let root = sb.root.path().canonicalize().unwrap().join("brew");
    let real = root.join("Cellar/fleetly/1.0/bin/fleetly");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::copy(EXE, &real).unwrap();
    let err = fail(&sb.run_exe(&real, &SETUP, &TOKEN));
    assert!(err.contains("versioned Homebrew path"), "{err}");
    assert!(sb.tree().is_empty());
}

#[test]
fn an_unreadable_setup_state_aborts_remove_instead_of_deleting_entries() {
    let sb = Sandbox::new(&["codex"]);
    ok(&sb.run(
        &[SETUP.as_slice(), &["--harness", "codex"]].concat(),
        &TOKEN,
    ));
    let user = format!(
        "{}\n[mcp_servers.fleetly]\ncommand = \"/mine\"\n",
        read(&sb, ".codex/config.toml")
    );
    // A directory where the state file should be: reading it fails with something other than NotFound.
    let state = sb.home().join(".config/fleetly/setup-state.json");
    std::fs::remove_file(&state).unwrap();
    std::fs::create_dir(&state).unwrap();
    write(&sb, ".codex/config.toml", &user);
    let err = fail(&sb.run(&["setup", "--remove", "--harness", "codex"], &[]));
    assert!(err.contains("setup-state.json"), "{err}");
    assert_eq!(read(&sb, ".codex/config.toml"), user);
}

#[test]
fn symlinked_harness_config_is_written_through_and_stays_a_link() {
    let sb = Sandbox::new(&["codex"]);
    let real = sb.root.path().join("dotfiles/codex.toml");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, USER_CODEX).unwrap();
    std::fs::create_dir(sb.home().join(".codex")).unwrap();
    let link = sb.home().join(".codex/config.toml");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    ok(&sb.run(
        &[SETUP.as_slice(), &["--harness", "codex"]].concat(),
        &TOKEN,
    ));
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        std::fs::read_to_string(&real)
            .unwrap()
            .contains("[mcp_servers.fleetly")
    );
    ok(&sb.run(&["setup", "--remove", "--harness", "codex"], &[]));
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read_to_string(&real).unwrap().trim(),
        USER_CODEX.trim()
    );
}

#[test]
fn omp_config_with_crlf_or_an_unsupported_shape() {
    let sb = Sandbox::new(&["omp"]);
    let crlf = "modelRoles:\r\n  default: a/b\r\ntools:\r\n  approval:\r\n    bash: prompt\r\n";
    write(&sb, ".omp/agent/config.yml", crlf);
    ok(&sb.run(&SETUP, &TOKEN));
    let cfg = read(&sb, ".omp/agent/config.yml");
    assert!(
        !cfg.replace("\r\n", "").contains('\n'),
        "mixed line endings: {cfg:?}"
    );
    assert!(cfg.contains("fleetly_send_message: allow"));
    ok(&sb.run(&["setup", "--remove"], &[]));
    assert_eq!(read(&sb, ".omp/agent/config.yml"), crlf);

    for bad in [
        "tools:\n  - a\n",
        "tools:\n  approval:\n    \"fleetly_reply\": deny\n    fleetly_reply: deny\n",
    ] {
        write(&sb, ".omp/agent/config.yml", bad);
        let err = fail(&sb.run(&[SETUP.as_slice(), &["--force"]].concat(), &TOKEN));
        assert!(err.contains("config.yml"), "{err}");
        assert_eq!(read(&sb, ".omp/agent/config.yml"), bad);
    }
}

#[test]
fn non_default_codex_home_is_written_into_the_mcp_env_and_removed_with_it() {
    let sb = Sandbox::new(&["codex"]);
    let alt = sb.root.path().join("alt-codex");
    std::fs::create_dir(&alt).unwrap();
    let alt_s = alt.to_str().unwrap();
    let setup = [SETUP.as_slice(), &["--harness", "codex"]].concat();
    let env = [TOKEN[0], ("CODEX_HOME", alt_s)];
    ok(&sb.run(&setup, &env));

    let cfg = std::fs::read_to_string(alt.join("config.toml")).unwrap();
    let doc: toml::Table = cfg.parse().unwrap();
    assert_eq!(
        doc["mcp_servers"]["fleetly"]["env"]["CODEX_HOME"].as_str(),
        Some(alt_s),
        "{cfg}"
    );
    assert!(!sb.home().join(".codex").exists());

    ok(&sb.run(
        &["setup", "--remove", "--harness", "codex"],
        &[("CODEX_HOME", alt_s)],
    ));
    assert!(
        !alt.join("config.toml").exists()
            || !std::fs::read_to_string(alt.join("config.toml"))
                .unwrap()
                .contains("CODEX_HOME")
    );
}

#[test]
fn default_codex_home_adds_no_env() {
    let sb = Sandbox::new(&["codex"]);
    ok(&sb.run(
        &[SETUP.as_slice(), &["--harness", "codex"]].concat(),
        &TOKEN,
    ));
    assert!(!read(&sb, ".codex/config.toml").contains("CODEX_HOME"));
}

#[test]
fn remove_deletes_the_bridge_state_dir_and_only_that() {
    let sb = Sandbox::new(&["codex"]);
    write(&sb, ".local/state/fleetly/outbox/s1", "task text");
    write(&sb, ".local/state/fleetly/reports/r1", "reply text");
    write(&sb, ".local/state/other/keep", "x");
    let dry = ok(&sb.run(&["setup", "--remove", "--dry-run"], &[]));
    assert!(dry.contains("delete bridge state"), "{dry}");
    assert!(sb.home().join(".local/state/fleetly/outbox/s1").exists());
    ok(&sb.run(&["setup", "--remove"], &[]));
    assert!(!sb.home().join(".local/state/fleetly").exists());
    assert_eq!(read(&sb, ".local/state/other/keep"), "x");
}
