//! What the OS says about mounts: per-platform, kept small.
//!
//! - macOS: the mount point is found exactly as the old scan cache did
//!   (`src/scanner/cache/volume.rs`): walk up while `st_dev` is unchanged.
//!   That keeps `vol:`/`mount:` keys and relative paths byte-identical to
//!   the old cache, so it can be imported. `statfs` adds the fs type and
//!   mount source; `diskutil` gives the volume UUID.
//! - Linux: `/proc/self/mountinfo` and `/dev/disk/by-uuid`.
//! - Anything else: walk up, no UUID.

use std::io;
use std::path::{Path, PathBuf};

use super::FileStat;

/// The filesystem holding a path, as the OS reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FsInfo {
    /// Where relative paths start: the highest ancestor on the same device
    /// (macOS, other); mountinfo's mount point (Linux).
    pub mount_point: PathBuf,
    /// `apfs`, `smbfs`, `ext4`, ... (empty when unknown).
    pub fstype: String,
    /// Mount source: `/dev/disk3s5`, `//user@nas/share`, `nas:/export`, ...
    pub source: String,
    /// Path inside the filesystem mounted at `mount_point` (`/` except for
    /// Linux bind mounts and btrfs subvolumes).
    pub fs_root: String,
    /// On the boot device (same `st_dev` as `/`; old cache rule).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))] // read on macOS only
    pub boot: bool,
}

/// The mount point of `path`: walk up while the device stays `dev`.
/// (Copied from the old scan cache; must stay identical.)
pub(super) fn mount_point_of(path: &Path, dev: u64) -> PathBuf {
    let mut mount = path;
    for ancestor in path.ancestors().skip(1) {
        match std::fs::metadata(ancestor) {
            Ok(meta) if FileStat::of(&meta).dev == dev => mount = ancestor,
            _ => break,
        }
    }
    mount.to_path_buf()
}

/// Whether `mount` is on the boot device (old cache `is_boot_mount`).
fn on_boot_device(mount: &Path) -> bool {
    match (std::fs::metadata(mount), std::fs::metadata("/")) {
        (Ok(a), Ok(b)) => FileStat::of(&a).dev == FileStat::of(&b).dev,
        _ => false,
    }
}

#[cfg(target_os = "macos")]
pub(super) use macos::*;

#[cfg(target_os = "linux")]
pub(super) use linux::*;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(super) use other::*;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    /// Where the boot Data volume is mounted.
    pub(in super::super) const DATA_VOLUME: &str = "/System/Volumes/Data";

    fn statfs(path: &Path) -> io::Result<libc::statfs> {
        let c = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // SAFETY: `statfs` is plain old data, valid when zeroed; `c` is a
        // NUL-terminated path and `buf` a valid out-pointer.
        let mut buf: libc::statfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statfs(c.as_ptr(), &mut buf) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(buf)
    }

    fn field(chars: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = chars
            .iter()
            .take_while(|c| **c != 0)
            .map(|c| c.to_ne_bytes()[0])
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// Cheap per-call tag naming what is mounted on a device now, so a
    /// device number reused by a different mount isn't served a stale memo
    /// entry.
    pub(in super::super) fn memo_tag(path: &Path, _dev: u64) -> io::Result<String> {
        let b = statfs(path)?;
        Ok(format!(
            "{}\0{}",
            field(&b.f_mntonname),
            field(&b.f_mntfromname)
        ))
    }

    pub(in super::super) fn fs_info(path: &Path, dev: u64) -> io::Result<FsInfo> {
        let b = statfs(path)?;
        let mount_point = mount_point_of(path, dev);
        Ok(FsInfo {
            boot: on_boot_device(&mount_point),
            mount_point,
            fstype: field(&b.f_fstypename),
            source: field(&b.f_mntfromname),
            fs_root: "/".into(),
        })
    }

    /// Filesystem UUID of a local volume, exactly as the old cache chose
    /// it: the boot device uses the Data volume's UUID (the sealed system
    /// volume gets a new UUID with every macOS update), falling back to the
    /// mount's own `diskutil` UUID.
    pub(in super::super) fn local_volume_uuid(info: &FsInfo) -> Option<String> {
        let data_uuid = if info.boot {
            diskutil_volume_uuid(Path::new(DATA_VOLUME))
        } else {
            None
        };
        data_uuid.or_else(|| diskutil_volume_uuid(&info.mount_point))
    }

    /// "Volume UUID" from `diskutil info <mount>`.
    fn diskutil_volume_uuid(mount: &Path) -> Option<String> {
        let output = std::process::Command::new("diskutil")
            .arg("info")
            .arg(mount)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_diskutil_volume_uuid(&String::from_utf8_lossy(&output.stdout))
    }

    /// The first non-empty "Volume UUID:" line, trimmed (old cache rule).
    pub(in super::super) fn parse_diskutil_volume_uuid(text: &str) -> Option<String> {
        text.lines()
            .filter_map(|l| l.trim().strip_prefix("Volume UUID:"))
            .map(str::trim)
            .find(|u| !u.is_empty())
            .map(str::to_string)
    }

    /// Candidate mount roots for `resolve`: `/` and the folders in
    /// `/Volumes` (symlinks, like `/Volumes/Macintosh HD -> /`, skipped).
    pub(in super::super) fn mount_roots() -> Vec<PathBuf> {
        let mut roots = vec![PathBuf::from("/")];
        if let Ok(entries) = std::fs::read_dir("/Volumes") {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|t| t.is_dir()) {
                    roots.push(entry.path());
                }
            }
        }
        roots
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::super::source::{choose_mount, parse_mountinfo, MountInfoEntry};
    use super::*;

    const PSEUDO_FS: &[&str] = &[
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "cgroup",
        "cgroup2",
        "securityfs",
        "debugfs",
        "tracefs",
        "pstore",
        "bpf",
        "mqueue",
        "hugetlbfs",
        "configfs",
        "fusectl",
        "autofs",
        "binfmt_misc",
        "rpc_pipefs",
        "nsfs",
        "efivarfs",
        "ramfs",
        "squashfs",
    ];

    fn mountinfo() -> io::Result<Vec<MountInfoEntry>> {
        let bytes = std::fs::read("/proc/self/mountinfo")?;
        Ok(parse_mountinfo(&String::from_utf8_lossy(&bytes)))
    }

    /// Reading mountinfo per call is too costly; the memo is per device.
    pub(in super::super) fn memo_tag(_path: &Path, _dev: u64) -> io::Result<String> {
        Ok(String::new())
    }

    pub(in super::super) fn fs_info(path: &Path, dev: u64) -> io::Result<FsInfo> {
        let entries = match mountinfo() {
            Ok(e) => e,
            Err(_) => {
                let mount_point = mount_point_of(path, dev);
                return Ok(FsInfo {
                    boot: on_boot_device(&mount_point),
                    mount_point,
                    fstype: String::new(),
                    source: String::new(),
                    fs_root: "/".into(),
                });
            }
        };
        let e = choose_mount(&entries, path, dev).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no mount holds {}", path.display()),
            )
        })?;
        Ok(FsInfo {
            boot: on_boot_device(&e.mount_point),
            mount_point: e.mount_point.clone(),
            fstype: e.fstype.clone(),
            source: e.source.clone(),
            fs_root: e.fs_root.clone(),
        })
    }

    /// The UUID under `/dev/disk/by-uuid` that points at the mount source.
    pub(in super::super) fn local_volume_uuid(info: &FsInfo) -> Option<String> {
        if !info.source.starts_with("/dev/") {
            return None;
        }
        let target = std::fs::canonicalize(&info.source).ok()?;
        std::fs::read_dir("/dev/disk/by-uuid")
            .ok()?
            .flatten()
            .find(|e| std::fs::canonicalize(e.path()).ok().as_ref() == Some(&target))
            .and_then(|e| e.file_name().to_str().map(str::to_string))
    }

    /// Every real (non-pseudo) mount point.
    pub(in super::super) fn mount_roots() -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = mountinfo()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| !PSEUDO_FS.contains(&e.fstype.as_str()))
            .map(|e| e.mount_point)
            .collect();
        if roots.is_empty() {
            roots.push(PathBuf::from("/"));
        }
        roots
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod other {
    use super::*;

    pub(in super::super) fn memo_tag(_path: &Path, _dev: u64) -> io::Result<String> {
        Ok(String::new())
    }

    pub(in super::super) fn fs_info(path: &Path, dev: u64) -> io::Result<FsInfo> {
        let mount_point = mount_point_of(path, dev);
        Ok(FsInfo {
            boot: on_boot_device(&mount_point),
            mount_point,
            fstype: String::new(),
            source: String::new(),
            fs_root: "/".into(),
        })
    }

    pub(in super::super) fn local_volume_uuid(_info: &FsInfo) -> Option<String> {
        None
    }

    pub(in super::super) fn mount_roots() -> Vec<PathBuf> {
        vec![PathBuf::from("/")]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev_of(p: &Path) -> u64 {
        FileStat::of(&std::fs::metadata(p).unwrap()).dev
    }

    #[test]
    fn root_is_its_own_mount_and_boot() {
        let info = fs_info(Path::new("/"), dev_of(Path::new("/"))).unwrap();
        assert_eq!(info.mount_point, PathBuf::from("/"));
        assert!(info.boot);
        assert_eq!(
            mount_point_of(Path::new("/"), dev_of(Path::new("/"))),
            PathBuf::from("/")
        );
    }

    #[test]
    fn temp_dir_mount_is_an_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        let info = fs_info(&path, dev_of(&path)).unwrap();
        assert!(path.starts_with(&info.mount_point), "{info:?}");
        assert!(!mount_roots().is_empty());
    }

    #[test]
    fn walk_up_stops_at_device_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::fs::canonicalize(dir.path()).unwrap();
        // A device id nothing has: the path itself is the "mount point".
        assert_eq!(mount_point_of(&path, u64::MAX), path);
        let m = mount_point_of(&path, dev_of(&path));
        assert!(path.starts_with(&m));
        assert_eq!(dev_of(&m), dev_of(&path));
        if let Some(parent) = m.parent() {
            assert_ne!(dev_of(parent), dev_of(&path), "walk-up stopped early");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn missing_path_is_an_error() {
        assert!(fs_info(Path::new("/definitely/not/here/dedupe2"), 0).is_err());
        assert!(memo_tag(Path::new("/definitely/not/here/dedupe2"), 0).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_diskutil_parsing() {
        let text = "   Device Identifier:         disk3s5\n   Volume Name:               Data\n\n   Volume UUID:               614DE387-3067-4935-8BE1-AEA17A1564BD\n   Disk / Partition UUID:     614DE387-3067-4935-8BE1-AEA17A1564BD\n";
        assert_eq!(
            parse_diskutil_volume_uuid(text).as_deref(),
            Some("614DE387-3067-4935-8BE1-AEA17A1564BD")
        );
        assert_eq!(parse_diskutil_volume_uuid("Volume UUID:   \n"), None);
        assert_eq!(parse_diskutil_volume_uuid(""), None);
        assert_eq!(
            parse_diskutil_volume_uuid("Disk / Partition UUID: X\n"),
            None
        );
    }
}
