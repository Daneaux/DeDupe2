use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use super::settings;
use crate::hashing::legacy::{self, LegacyReport};
use crate::hashing::moves::ReconcileReport;
use crate::hashing::store::Store;
use crate::hashing::HashService;

/// Server state: the hashing service (and its database) is shared by every
/// request for the lifetime of the process, so no file is hashed twice.
#[derive(Clone)]
pub struct AppState {
    pub hashing: Arc<HashService>,
    /// Where the database lives; `None` keeps everything in memory (tests
    /// and throwaway runs, or a database that could not be opened).
    /// Changeable from the Settings tab.
    pub cache_path: Arc<Mutex<Option<PathBuf>>>,
    /// Where the settings file lives; `None` skips writing it (tests).
    pub settings_path: Option<PathBuf>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::in_memory()
    }
}

/// What opening the database found and did.
#[derive(Debug, Default)]
pub struct StartupReport {
    /// The old scan-cache snapshot import (`None`: nothing to import).
    pub legacy: Option<LegacyReport>,
    /// Interrupted moves settled from the disk.
    pub reconciled: Option<ReconcileReport>,
    /// Why the database couldn't be used (the state then runs in memory).
    pub error: Option<String>,
}

impl AppState {
    /// In-memory state for tests.
    pub fn in_memory() -> AppState {
        AppState {
            hashing: Arc::new(HashService::in_memory().expect("an in-memory database opens")),
            cache_path: Arc::new(Mutex::new(None)),
            settings_path: None,
        }
    }

    /// Production state: the database at the settings' `cache_path`, else
    /// `$DEDUPE2_CACHE`'s, else the platform default; the old scan cache
    /// imported from its default location; interrupted moves reconciled.
    pub fn persistent() -> AppState {
        let settings = settings::Settings::load();
        let (state, report) = AppState::open(
            &resolve_cache_path(&settings),
            Some(&legacy_snapshot_path()),
            Some(settings::Settings::settings_path()),
        );
        report.log();
        state
    }

    /// Open the database at `db` (created if missing), import the old
    /// snapshot at `legacy_snapshot` if one is there (once per volume key;
    /// the snapshot file is never modified or deleted), then reconcile
    /// pending events. A database that can't be opened is left untouched
    /// and the state runs in memory, with the reason in the report.
    ///
    /// If `db` is itself an old snapshot (a settings file from before the
    /// database), it is imported and the database goes next to it as
    /// `hashes.sqlite`.
    pub fn open(
        db: &Path,
        legacy_snapshot: Option<&Path>,
        settings_path: Option<PathBuf>,
    ) -> (AppState, StartupReport) {
        let mut report = StartupReport::default();
        let mut snapshots: Vec<PathBuf> =
            legacy_snapshot.map(Path::to_path_buf).into_iter().collect();
        let db = if is_legacy_snapshot(db) {
            snapshots.push(db.to_path_buf());
            db.with_file_name("hashes.sqlite")
        } else {
            db.to_path_buf()
        };

        let opened = db
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .map_err(|e| e.to_string())
            .and_then(|()| Store::open(&db).map_err(|e| e.to_string()));
        let (hashing, path) = match opened {
            Ok(store) => (HashService::new(store), Some(db.clone())),
            Err(e) => {
                report.error = Some(format!(
                    "could not open the database {}: {e}; working in memory",
                    db.display()
                ));
                (
                    HashService::in_memory().expect("an in-memory database opens"),
                    None,
                )
            }
        };

        for snapshot in &snapshots {
            match legacy::import_snapshot(snapshot, hashing.store(), hashing.identity()) {
                Ok(imported) => {
                    let merged = report.legacy.get_or_insert_with(LegacyReport::default);
                    merged.imported_keys.extend(imported.imported_keys);
                    merged.pending_keys.extend(imported.pending_keys);
                    merged.already_done += imported.already_done;
                    merged.stats.imported += imported.stats.imported;
                    merged.stats.skipped_existing += imported.stats.skipped_existing;
                    merged.stats.contents_linked += imported.stats.contents_linked;
                    if imported.skipped.is_some() {
                        merged.skipped = imported.skipped;
                    }
                }
                Err(e) => {
                    report.error = Some(format!(
                        "could not import the old scan cache {}: {e}",
                        snapshot.display()
                    ))
                }
            }
        }

        match hashing.reconcile_pending() {
            Ok(reconciled) => report.reconciled = Some(reconciled),
            Err(e) => report.error = Some(format!("could not reconcile pending moves: {e}")),
        }

        let state = AppState {
            hashing: Arc::new(hashing),
            cache_path: Arc::new(Mutex::new(path)),
            settings_path,
        };
        (state, report)
    }

    pub fn cache_path(&self) -> Option<PathBuf> {
        self.cache_path
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Move the database to a new file: a consistent copy is written there
    /// (which must not exist yet) and every later read and write uses it.
    /// The old file is left in place.
    pub fn switch_cache_path(&self, new_path: PathBuf) -> Result<(), String> {
        self.hashing
            .store()
            .move_to(&new_path)
            .map_err(|e| e.to_string())?;
        *self
            .cache_path
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(new_path);
        Ok(())
    }
}

impl StartupReport {
    fn log(&self) {
        if let Some(legacy) = &self.legacy {
            tracing::info!(
                "old scan cache: {} file(s) imported from {} volume key(s), {} key(s) already \
                 imported, {} waiting for their volume{}",
                legacy.stats.imported,
                legacy.imported_keys.len(),
                legacy.already_done,
                legacy.pending_keys.len(),
                legacy
                    .skipped
                    .as_deref()
                    .map(|why| format!(" (not used: {why})"))
                    .unwrap_or_default()
            );
        }
        if let Some(reconciled) = &self.reconciled {
            if reconciled != &ReconcileReport::default() {
                tracing::info!(
                    "interrupted moves: {} completed, {} rolled back, {} left pending",
                    reconciled.completed.len(),
                    reconciled.failed.len(),
                    reconciled.unresolved.len()
                );
            }
        }
        if let Some(error) = &self.error {
            tracing::warn!("{error}");
        }
    }
}

/// Resolution order: `$DEDUPE2_CACHE` (for scripts/tests) beats the settings
/// file, which beats the platform default.
fn resolve_cache_path(settings: &settings::Settings) -> PathBuf {
    if let Some(p) = std::env::var_os("DEDUPE2_CACHE") {
        return PathBuf::from(p);
    }
    settings
        .cache_path
        .clone()
        .unwrap_or_else(default_cache_path)
}

/// The platform cache folder: `~/Library/Caches/dedupe2` on macOS,
/// `~/.cache/dedupe2` elsewhere.
fn cache_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    if cfg!(target_os = "macos") {
        home.join("Library/Caches/dedupe2")
    } else {
        home.join(".cache/dedupe2")
    }
}

/// The default database: `hashes.sqlite` in the platform cache folder.
pub fn default_cache_path() -> PathBuf {
    cache_dir().join("hashes.sqlite")
}

/// Where the old (pre-database) scan cache snapshot was kept by default.
pub fn legacy_snapshot_path() -> PathBuf {
    cache_dir().join("scan-cache.bin")
}

/// Whether `path` is an existing file that isn't a SQLite database (an old
/// scan-cache snapshot named in a settings file).
fn is_legacy_snapshot(path: &Path) -> bool {
    use std::io::Read;
    let mut header = [0u8; 16];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut header)) {
        Ok(()) => &header != b"SQLite format 3\0",
        Err(_) => false,
    }
}
