//! `fleetly service install|uninstall|status`: a per-user launchd agent (macOS) or systemd
//! user unit (Linux) that runs `fleetly serve` and restarts it on failure. Never needs root.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use clap::Subcommand;
use serde::Serialize;

use super::write_atomic;

const LABEL: &str = "dev.fleetly.serve";
const UNIT: &str = "fleetly.service";

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// Install and start the per-user service.
    Install,
    /// Stop and remove the service.
    Uninstall,
    /// Show whether the service is installed and running.
    Status,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Plist {
    label: &'static str,
    program_arguments: Vec<String>,
    run_at_load: bool,
    keep_alive: KeepAlive,
    throttle_interval: u32,
    standard_out_path: String,
    standard_error_path: String,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct KeepAlive {
    successful_exit: bool,
}

fn plist_xml(exe: &Path, log: &Path) -> anyhow::Result<Vec<u8>> {
    let p = Plist {
        label: LABEL,
        program_arguments: vec![exe.to_string_lossy().into_owned(), "serve".into()],
        run_at_load: true,
        // Restart after a crash or a non-zero exit, not after a clean stop.
        keep_alive: KeepAlive {
            successful_exit: false,
        },
        throttle_interval: 5,
        standard_out_path: log.to_string_lossy().into_owned(),
        standard_error_path: log.to_string_lossy().into_owned(),
    };
    let mut out = Vec::new();
    plist::to_writer_xml(&mut out, &p)?;
    Ok(out)
}

/// systemd treats `%`, `"` and `\` specially inside a quoted ExecStart word.
fn systemd_quote(s: &str) -> String {
    let e = s
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{e}\"")
}

fn systemd_unit(exe: &Path) -> String {
    format!(
        "[Unit]\nDescription=fleetly gateway\nAfter=network-online.target\n\n\
         [Service]\nExecStart={} serve\nRestart=on-failure\nRestartSec=2\n\n\
         [Install]\nWantedBy=default.target\n",
        systemd_quote(&exe.to_string_lossy())
    )
}

fn run(cmd: &str, args: &[&str]) -> anyhow::Result<std::process::Output> {
    Command::new(cmd)
        .args(args)
        .output()
        .with_context(|| format!("cannot run `{cmd}`"))
}

fn run_ok(cmd: &str, args: &[&str]) -> anyhow::Result<()> {
    let o = run(cmd, args)?;
    if !o.status.success() {
        bail!(
            "`{cmd} {}` failed ({}): {}",
            args.join(" "),
            o.status,
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}

enum Platform {
    Launchd {
        plist: PathBuf,
        log: PathBuf,
        domain: String,
    },
    Systemd {
        unit: PathBuf,
    },
}

fn platform() -> anyhow::Result<Platform> {
    let home = std::env::home_dir().context("cannot determine the home directory")?;
    if cfg!(target_os = "macos") {
        let uid = String::from_utf8(run("id", &["-u"])?.stdout)?
            .trim()
            .to_owned();
        Ok(Platform::Launchd {
            plist: home
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
            log: home.join("Library/Logs/fleetly/fleetly.log"),
            domain: format!("gui/{uid}"),
        })
    } else if cfg!(target_os = "linux") {
        let unit = crate::config::config_dir()
            .parent()
            .map_or_else(|| home.join(".config"), Path::to_path_buf)
            .join("systemd/user")
            .join(UNIT);
        Ok(Platform::Systemd { unit })
    } else {
        bail!("`fleetly service` supports macOS (launchd) and Linux (systemd) only")
    }
}

pub fn run_command(cmd: ServiceCommand) -> anyhow::Result<()> {
    match (platform()?, cmd) {
        (Platform::Launchd { plist, log, domain }, ServiceCommand::Install) => {
            let exe = super::setup::stable_exe()?;
            if let Some(dir) = log.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_atomic(&plist, &plist_xml(&exe, &log)?, Some(0o644))?;
            let target = format!("{domain}/{LABEL}");
            let _ = run("launchctl", &["bootout", &target]); // reload if it was loaded
            run_ok(
                "launchctl",
                &["bootstrap", &domain, &plist.to_string_lossy()],
            )?;
            println!(
                "Installed and started {LABEL}\nplist: {}\nlogs:  {}",
                plist.display(),
                log.display()
            );
        }
        (Platform::Launchd { plist, domain, .. }, ServiceCommand::Uninstall) => {
            let _ = run("launchctl", &["bootout", &format!("{domain}/{LABEL}")]);
            match std::fs::remove_file(&plist) {
                Ok(()) => println!("Removed {LABEL}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("{LABEL} was not installed")
                }
                Err(e) => return Err(e.into()),
            }
        }
        (Platform::Launchd { plist, log, domain }, ServiceCommand::Status) => {
            if !plist.exists() {
                println!("not installed");
            } else if run("launchctl", &["print", &format!("{domain}/{LABEL}")])?
                .status
                .success()
            {
                println!("installed, loaded\nlogs: {}", log.display());
            } else {
                println!("installed, not loaded (run `fleetly service install`)");
            }
        }
        (Platform::Systemd { unit }, ServiceCommand::Install) => {
            let exe = super::setup::stable_exe()?;
            write_atomic(&unit, systemd_unit(&exe).as_bytes(), Some(0o644))?;
            run_ok("systemctl", &["--user", "daemon-reload"])?;
            run_ok("systemctl", &["--user", "enable", "--now", UNIT])?;
            println!(
                "Installed and started {UNIT}\nunit: {}\nlogs: journalctl --user -u {UNIT}\n\
                 To keep it running after you log out: loginctl enable-linger",
                unit.display()
            );
        }
        (Platform::Systemd { unit }, ServiceCommand::Uninstall) => {
            let _ = run("systemctl", &["--user", "disable", "--now", UNIT]);
            match std::fs::remove_file(&unit) {
                Ok(()) => println!("Removed {UNIT}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("{UNIT} was not installed")
                }
                Err(e) => return Err(e.into()),
            }
            let _ = run("systemctl", &["--user", "daemon-reload"]);
        }
        (Platform::Systemd { unit }, ServiceCommand::Status) => {
            if !unit.exists() {
                println!("not installed");
            } else {
                let o = run("systemctl", &["--user", "is-active", UNIT])?;
                println!("installed, {}", String::from_utf8_lossy(&o.stdout).trim());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_restarts_on_failure_and_escapes_paths() {
        let xml = String::from_utf8(
            plist_xml(Path::new("/opt/a&b/fleetly"), Path::new("/tmp/l.log")).unwrap(),
        )
        .unwrap();
        assert!(xml.contains("<string>/opt/a&amp;b/fleetly</string>"));
        assert!(xml.contains("<key>SuccessfulExit</key>") && xml.contains("<false/>"));
        assert!(xml.contains("<string>serve</string>"));
    }

    #[test]
    fn service_records_the_stable_homebrew_link_not_the_cellar_path() {
        let d = tempfile::TempDir::new().unwrap();
        let real_dir = d.path().join("Cellar/fleetly/1.0/bin");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(d.path().join("bin")).unwrap();
        let real = real_dir.join("fleetly");
        std::fs::write(&real, "").unwrap();
        let link = d.path().join("bin/fleetly");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let real = real.canonicalize().unwrap();
        let exe = super::super::setup::stable_exe_from(Some(link.clone()), &real).unwrap();
        assert_eq!(exe, link);
        assert!(
            !plist_xml(&exe, Path::new("/tmp/l"))
                .is_ok_and(|x| { String::from_utf8(x).unwrap().contains("Cellar") })
        );
    }

    #[test]
    fn unit_quotes_exec_start() {
        let u = systemd_unit(Path::new("/opt/my dir/100%/fleetly"));
        assert!(u.contains("ExecStart=\"/opt/my dir/100%%/fleetly\" serve"));
        assert!(u.contains("Restart=on-failure"));
    }
}
