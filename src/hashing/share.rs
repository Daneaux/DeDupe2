//! Using a share's own hash database (issue 3, WP2).
//!
//! The Synology hasher (`dedupe2-hasher`) runs on the NAS and stores its
//! results in `<share>/.dedupe2/hashes.sqlite`, naming files exactly as the
//! Mac does (`share:<uuid>` + path relative to the share root). Before a
//! scan reads files on such a share, [`HashService::use_share_results`]
//! imports the results for files the Mac sees unchanged, so they cost no
//! reads over the network.
//!
//! # Matching rule
//!
//! A share row is imported only when the file exists on the Mac, is a
//! regular file, has the same size, and its mtime is within a tolerance
//! of the share's (default [`DEFAULT_MTIME_TOLERANCE`], ±1 s: SMB may
//! report coarser timestamps than the NAS's own `stat`). The Mac's own
//! stat is stored, so every later change check uses the Mac's view with
//! exact equality, as for any other file.
//!
//! # Safety
//!
//! The share database is opened read-only and immutable (no locks, no
//! `-wal`/`-shm`/`-journal` files): it is never written. It is skipped
//! while the hasher is writing it (a `-wal` or `-journal` file next to it,
//! or a size/mtime change during the read), when it records another share
//! id than the Mac sees, or when it can't be read (with a warning). It is
//! imported again only when its size or mtime changes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rayon::prelude::*;

use super::identity::{normalize_rel_path, path_below, FileRef, FileStat, MARKER_DIR};
use super::store::{read_share_db, ShareEntry, ShareImportStats, ShareRow, ShareStamp};
use super::HashService;

/// The share database's file name inside `<share>/.dedupe2/`.
pub const SHARE_DB_FILE: &str = "hashes.sqlite";

/// How far apart the share's and the Mac's mtimes may be for a share row
/// to be used. Verify against the real NAS (issue 3, "mtime agreement").
pub const DEFAULT_MTIME_TOLERANCE: Duration = Duration::from_secs(1);

/// `<root>/.dedupe2/hashes.sqlite`.
pub fn share_db_path(root: &Path) -> PathBuf {
    root.join(MARKER_DIR).join(SHARE_DB_FILE)
}

/// What [`HashService::use_share_results`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareImport {
    /// The folder isn't on a marked share (`share:<uuid>`).
    NotAShare,
    /// The share has no hash database.
    NoDatabase,
    /// This database was already imported for this folder.
    Unchanged,
    /// The hasher seems to be writing the database right now; try later.
    Busy(String),
    /// The database was not used (wrong share id, unreadable, corrupt);
    /// the reason is also logged as a warning.
    Ignored(String),
    Imported(ShareImportReport),
}

/// Counts of one import.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShareImportReport {
    /// Share rows under the folder.
    pub rows: usize,
    /// Rows whose file the Mac sees with the same size and mtime.
    pub matched: usize,
    /// Rows whose file differs on the Mac (size, mtime beyond tolerance,
    /// not a regular file): left for the Mac to hash.
    pub changed: usize,
    /// Rows whose file the Mac can't find.
    pub missing: usize,
    /// What the store did with the matched rows.
    pub stored: ShareImportStats,
}

/// Whether two mtimes (ns since the epoch) agree within `tolerance`.
/// Unknown mtimes never agree.
pub fn mtimes_agree(a: Option<i64>, b: Option<i64>, tolerance: Duration) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            (i128::from(a) - i128::from(b)).unsigned_abs() <= tolerance.as_nanos()
        }
        _ => false,
    }
}

fn stamp_of(path: &Path) -> std::io::Result<ShareStamp> {
    let stat = FileStat::of(&fs::metadata(path)?);
    Ok(ShareStamp {
        size: stat.size,
        mtime_ns: stat.mtime_ns,
    })
}

/// `<db>-<suffix>`.
fn sibling(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

enum RowMatch {
    Matched(Box<ShareEntry>),
    Changed,
    Missing,
}

impl HashService {
    /// Import the share's own results for `root` (a folder about to be
    /// scanned) with the default mtime tolerance. See the module docs.
    pub fn use_share_results(&self, root: &Path) -> ShareImport {
        self.use_share_results_with(root, DEFAULT_MTIME_TOLERANCE)
    }

    /// [`HashService::use_share_results`] with an explicit mtime tolerance.
    pub fn use_share_results_with(&self, root: &Path, tolerance: Duration) -> ShareImport {
        let outcome = self.import_share_results(root, tolerance);
        match &outcome {
            ShareImport::Ignored(why) | ShareImport::Busy(why) => {
                tracing::warn!("share results for {}: {why}", root.display())
            }
            ShareImport::Imported(report) => {
                tracing::info!("share results for {}: {report:?}", root.display())
            }
            _ => {}
        }
        outcome
    }

    fn import_share_results(&self, root: &Path, tolerance: Duration) -> ShareImport {
        let ignored = |why: String| ShareImport::Ignored(why);
        let (volume, share_root) = match self.identity().volume_root(root) {
            Ok(Some(found)) => found,
            Ok(None) => return ShareImport::NotAShare,
            Err(e) => return ignored(format!("can't name {}: {e}", root.display())),
        };
        if let Err(e) = self.store().record_volume(&volume, &share_root) {
            tracing::warn!("Cannot record volume sighting: {e}");
        }
        if !volume.as_str().starts_with("share:") {
            return ShareImport::NotAShare;
        }
        let db = share_db_path(&share_root);
        let stamp = match stamp_of(&db) {
            Ok(stamp) => stamp,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return ShareImport::NoDatabase,
            Err(e) => return ignored(format!("{}: {e}", db.display())),
        };
        let prefix = match self.identity().locate(root) {
            Ok(located) => located.file.rel_path,
            Err(e) => return ignored(format!("can't name {}: {e}", root.display())),
        };
        match self.store().share_import_done(&volume, &prefix, stamp) {
            Ok(true) => return ShareImport::Unchanged,
            Ok(false) => {}
            Err(e) => return ignored(e.to_string()),
        }
        for suffix in ["-wal", "-journal"] {
            if sibling(&db, suffix).exists() {
                return ShareImport::Busy(format!(
                    "{} has a {suffix} file: the hasher is running (or was interrupted)",
                    db.display()
                ));
            }
        }
        let share = match read_share_db(&db, &prefix) {
            Ok(share) => share,
            Err(e) => return ignored(format!("can't read {}: {e}", db.display())),
        };
        if share.share_id != volume {
            return ignored(format!(
                "{} belongs to {}, but this share is {}",
                db.display(),
                share.share_id.as_str(),
                volume.as_str()
            ));
        }
        if stamp_of(&db).ok() != Some(stamp) {
            return ShareImport::Busy(format!("{} changed while it was read", db.display()));
        }

        // An import stats each matching path, even before the media walk.
        // Exclude bundles here too and leave partial imports eligible for a
        // later scan with the filters off.
        let mut rows = share.rows;
        let all_rows = rows.len();
        rows.retain(|row| {
            !Path::new(&row.rel_path)
                .parent()
                .is_some_and(|dir| self.options.excludes_tree(dir))
        });
        let complete = rows.len() == all_rows;
        let mut report = ShareImportReport {
            rows: rows.len(),
            ..Default::default()
        };
        let matches: Vec<RowMatch> = rows
            .into_par_iter()
            .map(|row| match_row(&share_root, &volume, row, tolerance))
            .collect();
        let mut entries = Vec::new();
        for m in matches {
            match m {
                RowMatch::Matched(entry) => entries.push(*entry),
                RowMatch::Changed => report.changed += 1,
                RowMatch::Missing => report.missing += 1,
            }
        }
        report.matched = entries.len();
        report.stored = match self.store().import_share(entries) {
            Ok(stats) => stats,
            Err(e) => return ignored(format!("importing {}: {e}", db.display())),
        };
        if complete {
            if let Err(e) = self.store().mark_share_imported(&volume, &prefix, stamp) {
                return ignored(e.to_string());
            }
        }
        ShareImport::Imported(report)
    }
}

/// Check one share row against what the Mac sees.
fn match_row(
    share_root: &Path,
    volume: &super::identity::VolumeId,
    row: ShareRow,
    tolerance: Duration,
) -> RowMatch {
    // Never trust a path from the database that isn't a clean relative path.
    if normalize_rel_path(Path::new(&row.rel_path)).as_deref() != Some(row.rel_path.as_str())
        || row.rel_path.is_empty()
    {
        return RowMatch::Missing;
    }
    let path = path_below(share_root, &row.rel_path);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(_) => return RowMatch::Missing,
    };
    if !meta.is_file() {
        return RowMatch::Changed;
    }
    let stat = FileStat::of(&meta);
    if stat.size != row.size || !mtimes_agree(stat.mtime_ns, row.mtime_ns, tolerance) {
        return RowMatch::Changed;
    }
    RowMatch::Matched(Box::new(ShareEntry {
        file: FileRef {
            volume: volume.clone(),
            rel_path: row.rel_path,
        },
        stat,
        shallow: row.shallow,
        unreadable: row.unreadable,
        capture_date: row.capture_date,
        full: row.full,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mtime_tolerance() {
        let s = 1_000_000_000i64;
        let t = DEFAULT_MTIME_TOLERANCE;
        assert!(mtimes_agree(Some(5 * s), Some(5 * s), t));
        assert!(mtimes_agree(Some(5 * s), Some(6 * s), t), "exactly 1 s");
        assert!(mtimes_agree(Some(6 * s), Some(5 * s + 1), t));
        assert!(!mtimes_agree(Some(5 * s), Some(6 * s + 1), t));
        assert!(!mtimes_agree(Some(6 * s + 1), Some(5 * s), t));
        assert!(!mtimes_agree(None, Some(5 * s), t));
        assert!(!mtimes_agree(None, None, t));
        assert!(mtimes_agree(Some(i64::MIN), Some(i64::MIN), Duration::ZERO));
        assert!(!mtimes_agree(Some(i64::MIN), Some(i64::MAX), t));
    }

    #[test]
    fn wal_sibling_names() {
        assert_eq!(
            sibling(Path::new("/x/.dedupe2/hashes.sqlite"), "-wal"),
            PathBuf::from("/x/.dedupe2/hashes.sqlite-wal")
        );
    }
}
