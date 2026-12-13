//! Placing files through the hashing service's journaled moves
//! ([`HashService::move_file`]): every move or copy a workflow makes is an
//! event in the database, grouped by one run id per user action.

use std::path::{Path, PathBuf};

use super::naming::{file_name, NameRegistry};
use super::safe_fs::TransferError;
use super::{FileMoverError, Operation};
use crate::hashing::moves::{new_run, MoveError, MoveOp};
use crate::hashing::HashService;

/// A file that landed: where it now lives and whether its name had to
/// change to avoid a collision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Placed {
    pub target: PathBuf,
    pub renamed: bool,
    /// A same-volume rename (same inode, no bytes copied).
    pub renamed_in_place: bool,
}

/// A file that was not placed, reported against the path the user should
/// look at: the destination when both copies exist, otherwise the source.
#[derive(Debug)]
pub(super) struct Failed {
    pub path: PathBuf,
    pub error: MoveError,
}

impl Failed {
    fn new(src: &Path, target: &Path, error: MoveError) -> Self {
        let path = match error {
            MoveError::Transfer(TransferError::RemoveSource(_)) => target,
            _ => src,
        };
        Self {
            path: path.to_path_buf(),
            error,
        }
    }

    /// `(path, message)` as the public outcome structs record failures.
    pub fn into_row(self) -> (PathBuf, String) {
        (self.path, self.error.to_string())
    }
}

/// The op a workflow's move becomes: a copy whenever the user asked to
/// copy, `moved` otherwise.
pub(super) fn op_for(op: Operation, moved: MoveOp) -> MoveOp {
    match op {
        Operation::Copy => MoveOp::Copy,
        Operation::Move => moved,
    }
}

/// One user action's moves, all logged under one run id.
pub(super) struct Journal<'a> {
    pub hashing: &'a HashService,
    run: String,
}

impl<'a> Journal<'a> {
    pub fn new(hashing: &'a HashService, label: &str) -> Self {
        Self {
            hashing,
            run: new_run(label),
        }
    }

    /// Place `src` into `dir` under a name reserved from `names` (its own
    /// name unless that collides).
    ///
    /// An unreadable source is refused even when a rename would not need
    /// to read it: the batch workflows report such files rather than move
    /// what they could never verify.
    pub fn place_into(
        &self,
        src: &Path,
        dir: &Path,
        names: &mut NameRegistry,
        op: MoveOp,
        keeper: Option<&Path>,
        reason: &str,
    ) -> Result<Placed, Failed> {
        let original = file_name(src);
        let unique = names.claim(dir, &original);
        let target = dir.join(&unique);
        if let Err(e) = std::fs::File::open(src) {
            let error = MoveError::Transfer(TransferError::SourceUnreadable(e));
            return Err(Failed::new(src, &target, error));
        }
        match self
            .hashing
            .move_file(src, &target, op, keeper, reason, Some(&self.run))
        {
            Ok(moved) => Ok(Placed {
                target,
                renamed: unique != original,
                renamed_in_place: moved.renamed_in_place,
            }),
            Err(error) => Err(Failed::new(src, &target, error)),
        }
    }

    /// Place `src` at exactly `dst`, which must not exist.
    pub fn place(
        &self,
        src: &Path,
        dst: &Path,
        op: MoveOp,
        keeper: Option<&Path>,
        reason: &str,
    ) -> Result<(), FileMoverError> {
        self.hashing
            .move_file(src, dst, op, keeper, reason, Some(&self.run))
            .map(drop)
            .map_err(|e| match e {
                // Moves have always reported folder creation as plain I/O.
                MoveError::Transfer(TransferError::CreateDir(e)) if op != MoveOp::Copy => {
                    FileMoverError::Io(e)
                }
                other => other.into(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashing::store::{EventKind, EventStatus};

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn read(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[test]
    fn place_into_renames_on_collision_and_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        write(&out.join("IMG_1.jpg"), b"existing");
        write(&dir.path().join("a/IMG_1.jpg"), b"first");
        write(&dir.path().join("b/img_1.JPG"), b"second");
        write(&dir.path().join("c/fresh.jpg"), b"third");
        let hashing = HashService::in_memory().unwrap();
        let journal = Journal::new(&hashing, "test");

        let mut names = NameRegistry::new();
        let mut place = |rel: &str, op| {
            journal
                .place_into(&dir.path().join(rel), &out, &mut names, op, None, "test")
                .unwrap()
        };
        let first = place("a/IMG_1.jpg", MoveOp::Transfer);
        let second = place("b/img_1.JPG", MoveOp::Transfer);
        let third = place("c/fresh.jpg", MoveOp::Copy);

        assert_eq!(first.target, out.join("IMG_1 (1).jpg"));
        assert!(first.renamed);
        assert!(first.renamed_in_place, "same-volume move is a rename");
        assert_eq!(second.target, out.join("img_1 (2).JPG"));
        assert!(!third.renamed);
        assert!(!third.renamed_in_place, "a copy is never a rename");
        assert_eq!(read(&out.join("IMG_1.jpg")), b"existing");
        assert_eq!(read(&first.target), b"first");
        assert_eq!(read(&second.target), b"second");
        assert!(
            dir.path().join("c/fresh.jpg").exists(),
            "copy keeps the source"
        );

        // Each placement is one done event of the run.
        let (_, row) = hashing.observe(&first.target).unwrap();
        let events = hashing.store().events_for(row.id).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::Move(MoveOp::Transfer));
        assert_eq!(events[0].status, EventStatus::Done);
        assert_eq!(events[0].run.as_deref(), Some(journal.run.as_str()));
    }

    #[test]
    fn failures_are_reported_against_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.jpg");
        let hashing = HashService::in_memory().unwrap();
        let journal = Journal::new(&hashing, "test");
        let mut names = NameRegistry::new();

        let failed = journal
            .place_into(
                &missing,
                dir.path(),
                &mut names,
                MoveOp::Transfer,
                None,
                "test",
            )
            .unwrap_err();
        let (path, message) = failed.into_row();
        assert_eq!(path, missing);
        assert!(message.starts_with("source not readable"), "{message}");
    }

    #[test]
    fn removal_failures_point_at_the_surviving_destination() {
        let src = Path::new("/src.jpg");
        let dst = Path::new("/dst.jpg");
        let removal = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");

        let failed = Failed::new(
            src,
            dst,
            MoveError::Transfer(TransferError::RemoveSource(removal)),
        );
        assert_eq!(failed.path, dst);
        assert!(failed.error.to_string().contains("both copies exist"));

        let failed = Failed::new(src, dst, MoveError::Transfer(TransferError::VerifyMismatch));
        assert_eq!(failed.path, src);

        let rename = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let failed = Failed::new(src, dst, MoveError::Transfer(TransferError::Rename(rename)));
        assert_eq!(failed.path, src, "a failed rename moved nothing");
        assert!(failed.error.to_string().starts_with("rename failed"));

        let failed = Failed::new(src, dst, MoveError::Refused("no".into()));
        assert_eq!(failed.path, src);
    }

    #[test]
    fn place_renames_within_a_volume_and_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("sub/a.jpg");
        write(&src, b"a");
        let hashing = HashService::in_memory().unwrap();
        let journal = Journal::new(&hashing, "test");

        journal
            .place(&src, &dst, MoveOp::Transfer, None, "test")
            .unwrap();
        assert!(!src.exists());
        assert_eq!(read(&dst), b"a");

        write(&src, b"other");
        assert!(journal
            .place(&src, &dst, MoveOp::Transfer, None, "test")
            .is_err());
        assert!(journal
            .place(&src, &dst, MoveOp::Copy, None, "test")
            .is_err());
        let err = journal
            .place(&src, &src, MoveOp::Transfer, None, "test")
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(read(&dst), b"a");
        assert_eq!(read(&src), b"other");
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_source_is_refused_even_where_a_rename_would_do() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.jpg");
        write(&src, b"pixels");
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::File::open(&src).is_ok() {
            return; // running as root: permissions aren't enforced
        }
        let hashing = HashService::in_memory().unwrap();
        let journal = Journal::new(&hashing, "test");
        let mut names = NameRegistry::new();

        let failed = journal
            .place_into(
                &src,
                &dir.path().join("out"),
                &mut names,
                MoveOp::Transfer,
                None,
                "test",
            )
            .unwrap_err();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            failed.error,
            MoveError::Transfer(TransferError::SourceUnreadable(_))
        ));
        assert_eq!(failed.path, src);
        assert!(src.exists());
    }
}
