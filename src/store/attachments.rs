//! Attachments: bytes live in `<data_dir>/attachments/<sha256>`; the database keeps
//! only reference, hash, size and type.

use super::{Ctx, Store, ms};
use crate::domain::{AttachmentId, Error, ErrorCode, MessageId, Result, SessionId};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRef {
    pub id: AttachmentId,
    pub name: String,
    pub sha256: String,
    pub size: i64,
    pub media_type: String,
}

/// An upload waiting to be referenced by a message of the same session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
    pub reference: AttachmentRef,
    pub expires_at: i64,
}

/// What the download endpoint needs: metadata plus where the bytes are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    pub reference: AttachmentRef,
    pub path: PathBuf,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// Write the file (content-addressed, atomic rename). Idempotent for an existing hash.
fn write_file(dir: &Path, sha256: &str, data: &[u8]) -> Result<()> {
    let target = dir.join("attachments").join(sha256);
    if !target.exists() {
        let tmp = dir
            .join("attachments")
            .join(format!(".tmp-{}", uuid::Uuid::now_v7()));
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, &target)?;
        // Without this the rename itself can be lost after a power cut.
        sync_dir(&dir.join("attachments"))?;
    }
    Ok(())
}

/// `(size, message_id, uploaded_by, staged_expires_at, deleted_at)` of an attachment row.
type StagedRow = (
    i64,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<i64>,
);

/// Reference every staged attachment of `owner` from `message`, in order. Everything
/// (ownership, expiry, count and total size) is checked in the caller's transaction.
pub(crate) fn bind_staged(
    ctx: &Ctx<'_>,
    message: &MessageId,
    owner: &SessionId,
    ids: &[AttachmentId],
) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    if !ids.iter().all(|i| seen.insert(i)) {
        return Err(Error::new(
            ErrorCode::InvalidRequest,
            "an attachment is listed twice",
        ));
    }
    let mut total = 0u64;
    for (pos, id) in ids.iter().enumerate() {
        let row: Option<StagedRow> = ctx
            .tx
            .query_row(
                "SELECT size, message_id, uploaded_by, staged_expires_at, deleted_at FROM attachments WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let unavailable = || {
            Error::new(
                ErrorCode::UnavailableOrForbidden,
                "attachment not available",
            )
        };
        let Some((size, bound, uploader, expires, deleted)) = row else {
            return Err(unavailable());
        };
        if bound.is_some() || uploader.as_deref() != Some(owner.as_str()) {
            return Err(unavailable());
        }
        if deleted.is_some() || expires.is_none_or(|e| e <= ctx.now) {
            return Err(Error::new(ErrorCode::Expired, "attachment expired"));
        }
        total += size as u64;
        if total > ctx.cfg.max_total_attachment_bytes {
            return Err(too_large(&format!(
                "attachments exceed {} bytes in total",
                ctx.cfg.max_total_attachment_bytes
            )));
        }
        ctx.tx.execute(
            "UPDATE attachments SET message_id = ?, position = ?, staged_expires_at = NULL WHERE id = ?",
            params![message, pos as i64, id],
        )?;
    }
    Ok(())
}

impl Store {
    /// Stage an upload owned by the calling session; it must be referenced by a send or a
    /// reply of the same session before `expires_at` or it is deleted.
    pub fn upload_attachment(
        &self,
        token: &str,
        name: &str,
        media_type: &str,
        data: &[u8],
    ) -> Result<Staged> {
        if name.is_empty() || name.chars().count() > 255 {
            return Err(Error::new(
                ErrorCode::InvalidRequest,
                "attachment name must have 1 to 255 characters",
            ));
        }
        if data.len() as u64 > self.cfg.max_attachment_bytes {
            return Err(too_large(&format!(
                "attachment exceeds {} bytes",
                self.cfg.max_attachment_bytes
            )));
        }
        let media_type = if media_type.is_empty() {
            "application/octet-stream"
        } else {
            media_type
        };
        self.write_for(token, |ctx| {
            let caller = ctx.authenticate(token, false)?;
            let reference = AttachmentRef {
                id: AttachmentId::generate(),
                name: name.to_owned(),
                sha256: sha256_hex(data),
                size: data.len() as i64,
                media_type: media_type.to_owned(),
            };
            let expires_at = ctx.now + ms(ctx.cfg.staging_ttl);
            ctx.tx.execute(
                "INSERT INTO attachments (id, uploaded_by, name, sha256, size, media_type, staged_expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![reference.id, caller.session.id, reference.name, reference.sha256, reference.size, reference.media_type, expires_at],
            )?;
            // Registered for cleanup first: a rollback must not leave an unreferenced file.
            ctx.gc.push(reference.sha256.clone());
            write_file(&ctx.cfg.data_dir, &reference.sha256, data)?;
            ctx.audit("upload_attachment", Some(&caller.session.id), None, None, "staged")?;
            Ok(Staged { reference, expires_at })
        })
    }

    /// Metadata and file location for the recipient session of a message that references it.
    pub fn download_attachment(&self, token: &str, id: &AttachmentId) -> Result<Download> {
        self.write_for(token, |ctx| {
            let caller = ctx.authenticate(token, false)?;
            let row = ctx
                .tx
                .query_row(
                    "SELECT a.name, a.sha256, a.size, a.media_type, a.deleted_at, m.to_session
                     FROM attachments a JOIN messages m ON m.id = a.message_id WHERE a.id = ?",
                    [id],
                    |r| {
                        Ok((
                            AttachmentRef {
                                id: id.clone(),
                                name: r.get(0)?,
                                sha256: r.get(1)?,
                                size: r.get(2)?,
                                media_type: r.get(3)?,
                            },
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, SessionId>(5)?,
                        ))
                    },
                )
                .optional()?;
            let Some((reference, deleted, to)) = row else {
                return Err(Error::new(
                    ErrorCode::UnavailableOrForbidden,
                    "attachment not available",
                ));
            };
            if to != caller.session.id {
                return Err(Error::new(
                    ErrorCode::UnavailableOrForbidden,
                    "attachment not available",
                ));
            }
            if deleted.is_some() {
                return Err(Error::new(ErrorCode::Expired, "attachment expired"));
            }
            let path = ctx.cfg.data_dir.join("attachments").join(&reference.sha256);
            Ok(Download { reference, path })
        })
    }
}

fn too_large(what: &str) -> Error {
    Error::new(ErrorCode::PayloadTooLarge, what)
}

fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Remove `.tmp-*` files a crashed process left behind. Only files last modified before
/// `started` (the opening process's start) go: anything newer is not a leftover.
pub(crate) fn remove_stale_temp_files(dir: &Path, started: SystemTime) -> Result<()> {
    let attachments = dir.join("attachments");
    for entry in std::fs::read_dir(&attachments)? {
        let entry = entry?;
        let stale = entry.file_name().to_string_lossy().starts_with(".tmp-")
            && entry.metadata()?.modified()? < started;
        if stale {
            std::fs::remove_file(entry.path())?;
        }
    }
    sync_dir(&attachments)
}

pub(crate) fn of_message(
    conn: &rusqlite::Connection,
    id: &MessageId,
) -> Result<Vec<AttachmentRef>> {
    let mut st = conn.prepare(
        "SELECT id, name, sha256, size, media_type FROM attachments
         WHERE message_id = ? AND deleted_at IS NULL ORDER BY position",
    )?;
    let rows = st.query_map([id], |r| {
        Ok(AttachmentRef {
            id: r.get(0)?,
            name: r.get(1)?,
            sha256: r.get(2)?,
            size: r.get(3)?,
            media_type: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Delete files no live row references any more (after commit or rollback).
/// Only "no row references it" (`QueryReturnedNoRows`) lets a file go; any other SQLite
/// error stops and propagates, because deleting on doubt could destroy referenced bytes.
pub(crate) fn collect_garbage(conn: &Connection, dir: &Path, hashes: &[String]) -> Result<()> {
    for h in hashes {
        let referenced = conn
            .query_row(
                "SELECT 1 FROM attachments WHERE sha256 = ? AND deleted_at IS NULL LIMIT 1",
                [h],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !referenced {
            // A file that is already gone is fine; a leftover one is only wasted space.
            match std::fs::remove_file(dir.join("attachments").join(h)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
    }
    Ok(())
}
