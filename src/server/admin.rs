//! Operator API on a Unix socket in the data directory (`admin.sock`, mode 0600): token
//! management and `status` for `fleetly token` and `fleetly status` while the server runs.
//! Never reachable over TCP; reachability is the file permission of the socket.

use super::AppState;
use super::api::ApiError;
use crate::domain::{Error, ErrorCode, Result};
use crate::store::{InstallationInfo, StatusReport};
use axum::extract::{Path, State};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::path::{Path as FsPath, PathBuf};
use tokio::net::UnixListener;

/// Longest socket path that fits `sun_path` on every platform we run on (macOS: 104 bytes
/// with the terminating NUL).
const MAX_SOCKET_PATH: usize = 100;

/// Where the running server listens for operator commands: `admin.sock` in the data
/// directory, or, when that path is too long for a Unix socket, a short one in an
/// owner-only directory derived from the data directory (`/tmp/fleetly-<uid>/<hash>.sock`).
pub fn admin_socket_path(data_dir: &FsPath) -> PathBuf {
    let direct = data_dir.join("admin.sock");
    if direct.as_os_str().len() <= MAX_SOCKET_PATH {
        return direct;
    }
    let id = crate::store::hash_token(&data_dir.to_string_lossy());
    short_dir().join(format!("{}.sock", &id[..16]))
}

fn short_dir() -> PathBuf {
    PathBuf::from(format!(
        "/tmp/fleetly-{}",
        rustix::process::geteuid().as_raw()
    ))
}

/// The directory of a short socket must be ours and closed to others, or anyone could
/// swap the socket under a path the CLI trusts.
fn prepare_short_dir(dir: &FsPath) -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    check_short_dir(dir)
}

/// Pure predicate of the short-dir rule: a real directory, ours, closed to group and others.
fn owner_only_dir(is_dir: bool, uid: u32, mode: u32, euid: u32) -> bool {
    is_dir && uid == euid && mode & 0o077 == 0
}

/// Verifies (never creates) the short socket directory; the CLI runs it before trusting a
/// socket found there.
pub(crate) fn check_short_dir(dir: &FsPath) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(dir)?;
    if !owner_only_dir(
        m.is_dir(),
        m.uid(),
        m.mode(),
        rustix::process::geteuid().as_raw(),
    ) {
        return Err(Error::new(
            ErrorCode::StorageUnavailable,
            format!("{} is not an owner-only directory of ours", dir.display()),
        ));
    }
    Ok(())
}

/// Client side of the admin socket trust: the short directory (if used) is ours and the
/// process that answers runs as our user. `Ok(false)`: nobody listens (stale socket).
pub(crate) async fn verify_admin_socket(path: &FsPath) -> Result<bool> {
    if let Some(dir) = path.parent().filter(|d| *d == short_dir()) {
        check_short_dir(dir)?;
    }
    let stream = match tokio::net::UnixStream::connect(path).await {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
            ) =>
        {
            return Ok(false);
        }
        Err(e) => return Err(e.into()),
    };
    if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(Error::new(
            ErrorCode::StorageUnavailable,
            format!(
                "the admin socket {} is served by another user; refusing to talk to it",
                path.display()
            ),
        ));
    }
    Ok(true)
}

/// Bind the socket, replacing a stale one (the data directory lock proves nobody serves it),
/// and restrict it to the owner. Fails when the mode cannot be set; the caller then serves
/// without the admin socket.
pub(super) fn bind(data_dir: &FsPath) -> Result<OwnerOnly> {
    use std::os::unix::fs::PermissionsExt;
    let path = admin_socket_path(data_dir);
    if let Some(dir) = path.parent().filter(|d| *d == short_dir()) {
        prepare_short_dir(dir)?;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(&path)?;
    if let Err(e) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(&path);
        return Err(Error::new(
            ErrorCode::StorageUnavailable,
            format!("cannot restrict {} to its owner: {e}", path.display()),
        ));
    }
    Ok(OwnerOnly(listener))
}

/// A Unix listener that drops every connection whose peer is not the server's own user,
/// whatever the file mode says.
pub(super) struct OwnerOnly(UnixListener);

impl axum::serve::Listener for OwnerOnly {
    type Io = tokio::net::UnixStream;
    type Addr = tokio::net::unix::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((io, addr)) => match io.peer_cred() {
                    Ok(c) if c.uid() == rustix::process::geteuid().as_raw() => return (io, addr),
                    Ok(c) => tracing::warn!(
                        uid = c.uid(),
                        "admin socket: connection from another user refused"
                    ),
                    // The peer hung up before its credentials could be read (a liveness probe).
                    Err(e) => {
                        tracing::debug!(error = %e, "admin socket: peer credentials unavailable")
                    }
                },
                Err(e) => {
                    tracing::warn!(error = %e, "admin socket accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

#[derive(Serialize, Deserialize)]
pub struct CreateToken {
    pub name: String,
}

#[derive(Serialize, Deserialize)]
pub struct CreatedToken {
    pub token: String,
}

pub(super) fn router(state: AppState) -> Router {
    Router::new()
        .route("/tokens", post(create).get(list))
        .route("/tokens/{name}", delete(revoke))
        .route("/status", get(status))
        .with_state(state)
}

type Res<T> = std::result::Result<T, ApiError>;

async fn create(State(s): State<AppState>, Json(b): Json<CreateToken>) -> Res<Json<CreatedToken>> {
    let token = s.call(move |st| st.create_installation(&b.name)).await?;
    Ok(Json(CreatedToken { token }))
}

async fn list(State(s): State<AppState>) -> Res<Json<Vec<InstallationInfo>>> {
    Ok(Json(s.call(|st| st.list_installations()).await?))
}

async fn revoke(State(s): State<AppState>, Path(name): Path<String>) -> Res<()> {
    s.call(move |st| st.revoke_installation(&name)).await?;
    // Waiting claims re-check their token and end with an error instead of polling on.
    s.wake.wake_all();
    Ok(())
}

async fn status(State(s): State<AppState>) -> Res<Json<StatusReport>> {
    Ok(Json(s.call(|st| st.status()).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_dir_rule_rejects_foreign_loose_and_non_dirs() {
        assert!(owner_only_dir(true, 501, 0o40700, 501));
        assert!(!owner_only_dir(true, 0, 0o40700, 501), "other owner");
        assert!(!owner_only_dir(true, 501, 0o40750, 501), "group access");
        assert!(!owner_only_dir(true, 501, 0o40707, 501), "world access");
        assert!(
            !owner_only_dir(false, 501, 0o120700, 501),
            "symlink or file"
        );
    }

    #[test]
    fn check_short_dir_reads_the_real_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::TempDir::new().unwrap();
        let p = d.path().join("s");
        std::fs::create_dir(&p).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_short_dir(&p).is_err());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
        check_short_dir(&p).unwrap();
    }

    #[tokio::test]
    async fn verify_accepts_our_own_listener_and_treats_a_stale_socket_as_absent() {
        let d = tempfile::TempDir::new().unwrap();
        let p = d.path().join("a.sock");
        let l = UnixListener::bind(&p).unwrap();
        assert!(verify_admin_socket(&p).await.unwrap());
        drop(l);
        assert!(!verify_admin_socket(&p).await.unwrap());
    }
}
