//! Stable, globally unique file identity: a volume id plus the file's path
//! relative to that volume's root.
//!
//! SKELETON (WP1 phase 1): types and signatures are final; bodies marked
//! `todo!()` are implemented by the identity work package.

use std::fs::Metadata;
use std::io;
use std::path::{Path, PathBuf};

/// Folder at a volume (or share) root holding DeDupe2's own files.
pub const MARKER_DIR: &str = ".dedupe2";
/// File inside [`MARKER_DIR`] holding a share's stable id (one UUID line).
pub const VOLUME_ID_FILE: &str = "volume-id";

/// A volume's stable key. Forms, most to least stable:
/// - `vol:<uuid>`: a local volume's filesystem UUID (the boot volume uses
///   its Data volume UUID, which survives macOS updates);
/// - `share:<uuid>`: a network share carrying a `.dedupe2/volume-id` marker;
/// - `smb://<server>/<share>` (lowercase server, no user): an unmarked
///   network share;
/// - `mount:<mount point>`: last resort when nothing better is known.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VolumeId(String);

impl VolumeId {
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A file (or folder) anywhere: volume + relative path. `rel_path` is
/// NFC-normalized, `/`-separated, with no leading or trailing `/`; the
/// volume root itself is `""`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FileRef {
    pub volume: VolumeId,
    pub rel_path: String,
}

/// What `stat` says about a file. `size` + `mtime_ns` is the change stamp:
/// stored results stay valid while both are unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStat {
    pub size: u64,
    /// Modification time, nanoseconds since the Unix epoch.
    pub mtime_ns: Option<i64>,
    /// Inode / file id, where the platform provides one.
    pub file_id: Option<u64>,
    /// Device id (`st_dev`): equal device = same volume = rename possible.
    pub dev: u64,
}

impl FileStat {
    pub fn of(meta: &Metadata) -> Self {
        let mtime_ns = meta.modified().ok().and_then(|t| {
            match t.duration_since(std::time::UNIX_EPOCH) {
                Ok(d) => i64::try_from(d.as_nanos()).ok(),
                Err(e) => i64::try_from(e.duration().as_nanos()).ok().map(|n| -n),
            }
        });
        #[cfg(unix)]
        let (file_id, dev) = {
            use std::os::unix::fs::MetadataExt;
            (Some(meta.ino()), meta.dev())
        };
        #[cfg(not(unix))]
        let (file_id, dev) = (None, 0);
        Self {
            size: meta.len(),
            mtime_ns,
            file_id,
            dev,
        }
    }

    /// Whether stored results computed at `earlier` still describe this
    /// file: same size and same mtime.
    pub fn unchanged_since(&self, earlier: &FileStat) -> bool {
        self.size == earlier.size && self.mtime_ns == earlier.mtime_ns
    }
}

/// A file as found on disk right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Located {
    pub path: PathBuf,
    pub file: FileRef,
    pub stat: FileStat,
}

/// Resolves paths to [`FileRef`]s and back. Mount lookups (which may shell
/// out to `diskutil`) are memoized per device for the life of the value.
/// `Send + Sync`: shared by parallel workers.
pub struct Identity {
    // Implementation-defined memo (e.g. Mutex<HashMap<dev, Mount>>).
    _private: (),
}

impl Default for Identity {
    fn default() -> Self {
        Self::new()
    }
}

impl Identity {
    pub fn new() -> Self {
        todo!("identity WP")
    }

    /// `stat` a path and name it. Errors when the path doesn't exist or
    /// can't be stat-ed.
    pub fn locate(&self, path: &Path) -> io::Result<Located> {
        let _ = path;
        todo!("identity WP")
    }

    /// Name a path without requiring it to exist (for move destinations):
    /// the deepest existing ancestor determines the volume.
    pub fn name(&self, path: &Path) -> io::Result<FileRef> {
        let _ = path;
        todo!("identity WP")
    }

    /// Where a [`FileRef`] lives right now, if its volume is mounted.
    pub fn resolve(&self, file: &FileRef) -> Option<PathBuf> {
        let _ = file;
        todo!("identity WP")
    }
}

/// `rel` as a stored relative path: NFC, `/`-separated, no leading/trailing
/// `/`, no `.` or `..` components (those return `None`).
pub fn normalize_rel_path(rel: &Path) -> Option<String> {
    let _ = rel;
    todo!("identity WP")
}

/// Give a network share a stable id by writing `<root>/.dedupe2/volume-id`
/// (a fresh UUID), or return the existing one. Only called on the user's
/// explicit request.
pub fn create_share_marker(root: &Path) -> io::Result<VolumeId> {
    let _ = root;
    todo!("identity WP")
}
