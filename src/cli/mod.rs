//! Operator commands: `setup`, `service`, `status`, `token`.

pub mod service;
pub mod setup;
pub mod status;
pub mod token;

use std::io::Write;
use std::path::Path;

/// Reads a UTF-8 file; `None` only when it does not exist (any other error is real).
pub(crate) fn read_opt(path: &Path) -> anyhow::Result<Option<String>> {
    use anyhow::Context;
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// `write_atomic`, but only if the file still holds what the caller read (`seen`, `None` = it did not exist).
/// A harness that wrote the file meanwhile wins: setup stops instead of losing that write.
pub(crate) fn write_checked(
    path: &Path,
    data: &[u8],
    mode: Option<u32>,
    seen: Option<&str>,
) -> anyhow::Result<()> {
    if read_opt(path)?.as_deref() != seen {
        anyhow::bail!(
            "{} changed while setup was running; nothing was written, run setup again",
            path.display()
        );
    }
    write_atomic(path, data, mode)
}

/// Writes `data` next to `path` and renames it into place, so a crash never leaves a torn file.
/// A symlinked `path` (dotfiles repositories) is written through: the link stays a link.
/// `mode` is applied to the new file (unix); an existing file keeps its permissions only if `mode` is `None`.
pub(crate) fn write_atomic(path: &Path, data: &[u8], mode: Option<u32>) -> anyhow::Result<()> {
    use anyhow::Context;
    let linked = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let real;
    let path = if linked {
        real = std::fs::canonicalize(path)
            .with_context(|| format!("{} is a symlink that does not resolve", path.display()))?;
        real.as_path()
    } else {
        path
    };
    let dir = path.parent().context("path has no parent directory")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.fleetly-tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file")
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mode = mode.or_else(|| {
            std::fs::metadata(path)
                .ok()
                .map(|m| m.permissions().mode() & 0o777)
        });
        opts.mode(mode.unwrap_or(0o644));
    }
    let mut f = opts
        .open(&tmp)
        .with_context(|| format!("cannot write {}", tmp.display()))?;
    f.write_all(data)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path).with_context(|| format!("cannot replace {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_writes_through_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("dotfiles/config.toml");
        std::fs::create_dir(tmp.path().join("dotfiles")).unwrap();
        std::fs::write(&real, "old").unwrap();
        let link = tmp.path().join("config.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        write_atomic(&link, b"new", None).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
    }

    #[test]
    fn write_checked_refuses_a_file_changed_since_it_was_read() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("c");
        write_checked(&f, b"1", None, None).unwrap();
        std::fs::write(&f, "harness wrote this").unwrap();
        let e = write_checked(&f, b"2", None, Some("1"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("changed while setup was running"), "{e}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "harness wrote this");
        let e = write_checked(&f, b"2", None, None).unwrap_err().to_string();
        assert!(e.contains("changed"), "{e}");
        write_checked(&f, b"2", None, Some("harness wrote this")).unwrap();
    }
}
