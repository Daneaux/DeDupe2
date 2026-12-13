//! The only code in the crate that copies, renames or removes media files.
//!
//! Guarantees, for every function here:
//! - a destination that already exists is never written to or removed. There
//!   is no "check, then act" window: renames use the kernel's no-replace
//!   flag and copies create their destination with create-new semantics, so
//!   a destination that appears mid-operation is refused, not replaced
//!   (except on the last-resort fallback described at [`rename_no_replace`]);
//! - a move on one volume is a single no-replace rename: no bytes move, the
//!   file keeps its inode, and there is nothing to verify;
//! - a copy (and a move across volumes) writes a new destination and confirms
//!   it is identical to the source (same length and same BLAKE3 digest)
//!   before the source is removed;
//! - any failure before that point leaves the source untouched and removes
//!   only the partial copy this call created.

use std::fmt;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::naming::{file_name, NameRegistry};
use super::{FileMoverError, Operation};
use crate::hashing::digest::{file_digest, Digest};

/// Why a verified transfer did not complete. For every variant except
/// [`TransferError::RemoveSource`] the source is intact and no destination
/// file was left behind.
#[derive(Debug)]
pub enum TransferError {
    SourceUnreadable(io::Error),
    SourceHash(String),
    CreateDir(io::Error),
    TargetExists(PathBuf),
    Copy(io::Error),
    VerifyMismatch,
    /// The copy is verified but the source could not be removed: both
    /// copies now exist.
    RemoveSource(io::Error),
    /// A same-volume rename failed for a reason other than an existing
    /// destination (which is [`TransferError::TargetExists`]). Nothing moved.
    Rename(io::Error),
}

impl fmt::Display for TransferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceUnreadable(e) => write!(f, "source not readable: {e}"),
            Self::SourceHash(e) => write!(f, "source hash failed: {e}"),
            Self::CreateDir(e) => write!(f, "cannot create destination folder: {e}"),
            Self::TargetExists(p) => write!(f, "destination already exists: {}", p.display()),
            Self::Copy(e) => write!(f, "copy failed: {e}"),
            Self::VerifyMismatch => write!(f, "verification failed: destination bytes differ"),
            Self::RemoveSource(e) => write!(
                f,
                "copied and verified, but source removal failed (both copies exist): {e}"
            ),
            Self::Rename(e) => write!(f, "rename failed: {e}"),
        }
    }
}

impl std::error::Error for TransferError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::SourceUnreadable(e)
            | Self::CreateDir(e)
            | Self::Copy(e)
            | Self::RemoveSource(e)
            | Self::Rename(e) => Some(e),
            _ => None,
        }
    }
}

/// A transfer that landed: where the file now lives and whether its name had
/// to change to avoid a collision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Placed {
    pub target: PathBuf,
    pub renamed: bool,
    /// The move was a same-volume rename (same inode, no bytes copied)
    /// rather than a verified copy.
    #[allow(dead_code)] // for callers that log how a file moved (WP1 events)
    pub renamed_in_place: bool,
}

/// A transfer that failed, reported against the path the user should look
/// at: the destination when both copies exist, otherwise the source.
#[derive(Debug)]
pub(super) struct Failed {
    pub path: PathBuf,
    pub error: TransferError,
}

impl Failed {
    fn new(src: &Path, target: &Path, error: TransferError) -> Self {
        let path = match error {
            TransferError::RemoveSource(_) => target,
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

/// How a successful [`transfer`] put the file in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Transferred {
    /// `true`: a same-volume rename (the file keeps its inode; no bytes
    /// were copied or verified). `false`: a new, verified copy.
    pub renamed_in_place: bool,
}

/// Which mechanisms a transfer may use. Production code always uses
/// [`Strategy::AUTO`]; tests switch mechanisms off to exercise the
/// cross-volume path on a single disk.
#[derive(Debug, Clone, Copy)]
struct Strategy {
    /// A move may be a rename when source and destination share a volume.
    rename: bool,
    /// A copy may be a copy-on-write clone where the filesystem supports it.
    clone: bool,
}

impl Strategy {
    const AUTO: Self = Self {
        rename: true,
        clone: true,
    };
}

/// Move or copy `src` to `target`, which must not exist (missing parent
/// folders are created):
/// - a move on one volume is a no-replace rename;
/// - a copy, or a move across volumes, writes a new file, verifies it, and
///   (move) only then removes the source.
///
/// `expected` is the source's whole-file digest when the caller already
/// knows it (from the database): the source is then not hashed, and the copy
/// is verified against `expected`. Without it the source is hashed once.
pub(super) fn transfer(
    src: &Path,
    target: &Path,
    op: Operation,
    expected: Option<Digest>,
) -> Result<Transferred, TransferError> {
    transfer_with(src, target, op, expected, Strategy::AUTO)
}

fn transfer_with(
    src: &Path,
    target: &Path,
    op: Operation,
    expected: Option<Digest>,
    strategy: Strategy,
) -> Result<Transferred, TransferError> {
    let src_meta = fs::metadata(src).map_err(TransferError::SourceUnreadable)?;

    if strategy.rename && op == Operation::Move && same_volume(&src_meta, target) {
        create_parent(target)?;
        match rename_no_replace(src, target) {
            Ok(()) => {
                return Ok(Transferred {
                    renamed_in_place: true,
                })
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(TransferError::TargetExists(target.to_path_buf()))
            }
            // Same device number but still not renamable (e.g. a bind
            // mount): fall through to the copy path.
            Err(e) if is_cross_device(&e) => {}
            Err(e) => return Err(TransferError::Rename(e)),
        }
    }

    let expected = match expected {
        Some(digest) => digest,
        None => file_digest(src).map_err(|e| TransferError::SourceHash(e.to_string()))?,
    };
    create_parent(target)?;
    copy_new(src, target, &src_meta, strategy.clone)?;
    // From here on `target` is the file this call created.
    let discard = |error: TransferError| {
        let _ = fs::remove_file(target);
        Err(error)
    };
    if op == Operation::Move {
        // The source is about to go: make sure the copy is on disk first.
        if let Err(e) = File::open(target).and_then(|f| f.sync_all()) {
            return discard(TransferError::Copy(e));
        }
    }
    if !is_identical(target, src_meta.len(), expected) {
        return discard(TransferError::VerifyMismatch);
    }
    if op == Operation::Move {
        fs::remove_file(src).map_err(TransferError::RemoveSource)?;
    }
    Ok(Transferred {
        renamed_in_place: false,
    })
}

/// Transfer `src` into `dir` under a name reserved from `names` (its own
/// name unless that collides).
///
/// Unlike [`transfer`], an unreadable source is refused even when a rename
/// would not need to read it: these batch workflows report such files
/// rather than moving what they could never verify.
pub(super) fn transfer_into(
    src: &Path,
    dir: &Path,
    names: &mut NameRegistry,
    op: Operation,
) -> Result<Placed, Failed> {
    let original = file_name(src);
    let unique = names.claim(dir, &original);
    let target = dir.join(&unique);
    if let Err(e) = File::open(src) {
        return Err(Failed::new(
            src,
            &target,
            TransferError::SourceUnreadable(e),
        ));
    }
    match transfer(src, &target, op, None) {
        Ok(done) => Ok(Placed {
            target,
            renamed: unique != original,
            renamed_in_place: done.renamed_in_place,
        }),
        Err(error) => Err(Failed::new(src, &target, error)),
    }
}

/// Move or copy `src` to the exact path `dst`, which must not exist: see
/// [`transfer`].
pub(super) fn relocate_file(src: &Path, dst: &Path, op: Operation) -> Result<(), FileMoverError> {
    match transfer(src, dst, op, None) {
        Ok(_) => Ok(()),
        // Moves have always reported folder creation as a plain I/O error.
        Err(TransferError::CreateDir(e)) if op == Operation::Move => Err(e.into()),
        Err(e) => Err(e.into()),
    }
}

/// Rename `src` to `dst` atomically, failing with
/// [`io::ErrorKind::AlreadyExists`] (and touching neither file) if `dst`
/// exists. Both paths must be on one volume.
///
/// - macOS: `renamex_np(RENAME_EXCL)`. Linux: `renameat2(RENAME_NOREPLACE)`
///   (as a raw syscall, so it works on musl too).
/// - If the filesystem rejects the no-replace flag (some network and FUSE
///   filesystems), fall back to hard-linking `dst` and then unlinking `src`;
///   the link is just as atomic about an existing `dst`.
/// - If hard links are unsupported too (e.g. SMB mounts, FAT), fall back to
///   checking that `dst` is absent and then renaming. That last fallback has
///   a window in which a `dst` created by another process would be replaced;
///   it is used only where the filesystem offers nothing better. Other
///   platforms always use it.
///
/// On a case- or normalization-insensitive filesystem, renaming a file to
/// another spelling of its own name (`a.jpg` -> `A.jpg`) is allowed: both
/// paths name the same directory entry, so nothing can be replaced.
pub(crate) fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    // A rename onto another name for the same file (the same path, or a
    // hard link) "succeeds" as a no-op on some platforms, even with the
    // no-replace flag; it moves nothing, so refuse it explicitly.
    if same_file_at(src, dst) && !is_respelling(src, dst) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination is the source file itself",
        ));
    }
    match rename_exclusive(src, dst) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && is_respelling(src, dst) => {
            fs::rename(src, dst)
        }
        other => other,
    }
}

fn rename_exclusive(src: &Path, dst: &Path) -> io::Result<()> {
    match sys::rename_excl(src, dst) {
        Err(e) if flag_unsupported(&e) => {}
        other => return other,
    }
    match link_then_unlink(src, dst) {
        Err(e) if link_unsupported(&e) => {}
        other => return other,
    }
    check_then_rename(src, dst)
}

/// No-replace rename via a hard link: `link` refuses an existing `dst`
/// atomically.
fn link_then_unlink(src: &Path, dst: &Path) -> io::Result<()> {
    fs::hard_link(src, dst)?;
    if let Err(e) = fs::remove_file(src) {
        // `dst` is a second name for the file, made a moment ago: dropping
        // it loses nothing and leaves things as they were.
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

/// Last resort: racy between the check and the rename (see
/// [`rename_no_replace`]).
fn check_then_rename(src: &Path, dst: &Path) -> io::Result<()> {
    if exists(dst) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    fs::rename(src, dst)
}

/// What [`reconcile_move`] found and did.
#[allow(dead_code)] // used by the WP1 move journal
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reconciled {
    /// Only the source exists: the move never happened.
    NotMoved,
    /// Only the destination exists: the move finished.
    Moved,
    /// Both existed, the destination was a verified complete copy of an
    /// unchanged source: the source was removed.
    Completed,
    /// Both existed and the destination was an incomplete copy (a prefix of
    /// the source): the destination was removed.
    RolledBack,
    /// Both exist and neither can be proven redundant (the destination is
    /// not a copy of the source, or the source changed since the move was
    /// journaled). Both are kept; the user must decide.
    Diverged,
    /// Neither exists. Reported, never "fixed".
    Missing,
}

/// Settle an interrupted, journaled move of `src` to `dst`, where
/// `expected` is the source's digest when the move began. Decides from what
/// is on disk; removes a file only when another file provably holds its
/// content, and never removes the only copy. I/O errors (e.g. a file that
/// cannot be read) are returned with nothing removed.
#[allow(dead_code)] // used by the WP1 move journal
pub(crate) fn reconcile_move(src: &Path, dst: &Path, expected: Digest) -> io::Result<Reconciled> {
    let (src_meta, dst_meta) = match (probe(src)?, probe(dst)?) {
        (Some(s), Some(d)) => (s, d),
        (Some(_), None) => return Ok(Reconciled::NotMoved),
        (None, Some(_)) => return Ok(Reconciled::Moved),
        (None, None) => return Ok(Reconciled::Missing),
    };

    if same_file(&src_meta, &dst_meta) {
        if same_entry(src, dst) {
            // One directory entry under two spellings (case-insensitive
            // volume): the stored spelling says whether the rename landed.
            return Ok(if listed_exactly(dst) {
                Reconciled::Moved
            } else {
                Reconciled::NotMoved
            });
        }
        // Two names for one file (an interrupted link-then-unlink): the
        // content lives on under `dst`.
        fs::remove_file(src)?;
        return Ok(Reconciled::Completed);
    }

    if file_digest(dst)? == expected {
        if file_digest(src)? != expected {
            return Ok(Reconciled::Diverged);
        }
        fs::remove_file(src)?;
        return Ok(Reconciled::Completed);
    }
    if is_prefix_of(dst, src)? {
        fs::remove_file(dst)?;
        return Ok(Reconciled::RolledBack);
    }
    Ok(Reconciled::Diverged)
}

/// Remove every empty directory below `dir`, bottom-up. `dir` itself is
/// kept.
pub(super) fn prune_empty_children(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            prune_empty_children(&path);
            let _ = std::fs::remove_dir(&path);
        }
    }
}

/// Remove `dir` and its descendants if they hold no files.
pub(super) fn remove_if_empty(dir: &Path) {
    prune_empty_children(dir);
    let _ = std::fs::remove_dir(dir);
}

/// Whether anything (file, directory or dangling symlink) sits at `path`.
fn exists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// `Some(metadata)` if `path` exists, `None` if it does not, an error if
/// that cannot be told.
#[allow(dead_code)] // used by reconcile_move
fn probe(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn is_identical(path: &Path, expected_len: u64, expected: Digest) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.len() == expected_len)
        && file_digest(path).is_ok_and(|d| d == expected)
}

/// Whether every byte of `part` equals the start of `whole`.
#[allow(dead_code)] // used by reconcile_move
fn is_prefix_of(part: &Path, whole: &Path) -> io::Result<bool> {
    if fs::metadata(part)?.len() > fs::metadata(whole)?.len() {
        return Ok(false);
    }
    let mut part = File::open(part)?;
    let mut whole = File::open(whole)?;
    let mut a = vec![0u8; 256 * 1024];
    let mut b = vec![0u8; 256 * 1024];
    loop {
        let n = read_full(&mut part, &mut a)?;
        if n == 0 {
            return Ok(true);
        }
        if read_full(&mut whole, &mut b[..n])? != n || a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

#[allow(dead_code)] // used by reconcile_move
fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn create_parent(target: &Path) -> Result<(), TransferError> {
    match target.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            fs::create_dir_all(parent).map_err(TransferError::CreateDir)
        }
        _ => Ok(()),
    }
}

/// The folder `path` would live in, `.` for a bare file name.
fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Create `target` (which must not exist) as a copy of `src`'s bytes, mode
/// and times. Returns [`TransferError::TargetExists`] if `target` exists at
/// the moment of creation; on any other failure removes what it created.
fn copy_new(
    src: &Path,
    target: &Path,
    src_meta: &fs::Metadata,
    allow_clone: bool,
) -> Result<(), TransferError> {
    let mut reader = File::open(src).map_err(TransferError::SourceUnreadable)?;
    let refuse = |e: io::Error| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            TransferError::TargetExists(target.to_path_buf())
        } else {
            TransferError::Copy(e)
        }
    };

    if allow_clone {
        match sys::clone_new(&reader, target) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Err(refuse(e)),
            Err(_) => {} // not supported here: copy the bytes instead
        }
    }

    let mut writer = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(refuse)?;
    if let Err(e) = sys::copy_contents(&mut reader, &mut writer) {
        drop(writer);
        let _ = fs::remove_file(target);
        return Err(TransferError::Copy(e));
    }
    // Best effort, as `fs::copy` would: the bytes are what matter.
    let _ = writer.set_permissions(src_meta.permissions());
    let mut times = FileTimes::new();
    if let Ok(t) = src_meta.accessed() {
        times = times.set_accessed(t);
    }
    if let Ok(t) = src_meta.modified() {
        times = times.set_modified(t);
    }
    let _ = writer.set_times(times);
    Ok(())
}

/// Whether `target` (once its folder exists) would be on `src`'s volume,
/// judged by the device of its nearest existing ancestor.
#[cfg(unix)]
fn same_volume(src_meta: &fs::Metadata, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    parent_dir(target)
        .ancestors()
        .find_map(|dir| fs::metadata(dir).ok())
        .is_some_and(|dir| dir.dev() == src_meta.dev())
}

#[cfg(not(unix))]
fn same_volume(_src_meta: &fs::Metadata, _target: &Path) -> bool {
    false
}

#[cfg(unix)]
fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

#[cfg(not(unix))]
fn same_file(_a: &fs::Metadata, _b: &fs::Metadata) -> bool {
    false
}

/// Whether both paths exist and are the same file (not following a final
/// symlink).
fn same_file_at(a: &Path, b: &Path) -> bool {
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(ma), Ok(mb)) => same_file(&ma, &mb),
        _ => false,
    }
}

/// Whether `path`'s final component appears byte-for-byte in its folder's
/// listing (rather than only matching an entry case-insensitively).
fn listed_exactly(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    fs::read_dir(parent_dir(path))
        .map(|entries| entries.flatten().any(|e| e.file_name() == name))
        .unwrap_or(false)
}

/// Whether `a` and `b` reach the same directory entry: the same file, and
/// not two distinct names (hard links) for it.
fn same_entry(a: &Path, b: &Path) -> bool {
    if !same_file_at(a, b) {
        return false;
    }
    if !(listed_exactly(a) && listed_exactly(b)) {
        // At least one path is another spelling of a stored name.
        return true;
    }
    // Both spellings are stored names: one entry only if it is literally
    // the same name in the same folder.
    let folder = |p: &Path| fs::metadata(parent_dir(p)).ok();
    a.file_name() == b.file_name()
        && match (folder(a), folder(b)) {
            (Some(fa), Some(fb)) => same_file(&fa, &fb),
            _ => false,
        }
}

/// Whether renaming `src` to `dst` only changes the stored spelling of one
/// directory entry (`a.jpg` -> `A.jpg` on a case-insensitive volume).
fn is_respelling(src: &Path, dst: &Path) -> bool {
    same_entry(src, dst) && !listed_exactly(dst)
}

#[cfg(unix)]
fn os_error_in(e: &io::Error, codes: &[i32]) -> bool {
    e.raw_os_error().is_some_and(|code| codes.contains(&code))
}

/// The filesystem does not support the no-replace rename flag.
fn flag_unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    if os_error_in(
        e,
        &[libc::ENOTSUP, libc::EOPNOTSUPP, libc::EINVAL, libc::ENOSYS],
    ) {
        return true;
    }
    e.kind() == io::ErrorKind::Unsupported
}

/// The filesystem does not support hard links.
fn link_unsupported(e: &io::Error) -> bool {
    #[cfg(unix)]
    if os_error_in(
        e,
        &[
            libc::EPERM,
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::ENOSYS,
            libc::EMLINK,
        ],
    ) {
        return true;
    }
    e.kind() == io::ErrorKind::Unsupported
}

fn is_cross_device(e: &io::Error) -> bool {
    #[cfg(unix)]
    if os_error_in(e, &[libc::EXDEV]) {
        return true;
    }
    e.kind() == io::ErrorKind::CrossesDevices
}

/// Platform system calls. Every function here either does the whole job or
/// returns an error having changed nothing.
mod sys {
    use std::fs::File;
    use std::io;
    use std::path::Path;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn c_path(path: &Path) -> io::Result<std::ffi::CString> {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains a NUL byte"))
    }

    /// A C-style `-1 means failure (see errno)` result.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn check<T: PartialEq + From<i8>>(result: T) -> io::Result<()> {
        if result == T::from(-1) {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// `rename` that fails with `EEXIST` if `dst` exists.
    #[cfg(target_os = "macos")]
    pub(super) fn rename_excl(src: &Path, dst: &Path) -> io::Result<()> {
        let (src, dst) = (c_path(src)?, c_path(dst)?);
        // SAFETY: both pointers are valid NUL-terminated strings for the
        // duration of the call.
        check(unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) })
    }

    /// `rename` that fails with `EEXIST` if `dst` exists.
    #[cfg(target_os = "linux")]
    pub(super) fn rename_excl(src: &Path, dst: &Path) -> io::Result<()> {
        let (src, dst) = (c_path(src)?, c_path(dst)?);
        // SAFETY: both pointers are valid NUL-terminated strings for the
        // duration of the call; the other arguments are plain integers,
        // widened to the syscall ABI's register size.
        check(unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD as libc::c_long,
                src.as_ptr(),
                libc::AT_FDCWD as libc::c_long,
                dst.as_ptr(),
                libc::RENAME_NOREPLACE as libc::c_long,
            )
        })
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(super) fn rename_excl(_src: &Path, _dst: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    /// Create `dst` as a copy-on-write clone of `src` (APFS). Fails with
    /// `EEXIST` if `dst` exists.
    #[cfg(target_os = "macos")]
    pub(super) fn clone_new(src: &File, dst: &Path) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let dst = c_path(dst)?;
        // SAFETY: `src` is an open descriptor and `dst` a valid
        // NUL-terminated string for the duration of the call.
        check(unsafe { libc::fclonefileat(src.as_raw_fd(), libc::AT_FDCWD, dst.as_ptr(), 0) })
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn clone_new(_src: &File, _dst: &Path) -> io::Result<()> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    /// Copy all of `reader`'s bytes (and on macOS its metadata, as
    /// `fs::copy` does) into the freshly created `writer`.
    #[cfg(target_os = "macos")]
    pub(super) fn copy_contents(reader: &mut File, writer: &mut File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: both descriptors are open; a null state is allowed.
        check(unsafe {
            libc::fcopyfile(
                reader.as_raw_fd(),
                writer.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_DATA | libc::COPYFILE_METADATA,
            )
        })
    }

    /// Copy all of `reader`'s bytes into the freshly created `writer`
    /// (`copy_file_range` on Linux, via the standard library).
    #[cfg(not(target_os = "macos"))]
    pub(super) fn copy_contents(reader: &mut File, writer: &mut File) -> io::Result<()> {
        io::copy(reader, writer).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything off: copy byte by byte, as across volumes.
    const BYTE_COPY: Strategy = Strategy {
        rename: false,
        clone: false,
    };
    /// Copy as across volumes, but clone where the filesystem can.
    const CLONE_COPY: Strategy = Strategy {
        rename: false,
        clone: true,
    };
    const ALL: [Strategy; 3] = [Strategy::AUTO, CLONE_COPY, BYTE_COPY];

    fn write(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn read(path: &Path) -> Vec<u8> {
        std::fs::read(path).unwrap()
    }

    #[cfg(unix)]
    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(path).unwrap().ino()
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Whether the folder at `dir` treats `a` and `A` as one name.
    fn case_insensitive(dir: &Path) -> bool {
        let probe = dir.join("case-probe");
        write(&probe, b"");
        let insensitive = dir.join("CASE-PROBE").exists();
        std::fs::remove_file(&probe).unwrap();
        insensitive
    }

    /// Whether permission bits are enforced for this user (not root).
    #[cfg(unix)]
    fn permissions_enforced(dir: &Path) -> bool {
        let probe = dir.join("perm-probe");
        std::fs::create_dir_all(&probe).unwrap();
        set_mode(&probe, 0o555);
        let denied = std::fs::write(probe.join("x"), b"x").is_err();
        set_mode(&probe, 0o755);
        std::fs::remove_dir_all(&probe).unwrap();
        denied
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    // ---- existing behaviour -------------------------------------------

    #[test]
    fn copy_creates_parents_and_keeps_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jpg");
        let dst = dir.path().join("deep/nested/dst.jpg");
        write(&src, b"pixels");

        transfer(&src, &dst, Operation::Copy, None).unwrap();

        assert_eq!(read(&src), b"pixels");
        assert_eq!(read(&dst), b"pixels");
    }

    #[test]
    fn move_removes_the_source_only_after_copying() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jpg");
        let dst = dir.path().join("out/dst.jpg");
        write(&src, b"pixels");

        transfer(&src, &dst, Operation::Move, None).unwrap();

        assert!(!src.exists());
        assert_eq!(read(&dst), b"pixels");
    }

    #[test]
    fn an_existing_destination_is_never_touched() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.jpg");
        let dst = dir.path().join("dst.jpg");
        write(&src, b"new");
        write(&dst, b"precious");

        for strategy in ALL {
            for op in [Operation::Copy, Operation::Move] {
                let err = transfer_with(&src, &dst, op, None, strategy).unwrap_err();
                assert!(matches!(err, TransferError::TargetExists(_)), "{err}");
                assert_eq!(read(&dst), b"precious");
                assert_eq!(read(&src), b"new");
            }
        }
    }

    #[test]
    fn transferring_a_file_onto_itself_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("only.jpg");
        write(&src, b"only copy");

        for strategy in ALL {
            for op in [Operation::Copy, Operation::Move] {
                let err = transfer_with(&src, &src, op, None, strategy).unwrap_err();
                assert!(matches!(err, TransferError::TargetExists(_)), "{err}");
                assert_eq!(read(&src), b"only copy");
            }
        }

        let err = relocate_file(&src, &src, Operation::Move).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(read(&src), b"only copy");

        let err = rename_no_replace(&src, &src).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&src), b"only copy");
    }

    #[test]
    fn a_missing_source_fails_without_creating_anything() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("out/dst.jpg");

        for strategy in ALL {
            for op in [Operation::Copy, Operation::Move] {
                let err = transfer_with(&dir.path().join("gone.jpg"), &dst, op, None, strategy)
                    .unwrap_err();
                assert!(matches!(err, TransferError::SourceUnreadable(_)), "{err}");
                assert!(
                    !dst.parent().unwrap().exists(),
                    "no folder created for a missing source"
                );
            }
        }
    }

    #[test]
    fn identity_check_detects_length_and_content_differences() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        write(&file, b"abcd");
        let digest = Digest::of(b"abcd");

        assert!(is_identical(&file, 4, digest));
        assert!(!is_identical(&file, 5, digest), "length mismatch");
        assert!(
            !is_identical(&file, 4, Digest::of(b"abce")),
            "content mismatch"
        );
        assert!(!is_identical(&dir.path().join("missing"), 4, digest));
    }

    #[test]
    fn transfer_into_renames_on_collision_and_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        write(&out.join("IMG_1.jpg"), b"existing");
        write(&dir.path().join("a/IMG_1.jpg"), b"first");
        write(&dir.path().join("b/img_1.JPG"), b"second");
        write(&dir.path().join("c/fresh.jpg"), b"third");

        let mut names = NameRegistry::new();
        let first = transfer_into(
            &dir.path().join("a/IMG_1.jpg"),
            &out,
            &mut names,
            Operation::Move,
        )
        .unwrap();
        let second = transfer_into(
            &dir.path().join("b/img_1.JPG"),
            &out,
            &mut names,
            Operation::Move,
        )
        .unwrap();
        let third = transfer_into(
            &dir.path().join("c/fresh.jpg"),
            &out,
            &mut names,
            Operation::Copy,
        )
        .unwrap();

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
    }

    #[test]
    fn failures_are_reported_against_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.jpg");
        let mut names = NameRegistry::new();

        let failed = transfer_into(&missing, dir.path(), &mut names, Operation::Move).unwrap_err();
        let (path, message) = failed.into_row();
        assert_eq!(path, missing);
        assert!(message.starts_with("source not readable"), "{message}");
    }

    #[test]
    fn removal_failures_point_at_the_surviving_destination() {
        let src = Path::new("/src.jpg");
        let dst = Path::new("/dst.jpg");
        let removal = io::Error::new(io::ErrorKind::PermissionDenied, "denied");

        let failed = Failed::new(src, dst, TransferError::RemoveSource(removal));
        assert_eq!(failed.path, dst);
        assert!(failed.error.to_string().contains("both copies exist"));

        let failed = Failed::new(src, dst, TransferError::VerifyMismatch);
        assert_eq!(failed.path, src);

        let rename = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let failed = Failed::new(src, dst, TransferError::Rename(rename));
        assert_eq!(failed.path, src, "a failed rename moved nothing");
        assert!(failed.error.to_string().starts_with("rename failed"));
    }

    #[test]
    fn relocate_renames_within_a_volume_and_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("sub/a.jpg");
        write(&src, b"a");

        relocate_file(&src, &dst, Operation::Move).unwrap();
        assert!(!src.exists());
        assert_eq!(read(&dst), b"a");

        write(&src, b"other");
        assert!(relocate_file(&src, &dst, Operation::Move).is_err());
        assert!(relocate_file(&src, &dst, Operation::Copy).is_err());
        assert_eq!(read(&dst), b"a");
        assert_eq!(read(&src), b"other");
    }

    #[test]
    fn prune_keeps_the_root_and_non_empty_folders() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("empty/deeper")).unwrap();
        write(&dir.path().join("full/keep.jpg"), b"x");

        prune_empty_children(dir.path());

        assert!(dir.path().exists());
        assert!(!dir.path().join("empty").exists());
        assert!(dir.path().join("full/keep.jpg").exists());

        remove_if_empty(&dir.path().join("full"));
        assert!(
            dir.path().join("full").exists(),
            "a folder with files is kept"
        );
    }

    // ---- same-volume move: a rename -----------------------------------

    #[cfg(unix)]
    #[test]
    fn same_volume_move_is_a_rename_that_keeps_the_inode() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a/photo.jpg");
        let dst = dir.path().join("b/c/photo.jpg");
        write(&src, b"pixels");
        let before = inode(&src);

        let done = transfer(&src, &dst, Operation::Move, None).unwrap();

        assert!(done.renamed_in_place);
        assert!(!src.exists());
        assert_eq!(read(&dst), b"pixels");
        assert_eq!(inode(&dst), before, "a rename keeps the file id");
    }

    #[test]
    fn same_volume_move_ignores_the_expected_digest() {
        // Bytes do not move, so there is nothing to verify: a stale digest
        // must not block (or corrupt) a rename.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"pixels");

        let done = transfer(&src, &dst, Operation::Move, Some(Digest::of(b"other"))).unwrap();
        assert!(done.renamed_in_place);
        assert_eq!(read(&dst), b"pixels");
    }

    #[test]
    fn same_volume_copy_is_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"pixels");

        let done = transfer(&src, &dst, Operation::Copy, None).unwrap();
        assert!(!done.renamed_in_place);
        assert_eq!(read(&src), b"pixels");
        assert_eq!(read(&dst), b"pixels");
        #[cfg(unix)]
        assert_ne!(inode(&src), inode(&dst));

        // Changing the copy leaves the source alone (a clone is not a link).
        std::fs::write(&dst, b"edited").unwrap();
        assert_eq!(read(&src), b"pixels");
    }

    // ---- rename_no_replace --------------------------------------------

    #[cfg(unix)]
    #[test]
    fn rename_no_replace_moves_and_keeps_the_inode() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"a");
        let before = inode(&src);

        rename_no_replace(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(read(&dst), b"a");
        assert_eq!(inode(&dst), before);
    }

    #[test]
    fn rename_no_replace_refuses_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"a");
        write(&dst, b"b");

        let err = rename_no_replace(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&src), b"a");
        assert_eq!(read(&dst), b"b");
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn the_kernel_refuses_a_destination_that_appeared_after_any_check() {
        // `transfer` makes no existence check of its own before renaming:
        // the syscall is the only check, so a destination created at any
        // moment before it (the race) is refused here.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"a");
        assert!(!dst.exists(), "the destination is free when we look");
        write(&dst, b"raced in");

        let err = sys::rename_excl(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
        assert_eq!(read(&src), b"a");
        assert_eq!(read(&dst), b"raced in");

        std::fs::remove_file(&dst).unwrap();
        sys::rename_excl(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(read(&dst), b"a");
    }

    #[test]
    fn copy_creation_refuses_a_destination_that_appeared_after_any_check() {
        // Likewise the copy path: create-new is the only check.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"a");
        let meta = std::fs::metadata(&src).unwrap();
        write(&dst, b"raced in");

        for clone in [true, false] {
            let err = copy_new(&src, &dst, &meta, clone).unwrap_err();
            assert!(matches!(err, TransferError::TargetExists(_)), "{err}");
            assert_eq!(read(&dst), b"raced in");
            assert_eq!(read(&src), b"a");
        }
    }

    #[cfg(unix)]
    #[test]
    fn link_fallback_moves_and_refuses_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"a");
        write(&dst, b"b");

        let err = link_then_unlink(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&src), b"a");
        assert_eq!(read(&dst), b"b");

        std::fs::remove_file(&dst).unwrap();
        let before = inode(&src);
        link_then_unlink(&src, &dst).unwrap();
        assert!(!src.exists());
        assert_eq!(read(&dst), b"a");
        assert_eq!(inode(&dst), before);
    }

    #[test]
    fn last_resort_fallback_refuses_an_existing_destination() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("b.jpg");
        write(&src, b"a");
        write(&dst, b"b");

        let err = check_then_rename(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(read(&src), b"a");
        assert_eq!(read(&dst), b"b");

        std::fs::remove_file(&dst).unwrap();
        check_then_rename(&src, &dst).unwrap();
        assert_eq!(read(&dst), b"a");
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_is_a_distinct_name_and_is_never_renamed_over() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("A2.jpg");
        write(&src, b"a");
        std::fs::hard_link(&src, &dst).unwrap();

        let err = rename_no_replace(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert!(src.exists() && dst.exists());
        assert!(!is_respelling(&src, &dst));
    }

    #[test]
    fn error_classification() {
        #[cfg(unix)]
        {
            let os = io::Error::from_raw_os_error;
            assert!(flag_unsupported(&os(libc::ENOTSUP)));
            assert!(flag_unsupported(&os(libc::EINVAL)));
            assert!(flag_unsupported(&os(libc::ENOSYS)));
            assert!(!flag_unsupported(&os(libc::EEXIST)));
            assert!(!flag_unsupported(&os(libc::EACCES)));
            assert!(link_unsupported(&os(libc::EPERM)));
            assert!(!link_unsupported(&os(libc::EEXIST)));
            assert!(!link_unsupported(&os(libc::EXDEV)));
            assert!(is_cross_device(&os(libc::EXDEV)));
            assert!(!is_cross_device(&os(libc::EEXIST)));
        }
        assert!(flag_unsupported(&io::Error::from(
            io::ErrorKind::Unsupported
        )));
    }

    // ---- the copy path (cross-volume move, every copy) ----------------

    #[cfg(unix)]
    #[test]
    fn forced_copy_move_verifies_then_removes_the_source() {
        for strategy in [CLONE_COPY, BYTE_COPY] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("a/photo.jpg");
            let dst = dir.path().join("b/photo.jpg");
            let bytes: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
            write(&src, &bytes);
            let old =
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
            File::options()
                .write(true)
                .open(&src)
                .unwrap()
                .set_modified(old)
                .unwrap();
            set_mode(&src, 0o640);
            let before = inode(&src);

            let done = transfer_with(&src, &dst, Operation::Move, None, strategy).unwrap();

            assert!(!done.renamed_in_place);
            assert!(!src.exists(), "source removed after verification");
            assert_eq!(read(&dst), bytes);
            assert_ne!(inode(&dst), before, "a new file was written");
            let meta = std::fs::metadata(&dst).unwrap();
            assert_eq!(meta.modified().unwrap(), old, "mtime preserved");
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o640, "mode preserved");
        }
    }

    #[test]
    fn forced_copy_keeps_the_source_for_a_copy() {
        for strategy in [CLONE_COPY, BYTE_COPY] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("photo.jpg");
            let dst = dir.path().join("out/photo.jpg");
            write(&src, b"pixels");

            let done = transfer_with(&src, &dst, Operation::Copy, None, strategy).unwrap();
            assert!(!done.renamed_in_place);
            assert_eq!(read(&src), b"pixels");
            assert_eq!(read(&dst), b"pixels");
        }
    }

    #[test]
    fn an_empty_file_is_copied_and_moved() {
        for strategy in ALL {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("empty.jpg");
            let dst = dir.path().join("out/empty.jpg");
            write(&src, b"");

            transfer_with(&src, &dst, Operation::Move, None, strategy).unwrap();
            assert!(!src.exists());
            assert_eq!(read(&dst), b"");
        }
    }

    #[test]
    fn a_known_digest_is_trusted_instead_of_rehashing_the_source() {
        for strategy in [CLONE_COPY, BYTE_COPY] {
            for op in [Operation::Move, Operation::Copy] {
                let dir = tempfile::tempdir().unwrap();
                let src = dir.path().join("photo.jpg");
                let dst = dir.path().join("out/photo.jpg");
                write(&src, b"pixels");

                // The copy is faithful, but verified against the stored
                // digest, not a fresh hash of the source: a wrong digest
                // rejects it.
                let wrong = Digest::of(b"what the database remembered");
                let err = transfer_with(&src, &dst, op, Some(wrong), strategy).unwrap_err();
                assert!(matches!(err, TransferError::VerifyMismatch), "{err}");
                assert!(!dst.exists(), "rejected copy removed");
                assert_eq!(read(&src), b"pixels", "source intact");

                let right = Digest::of(b"pixels");
                transfer_with(&src, &dst, op, Some(right), strategy).unwrap();
                assert_eq!(read(&dst), b"pixels");
                assert_eq!(src.exists(), op == Operation::Copy);
            }
        }
    }

    #[test]
    fn a_failed_verification_never_removes_a_pre_existing_file() {
        // The destination is claimed before anything is written, so the
        // "remove partial copy" cleanup can only ever hit our own file.
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("photo.jpg");
        let dst = dir.path().join("photo copy.jpg");
        write(&src, b"pixels");
        write(&dst, b"precious");

        for strategy in [CLONE_COPY, BYTE_COPY] {
            let wrong = Some(Digest::of(b"nope"));
            let err = transfer_with(&src, &dst, Operation::Move, wrong, strategy).unwrap_err();
            assert!(matches!(err, TransferError::TargetExists(_)), "{err}");
            assert_eq!(read(&dst), b"precious");
            assert_eq!(read(&src), b"pixels");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_destination_folder_keeps_the_source() {
        let dir = tempfile::tempdir().unwrap();
        if !permissions_enforced(dir.path()) {
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }
        let src = dir.path().join("photo.jpg");
        let locked = dir.path().join("locked");
        write(&src, b"pixels");
        std::fs::create_dir_all(&locked).unwrap();
        set_mode(&locked, 0o555);

        let mut errors = Vec::new();
        for strategy in ALL {
            for op in [Operation::Move, Operation::Copy] {
                errors.push(
                    transfer_with(&src, &locked.join("photo.jpg"), op, None, strategy).unwrap_err(),
                );
            }
        }
        let nested = transfer(&src, &locked.join("sub/photo.jpg"), Operation::Move, None);
        set_mode(&locked, 0o755);

        assert!(
            matches!(errors[0], TransferError::Rename(_)),
            "{}",
            errors[0]
        );
        for err in &errors[1..] {
            assert!(matches!(err, TransferError::Copy(_)), "{err}");
        }
        assert!(matches!(nested, Err(TransferError::CreateDir(_))));
        assert_eq!(read(&src), b"pixels");
        assert!(names_in(&locked).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_source_is_renamed_but_never_copied() {
        let dir = tempfile::tempdir().unwrap();
        if !permissions_enforced(dir.path()) {
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }
        let src = dir.path().join("photo.jpg");
        let out = dir.path().join("out");
        write(&src, b"pixels");
        set_mode(&src, 0o000);

        // A copy needs the bytes: refused, nothing created.
        let mut errors = Vec::new();
        for strategy in [CLONE_COPY, BYTE_COPY] {
            for op in [Operation::Move, Operation::Copy] {
                errors.push(
                    transfer_with(&src, &out.join("photo.jpg"), op, None, strategy).unwrap_err(),
                );
            }
        }
        errors.push(transfer(&src, &out.join("photo.jpg"), Operation::Copy, None).unwrap_err());
        // Batch workflows refuse it even where a rename would work.
        let mut names = NameRegistry::new();
        let failed = transfer_into(&src, &out, &mut names, Operation::Move).unwrap_err();
        // A plain same-volume move is a rename: no bytes are read.
        let renamed = transfer(&src, &out.join("renamed.jpg"), Operation::Move, None);
        let renamed_to = out.join("renamed.jpg");
        set_mode(
            if renamed_to.exists() {
                &renamed_to
            } else {
                &src
            },
            0o644,
        );

        for err in &errors {
            assert!(
                matches!(
                    err,
                    TransferError::SourceUnreadable(_) | TransferError::SourceHash(_)
                ),
                "{err}"
            );
        }
        assert!(matches!(failed.error, TransferError::SourceUnreadable(_)));
        assert_eq!(failed.path, src);
        assert!(renamed.unwrap().renamed_in_place);
        assert!(!src.exists());
        assert_eq!(read(&renamed_to), b"pixels");
        assert_eq!(names_in(&out), ["renamed.jpg"]);
    }

    // ---- names --------------------------------------------------------

    #[test]
    fn a_case_only_rename_never_loses_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let insensitive = case_insensitive(dir.path());
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("A.jpg");
        write(&src, b"only copy");

        let done = transfer(&src, &dst, Operation::Move, None).unwrap();
        assert!(done.renamed_in_place);
        assert_eq!(read(&dst), b"only copy");
        assert_eq!(
            names_in(dir.path()),
            ["A.jpg"],
            "the new spelling is stored"
        );

        // A copy (or cross-volume move) cannot put a second file under the
        // same name; on a case-sensitive volume it is just another name.
        for strategy in [CLONE_COPY, BYTE_COPY] {
            let back = dir.path().join("a.jpg");
            let result = transfer_with(&dst, &back, Operation::Move, None, strategy);
            if insensitive {
                assert!(
                    matches!(result, Err(TransferError::TargetExists(_))),
                    "{result:?}"
                );
                assert_eq!(names_in(dir.path()), ["A.jpg"]);
                assert_eq!(read(&dst), b"only copy");
            } else {
                result.unwrap();
                assert_eq!(read(&back), b"only copy");
                rename_no_replace(&back, &dst).unwrap();
            }
        }
    }

    #[test]
    fn a_case_only_respelling_does_not_hide_a_real_conflict() {
        let dir = tempfile::tempdir().unwrap();
        if case_insensitive(dir.path()) {
            // a.jpg and A.jpg cannot both exist here.
            return;
        }
        let src = dir.path().join("a.jpg");
        let dst = dir.path().join("A.jpg");
        write(&src, b"lower");
        write(&dst, b"upper");

        let err = transfer(&src, &dst, Operation::Move, None).unwrap_err();
        assert!(matches!(err, TransferError::TargetExists(_)), "{err}");
        assert_eq!(read(&src), b"lower");
        assert_eq!(read(&dst), b"upper");
    }

    #[test]
    fn unicode_names_move_and_copy_intact() {
        for strategy in ALL {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("Été/café 📷 ü.jpg");
            let dst = dir.path().join("写真/2024 — 日本/naïve ✓.jpg");
            write(&src, "bytes ✓".as_bytes());

            transfer_with(&src, &dst, Operation::Move, None, strategy).unwrap();
            assert!(!src.exists());
            assert_eq!(read(&dst), "bytes ✓".as_bytes());

            let copy = dir.path().join("Ελληνικά/ф.jpg");
            transfer_with(&dst, &copy, Operation::Copy, None, strategy).unwrap();
            assert_eq!(read(&copy), read(&dst));
        }
    }

    #[test]
    fn a_normalization_only_rename_never_loses_the_file() {
        // "é" precomposed (NFC) vs "e" + combining accent (NFD): one name on
        // APFS, two names on most Linux filesystems. Either way the file
        // must survive and be readable under the new name.
        let dir = tempfile::tempdir().unwrap();
        let nfc = dir.path().join("caf\u{e9}.jpg");
        let nfd = dir.path().join("cafe\u{301}.jpg");
        write(&nfc, b"only copy");

        let result = transfer(&nfc, &nfd, Operation::Move, None);
        assert!(
            result.is_ok() || matches!(result, Err(TransferError::TargetExists(_))),
            "{result:?}"
        );
        assert_eq!(read(&nfd), b"only copy");
        assert_eq!(names_in(dir.path()).len(), 1, "no second file appeared");
    }

    // ---- reconcile_move -----------------------------------------------

    struct Journaled {
        _dir: tempfile::TempDir,
        src: PathBuf,
        dst: PathBuf,
        digest: Digest,
    }

    fn journaled(content: &[u8]) -> Journaled {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("from/photo.jpg");
        let dst = dir.path().join("to/photo.jpg");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        write(&src, content);
        Journaled {
            _dir: dir,
            src,
            dst,
            digest: Digest::of(content),
        }
    }

    #[test]
    fn reconcile_only_source_means_not_moved() {
        let j = journaled(b"pixels");
        assert_eq!(
            reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
            Reconciled::NotMoved
        );
        assert_eq!(read(&j.src), b"pixels");
        assert!(!j.dst.exists());
    }

    #[test]
    fn reconcile_only_destination_means_moved() {
        let j = journaled(b"pixels");
        std::fs::rename(&j.src, &j.dst).unwrap();
        assert_eq!(
            reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
            Reconciled::Moved
        );
        assert_eq!(read(&j.dst), b"pixels");
    }

    #[test]
    fn reconcile_complete_copy_removes_the_source() {
        let j = journaled(b"pixels");
        std::fs::copy(&j.src, &j.dst).unwrap();
        assert_eq!(
            reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
            Reconciled::Completed
        );
        assert!(!j.src.exists());
        assert_eq!(read(&j.dst), b"pixels");
    }

    #[test]
    fn reconcile_partial_copy_is_rolled_back() {
        for partial in [&b""[..], b"pix", b"pixel"] {
            let j = journaled(b"pixels");
            write(&j.dst, partial);
            assert_eq!(
                reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
                Reconciled::RolledBack
            );
            assert!(!j.dst.exists());
            assert_eq!(read(&j.src), b"pixels");
        }
    }

    #[test]
    fn reconcile_neither_is_reported_missing_and_creates_nothing() {
        let j = journaled(b"pixels");
        std::fs::remove_file(&j.src).unwrap();
        assert_eq!(
            reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
            Reconciled::Missing
        );
        assert!(!j.src.exists() && !j.dst.exists());
    }

    #[test]
    fn reconcile_never_deletes_the_source_for_a_different_destination() {
        // Same length, different bytes; longer; unrelated shorter content.
        for other in [&b"pixelz"[..], b"pixels and more", b"xyz"] {
            let j = journaled(b"pixels");
            write(&j.dst, other);
            assert_eq!(
                reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
                Reconciled::Diverged
            );
            assert_eq!(read(&j.src), b"pixels", "source never deleted");
            assert_eq!(read(&j.dst), other, "unproven file kept for the user");
        }
    }

    #[test]
    fn reconcile_keeps_a_source_that_changed_since_the_journal() {
        let j = journaled(b"pixels");
        std::fs::copy(&j.src, &j.dst).unwrap();
        std::fs::write(&j.src, b"edited since").unwrap();

        assert_eq!(
            reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
            Reconciled::Diverged
        );
        assert_eq!(read(&j.src), b"edited since");
        assert_eq!(read(&j.dst), b"pixels");
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_an_interrupted_link_fallback_keeps_the_content() {
        let j = journaled(b"pixels");
        std::fs::hard_link(&j.src, &j.dst).unwrap();
        assert_eq!(
            reconcile_move(&j.src, &j.dst, j.digest).unwrap(),
            Reconciled::Completed
        );
        assert!(!j.src.exists());
        assert_eq!(read(&j.dst), b"pixels");
    }

    #[test]
    fn reconcile_a_case_only_move_never_deletes_the_only_file() {
        let dir = tempfile::tempdir().unwrap();
        if !case_insensitive(dir.path()) {
            return;
        }
        let lower = dir.path().join("a.jpg");
        let upper = dir.path().join("A.jpg");
        write(&lower, b"only copy");
        let digest = Digest::of(b"only copy");

        // Not yet renamed: both spellings reach the one file.
        assert_eq!(
            reconcile_move(&lower, &upper, digest).unwrap(),
            Reconciled::NotMoved
        );
        assert_eq!(read(&lower), b"only copy");

        rename_no_replace(&lower, &upper).unwrap();
        assert_eq!(
            reconcile_move(&lower, &upper, digest).unwrap(),
            Reconciled::Moved
        );
        assert_eq!(names_in(dir.path()), ["A.jpg"]);
        assert_eq!(read(&upper), b"only copy");
    }

    #[cfg(unix)]
    #[test]
    fn reconcile_reports_unreadable_files_and_removes_nothing() {
        let j = journaled(b"pixels");
        if !permissions_enforced(j.src.parent().unwrap()) {
            eprintln!("skipping: permissions are not enforced for this user");
            return;
        }
        std::fs::copy(&j.src, &j.dst).unwrap();
        set_mode(&j.dst, 0o000);
        let result = reconcile_move(&j.src, &j.dst, j.digest);
        set_mode(&j.dst, 0o644);

        assert!(result.is_err(), "{result:?}");
        assert_eq!(read(&j.src), b"pixels");
        assert_eq!(read(&j.dst), b"pixels");
    }
}
