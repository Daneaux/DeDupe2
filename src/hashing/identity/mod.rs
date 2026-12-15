//! Stable, globally unique file identity: a volume id plus the file's path
//! relative to that volume's root.
//!
//! - Local volumes: the filesystem UUID (macOS `diskutil`, Linux
//!   `/dev/disk/by-uuid`); on macOS the boot device uses its Data volume's
//!   UUID. Mount points, keys and relative paths match the old scan cache
//!   byte for byte, so its entries can be imported.
//! - Network shares: the `.dedupe2/volume-id` marker, else a normalized
//!   `smb://server/share` (or `afp://`, `nfs://`, `http(s)://`) built from
//!   the mount source, so a remount under another name keeps its id.
//! - Relative paths are NFC, so macOS and Linux spellings agree.

mod marker;
mod source;
mod sys;

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use unicode_normalization::UnicodeNormalization;

pub use marker::read_share_marker;
use sys::FsInfo;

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
        let mtime_ns =
            meta.modified()
                .ok()
                .and_then(|t| match t.duration_since(std::time::UNIX_EPOCH) {
                    Ok(d) => i64::try_from(d.as_nanos()).ok(),
                    Err(e) => i64::try_from(e.duration().as_nanos()).ok().map(|n| -n),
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
    /// Per (device, mount tag): the mount, probed once. Each slot has its
    /// own lock, so a slow probe (a network share) only blocks lookups on
    /// the same device.
    memo: Mutex<HashMap<(u64, String), Slot>>,
    /// The expensive part of a mount lookup: decide its volume id.
    probe: Box<Probe>,
    /// Folders bound to a volume id ([`Identity::with_root`]), by canonical
    /// path, deepest first.
    roots: Vec<(PathBuf, VolumeId)>,
}

/// One memo entry: empty until its mount is probed.
type Slot = Arc<Mutex<Option<Arc<Mount>>>>;

/// Decides a filesystem's [`VolumeId`] (may shell out or read the share).
type Probe = dyn Fn(&FsInfo) -> VolumeId + Send + Sync;

/// A mounted filesystem and how its paths map to relative paths.
#[derive(Debug)]
struct Mount {
    dev: u64,
    tag: String,
    info: FsInfo,
    volume: VolumeId,
    /// Relative path (inside the volume) of what is mounted here: non-empty
    /// only for Linux bind mounts / subvolumes of a `vol:` filesystem.
    prefix: String,
}

impl Mount {
    fn new(dev: u64, tag: String, info: FsInfo, volume: VolumeId) -> Self {
        let prefix = if volume.as_str().starts_with("vol:") {
            normalize_rel_path(Path::new(info.fs_root.trim_start_matches('/'))).unwrap_or_default()
        } else {
            String::new()
        };
        Self {
            dev,
            tag,
            info,
            volume,
            prefix,
        }
    }

    /// The relative path of `path` (absolute, canonical, on device `dev`):
    /// its components below the mount point, as the old cache had them. A
    /// path outside the memoized mount point gets its own walk-up (old
    /// cache rule; the volume id stays the device's).
    fn rel_of(&self, path: &Path, dev: u64) -> io::Result<String> {
        let walked;
        let mount = if path.starts_with(&self.info.mount_point) {
            &self.info.mount_point
        } else {
            walked = sys::mount_point_of(path, dev);
            &walked
        };
        let rest = path.strip_prefix(mount).map_err(io::Error::other)?;
        let rel = normalize_rel_path(rest).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a valid UTF-8 path", path.display()),
            )
        })?;
        Ok(join_rel(&self.prefix, &rel))
    }

    /// Where `rel` (already validated) lives under this mount, if it can.
    fn path_for(&self, rel: &str) -> Option<PathBuf> {
        let rest = if self.prefix.is_empty() {
            rel
        } else if rel == self.prefix {
            ""
        } else {
            rel.strip_prefix(self.prefix.as_str())?.strip_prefix('/')?
        };
        Some(find_on_disk(&self.info.mount_point, rest))
    }

    /// Whether this filesystem is still mounted where it was.
    fn still_mounted(&self) -> bool {
        // On macOS the tag starts with statfs's mount point, which for
        // firmlinked boot paths (`/System/Volumes/Data`) differs from the
        // walk-up mount point (`/`).
        let mp = match self.tag.split('\0').next() {
            Some(t) if !t.is_empty() => Path::new(t),
            _ => &self.info.mount_point,
        };
        fs::metadata(mp).is_ok_and(|m| FileStat::of(&m).dev == self.dev)
            && sys::memo_tag(mp, self.dev).is_ok_and(|t| t == self.tag)
    }
}

impl Default for Identity {
    fn default() -> Self {
        Self::new()
    }
}

impl Identity {
    pub fn new() -> Self {
        Self::with_probe(default_probe)
    }

    /// An `Identity` deciding volume ids with `probe` (tests count calls or
    /// fake network shares through it).
    fn with_probe(probe: impl Fn(&FsInfo) -> VolumeId + Send + Sync + 'static) -> Self {
        Self {
            memo: Mutex::new(HashMap::new()),
            probe: Box::new(probe),
            roots: Vec::new(),
        }
    }

    /// An `Identity` that names everything under `root` relative to `root`,
    /// with volume id `volume`; everything else is named as by
    /// [`Identity::new`].
    ///
    /// This is how the Synology hasher names a share from the inside:
    /// `/volume1/photos` bound to the share's `share:<uuid>` (from its
    /// `.dedupe2/volume-id`) names `/volume1/photos/2020/a.jpg` exactly as
    /// the Mac names `/Volumes/photos/2020/a.jpg` over SMB. `root` must
    /// exist; it is canonicalized, so a symlinked spelling binds the same
    /// folder.
    pub fn with_root(root: &Path, volume: VolumeId) -> io::Result<Self> {
        let mut identity = Self::new();
        identity.bind_root(root, volume)?;
        Ok(identity)
    }

    /// Bind one more folder (see [`Identity::with_root`]). When bound
    /// folders nest, the deepest one names a path.
    pub fn bind_root(&mut self, root: &Path, volume: VolumeId) -> io::Result<()> {
        let root = fs::canonicalize(root)?;
        if !fs::metadata(&root)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a folder", root.display()),
            ));
        }
        self.roots.retain(|(r, _)| *r != root);
        self.roots.push((root, volume));
        self.roots
            .sort_by_key(|(r, _)| std::cmp::Reverse(r.components().count()));
        Ok(())
    }

    /// The bound root holding `path` (canonical), if any.
    fn bound(&self, path: &Path) -> Option<(&Path, &VolumeId)> {
        self.roots
            .iter()
            .find(|(root, _)| path.starts_with(root))
            .map(|(root, volume)| (root.as_path(), volume))
    }

    /// `path` (canonical, under a bound root) named relative to that root.
    fn bound_ref(&self, path: &Path) -> Option<io::Result<FileRef>> {
        let (root, volume) = self.bound(path)?;
        Some(rel_below(path, root).map(|rel_path| FileRef {
            volume: volume.clone(),
            rel_path,
        }))
    }

    /// Mounts available for volume-wide operations, including bound shares.
    pub(crate) fn mounted_roots(&self) -> HashMap<VolumeId, PathBuf> {
        let mut paths = sys::mount_roots();
        paths.extend(self.roots.iter().map(|(root, _)| root.clone()));
        paths
            .into_iter()
            .filter(|p| p.is_dir())
            .filter_map(|p| self.volume_root(&p).ok().flatten())
            .collect()
    }

    /// The root of the volume holding `path` and its id: the bound root
    /// ([`Identity::with_root`]), or else the mount point (where relative
    /// paths start). `None` when the volume's root isn't reachable from
    /// here (a Linux bind mount of a subfolder of a filesystem).
    pub fn volume_root(&self, path: &Path) -> io::Result<Option<(VolumeId, PathBuf)>> {
        let path = fs::canonicalize(path)?;
        if let Some((root, volume)) = self.bound(&path) {
            return Ok(Some((volume.clone(), root.to_path_buf())));
        }
        let stat = FileStat::of(&fs::metadata(&path)?);
        let mount = self.mount_for(&path, stat.dev)?;
        Ok(mount
            .prefix
            .is_empty()
            .then(|| (mount.volume.clone(), mount.info.mount_point.clone())))
    }

    /// `stat` a path and name it. Errors when the path doesn't exist or
    /// can't be stat-ed.
    ///
    /// The path is canonicalized first (symlinks followed, `.`/`..`
    /// removed), so every spelling of a file gets the same [`FileRef`] and
    /// [`Located::path`] is the canonical path.
    pub fn locate(&self, path: &Path) -> io::Result<Located> {
        self.locate_checked(path, false)
    }

    pub(crate) fn locate_file(&self, path: &Path) -> io::Result<Located> {
        self.locate_checked(path, true)
    }

    fn locate_checked(&self, path: &Path, require_file: bool) -> io::Result<Located> {
        let path = fs::canonicalize(path)?;
        let meta = fs::metadata(&path)?;
        if require_file && !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a file: {}", path.display()),
            ));
        }
        let stat = FileStat::of(&meta);
        if let Some(file) = self.bound_ref(&path) {
            return Ok(Located {
                file: file?,
                path,
                stat,
            });
        }
        let mount = self.mount_for(&path, stat.dev)?;
        let file = FileRef {
            volume: mount.volume.clone(),
            rel_path: mount.rel_of(&path, stat.dev)?,
        };
        Ok(Located { path, file, stat })
    }

    /// Name a path without requiring it to exist (for move destinations):
    /// the deepest existing ancestor determines the volume.
    ///
    /// The existing part is canonicalized as in [`Identity::locate`], so an
    /// existing path gets the same name from both. The missing tail is
    /// appended as written; `.` or `..` in it is an `InvalidInput` error.
    pub fn name(&self, path: &Path) -> io::Result<FileRef> {
        let abs = std::path::absolute(path)?;
        let (existing, canonical) = abs
            .ancestors()
            .find_map(|a| fs::canonicalize(a).ok().map(|c| (a, c)))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no part of {} exists", abs.display()),
                )
            })?;
        let tail = abs.strip_prefix(existing).map_err(io::Error::other)?;
        let tail = normalize_rel_path(tail).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has `.`, `..` or non-UTF-8 parts", path.display()),
            )
        })?;
        if let Some(file) = self.bound_ref(&canonical) {
            let file = file?;
            return Ok(FileRef {
                rel_path: join_rel(&file.rel_path, &tail),
                volume: file.volume,
            });
        }
        let stat = FileStat::of(&fs::metadata(&canonical)?);
        let mount = self.mount_for(&canonical, stat.dev)?;
        Ok(FileRef {
            volume: mount.volume.clone(),
            rel_path: join_rel(&mount.rel_of(&canonical, stat.dev)?, &tail),
        })
    }

    /// Where a [`FileRef`] lives right now, if its volume is mounted.
    ///
    /// The volume is found by id, so a share remounted under another name
    /// (`/Volumes/photos-1`) still resolves. The file itself need not exist;
    /// if it doesn't under its NFC name, a directory entry spelled
    /// differently (NFD) but equal after NFC is used instead. `None` for an
    /// unmounted volume or a malformed `rel_path`.
    pub fn resolve(&self, file: &FileRef) -> Option<PathBuf> {
        if normalize_rel_path(Path::new(&file.rel_path)).as_deref() != Some(file.rel_path.as_str())
        {
            return None;
        }
        if let Some((root, _)) = self.roots.iter().find(|(_, v)| *v == file.volume) {
            return Some(find_on_disk(root, &file.rel_path));
        }
        let known = self
            .known_mounts()
            .into_iter()
            .filter(|m| m.volume == file.volume && m.still_mounted());
        if let Some(p) = pick(known, file) {
            return Some(p);
        }
        let fresh = sys::mount_roots().into_iter().filter_map(|root| {
            let dev = FileStat::of(&fs::metadata(&root).ok()?).dev;
            self.mount_for(&root, dev).ok()
        });
        pick(fresh, file)
    }

    /// The mount holding `path` (absolute, canonical) on device `dev`.
    fn mount_for(&self, path: &Path, dev: u64) -> io::Result<Arc<Mount>> {
        let tag = sys::memo_tag(path, dev)?;
        let slot = lock(&self.memo)
            .entry((dev, tag.clone()))
            .or_default()
            .clone();
        let mut slot = lock(&slot);
        if let Some(m) = &*slot {
            return Ok(m.clone());
        }
        let info = sys::fs_info(path, dev)?;
        let volume = (self.probe)(&info);
        let mount = Arc::new(Mount::new(dev, tag, info, volume));
        *slot = Some(mount.clone());
        Ok(mount)
    }

    /// Every mount probed so far.
    fn known_mounts(&self) -> Vec<Arc<Mount>> {
        let slots: Vec<_> = lock(&self.memo).values().cloned().collect();
        slots.iter().filter_map(|s| lock(s).clone()).collect()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The first of `mounts` holding `file`'s volume that can place it.
fn pick(mounts: impl IntoIterator<Item = Arc<Mount>>, file: &FileRef) -> Option<PathBuf> {
    mounts
        .into_iter()
        .filter(|m| m.volume == file.volume)
        .find_map(|m| m.path_for(&file.rel_path))
}

/// `base/rel`, preferring existing directory entries whose names equal the
/// wanted ones after NFC (a byte-exact filesystem may store NFD names).
fn find_on_disk(base: &Path, rel: &str) -> PathBuf {
    let direct = base.join(rel);
    if rel.is_empty() || direct.symlink_metadata().is_ok() {
        return direct;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    let mut cur = base.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        let next = cur.join(part);
        if next.symlink_metadata().is_ok() {
            cur = next;
            continue;
        }
        let found = fs::read_dir(&cur).ok().and_then(|entries| {
            entries
                .flatten()
                .map(|e| e.file_name())
                .find(|n| n.to_str().is_some_and(|s| s.nfc().eq(part.chars())))
        });
        match found {
            Some(name) => cur.push(name),
            None => {
                parts[i..].iter().for_each(|p| cur.push(p));
                return cur;
            }
        }
    }
    cur
}

/// `path` relative to `root` (an ancestor), as a stored relative path.
fn rel_below(path: &Path, root: &Path) -> io::Result<String> {
    let rest = path.strip_prefix(root).map_err(io::Error::other)?;
    normalize_rel_path(rest).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a valid UTF-8 path", path.display()),
        )
    })
}

/// Where a stored relative path lives below `root`: `root/rel`, or the
/// directory entries that equal it after NFC (macOS may have written the
/// name as NFD). `rel` must already be a valid stored path.
pub(crate) fn path_below(root: &Path, rel: &str) -> PathBuf {
    find_on_disk(root, rel)
}

fn join_rel(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("{a}/{b}"),
    }
}

/// `vol:<uuid>`: byte-identical to the old scan cache's key.
fn vol_key(uuid: &str) -> VolumeId {
    VolumeId::new(format!("vol:{uuid}"))
}

/// `mount:<mount point>`: byte-identical to the old scan cache's key.
fn mount_key(mount: &Path) -> VolumeId {
    VolumeId::new(format!("mount:{}", mount.display()))
}

/// A local volume's key, exactly as the old cache's `volume_key_from`: the
/// boot Data-volume UUID if given, else the mount's own UUID (computed
/// lazily), else the mount point.
fn local_volume_key(
    data_uuid: Option<String>,
    volume_uuid: impl FnOnce() -> Option<String>,
    mount: &Path,
) -> VolumeId {
    match data_uuid.or_else(volume_uuid) {
        Some(uuid) => vol_key(&uuid),
        None => mount_key(mount),
    }
}

/// The real probe: network shares by marker or URL, local volumes by
/// filesystem UUID, else the mount point.
fn default_probe(info: &FsInfo) -> VolumeId {
    volume_id_from(info, source::is_network_fs(&info.fstype), || {
        sys::local_volume_uuid(info)
    })
}

/// Decide a volume id (see [`VolumeId`] for the forms). `is_network` and
/// `local_uuid` are injected so every branch is testable without a real
/// share or `diskutil`.
fn volume_id_from(
    info: &FsInfo,
    is_network: bool,
    local_uuid: impl FnOnce() -> Option<String>,
) -> VolumeId {
    if !is_network {
        return local_volume_key(None, local_uuid, &info.mount_point);
    }
    if let Ok(Some(id)) = read_share_marker(&info.mount_point) {
        return id;
    }
    match source::share_url(&info.fstype, &info.source) {
        Some(url) => VolumeId::new(url),
        None => mount_key(&info.mount_point),
    }
}

/// `rel` as a stored relative path: NFC, `/`-separated, no leading/trailing
/// `/`, no `.` or `..` components (those return `None`).
///
/// Also `None` for absolute paths and names that aren't valid UTF-8. The
/// empty path (the volume root) is `Some("")`.
pub fn normalize_rel_path(rel: &Path) -> Option<String> {
    use std::path::Component;
    if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    // `components()` silently drops interior `.`; check the raw segments.
    let raw = rel.as_os_str().to_str()?;
    let mut out = Vec::new();
    for seg in raw.split(is_separator) {
        match seg {
            "" => {}
            "." | ".." => return None,
            s => out.push(s.nfc().collect::<String>()),
        }
    }
    Some(out.join("/"))
}

fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// Give a network share a stable id by writing `<root>/.dedupe2/volume-id`
/// (a fresh UUID), or return the existing one. Only called on the user's
/// explicit request.
///
/// Idempotent. The file is written atomically (temp file, then link or
/// rename). An existing marker that doesn't hold a UUID is never
/// overwritten: that is an error.
pub fn create_share_marker(root: &Path) -> io::Result<VolumeId> {
    marker::create_share_marker(root)
}

#[cfg(test)]
mod tests;
