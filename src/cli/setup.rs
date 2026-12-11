//! `fleetly setup`: write the config and register the bridge in each installed harness
//! through that harness's own mechanism. `--remove` undoes exactly that.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use std::collections::BTreeMap;

use anyhow::{Context, bail};
use clap::{Args, ValueEnum};
use include_dir::{Dir, include_dir};
use serde::{Deserialize, Serialize};

use super::{read_opt, write_atomic, write_checked};
use crate::config::{self, Config};

/// The OMP extension, bundled so an installed binary does not need the repository.
static OMP_EXTENSION: Dir = include_dir!("$CARGO_MANIFEST_DIR/bridges/omp/extension");

const NAME: &str = "fleetly";

/// fleetly's own MCP tools: the only ones setup auto-approves in every harness.
pub const TOOLS: [&str; 9] = [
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

/// OMP does not namespace extension tools, so approving a bare `send_message` would also approve
/// another extension's: the fleetly extension registers every tool with this prefix.
pub const OMP_TOOLS: [&str; 7] = [
    "fleetly_reply",
    "fleetly_send_message",
    "fleetly_message_status",
    "fleetly_list_sessions",
    "fleetly_receive_messages",
    "fleetly_ack_message",
    "fleetly_session_mode",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum)]
pub enum Target {
    Claude,
    Codex,
    Omp,
}

impl Target {
    const ALL: [Target; 3] = [Target::Claude, Target::Codex, Target::Omp];

    fn bin(self) -> &'static str {
        match self {
            Target::Claude => "claude",
            Target::Codex => "codex",
            Target::Omp => "omp",
        }
    }
}

#[derive(Args)]
pub struct SetupArgs {
    /// Harness to (un)register; repeatable. Default: every harness found on PATH.
    #[arg(long = "harness", value_enum)]
    harness: Vec<Target>,
    /// Undo what setup added.
    #[arg(long)]
    remove: bool,
    /// Print the actions without performing them.
    #[arg(long)]
    dry_run: bool,
    /// Gateway URL (asked for when missing).
    #[arg(long)]
    url: Option<String>,
    /// Read the installation token from this file (else FLEETLY_TOKEN, else asked for).
    #[arg(long)]
    token_file: Option<PathBuf>,
    /// Overwrite a pre-existing fleetly entry or approval that differs from what setup writes.
    #[arg(long)]
    force: bool,
    /// Accept plain http to a non-loopback host (private networks such as Tailscale).
    #[arg(long)]
    allow_insecure_http: bool,
}

struct Ctx {
    dry: bool,
    /// Preflight pass: checks for conflicts and prints nothing.
    quiet: bool,
    /// The user asked for `--dry-run`: no harness CLI is run, not even to read.
    inspect_only: bool,
    force: bool,
    home: PathBuf,
    exe: PathBuf,
}

impl Ctx {
    fn say(&self, msg: impl std::fmt::Display) {
        if !self.quiet {
            println!("{}{msg}", if self.dry { "[dry-run] would: " } else { "" });
        }
    }

    fn info(&self, msg: impl std::fmt::Display) {
        if !self.quiet {
            println!("{msg}");
        }
    }

    fn preflight(&self) -> Ctx {
        Ctx {
            dry: true,
            quiet: true,
            inspect_only: self.inspect_only,
            force: self.force,
            home: self.home.clone(),
            exe: self.exe.clone(),
        }
    }
}

/// What setup itself added, so `--remove` takes out exactly that and nothing else.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
struct State {
    claude: ClaudeState,
    codex: CodexState,
    omp: OmpState,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
struct ClaudeState {
    mcp_added: bool,
    allow_added: Vec<String>,
    created_permissions: bool,
    created_allow: bool,
    file_created: bool,
    dirs: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
struct CodexState {
    entry_added: bool,
    /// The user's own `[mcp_servers.fleetly]`, as TOML, replaced under `--force`.
    previous: Option<String>,
    servers_created: bool,
    file_created: bool,
    dirs: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
struct OmpState {
    ext_dirs: Vec<PathBuf>,
    config_created: bool,
    config_dirs: Vec<PathBuf>,
    yaml: YamlDelta,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
struct YamlDelta {
    added: Vec<String>,
    replaced: BTreeMap<String, String>,
    tools_created: bool,
    approval_created: bool,
}

fn state_path() -> PathBuf {
    config::config_dir().join("setup-state.json")
}

impl State {
    fn load() -> anyhow::Result<Option<State>> {
        let p = state_path();
        // Only a missing file means "no record"; any other failure must not turn into a legacy removal.
        read_opt(&p)?
            .map(|t| serde_json::from_str(&t).with_context(|| format!("invalid {}", p.display())))
            .transpose()
    }

    fn save(&self, ctx: &Ctx) -> anyhow::Result<()> {
        if ctx.dry {
            return Ok(());
        }
        if *self == State::default() {
            let _ = std::fs::remove_file(state_path());
            return Ok(());
        }
        write_atomic(
            &state_path(),
            serde_json::to_string_pretty(self)?.as_bytes(),
            None,
        )
    }
}

/// Directories above `file` that do not exist yet, outermost first.
fn new_dirs(file: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let mut d = file.parent();
    while let Some(p) = d.filter(|p| !p.exists()) {
        v.push(p.to_path_buf());
        d = p.parent();
    }
    v.reverse();
    v
}

fn note_dirs(rec: &mut Vec<PathBuf>, new: Vec<PathBuf>) {
    for d in new {
        if !rec.contains(&d) {
            rec.push(d);
        }
    }
}

/// Removes the directories setup created, innermost first; a non-empty one stays.
fn drop_dirs(rec: &[PathBuf]) {
    for d in rec.iter().rev() {
        let _ = std::fs::remove_dir(d);
    }
}

/// Writes `data`, noting whether the file and its directories did not exist before.
fn put(
    path: &Path,
    data: &[u8],
    seen: Option<&str>,
    created: &mut bool,
    dirs: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    if !path.exists() {
        *created = true;
        note_dirs(dirs, new_dirs(path));
    }
    write_checked(path, data, None, seen)
}

pub fn run(args: SetupArgs) -> anyhow::Result<()> {
    let ctx = Ctx {
        dry: args.dry_run,
        quiet: false,
        inspect_only: args.dry_run,
        force: args.force,
        home: std::env::home_dir().context("cannot determine the home directory")?,
        exe: stable_exe()?,
    };
    if args.remove {
        remove(&ctx, &args)
    } else {
        install(&ctx, &args)
    }
}

/// The path to record in the harness configs. With Homebrew the real file is
/// `<prefix>/Cellar/fleetly/<version>/bin/fleetly`, which `brew upgrade` deletes: the stable
/// symlink `<prefix>/bin/fleetly` is recorded instead.
pub(crate) fn stable_exe() -> anyhow::Result<PathBuf> {
    let real = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("cannot determine the path of the fleetly binary")?;
    stable_exe_from(std::env::args_os().next().map(PathBuf::from), &real)
}

pub(crate) fn stable_exe_from(arg0: Option<PathBuf>, real: &Path) -> anyhow::Result<PathBuf> {
    let invoked = arg0.and_then(|a| {
        if a.components().count() > 1 {
            std::path::absolute(a).ok()
        } else {
            which::which(a).ok()
        }
    });
    stable_path(invoked.as_deref(), real)
}

fn stable_path(invoked: Option<&Path>, real: &Path) -> anyhow::Result<PathBuf> {
    let versioned = |p: &Path| p.components().any(|c| c.as_os_str() == "Cellar");
    let same = |p: &Path| p.canonicalize().is_ok_and(|c| c == real);
    let linked = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if let Some(i) = invoked.filter(|i| same(i) && (versioned(real) && !versioned(i) || linked(i)))
    {
        return Ok(i.to_path_buf());
    }
    if !versioned(real) {
        return Ok(real.to_path_buf());
    }
    let prefix: PathBuf = real
        .components()
        .take_while(|c| c.as_os_str() != "Cellar")
        .collect();
    let link = prefix.join("bin").join(NAME);
    if same(&link) {
        return Ok(link);
    }
    bail!(
        "fleetly is running from the versioned Homebrew path {}, which `brew upgrade` deletes; run it through {} and try again",
        real.display(),
        link.display()
    )
}

fn detect(explicit: &[Target]) -> anyhow::Result<Vec<Target>> {
    if !explicit.is_empty() {
        let mut v = explicit.to_vec();
        v.dedup();
        if v.contains(&Target::Claude) && which::which("claude").is_err() {
            bail!("`claude` is not on PATH; install Claude Code first");
        }
        return Ok(v);
    }
    let found: Vec<_> = Target::ALL
        .into_iter()
        .filter(|t| which::which(t.bin()).is_ok())
        .collect();
    if found.is_empty() {
        bail!("no supported harness found on PATH (looked for claude, codex, omp)");
    }
    Ok(found)
}

fn prompt(label: &str, secret: bool) -> anyhow::Result<String> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "{label} is required: pass it as a flag or environment variable (stdin is not a terminal)"
        );
    }
    let v = if secret {
        rpassword::prompt_password(format!("{label}: "))?
    } else {
        eprint!("{label}: ");
        std::io::stderr().flush()?;
        let mut s = String::new();
        std::io::stdin().lock().read_line(&mut s)?;
        s
    };
    Ok(v.trim().to_owned())
}

fn install(ctx: &Ctx, args: &SetupArgs) -> anyhow::Result<()> {
    let env = |k: &str| std::env::var(k).ok();
    let path = config::config_path();
    let mut cfg = Config::load_from(&path, &env)?;
    let targets = detect(&args.harness)?;
    ctx.info(format!(
        "Harnesses: {}",
        targets
            .iter()
            .map(|t| t.bin())
            .collect::<Vec<_>>()
            .join(", ")
    ));
    let mut st = State::load()?.unwrap_or_default();
    // Conflicts abort before anything is written.
    let pre = ctx.preflight();
    let mut scratch = st.clone();
    for t in &targets {
        add(&pre, &mut scratch, *t)?;
    }

    if args.allow_insecure_http {
        cfg.bridge.allow_insecure_http = true;
    }
    let url = match (&args.url, &cfg.bridge.url) {
        (Some(u), _) | (None, Some(u)) => u.clone(),
        (None, None) if ctx.dry => "<asked at setup>".to_owned(),
        (None, None) => prompt("Gateway URL", false)?,
    };
    if args.url.is_some() || cfg.bridge.url.is_some() || !ctx.dry {
        config::check_url(&url, cfg.bridge.allow_insecure_http)?;
    }
    let token_path = cfg.bridge.token_file.clone();
    let new_token = match (&args.token_file, env("FLEETLY_TOKEN")) {
        (Some(f), _) => Some(config::read_token_file(f)?),
        (None, Some(t)) if !t.trim().is_empty() => Some(t.trim().to_owned()),
        _ if token_path.exists() => None,
        _ if ctx.dry => None,
        _ => Some(prompt("Installation token", true)?),
    };

    write_config(ctx, &path, &url, &token_path, &cfg, new_token.as_deref())?;
    for t in targets {
        add(ctx, &mut st, t)?;
        st.save(ctx)?;
    }
    Ok(())
}

fn add(ctx: &Ctx, st: &mut State, t: Target) -> anyhow::Result<()> {
    match t {
        Target::Claude => claude_add(ctx, &mut st.claude),
        Target::Codex => codex_add(ctx, &mut st.codex),
        Target::Omp => omp_add(ctx, &mut st.omp),
    }
}

fn write_config(
    ctx: &Ctx,
    path: &Path,
    url: &str,
    token_path: &Path,
    cfg: &Config,
    token: Option<&str>,
) -> anyhow::Result<()> {
    let seen = read_opt(path)?;
    let old = seen.clone().unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("invalid config {}", path.display()))?;
    let b = doc
        .entry("bridge")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .with_context(|| format!("`bridge` in {} is not a table", path.display()))?;
    b["url"] = toml_edit::value(url);
    b["token_file"] = toml_edit::value(token_path.to_string_lossy().as_ref());
    if cfg.bridge.allow_insecure_http {
        b["allow_insecure_http"] = toml_edit::value(true);
    }
    let new = doc.to_string();
    if new == old {
        println!("config {}: up to date", path.display());
    } else {
        ctx.say(format!("write config {}", path.display()));
        if !ctx.dry {
            write_checked(path, new.as_bytes(), None, seen.as_deref())?;
        }
    }
    if let Some(t) = token {
        let same = std::fs::read_to_string(token_path).is_ok_and(|c| c.trim() == t);
        if same {
            println!("token file {}: up to date", token_path.display());
        } else {
            ctx.say(format!(
                "write token file {} (mode 0600)",
                token_path.display()
            ));
            if !ctx.dry {
                write_atomic(token_path, format!("{t}\n").as_bytes(), Some(0o600))?;
            }
        }
    }
    Ok(())
}

fn run_checked(cmd: &mut Command) -> anyhow::Result<()> {
    let out = cmd
        .output()
        .with_context(|| format!("cannot run {cmd:?}"))?;
    if !out.status.success() {
        bail!(
            "{cmd:?} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// `~/.claude.json`, where Claude Code keeps its user-scope MCP servers.
fn claude_json(ctx: &Ctx) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map_or_else(|| ctx.home.join(".claude.json"), |d| d.join(".claude.json"))
}

/// The user-scope `fleetly` server: `None` when not registered, else its description.
/// Under `--dry-run` the file is read directly: any `claude` call may create files and backups.
fn claude_registration(ctx: &Ctx) -> anyhow::Result<Option<String>> {
    if ctx.inspect_only {
        let path = claude_json(ctx);
        let Some(t) = read_opt(&path)? else {
            return Ok(None);
        };
        let v: serde_json::Value = serde_json::from_str(&t)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        return Ok(v
            .get("mcpServers")
            .and_then(|m| m.get(NAME))
            .map(ToString::to_string));
    }
    Ok(claude_get())
}

/// `claude mcp get fleetly`.
fn claude_get() -> Option<String> {
    let o = Command::new("claude")
        .args(["mcp", "get", NAME])
        .output()
        .ok()?;
    o.status
        .success()
        .then(|| String::from_utf8_lossy(&o.stdout).into_owned())
}

fn claude_settings(ctx: &Ctx) -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| ctx.home.join(".claude"))
        .join("settings.json")
}

/// The parsed file and its raw text (`None` when it does not exist), kept to detect concurrent writes.
fn read_json(path: &Path) -> anyhow::Result<(serde_json::Value, Option<String>)> {
    let raw = read_opt(path)?;
    let v = match raw.as_deref() {
        Some(t) if !t.trim().is_empty() => serde_json::from_str(t)
            .with_context(|| format!("invalid JSON in {}", path.display()))?,
        _ => serde_json::json!({}),
    };
    Ok((v, raw))
}

fn write_json(path: &Path, v: &serde_json::Value, seen: Option<&str>) -> anyhow::Result<()> {
    write_checked(
        path,
        format!("{}\n", serde_json::to_string_pretty(v)?).as_bytes(),
        None,
        seen,
    )
}

fn claude_add(ctx: &Ctx, st: &mut ClaudeState) -> anyhow::Result<()> {
    match claude_registration(ctx)? {
        Some(d) if d.contains(&*ctx.exe.to_string_lossy()) => {
            ctx.info("claude: already registered")
        }
        // Our own entry (a path that no longer exists after an upgrade) is updated without --force.
        Some(_) if !ctx.force && !st.mcp_added => bail!(
            "claude: a different `{NAME}` MCP server is already registered; setup will not overwrite it (use --force)"
        ),
        found => {
            ctx.say(format!(
                "claude mcp add --scope user {NAME} -- {} bridge claude",
                ctx.exe.display()
            ));
            if !ctx.dry {
                if found.is_some() {
                    run_checked(
                        Command::new("claude").args(["mcp", "remove", "--scope", "user", NAME]),
                    )?;
                }
                run_checked(
                    Command::new("claude")
                        .args(["mcp", "add", "--scope", "user", NAME, "--"])
                        .arg(&ctx.exe)
                        .args(["bridge", "claude"]),
                )?;
                st.mcp_added = true;
            }
        }
    }
    // No CLI edits permissions: the allow list in the user-level settings is the official mechanism.
    let path = claude_settings(ctx);
    let (mut doc, seen) = read_json(&path)?;
    let root = doc
        .as_object_mut()
        .with_context(|| format!("{} is not a JSON object", path.display()))?;
    let (perm_new, allow_new) = (
        !root.contains_key("permissions"),
        !root
            .get("permissions")
            .is_some_and(|p| p.get("allow").is_some()),
    );
    let perms = root
        .entry("permissions")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .with_context(|| format!("`permissions` in {} is not an object", path.display()))?;
    let allow = perms
        .entry("allow")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .with_context(|| format!("`permissions.allow` in {} is not an array", path.display()))?;
    let mut added = Vec::new();
    for t in TOOLS {
        let entry = format!("mcp__{NAME}__{t}");
        if !allow.iter().any(|e| e.as_str() == Some(&entry)) {
            allow.push(entry.clone().into());
            added.push(entry);
        }
    }
    if added.is_empty() {
        ctx.info("claude: fleetly tools already allowed");
        return Ok(());
    }
    ctx.say(format!(
        "allow {} fleetly tools in {}",
        added.len(),
        path.display()
    ));
    if !ctx.dry {
        st.created_permissions |= perm_new;
        st.created_allow |= allow_new;
        st.allow_added.extend(added);
        put(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&doc)?).as_bytes(),
            seen.as_deref(),
            &mut st.file_created,
            &mut st.dirs,
        )?;
    }
    Ok(())
}

fn claude_remove(ctx: &Ctx, st: &mut ClaudeState, legacy: bool) -> anyhow::Result<()> {
    if !st.mcp_added && !legacy {
        ctx.info("claude: registration was not added by setup, kept");
    } else if which::which("claude").is_err() {
        ctx.info("claude: not on PATH, nothing to unregister");
    } else if claude_registration(ctx)?.is_none() {
        ctx.info("claude: not registered");
    } else {
        ctx.say(format!("claude mcp remove --scope user {NAME}"));
        if !ctx.dry {
            run_checked(Command::new("claude").args(["mcp", "remove", "--scope", "user", NAME]))?;
        }
    }
    let path = claude_settings(ctx);
    if !st.allow_added.is_empty() {
        let (mut doc, seen) = read_json(&path)?;
        if let Some(perms) = doc.get_mut("permissions").and_then(|p| p.as_object_mut()) {
            if let Some(allow) = perms.get_mut("allow").and_then(|a| a.as_array_mut()) {
                allow.retain(|e| !st.allow_added.iter().any(|a| e.as_str() == Some(a)));
            }
            if st.created_allow
                && perms
                    .get("allow")
                    .is_some_and(|a| a.as_array().is_some_and(Vec::is_empty))
            {
                perms.remove("allow");
            }
        }
        if st.created_permissions
            && doc
                .get("permissions")
                .is_some_and(|p| p.as_object().is_some_and(|o| o.is_empty()))
        {
            doc.as_object_mut().map(|o| o.remove("permissions"));
        }
        ctx.say(format!(
            "remove the fleetly allow entries from {}",
            path.display()
        ));
        if !ctx.dry {
            if st.file_created && doc.as_object().is_some_and(|o| o.is_empty()) {
                std::fs::remove_file(&path)?;
            } else {
                write_json(&path, &doc, seen.as_deref())?;
            }
        }
    }
    if !ctx.dry {
        drop_dirs(&st.dirs);
        *st = ClaudeState::default();
    }
    Ok(())
}

fn codex_home(ctx: &Ctx) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| ctx.home.join(".codex"))
}

fn codex_config(ctx: &Ctx) -> PathBuf {
    codex_home(ctx).join("config.toml")
}

/// `[mcp_servers.fleetly]` with fleetly's tools approved one by one (never a server-wide switch).
fn codex_entry(ctx: &Ctx) -> toml_edit::Table {
    let mut entry = toml_edit::Table::new();
    entry["command"] = toml_edit::value(ctx.exe.to_string_lossy().as_ref());
    let mut args = toml_edit::Array::new();
    args.push("bridge");
    args.push("codex");
    entry["args"] = toml_edit::value(args);
    // Codex does not pass its own CODEX_HOME to MCP servers: without this the bridge looks in $HOME/.codex.
    let home = codex_home(ctx);
    if home != ctx.home.join(".codex") {
        let mut env = toml_edit::Table::new();
        env["CODEX_HOME"] = toml_edit::value(home.to_string_lossy().as_ref());
        entry.insert("env", toml_edit::Item::Table(env));
    }
    let mut tools = toml_edit::Table::new();
    tools.set_implicit(true);
    for t in TOOLS {
        let mut one = toml_edit::Table::new();
        one["approval_mode"] = toml_edit::value("approve");
        tools.insert(t, toml_edit::Item::Table(one));
    }
    entry.insert("tools", toml_edit::Item::Table(tools));
    entry
}

fn as_value(item: &toml_edit::Item) -> Option<toml::Value> {
    let mut d = toml_edit::DocumentMut::new();
    d.insert("x", item.clone());
    d.to_string().parse::<toml::Table>().ok()?.remove("x")
}

fn codex_add(ctx: &Ctx, st: &mut CodexState) -> anyhow::Result<()> {
    let path = codex_config(ctx);
    let seen = read_opt(&path)?;
    let old = seen.clone().unwrap_or_default();
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("invalid {}", path.display()))?;
    let servers_new = !doc.contains_key("mcp_servers");
    let servers = doc
        .entry("mcp_servers")
        .or_insert_with(|| {
            let mut t = toml_edit::Table::new();
            t.set_implicit(true);
            toml_edit::Item::Table(t)
        })
        .as_table_mut()
        .with_context(|| format!("`mcp_servers` in {} is not a table", path.display()))?;
    let entry = toml_edit::Item::Table(codex_entry(ctx));
    let mut previous = None;
    if let Some(cur) = servers.get(NAME) {
        if as_value(cur) == as_value(&entry) {
            ctx.info("codex: already registered");
            return Ok(());
        }
        // Our own entry (e.g. a binary path that no longer exists) is updated without --force.
        if !ctx.force && !st.entry_added {
            bail!(
                "codex: a different [mcp_servers.{NAME}] already exists in {}; setup will not overwrite it (use --force)",
                path.display()
            );
        }
        // Only the user's entry is worth restoring; a stale fleetly one must not come back on --remove.
        if !st.entry_added {
            previous = as_value(cur).and_then(|v| toml::to_string(&v).ok());
        }
    }
    servers.insert(NAME, entry);
    ctx.say(format!(
        "add [mcp_servers.{NAME}] and approve its tools in {}",
        path.display()
    ));
    if !ctx.dry {
        st.entry_added = true;
        st.servers_created |= servers_new;
        if previous.is_some() {
            st.previous = previous;
        }
        put(
            &path,
            doc.to_string().as_bytes(),
            seen.as_deref(),
            &mut st.file_created,
            &mut st.dirs,
        )?;
    }
    Ok(())
}

fn codex_remove(ctx: &Ctx, st: &mut CodexState, legacy: bool) -> anyhow::Result<()> {
    if !st.entry_added && !legacy {
        ctx.info("codex: entry was not added by setup, kept");
        return Ok(());
    }
    let path = codex_config(ctx);
    let Some(old) = read_opt(&path)? else {
        ctx.info("codex: no config, nothing to remove");
        return Ok(());
    };
    let mut doc: toml_edit::DocumentMut = old
        .parse()
        .with_context(|| format!("invalid {}", path.display()))?;
    let Some(servers) = doc.get_mut("mcp_servers").and_then(|i| i.as_table_mut()) else {
        ctx.info("codex: not registered");
        return Ok(());
    };
    if servers.remove(NAME).is_none() {
        ctx.info("codex: not registered");
        return Ok(());
    }
    if let Some(prev) = &st.previous {
        let t: toml_edit::DocumentMut = prev.parse().context("saved previous entry")?;
        servers.insert(NAME, t.as_item().clone());
    }
    if servers.is_empty() && (st.servers_created || legacy) {
        doc.remove("mcp_servers");
    }
    ctx.say(format!(
        "remove [mcp_servers.{NAME}] from {}",
        path.display()
    ));
    if !ctx.dry {
        if (st.file_created || legacy) && doc.to_string().trim().is_empty() {
            std::fs::remove_file(&path)?;
        } else {
            write_checked(&path, doc.to_string().as_bytes(), None, Some(&old))?;
        }
        drop_dirs(&st.dirs);
        if legacy && let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        *st = CodexState::default();
    }
    Ok(())
}

fn embedded_files<'a>(d: &'a Dir<'a>, out: &mut Vec<&'a include_dir::File<'a>>) {
    out.extend(d.files());
    for sub in d.dirs() {
        embedded_files(sub, out);
    }
}

fn omp_agent_dir(ctx: &Ctx) -> PathBuf {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| ctx.home.join(".omp/agent"))
}

fn omp_dir(ctx: &Ctx) -> PathBuf {
    omp_agent_dir(ctx).join("extensions").join(NAME)
}

fn omp_config(ctx: &Ctx) -> PathBuf {
    omp_agent_dir(ctx).join("config.yml")
}

fn omp_add(ctx: &Ctx, st: &mut OmpState) -> anyhow::Result<()> {
    let dest = omp_dir(ctx);
    let mut files = Vec::new();
    embedded_files(&OMP_EXTENSION, &mut files);
    let mut changed = 0;
    let mut dirs = Vec::new();
    for f in files {
        let target = dest.join(f.path());
        if std::fs::read(&target).is_ok_and(|c| c == f.contents()) {
            continue;
        }
        changed += 1;
        if !ctx.dry {
            note_dirs(&mut dirs, new_dirs(&target));
            write_atomic(&target, f.contents(), None)?;
        }
    }
    note_dirs(&mut st.ext_dirs, dirs);
    if changed == 0 {
        ctx.info("omp: extension up to date");
    } else {
        ctx.say(format!(
            "install {changed} extension file(s) into {}",
            dest.display()
        ));
    }

    // `tools.approval.<tool>: allow` in the agent config: per-tool, no global approval mode.
    let path = omp_config(ctx);
    let seen = read_opt(&path)?;
    let old = seen.clone().unwrap_or_default();
    let (new, delta) = yaml_allow(&old, ctx.force)
        .with_context(|| format!("cannot approve fleetly's tools in {}", path.display()))?;
    if new == old {
        ctx.info("omp: fleetly tools already approved");
        return Ok(());
    }
    ctx.say(format!("approve fleetly's own tools in {}", path.display()));
    if !ctx.dry {
        st.yaml.added.extend(delta.added);
        st.yaml.replaced.extend(delta.replaced);
        st.yaml.tools_created |= delta.tools_created;
        st.yaml.approval_created |= delta.approval_created;
        put(
            &path,
            new.as_bytes(),
            seen.as_deref(),
            &mut st.config_created,
            &mut st.config_dirs,
        )?;
    }
    Ok(())
}

fn indent(l: &str) -> usize {
    l.len() - l.trim_start().len()
}

fn is_blank(l: &str) -> bool {
    let t = l.trim();
    t.is_empty() || t.starts_with('#')
}

/// Key and value of a `key: value` line (value without trailing comment).
fn kv(l: &str) -> Option<(&str, &str)> {
    if is_blank(l) {
        return None;
    }
    let (k, v) = l.trim_start().split_once(':')?;
    let k = k.trim();
    let k = k
        .strip_prefix('"')
        .and_then(|k| k.strip_suffix('"'))
        .or_else(|| k.strip_prefix('\'').and_then(|k| k.strip_suffix('\'')))
        .unwrap_or(k);
    Some((k, v.split(" #").next().unwrap_or("").trim()))
}

/// End (exclusive) of the block under `lines[i]`: the more-indented lines after it.
fn block_end(lines: &[String], i: usize) -> usize {
    let base = indent(&lines[i]);
    let mut end = i + 1;
    for (j, l) in lines.iter().enumerate().skip(i + 1) {
        if is_blank(l) {
            continue;
        }
        if indent(l) <= base {
            break;
        }
        end = j + 1;
    }
    end
}

fn child_indent(lines: &[String], i: usize, default: usize) -> usize {
    lines[i + 1..block_end(lines, i)]
        .iter()
        .find(|l| !is_blank(l))
        .map_or(default, |l| indent(l))
}

fn find_child(lines: &[String], parent: usize, key: &str) -> Option<usize> {
    let ci = child_indent(lines, parent, usize::MAX);
    (parent + 1..block_end(lines, parent))
        .find(|&j| indent(&lines[j]) == ci && kv(&lines[j]).is_some_and(|(k, _)| k == key))
}

type Yaml = serde_norway::Value;

fn yaml_parse(text: &str) -> anyhow::Result<Yaml> {
    serde_norway::from_str(text).map_err(|e| anyhow::anyhow!("not valid YAML ({e})"))
}

/// The parsed document with every OMP tool set to `allow`, or why the shape cannot be edited.
fn yaml_expected(old: &Yaml) -> anyhow::Result<Yaml> {
    let hand = "add `tools.approval.<tool>: allow` for fleetly's tools by hand";
    let mut doc = old.clone();
    if doc.is_null() {
        doc = Yaml::Mapping(Default::default());
    }
    let Some(root) = doc.as_mapping_mut() else {
        bail!("the document is not a mapping; {hand}");
    };
    let tools = root
        .entry("tools".into())
        .or_insert(Yaml::Mapping(Default::default()));
    if tools.is_null() {
        *tools = Yaml::Mapping(Default::default());
    }
    let Some(tools) = tools.as_mapping_mut() else {
        bail!("`tools` is not a map; {hand}");
    };
    let approval = tools
        .entry("approval".into())
        .or_insert(Yaml::Mapping(Default::default()));
    if approval.is_null() {
        *approval = Yaml::Mapping(Default::default());
    }
    let Some(approval) = approval.as_mapping_mut() else {
        bail!("`tools.approval` is not a map; {hand}");
    };
    for t in OMP_TOOLS {
        approval.insert(t.into(), "allow".into());
    }
    Ok(doc)
}

/// Adds `tools.approval.<tool>: allow` with minimal line edits (no format-preserving YAML editor
/// exists), then re-parses the result: it must equal the original document plus exactly those keys,
/// otherwise the shape was not fully understood and nothing is written.
fn yaml_allow(text: &str, force: bool) -> anyhow::Result<(String, YamlDelta)> {
    let old = yaml_parse(text)?;
    let want = yaml_expected(&old)?;
    let crlf = text.contains("\r\n");
    let (out, d) = yaml_allow_lines(text, force)?;
    let got = yaml_parse(&out)?;
    if got != want {
        bail!(
            "the layout of this file is not one setup can edit safely; add `tools.approval.<tool>: allow` for fleetly's tools by hand"
        );
    }
    Ok((if crlf { out.replace('\n', "\r\n") } else { out }, d))
}

fn yaml_allow_lines(text: &str, force: bool) -> anyhow::Result<(String, YamlDelta)> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut d = YamlDelta::default();
    let ti = lines
        .iter()
        .position(|l| kv(l).is_some_and(|(k, _)| k == "tools") && indent(l) == 0);
    let ti = match ti {
        Some(t) => t,
        None => {
            lines.push("tools:".into());
            d.tools_created = true;
            lines.len() - 1
        }
    };
    if kv(&lines[ti]).is_some_and(|(_, v)| !v.is_empty()) {
        bail!(
            "omp: `tools` in the agent config.yml is not a block map; add `tools.approval.<tool>: allow` for fleetly's tools by hand"
        );
    }
    let ci = child_indent(&lines, ti, 2);
    let ai = match find_child(&lines, ti, "approval") {
        Some(a) => a,
        None => {
            lines.insert(ti + 1, format!("{}approval:", " ".repeat(ci)));
            d.approval_created = true;
            ti + 1
        }
    };
    if kv(&lines[ai]).is_some_and(|(_, v)| !v.is_empty()) {
        bail!(
            "omp: `tools.approval` in the agent config.yml is not a block map; add `<tool>: allow` for fleetly's tools by hand"
        );
    }
    let ei = child_indent(&lines, ai, ci + 2);
    for t in OMP_TOOLS {
        let line = format!("{}{t}: allow", " ".repeat(ei));
        match find_child(&lines, ai, t) {
            Some(j) => {
                let cur = kv(&lines[j]).map_or("", |(_, v)| v).to_owned();
                if cur == "allow" {
                    continue;
                }
                if !force {
                    bail!(
                        "omp: `tools.approval.{t}` is `{cur}` in the agent config.yml; setup will not overwrite it (use --force)"
                    );
                }
                d.replaced.insert(t.to_owned(), cur);
                lines[j] = line;
            }
            None => {
                lines.insert(ai + 1, line);
                d.added.push(t.to_owned());
            }
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok((out, d))
}

fn yaml_unallow(text: &str, d: &YamlDelta) -> String {
    let crlf = text.contains("\r\n");
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let top = |lines: &[String]| {
        lines
            .iter()
            .position(|l| kv(l).is_some_and(|(k, _)| k == "tools") && indent(l) == 0)
    };
    if let Some(ti) = top(&lines)
        && let Some(ai) = find_child(&lines, ti, "approval")
    {
        for t in &d.added {
            if let Some(j) = find_child(&lines, ai, t) {
                lines.remove(j);
            }
        }
        for (t, v) in &d.replaced {
            if let Some(j) = find_child(&lines, ai, t) {
                lines[j] = format!("{}{t}: {v}", " ".repeat(indent(&lines[j])));
            }
        }
        if d.approval_created && block_end(&lines, ai) == ai + 1 {
            lines.remove(ai);
        }
    }
    if let Some(ti) = top(&lines)
        && d.tools_created
        && block_end(&lines, ti) == ti + 1
    {
        lines.remove(ti);
    }
    if lines.iter().all(|l| l.trim().is_empty()) {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    if crlf { out.replace('\n', "\r\n") } else { out }
}

fn omp_remove(ctx: &Ctx, st: &mut OmpState, legacy: bool) -> anyhow::Result<()> {
    let dest = omp_dir(ctx);
    let mut files = Vec::new();
    embedded_files(&OMP_EXTENSION, &mut files);
    let present: Vec<_> = files
        .iter()
        .map(|f| dest.join(f.path()))
        .filter(|p| p.exists())
        .collect();
    if present.is_empty() {
        ctx.info("omp: extension not installed");
    } else {
        ctx.say(format!(
            "remove the extension files from {}",
            dest.display()
        ));
        if !ctx.dry {
            for p in &present {
                std::fs::remove_file(p)?;
            }
            if legacy {
                // No record of what setup created: only empty directories go.
                for sub in dest.read_dir()?.flatten().filter(|e| e.path().is_dir()) {
                    let _ = std::fs::remove_dir(sub.path());
                }
                for dir in dest.ancestors().take(4) {
                    let _ = std::fs::remove_dir(dir);
                }
            }
        }
    }
    let path = omp_config(ctx);
    if let Some(old) = read_opt(&path)? {
        let new = yaml_unallow(&old, &st.yaml);
        if new != old {
            ctx.say(format!(
                "remove fleetly's approvals from {}",
                path.display()
            ));
            if !ctx.dry {
                if st.config_created && new.is_empty() {
                    std::fs::remove_file(&path)?;
                } else {
                    write_checked(&path, new.as_bytes(), None, Some(&old))?;
                }
            }
        }
    }
    if !ctx.dry {
        // One pass over both lists so nested directories go innermost first.
        let mut dirs = [st.ext_dirs.clone(), st.config_dirs.clone()].concat();
        dirs.sort_by_key(|d| d.components().count());
        drop_dirs(&dirs);
        *st = OmpState::default();
    }
    Ok(())
}

fn remove(ctx: &Ctx, args: &SetupArgs) -> anyhow::Result<()> {
    let all = args.harness.is_empty();
    let targets = if all {
        Target::ALL.to_vec()
    } else {
        args.harness.clone()
    };
    // Without a record (installed by an older setup) the previous heuristics apply.
    let loaded = State::load()?;
    let legacy = loaded.is_none();
    let mut st = loaded.unwrap_or_default();
    for t in targets {
        match t {
            Target::Claude => claude_remove(ctx, &mut st.claude, legacy)?,
            Target::Codex => codex_remove(ctx, &mut st.codex, legacy)?,
            Target::Omp => omp_remove(ctx, &mut st.omp, legacy)?,
        }
        st.save(ctx)?;
    }
    if all {
        remove_config(ctx)?;
        remove_state(ctx)?;
    }
    Ok(())
}

/// The bridges' own state directory: its outbox and report queues can hold message text.
fn remove_state(ctx: &Ctx) -> anyhow::Result<()> {
    let dir = crate::bridge::outbox::state_dir();
    if std::fs::symlink_metadata(&dir).is_ok() {
        ctx.say(format!("delete bridge state {}", dir.display()));
        if !ctx.dry {
            std::fs::remove_dir_all(&dir)
                .with_context(|| format!("cannot delete {}", dir.display()))?;
        }
    }
    Ok(())
}

/// Drops the `[bridge]` table setup wrote (the server section is not ours to touch) and the token file.
fn remove_config(ctx: &Ctx) -> anyhow::Result<()> {
    let path = config::config_path();
    if let Some(old) = read_opt(&path)? {
        let mut doc: toml_edit::DocumentMut = old
            .parse()
            .with_context(|| format!("invalid config {}", path.display()))?;
        if doc.remove("bridge").is_some() {
            ctx.say(format!("remove [bridge] from {}", path.display()));
            if !ctx.dry {
                if doc.to_string().trim().is_empty() {
                    std::fs::remove_file(&path)?;
                } else {
                    write_checked(&path, doc.to_string().as_bytes(), None, Some(&old))?;
                }
            }
        }
    }
    let token = config::config_dir().join("token");
    if token.exists() {
        ctx.say(format!("delete token file {}", token.display()));
        if !ctx.dry {
            std::fs::remove_file(&token)?;
        }
    }
    if !ctx.dry {
        let dir = config::config_dir();
        let _ = std::fs::remove_dir(&dir);
        if dir.parent() == Some(ctx.home.join(".config").as_path()) {
            let _ = std::fs::remove_dir(ctx.home.join(".config"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const THEIRS: &str = "modelRoles:\n  default: a/b\ntools:\n  # keep\n  approvalMode: always-ask\n  approval:\n    bash: prompt\nretry:\n  max: 3\n";

    #[test]
    fn yaml_adds_only_missing_entries_and_round_trips() {
        for text in [
            "",
            "a: 1\n",
            THEIRS,
            "tools:\n  approvalMode: x\n",
            "tools:\n  approval:\n    fleetly_reply: allow\n",
        ] {
            let (new, d) = yaml_allow(text, false).unwrap();
            for t in OMP_TOOLS {
                assert!(new.contains(&format!("{t}: allow")), "{t} in {new}");
            }
            assert_eq!(yaml_allow(&new, false).unwrap().0, new, "idempotent");
            let back = yaml_unallow(&new, &d);
            assert_eq!(back, text, "exact removal from {text:?}");
        }
    }

    #[test]
    fn yaml_conflict_needs_force_and_is_restored() {
        let text = "tools:\n  approval:\n    fleetly_reply: deny\n";
        assert!(yaml_allow(text, false).is_err());
        let (new, d) = yaml_allow(text, true).unwrap();
        assert!(new.contains("fleetly_reply: allow") && !new.contains("deny"));
        assert_eq!(yaml_unallow(&new, &d), text);
        assert!(
            yaml_allow("tools: {}\n", false).is_err(),
            "flow style is not edited"
        );
    }

    #[test]
    fn yaml_refuses_shapes_it_cannot_edit_and_keeps_crlf() {
        for bad in [
            "tools:\n  approval:\n    fleetly_reply: allow\n    fleetly_reply: allow\n",
            "tools:\n  - a\n  - b\n",
            "tools:\n  approval:\n    - x\n",
            "- a\n",
            "a: [\n",
            "x: {\ntools:\n}\n",
            "x: [\ntools:\n]\n",
        ] {
            assert!(yaml_allow(bad, false).is_err(), "{bad:?}");
            assert!(yaml_allow(bad, true).is_err(), "{bad:?} even with force");
        }
        // A quoted key is the same key: a conflict without --force, replaced under it.
        let q = "tools:\n  approval:\n    \"fleetly_reply\": deny\n";
        assert!(yaml_allow(q, false).is_err());
        let (new, _) = yaml_allow(q, true).unwrap();
        assert_eq!(new.matches("fleetly_reply").count(), 1, "{new}");
        let quoted = "tools:\n  approval:\n    \"fleetly_reply\": allow\n";
        let (new, _) = yaml_allow(quoted, false).unwrap();
        assert_eq!(new.matches("fleetly_reply").count(), 1, "{new}");

        let crlf = "a: 1\r\ntools:\r\n  approvalMode: x\r\n";
        let (new, d) = yaml_allow(crlf, false).unwrap();
        assert!(new.contains("\r\n") && !new.replace("\r\n", "").contains('\n'));
        assert_eq!(yaml_unallow(&new, &d), crlf);
    }

    #[test]
    fn stable_path_never_records_a_versioned_homebrew_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let real = root.join("Cellar/fleetly/1.0/bin/fleetly");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "x").unwrap();
        // No link in <prefix>/bin: refuse rather than record a path `brew upgrade` deletes.
        assert!(stable_path(Some(&real), &real).is_err());
        let link = root.join("bin/fleetly");
        std::fs::create_dir(root.join("bin")).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(stable_path(Some(&link), &real).unwrap(), link);
        assert_eq!(stable_path(Some(&real), &real).unwrap(), link);
        assert_eq!(stable_path(None, &real).unwrap(), link);
        // A plain install keeps its own path.
        let plain = root.join("plain");
        std::fs::write(&plain, "x").unwrap();
        assert_eq!(stable_path(Some(&plain), &plain).unwrap(), plain);
    }

    #[test]
    fn new_dirs_lists_only_missing_ones_outermost_first() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("a/b/f.txt");
        assert_eq!(
            new_dirs(&f),
            vec![tmp.path().join("a"), tmp.path().join("a/b")]
        );
        std::fs::create_dir(tmp.path().join("a")).unwrap();
        assert_eq!(new_dirs(&f), vec![tmp.path().join("a/b")]);
    }
}
