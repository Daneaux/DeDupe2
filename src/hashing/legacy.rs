//! Import of the old scan cache (the bincode snapshot at
//! `~/Library/Caches/dedupe2/scan-cache.bin`, format version 6), so work
//! already done is never repeated.
//!
//! The snapshot is a tree: volume key → path components → file entry. Its
//! 64 KB and full seahash values are identical to what [`super::extract`]
//! computes today, so they carry over as-is, validated like any stored
//! result by size and mtime.
//!
//! Volume keys:
//! - `vol:<uuid>` keys are the same strings [`super::identity`] produces,
//!   and import directly, mounted or not;
//! - `mount:<mount point>` keys (network shares, volumes without a UUID)
//!   import only while that mount point is mounted, under the volume id the
//!   share has now; otherwise they wait for a later run;
//! - the `legacy` branch holds absolute paths from very old snapshots, and
//!   imports entries whose files still exist.
//!
//! Each key is marked done in the store once imported, so later runs only
//! load the snapshot while something is still pending.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::extract::ShallowRecord;
use super::identity::{normalize_rel_path, FileRef, FileStat, Identity, VolumeId};
use super::store::{DecodedRecord, ImportStats, LegacyEntry, Store};
use crate::exif::CreationDate;
use crate::image_reader::Phash;

/// The only snapshot version imported (the last one the old cache wrote).
pub const SUPPORTED_VERSION: u32 = 6;

/// Branch of very old snapshots keyed by absolute path components.
const LEGACY_BRANCH: &str = "legacy";

// ---- the v6 on-disk shape (field order matters for bincode) -------------

#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct PixelKeyV6 {
    pub width: usize,
    pub height: usize,
    pub cpp: usize,
    pub hash: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct FileEntryV6 {
    pub size: u64,
    pub mtime: Option<SystemTime>,
    pub dev: u64,
    pub shallow: Option<(u64, bool)>,
    pub full_bytes: Option<u64>,
    pub full_content: Option<u64>,
    pub pixel: Option<PixelKeyV6>,
    pub phash: Option<Phash>,
    pub chroma: Option<u8>,
    pub dhash: Option<u64>,
    pub date: Option<CreationDate>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct DirNodeV6 {
    pub children: HashMap<OsString, DirNodeV6>,
    pub files: HashMap<OsString, FileEntryV6>,
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct StatsV6 {
    pub files: usize,
    pub reused: usize,
    pub computed: usize,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct SnapshotV6 {
    pub version: u32,
    pub root: DirNodeV6,
    pub stats: StatsV6,
}

// ---- import --------------------------------------------------------------

/// What an import did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LegacyReport {
    /// Volume keys imported in this run.
    pub imported_keys: Vec<String>,
    /// Keys waiting for their volume to be mounted.
    pub pending_keys: Vec<String>,
    /// Keys imported by an earlier run.
    pub already_done: usize,
    pub stats: ImportStats,
    /// Why the snapshot wasn't used, when it wasn't.
    pub skipped: Option<String>,
}

#[derive(Debug)]
pub enum LegacyError {
    Io(std::io::Error),
    Store(super::store::StoreError),
}

impl std::fmt::Display for LegacyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for LegacyError {}

impl From<super::store::StoreError> for LegacyError {
    fn from(e: super::store::StoreError) -> Self {
        Self::Store(e)
    }
}

/// Import the old snapshot at `path` into `store`. A missing file is not an
/// error (nothing to import); an unreadable or unsupported one is reported
/// in [`LegacyReport::skipped`] and left untouched.
pub fn import_snapshot(
    path: &Path,
    store: &Store,
    identity: &Identity,
) -> Result<LegacyReport, LegacyError> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(LegacyReport::default()),
        Err(e) => return Err(LegacyError::Io(e)),
    };
    let snapshot = match parse(&data) {
        Ok(snapshot) => snapshot,
        Err(why) => {
            return Ok(LegacyReport {
                skipped: Some(why),
                ..LegacyReport::default()
            })
        }
    };
    import_tree(snapshot.root, store, &|key| resolve_key(key, identity))
}

/// Decode a snapshot, refusing other versions and corrupt data.
pub(crate) fn parse(data: &[u8]) -> Result<SnapshotV6, String> {
    let (version,): (u32,) =
        bincode::deserialize(data).map_err(|e| format!("not a scan-cache snapshot: {e}"))?;
    if version != SUPPORTED_VERSION {
        return Err(format!(
            "snapshot version {version} is not importable (only version {SUPPORTED_VERSION})"
        ));
    }
    bincode::deserialize(data).map_err(|e| format!("corrupt scan-cache snapshot: {e}"))
}

/// Where an old volume key's files live now.
pub(crate) enum KeyTarget {
    /// Import under this volume; paths are relative to it.
    Volume(VolumeId),
    /// The `legacy` branch: components form absolute paths, named one by
    /// one.
    Absolute,
    /// Not resolvable now; try again on a later run.
    Pending,
}

fn resolve_key(key: &str, identity: &Identity) -> KeyTarget {
    if key == LEGACY_BRANCH {
        return KeyTarget::Absolute;
    }
    if key.starts_with("vol:") {
        return KeyTarget::Volume(VolumeId::new(key));
    }
    if let Some(mount) = key.strip_prefix("mount:") {
        let mount = Path::new(mount);
        if mount.is_dir() {
            if let Ok(file) = identity.name(mount) {
                // Only when the mount point is that volume's root.
                if file.rel_path.is_empty() {
                    return KeyTarget::Volume(file.volume);
                }
            }
        }
        return KeyTarget::Pending;
    }
    KeyTarget::Pending
}

/// Import every not-yet-imported key of `root`, using `resolve` to place
/// each key.
pub(crate) fn import_tree(
    root: DirNodeV6,
    store: &Store,
    resolve: &dyn Fn(&str) -> KeyTarget,
) -> Result<LegacyReport, LegacyError> {
    let mut report = LegacyReport::default();
    let mut keys: Vec<(OsString, DirNodeV6)> = root.children.into_iter().collect();
    keys.sort_by(|a, b| a.0.cmp(&b.0));

    for (key, node) in keys {
        let key = key.to_string_lossy().into_owned();
        if store.legacy_done(&key)? {
            report.already_done += 1;
            continue;
        }
        let entries = match resolve(&key) {
            KeyTarget::Volume(volume) => {
                let mut out = Vec::new();
                collect(&node, &mut Vec::new(), &mut |components, entry| {
                    let rel: PathBuf = components.iter().collect();
                    if let Some(rel_path) = normalize_rel_path(&rel) {
                        out.push(convert(
                            FileRef {
                                volume: volume.clone(),
                                rel_path,
                            },
                            entry,
                        ));
                    }
                });
                out
            }
            KeyTarget::Absolute => {
                let identity = Identity::new();
                let mut out = Vec::new();
                collect(&node, &mut Vec::new(), &mut |components, entry| {
                    let mut abs = PathBuf::from("/");
                    abs.extend(components);
                    if abs.is_file() {
                        if let Ok(file) = identity.name(&abs) {
                            out.push(convert(file, entry));
                        }
                    }
                });
                out
            }
            KeyTarget::Pending => {
                report.pending_keys.push(key);
                continue;
            }
        };
        let stats = store.import_legacy(entries)?;
        report.stats.imported += stats.imported;
        report.stats.skipped_existing += stats.skipped_existing;
        report.stats.contents_linked += stats.contents_linked;
        store.mark_legacy_done(&key)?;
        report.imported_keys.push(key);
    }
    Ok(report)
}

/// Depth-first over a branch, calling `visit` with the components below the
/// key and each file entry.
fn collect(
    node: &DirNodeV6,
    prefix: &mut Vec<OsString>,
    visit: &mut dyn FnMut(&[OsString], &FileEntryV6),
) {
    for (name, entry) in &node.files {
        prefix.push(name.clone());
        visit(prefix, entry);
        prefix.pop();
    }
    for (name, child) in &node.children {
        prefix.push(name.clone());
        collect(child, prefix, visit);
        prefix.pop();
    }
}

/// One old entry as an import record. The old 64 KB fallback for
/// undecodable files hashed the whole file and isn't comparable with
/// today's, so only decoded 64 KB hashes carry over; old pixel keys are
/// dropped.
fn convert(file: FileRef, entry: &FileEntryV6) -> LegacyEntry {
    let mtime_ns = entry
        .mtime
        .and_then(|t| match t.duration_since(std::time::UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).ok(),
            Err(e) => i64::try_from(e.duration().as_nanos()).ok().map(|n| -n),
        });
    LegacyEntry {
        file,
        stat: FileStat {
            size: entry.size,
            mtime_ns,
            file_id: None,
            dev: entry.dev,
        },
        shallow: entry
            .shallow
            .filter(|(_, decoded)| *decoded)
            .map(|(hash, decoded)| ShallowRecord { hash, decoded }),
        bytes_sea: entry.full_bytes,
        image_sea: entry.full_content,
        capture_date: entry.date.as_ref().map(|date| match date {
            CreationDate::DateCreated(s) => Some(s.clone()),
            CreationDate::Unknown => None,
        }),
        decoded: entry.phash.map(|phash| DecodedRecord {
            phash,
            chroma: entry.chroma,
            dhash: entry.dhash,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hashing::store::LocationState;

    fn fixture_bytes() -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-cache-v6.bin"),
        )
        .unwrap()
    }

    fn by_name<'a>(
        rows: &'a [super::super::store::LocationRow],
        name: &str,
    ) -> &'a super::super::store::LocationRow {
        rows.iter()
            .find(|r| r.file.rel_path.ends_with(name))
            .unwrap_or_else(|| panic!("no row for {name}: {rows:?}"))
    }

    /// The snapshot written by the old cache code imports with every layer.
    #[test]
    fn the_real_v6_snapshot_imports_every_layer() {
        let snapshot = parse(&fixture_bytes()).unwrap();
        assert_eq!(snapshot.version, SUPPORTED_VERSION);
        let keys: Vec<String> = snapshot
            .root
            .children
            .keys()
            .map(|k| k.to_string_lossy().into_owned())
            .collect();
        assert_eq!(keys.len(), 1);
        assert!(keys[0].starts_with("vol:"), "{keys:?}");

        let store = Store::open_in_memory().unwrap();
        let report = import_tree(snapshot.root, &store, &|key| {
            KeyTarget::Volume(VolumeId::new(key))
        })
        .unwrap();
        assert_eq!(report.imported_keys, keys);
        assert_eq!(report.stats.imported, 3);
        assert_eq!(report.stats.contents_linked, 1);

        let volume = VolumeId::new(&keys[0]);
        let rows = store.locations_under(&volume, "").unwrap();
        assert_eq!(rows.len(), 3);

        let a = by_name(&rows, "2020/07-30 trip/a.jpg");
        assert_eq!(a.state, LocationState::Present);
        assert!(a.shallow.is_some_and(|s| s.decoded));
        assert_eq!(a.stat.size, 376_980);
        assert!(a.stat.mtime_ns.is_some());
        assert_eq!(
            a.capture_date,
            Some(Some("2022-08-17T19:33:47-07:00".to_string()))
        );
        let decoded = a.decoded.unwrap();
        assert_eq!(decoded.chroma, Some(17));
        assert_eq!(decoded.dhash, Some(0xFFFF_0000_1234_5678));
        let content = store.content(a.content.unwrap()).unwrap().unwrap();
        assert_eq!(content.size, 376_980);
        assert!(
            content.bytes.is_none(),
            "no BLAKE3 until the file is read again"
        );
        assert!(content.image_sea.is_some());

        // The accented name is stored NFC, whatever the snapshot held.
        let b = rows
            .iter()
            .find(|r| r.file.rel_path.ends_with("b.jpg"))
            .unwrap();
        assert!(
            b.file.rel_path.ends_with("Caf\u{e9} b.jpg"),
            "{:?}",
            b.file.rel_path
        );
        assert_eq!(b.shallow, a.shallow, "same bytes, same 64 KB hash");
        assert!(b.content.is_none(), "no full hash was cached for it");

        // The old fallback hash for undecodable files is not comparable.
        let c = by_name(&rows, "undecodable.jpg");
        assert_eq!(c.shallow, None);
        assert_eq!(
            c.capture_date,
            Some(None),
            "a cached Unknown date carries over"
        );
    }

    #[test]
    fn importing_twice_changes_nothing() {
        let store = Store::open_in_memory().unwrap();
        let resolve = |key: &str| KeyTarget::Volume(VolumeId::new(key));
        let first = import_tree(parse(&fixture_bytes()).unwrap().root, &store, &resolve).unwrap();
        let second = import_tree(parse(&fixture_bytes()).unwrap().root, &store, &resolve).unwrap();
        assert_eq!(first.imported_keys.len(), 1);
        assert!(second.imported_keys.is_empty());
        assert_eq!(second.already_done, 1);
        assert_eq!(second.stats, ImportStats::default());
    }

    fn snapshot_bytes(version: u32, root: DirNodeV6) -> Vec<u8> {
        bincode::serialize(&SnapshotV6 {
            version,
            root,
            stats: StatsV6::default(),
        })
        .unwrap()
    }

    fn branch(files: &[(&str, FileEntryV6)]) -> DirNodeV6 {
        let mut node = DirNodeV6::default();
        for (name, entry) in files {
            node.files.insert(OsString::from(name), entry.clone());
        }
        node
    }

    fn entry(size: u64) -> FileEntryV6 {
        FileEntryV6 {
            size,
            mtime: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000)),
            shallow: Some((42, true)),
            full_bytes: Some(7),
            ..FileEntryV6::default()
        }
    }

    #[test]
    fn other_versions_and_garbage_are_refused() {
        assert!(parse(&snapshot_bytes(5, DirNodeV6::default())).is_err());
        assert!(parse(&snapshot_bytes(7, DirNodeV6::default())).is_err());
        assert!(parse(b"garbage").is_err());
        assert!(parse(&[]).is_err());
        let mut truncated = fixture_bytes();
        truncated.truncate(truncated.len() / 2);
        assert!(parse(&truncated).is_err());
    }

    #[test]
    fn a_missing_or_unsupported_snapshot_imports_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory().unwrap();
        let identity = Identity::new();

        let report = import_snapshot(&dir.path().join("none.bin"), &store, &identity).unwrap();
        assert_eq!(report, LegacyReport::default());

        let old = dir.path().join("old.bin");
        std::fs::write(&old, snapshot_bytes(4, DirNodeV6::default())).unwrap();
        let report = import_snapshot(&old, &store, &identity).unwrap();
        assert!(report.skipped.unwrap().contains("version 4"));
        assert!(old.exists(), "an unusable snapshot is left alone");
    }

    #[test]
    fn unmounted_share_keys_wait_for_a_later_run() {
        let mut root = DirNodeV6::default();
        root.children.insert(
            OsString::from("mount:/Volumes/definitely-not-mounted-dedupe2"),
            branch(&[("a.jpg", entry(10))]),
        );
        let store = Store::open_in_memory().unwrap();
        let identity = Identity::new();
        let report = import_tree(root, &store, &|key| resolve_key(key, &identity)).unwrap();
        assert_eq!(
            report.pending_keys,
            vec!["mount:/Volumes/definitely-not-mounted-dedupe2".to_string()]
        );
        assert!(report.imported_keys.is_empty());
        assert!(!store
            .legacy_done("mount:/Volumes/definitely-not-mounted-dedupe2")
            .unwrap());
    }

    #[test]
    fn a_mounted_volume_root_resolves_but_a_plain_folder_does_not() {
        let identity = Identity::new();
        assert!(matches!(
            resolve_key("mount:/", &identity),
            KeyTarget::Volume(_)
        ));
        let dir = tempfile::tempdir().unwrap();
        let key = format!("mount:{}", dir.path().display());
        assert!(
            matches!(resolve_key(&key, &identity), KeyTarget::Pending),
            "a folder that isn't a volume root must not absorb entries"
        );
        assert!(
            matches!(resolve_key("vol:ABC", &identity), KeyTarget::Volume(v) if v.as_str() == "vol:ABC")
        );
        assert!(matches!(
            resolve_key("legacy", &identity),
            KeyTarget::Absolute
        ));
        assert!(matches!(
            resolve_key("something-else", &identity),
            KeyTarget::Pending
        ));
    }

    #[test]
    fn absolute_entries_import_only_while_the_file_exists() {
        let dir = tempfile::tempdir().unwrap();
        let present = dir.path().join("present.jpg");
        std::fs::write(&present, b"x").unwrap();
        let canonical = std::fs::canonicalize(&present).unwrap();

        // Build the legacy branch: absolute components of both paths.
        let mut legacy = DirNodeV6::default();
        for (path, size) in [
            (canonical.clone(), 1u64),
            (canonical.with_file_name("gone.jpg"), 2),
        ] {
            let mut node = &mut legacy;
            let comps: Vec<OsString> = path
                .components()
                .skip(1)
                .map(|c| c.as_os_str().to_os_string())
                .collect();
            for c in &comps[..comps.len() - 1] {
                node = node.children.entry(c.clone()).or_default();
            }
            node.files
                .insert(comps.last().unwrap().clone(), entry(size));
        }
        let mut root = DirNodeV6::default();
        root.children.insert(OsString::from(LEGACY_BRANCH), legacy);

        let store = Store::open_in_memory().unwrap();
        let report = import_tree(root, &store, &|_| KeyTarget::Absolute).unwrap();
        assert_eq!(report.stats.imported, 1, "{report:?}");

        let file = Identity::new().name(&canonical).unwrap();
        let row = store.location(&file).unwrap().unwrap();
        assert_eq!(row.stat.size, 1);
    }

    #[test]
    fn imported_rows_never_overwrite_fresher_ones() {
        let volume = VolumeId::new("vol:TEST");
        let file = FileRef {
            volume: volume.clone(),
            rel_path: "a.jpg".into(),
        };
        let store = Store::open_in_memory().unwrap();
        let fresh = FileStat {
            size: 99,
            mtime_ns: Some(5),
            file_id: None,
            dev: 1,
        };
        store.observe(&file, &fresh).unwrap();

        let mut root = DirNodeV6::default();
        root.children
            .insert(OsString::from("vol:TEST"), branch(&[("a.jpg", entry(10))]));
        let report =
            import_tree(root, &store, &|key| KeyTarget::Volume(VolumeId::new(key))).unwrap();
        assert_eq!(report.stats.skipped_existing, 1);
        assert_eq!(store.location(&file).unwrap().unwrap().stat.size, 99);
    }
}

#[cfg(test)]
mod compatibility {
    use super::*;

    /// The values the old cache stored for image1.JPG are exactly what the
    /// new extractor computes, so imported results are reused, not redone.
    #[test]
    fn imported_hashes_equal_the_new_extractor() {
        let data = std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-cache-v6.bin"),
        )
        .unwrap();
        let store = Store::open_in_memory().unwrap();
        import_tree(parse(&data).unwrap().root, &store, &|key| {
            KeyTarget::Volume(VolumeId::new(key))
        })
        .unwrap();
        let volume = store.roots().unwrap();
        assert!(volume.is_empty());
        let key = parse(&data)
            .unwrap()
            .root
            .children
            .keys()
            .next()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let rows = store.locations_under(&VolumeId::new(key), "").unwrap();
        let a = rows
            .iter()
            .find(|r| r.file.rel_path.ends_with("2020/07-30 trip/a.jpg"))
            .unwrap();

        let image =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/TestImages/jpg-exif-mod/image1.JPG");
        let fresh = crate::hashing::extract::full(&image).unwrap();
        assert_eq!(a.shallow, Some(fresh.shallow));
        let content = store.content(a.content.unwrap()).unwrap().unwrap();
        assert_eq!(content.bytes_sea, fresh.bytes_sea);
        assert_eq!(content.image_sea, fresh.image_sea);
        assert_eq!(content.size, fresh.size);
    }
}
