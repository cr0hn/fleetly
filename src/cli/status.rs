//! `fleetly status`: connected sessions and tasks in flight. Counts and labels only, never
//! message content. Asks the running server; reads the data directory when none runs.

use std::fmt::Write;

use crate::store::StatusReport;

pub async fn run() -> anyhow::Result<()> {
    let cfg = crate::config::load_server()?.store_config();
    let report = match super::token::admin_call::<StatusReport>(
        &cfg.data_dir,
        reqwest::Method::GET,
        &["status"],
        None,
    )
    .await?
    {
        Some(r) => r,
        None => super::token::open_direct(cfg)?.status()?,
    };
    print!("{}", render(&report));
    Ok(())
}

pub fn render(r: &StatusReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Sessions: {}", r.sessions.len());
    for s in &r.sessions {
        let _ = writeln!(
            out,
            "  {}\t{}\t{}\t{}\t{}\tmode={}\t[{}]",
            s.alias,
            s.harness,
            s.machine,
            s.presence,
            s.activity,
            s.mode,
            s.capabilities.join(",")
        );
    }
    let total: i64 = r.tasks.values().sum();
    let _ = writeln!(out, "Tasks in flight: {total}");
    for (state, n) in &r.tasks {
        let _ = writeln!(out, "  {state}\t{n}");
    }
    out
}
