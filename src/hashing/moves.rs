//! Journaled file moves, safe deletes from purgatory, and startup
//! reconciliation: the only way the app moves, copies or deletes a file.
//!
//! Every move is logged before the disk is touched (`pending`), then
//! completed (`done`, with the location's new path and stat) or failed in
//! the store. A crash in between leaves a pending event, which
//! [`HashService::reconcile_pending`] settles from what is on disk at the
//! next start.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use super::digest::Digest;
use super::identity::FileStat;
use super::service::{HashService, ServiceError};
use super::store::{
    DeleteCheck, EventId, EventKind, EventRow, LocationId, LocationRow, MoveIntent, StoreError,
};
use crate::filemover::safe_fs::{self, Reconciled, TransferError};
use crate::filemover::Operation;

pub use super::store::MoveOp;

/// A move that happened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Moved {
    /// The location now at the target (the moved one, or the new copy).
    pub location: LocationId,
    /// `true`: a same-volume rename (same inode, no bytes read).
    pub renamed_in_place: bool,
}

/// Why a move or delete did not happen.
#[derive(Debug)]
pub enum MoveError {
    /// A rule said no (unproven duplicate, changed keeper, …); nothing was
    /// touched. The message is user-facing.
    Refused(String),
    /// The filesystem operation failed; see [`TransferError`] for what is
    /// left on disk.
    Transfer(TransferError),
    /// Reading the source or the database failed; nothing was touched.
    Service(ServiceError),
    /// Removing a purgatory file failed; nothing was removed.
    Io(io::Error),
}

impl std::fmt::Display for MoveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(why) => f.write_str(why),
            Self::Transfer(e) => write!(f, "{e}"),
            Self::Service(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for MoveError {}

impl From<StoreError> for MoveError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::Refused(why) => Self::Refused(why),
            other => Self::Service(ServiceError::Store(other)),
        }
    }
}

impl From<ServiceError> for MoveError {
    fn from(e: ServiceError) -> Self {
        match e {
            ServiceError::Store(e) => e.into(),
            other => Self::Service(other),
        }
    }
}

/// A fresh run id: groups the events of one user action.
pub fn new_run(label: &str) -> String {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{label}-{secs}-{}", SEQ.fetch_add(1, Ordering::Relaxed))
}

/// What [`HashService::reconcile_pending`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Events found finished on disk and marked done.
    pub completed: Vec<EventId>,
    /// Events found not to have happened (or rolled back) and marked failed.
    pub failed: Vec<EventId>,
    /// Events left pending, with why: the disk state couldn't be settled
    /// safely (both files differ, a volume is not mounted, …). Nothing was
    /// removed for them.
    pub unresolved: Vec<(EventId, String)>,
}

impl HashService {
    /// Move (or copy) `src` to `target`, journaled. `target` must not exist;
    /// its folders are created.
    ///
    /// - [`MoveOp::Purge`] requires `keeper`, and moves only a proven
    ///   duplicate: both files' full results are stored and prove the same
    ///   picture, both files still have the stored size and mtime, and they
    ///   are not one file on disk. No file content is read.
    /// - [`MoveOp::Copy`] keeps the source; the copy shares its content row.
    /// - Every other op moves the file (a rename on one volume).
    ///
    /// A copy across volumes is verified against the stored BLAKE3 digest
    /// when the database knows it (the source is then not read).
    pub fn move_file(
        &self,
        src: &Path,
        target: &Path,
        op: MoveOp,
        keeper: Option<&Path>,
        reason: &str,
        run: Option<&str>,
    ) -> Result<Moved, MoveError> {
        self.move_inner(src, target, (op, keeper), reason, run, true)
    }

    pub(crate) fn move_backup(
        &self,
        src: &Path,
        target: &Path,
        run: &str,
        verify_hash: bool,
    ) -> Result<Moved, MoveError> {
        let reason = if verify_hash {
            "missing backup filename and size"
        } else {
            "missing backup filename and size (size-only transfer)"
        };
        self.move_inner(
            src,
            target,
            (MoveOp::Transfer, None),
            reason,
            Some(run),
            verify_hash,
        )
    }

    fn move_inner(
        &self,
        src: &Path,
        target: &Path,
        (op, keeper): (MoveOp, Option<&Path>),
        reason: &str,
        run: Option<&str>,
        verify_hash: bool,
    ) -> Result<Moved, MoveError> {
        if std::fs::symlink_metadata(target).is_ok() {
            return Err(MoveError::Transfer(TransferError::TargetExists(
                target.to_path_buf(),
            )));
        }
        let (row, keeper_id) = if op == MoveOp::Purge {
            let keeper = keeper.ok_or_else(|| {
                MoveError::Refused(format!(
                    "{} can't be purged without a keeper",
                    src.display()
                ))
            })?;
            let (row, keeper) = self.proven_pair(src, keeper)?;
            (row, Some(keeper))
        } else {
            let (_, row) = self.observe(src).map_err(|e| match e {
                ServiceError::Io(e) => MoveError::Transfer(TransferError::SourceUnreadable(e)),
                other => other.into(),
            })?;
            (row, None)
        };
        let source = self
            .identity()
            .resolve(&row.file)
            .unwrap_or_else(|| src.to_path_buf());
        let expected = match row.content.filter(|_| verify_hash) {
            Some(id) => self.store().content(id)?.and_then(|c| c.bytes),
            None => None,
        };
        let to = self
            .identity()
            .name(target)
            .map_err(|e| MoveError::Refused(format!("can't name {}: {e}", target.display())))?;
        // The target is free on disk (checked above): a row still recorded
        // there is a file that vanished without us. Drop it if nothing
        // refers to it.
        if let Some(stale) = self.store().location(&to)? {
            self.store().forget(stale.id)?;
        }

        let to_volume = to.volume.clone();
        let event = self.store().begin_move_with_verification(
            &MoveIntent {
                run: run.map(str::to_string),
                op,
                location: row.id,
                from: row.file.clone(),
                to,
                keeper: keeper_id,
                reason: reason.to_string(),
            },
            verify_hash,
        )?;
        let fs_op = match op {
            MoveOp::Copy => Operation::Copy,
            _ => Operation::Move,
        };
        let result = if verify_hash {
            safe_fs::transfer(&source, target, fs_op, expected)
        } else {
            safe_fs::move_size_only(&source, target)
        };
        match result {
            Ok(done) => {
                if row.file.volume != to_volume {
                    self.note_volume(target);
                }
                let recorded = std::fs::metadata(target)
                    .map_err(|e| e.to_string())
                    .and_then(|meta| {
                        self.store()
                            .complete_move(event, &FileStat::of(&meta))
                            .map_err(|e| e.to_string())
                    });
                let location = match recorded {
                    Ok(location) => location,
                    Err(e) => {
                        // The disk is right; the journal catches up at the
                        // next start (the event stays pending).
                        tracing::warn!(
                            "moved {} to {} but could not record it: {e}",
                            source.display(),
                            target.display()
                        );
                        row.id
                    }
                };
                Ok(Moved {
                    location,
                    renamed_in_place: done.renamed_in_place,
                })
            }
            Err(e) => {
                if let Err(log) = self.store().fail_event(event, &e.to_string()) {
                    tracing::warn!("could not record failed event {event}: {log}");
                }
                Err(MoveError::Transfer(e))
            }
        }
    }

    /// The move-time re-proof of a purge, from the store and a fresh
    /// `stat` only. Returns the duplicate's row and the keeper's id.
    fn proven_pair(
        &self,
        src: &Path,
        keeper: &Path,
    ) -> Result<(LocationRow, LocationId), MoveError> {
        let refuse = |why: String| Err(MoveError::Refused(why));
        let keeper_now = match self.identity().locate(keeper) {
            Ok(located) => located,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return refuse(format!("its keeper is gone: {}", keeper.display()))
            }
            Err(e) => {
                return refuse(format!(
                    "its keeper {} can't be checked: {e}",
                    keeper.display()
                ))
            }
        };
        let src_now = self
            .identity()
            .locate(src)
            .map_err(|e| MoveError::Transfer(TransferError::SourceUnreadable(e)))?;
        if src_now.stat.dev == keeper_now.stat.dev
            && src_now.stat.file_id.is_some()
            && src_now.stat.file_id == keeper_now.stat.file_id
        {
            return refuse(format!(
                "it is the same file on disk as its keeper {}",
                keeper.display()
            ));
        }
        let not_proven = || {
            format!(
                "it was not fully read, so it is not proven identical to {}",
                keeper.display()
            )
        };
        let Some(keeper_row) = self.store().location(&keeper_now.file)? else {
            return refuse(not_proven());
        };
        let Some(src_row) = self.store().location(&src_now.file)? else {
            return refuse(not_proven());
        };
        if !keeper_now.stat.unchanged_since(&keeper_row.stat) {
            return refuse(format!(
                "its keeper {} changed on disk since it was proven identical",
                keeper.display()
            ));
        }
        if !src_now.stat.unchanged_since(&src_row.stat) {
            return refuse(format!(
                "it changed on disk since it was proven identical to {}",
                keeper.display()
            ));
        }
        let (Some(a), Some(b)) = (src_row.content, keeper_row.content) else {
            return refuse(not_proven());
        };
        if !self.store().same_picture(a, b)? {
            return refuse(format!(
                "not identical to {} (neither the bytes nor the image data match)",
                keeper.display()
            ));
        }
        Ok((src_row, keeper_row.id))
    }

    /// Delete a purgatory file for good. Allowed only when the store's
    /// checks pass ([`super::store::Store::delete_check`]: it is in
    /// purgatory, its keeper is present and holds the same picture, and it
    /// is not the last copy) and, on disk, both the keeper and the file
    /// still have their stored size and mtime. Returns the deleted path.
    pub fn delete_from_purgatory(&self, location: LocationId) -> Result<PathBuf, MoveError> {
        let keeper = match self.store().delete_check(location)? {
            DeleteCheck::Refused(why) => return Err(MoveError::Refused(why)),
            DeleteCheck::Allowed { keeper } => keeper,
        };
        let row = self
            .store()
            .location_by_id(location)?
            .ok_or_else(|| MoveError::Refused(format!("location {location} does not exist")))?;
        let Some(path) = self.identity().resolve(&row.file) else {
            return Err(MoveError::Refused(format!(
                "the volume holding {} is not mounted",
                row.file.rel_path
            )));
        };
        if !self.unchanged_on_disk(&keeper) {
            return Err(MoveError::Refused(format!(
                "the keeper of {} changed on disk or is missing; restore the file instead",
                path.display()
            )));
        }
        if !self.unchanged_on_disk(&row) {
            return Err(MoveError::Refused(format!(
                "{} changed on disk since it was proven a duplicate; restore it instead",
                path.display()
            )));
        }
        let event = self
            .store()
            .begin_delete(location, "proven duplicate, deleted from purgatory")?;
        if let Err(e) = safe_fs::delete_file(&path) {
            if let Err(log) = self.store().fail_event(event, &e.to_string()) {
                tracing::warn!("could not record failed event {event}: {log}");
            }
            return Err(MoveError::Io(e));
        }
        self.store().complete_delete(event)?;
        Ok(path)
    }

    /// Settle the events an interrupted run left `pending`, from what is on
    /// disk (see [`safe_fs::reconcile_move`]). Never removes the only copy
    /// of anything; an event it can't settle safely stays pending and is
    /// reported.
    pub fn reconcile_pending(&self) -> Result<ReconcileReport, ServiceError> {
        let mut report = ReconcileReport::default();
        for event in self.store().pending_events()? {
            match self.settle(&event) {
                Ok(Settled::Done) => report.completed.push(event.id),
                Ok(Settled::Failed) => report.failed.push(event.id),
                Ok(Settled::Unresolved(why)) => report.unresolved.push((event.id, why)),
                Err(e) => report.unresolved.push((event.id, e.to_string())),
            }
        }
        for (event, why) in &report.unresolved {
            tracing::warn!("event {event} left pending: {why}");
        }
        Ok(report)
    }

    fn settle(&self, event: &EventRow) -> Result<Settled, ServiceError> {
        let Some(from) = self.identity().resolve(&event.from) else {
            return Ok(Settled::Unresolved(format!(
                "the volume of {} is not mounted",
                event.from.rel_path
            )));
        };
        let op = match event.kind {
            EventKind::Delete => {
                return Ok(if exists(&from)? {
                    self.store()
                        .fail_event(event.id, "interrupted: the file is still there")?;
                    Settled::Failed
                } else {
                    self.store().complete_delete(event.id)?;
                    Settled::Done
                });
            }
            EventKind::Move(op) => op,
        };
        let Some(to) = event.to.as_ref().and_then(|to| self.identity().resolve(to)) else {
            return Ok(Settled::Unresolved(
                "the destination volume is not mounted".to_string(),
            ));
        };
        let (src_there, dst_there) = (exists(&from)?, exists(&to)?);
        let verdict = match (src_there, dst_there) {
            (true, false) => Reconciled::NotMoved,
            (false, false) => Reconciled::Missing,
            // A rename is atomic: only the destination means it happened.
            (false, true) if op != MoveOp::Copy => Reconciled::Moved,
            _ => {
                let Some(expected) = self.expected_digest(event, &from, src_there)? else {
                    return Ok(Settled::Unresolved(format!(
                        "{} and {} can't be compared with a known digest",
                        from.display(),
                        to.display()
                    )));
                };
                if op == MoveOp::Copy {
                    safe_fs::reconcile_copy(&from, &to, expected)?
                } else {
                    safe_fs::reconcile_move(&from, &to, expected)?
                }
            }
        };
        Ok(match verdict {
            Reconciled::Moved | Reconciled::Completed => {
                let stat = FileStat::of(&std::fs::metadata(&to)?);
                self.store().complete_move(event.id, &stat)?;
                Settled::Done
            }
            Reconciled::NotMoved | Reconciled::RolledBack => {
                self.store()
                    .fail_event(event.id, "interrupted before it finished; rolled back")?;
                Settled::Failed
            }
            Reconciled::Diverged => Settled::Unresolved(format!(
                "both {} and {} exist and differ; both kept",
                from.display(),
                to.display()
            )),
            Reconciled::Missing => Settled::Unresolved(format!(
                "neither {} nor {} exists",
                from.display(),
                to.display()
            )),
        })
    }

    /// The BLAKE3 digest the moved file had: the stored one, or — for a
    /// content row imported from the old cache, which has only seahash —
    /// the source's, if a fresh read confirms it still has the stored
    /// seahash. `None` when that can't be established.
    fn expected_digest(
        &self,
        event: &EventRow,
        from: &Path,
        src_there: bool,
    ) -> Result<Option<Digest>, ServiceError> {
        let Some(content) = event
            .content
            .map(|id| self.store().content(id))
            .transpose()?
        else {
            return Ok(None);
        };
        let Some(content) = content else {
            return Ok(None);
        };
        if let Some(digest) = content.bytes {
            return Ok(Some(digest));
        }
        if !src_there {
            return Ok(None);
        }
        let record = super::extract::full(from)?;
        Ok(
            (record.size == content.size && record.bytes_sea == content.bytes_sea)
                .then_some(record.bytes),
        )
    }
}

enum Settled {
    Done,
    Failed,
    Unresolved(String),
}

/// Whether anything is at `path`; an error if that can't be told.
fn exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}
