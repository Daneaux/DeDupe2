//! Turning directories into snapshots of their media files.
//!
//! This module owns discovery and cheap stat metadata; the shallow hashes
//! come from the hashing service, so a file already hashed (by any tab, in
//! any earlier run) is not read again. Comparison consumes the resulting
//! [`TreeSnapshot`]s and only groups hashes; it never walks or hashes a
//! tree itself. Date extraction is a separate, slower pass, so a fast scan
//! does not pay for EXIF.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::hashing::HashService;
use crate::image_reader::{collect_image_files, ImageReaderError};
use crate::Progress;

/// One media file as discovered by a fast scan.
#[derive(Debug, Clone)]
pub struct ScannedFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<SystemTime>,
    /// The shallow hash: the first 64 KB of encoded image data (see
    /// [`crate::hashing::ShallowRecord`]).
    pub hash: u64,
    /// Whether the format was recognized and `hash` covers image data. An
    /// unrecognized file hashes its raw bytes; an unreadable one has no
    /// hash at all (`hash` 0). Either way it is `false`, and the file is
    /// reported, never grouped.
    pub decoded: bool,
}

/// What a scan did: how many files it found, how many shallow hashes came
/// from the database, how many had to be read, and how many could not be
/// decoded (unrecognized or unreadable).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ScanStats {
    pub files: usize,
    pub reused: usize,
    pub computed: usize,
    pub unreadable: usize,
}

/// The scan of one tree, self-contained: the root, every discovered media
/// file with its metadata and shallow hash, when it was scanned, and what
/// the scan did. Comparison and other passes take this as input.
#[derive(Debug, Clone)]
pub struct TreeSnapshot {
    pub root: PathBuf,
    pub files: Vec<ScannedFile>,
    pub scanned_at: SystemTime,
    pub stats: ScanStats,
}

impl TreeSnapshot {
    pub fn decoded(&self) -> impl Iterator<Item = &ScannedFile> {
        self.files.iter().filter(|file| file.decoded)
    }
}

/// Scan one tree.
pub fn scan_tree(
    root: &Path,
    hashing: &HashService,
    progress: Progress,
) -> Result<TreeSnapshot, ImageReaderError> {
    let mut trees = scan_trees(&[root.to_path_buf()], hashing, progress)?;
    Ok(trees.remove(0))
}

/// Scan several trees in one pass so progress covers all of them and each
/// file is asked for once. Snapshots come back in root order.
pub fn scan_trees(
    roots: &[PathBuf],
    hashing: &HashService,
    progress: Progress,
) -> Result<Vec<TreeSnapshot>, ImageReaderError> {
    let mut owners: Vec<usize> = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for (index, root) in roots.iter().enumerate() {
        // A share the NAS has hashed: take its results first, so unchanged
        // files cost no reads over the network.
        hashing.use_share_results(root);
        for path in collect_image_files(root)? {
            owners.push(index);
            paths.push(path);
        }
    }

    let shallow = hashing.shallow_batch(&paths, progress);

    let now = SystemTime::now();
    let mut trees: Vec<TreeSnapshot> = roots
        .iter()
        .map(|root| TreeSnapshot {
            root: root.clone(),
            files: Vec::new(),
            scanned_at: now,
            stats: ScanStats::default(),
        })
        .collect();

    // `shallow_batch` keeps input order, so files stay sorted per root
    // (`collect_image_files` sorts) and snapshots keep the caller's order.
    for ((index, path), result) in owners.into_iter().zip(paths).zip(shallow) {
        let tree = &mut trees[index];
        let (size, modified, hash, decoded) = match result {
            Ok(found) => {
                if found.reused {
                    tree.stats.reused += 1;
                } else {
                    tree.stats.computed += 1;
                }
                let modified = found.located.stat.mtime_ns.and_then(|ns| {
                    let ns = u64::try_from(ns).ok()?;
                    SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_nanos(ns))
                });
                (
                    found.located.stat.size,
                    modified,
                    found.record.hash,
                    found.record.decoded,
                )
            }
            Err(e) => {
                tracing::debug!("unreadable: {}: {e}", path.display());
                let meta = std::fs::metadata(&path).ok();
                let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let modified = meta.as_ref().and_then(|m| m.modified().ok());
                (size, modified, 0, false)
            }
        };
        tree.stats.files += 1;
        if !decoded {
            tree.stats.unreadable += 1;
        }
        tree.files.push(ScannedFile {
            path,
            size,
            modified,
            hash,
            decoded,
        });
    }

    Ok(trees)
}
