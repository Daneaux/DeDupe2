//! `dedupe2-hasher`: hash a share where its disks are (on the Synology),
//! so the Mac doesn't read every byte over the network (issue 3, WP2).
//!
//! It walks the share, runs the shallow and full stages (and embedded
//! capture dates, without exiftool) through the [`HashService`], and stores
//! the results in `<share>/.dedupe2/hashes.sqlite`, naming every file as
//! the Mac does: the share's `share:<uuid>` (from `.dedupe2/volume-id`) and
//! the path relative to the share root. The Mac imports them (see
//! [`crate::hashing::share`]).
//!
//! It only reads photos, and only writes inside `<share>/.dedupe2/`. A
//! rerun only reads new or changed files. At the end the database is left
//! as a single file (no `-wal`/`-shm`), so the Mac can read it over SMB.
//!
//! The binary (`src/bin/dedupe2-hasher.rs`) only parses arguments and
//! calls [`run`]; everything is here so it can be tested.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::hashing::identity::{create_share_marker, read_share_marker, Identity, VolumeId};
use crate::hashing::service::ServiceError;
use crate::hashing::share::share_db_path;
use crate::hashing::store::{Store, StoreError, META_SHARE_ID};
use crate::hashing::HashService;
use crate::image_reader::collect_image_files;

pub const USAGE: &str = "usage: dedupe2-hasher <share-root> [--init] [--shallow-only] [--threads N]

Hashes every photo and video under <share-root> and stores the results in
<share-root>/.dedupe2/hashes.sqlite for DeDupe2 on the Mac. Only reads
photos; only writes inside <share-root>/.dedupe2/. Reruns only read new or
changed files.

  --init          create the share's id file (<share-root>/.dedupe2/volume-id)
                  if it doesn't exist yet
  --shallow-only  only the quick 64 KB stage (no full read)
  --threads N     files hashed at once (default: one per CPU; use about one
                  per disk on a NAS)";

/// How often progress is reported by default.
pub const PROGRESS_EVERY: Duration = Duration::from_secs(5);

/// Unreadable files reported one by one; the rest are only counted.
const REPORT_UNREADABLE: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HasherOptions {
    pub root: PathBuf,
    /// Create the share marker if missing.
    pub init: bool,
    /// Only the shallow stage.
    pub shallow_only: bool,
    /// Worker threads; `None` = one per CPU.
    pub threads: Option<usize>,
    pub progress_every: Duration,
}

impl HasherOptions {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            init: false,
            shallow_only: false,
            threads: None,
            progress_every: PROGRESS_EVERY,
        }
    }
}

/// Parse the command line (without the program name).
pub fn parse_args(args: impl IntoIterator<Item = String>) -> Result<HasherOptions, String> {
    let mut root: Option<PathBuf> = None;
    let mut opts = HasherOptions::new(PathBuf::new());
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--init" => opts.init = true,
            "--shallow-only" => opts.shallow_only = true,
            "--threads" => {
                let n = args.next().ok_or("--threads needs a number")?;
                opts.threads = Some(parse_threads(&n)?);
            }
            s if s.starts_with("--threads=") => {
                opts.threads = Some(parse_threads(&s["--threads=".len()..])?);
            }
            "-h" | "--help" => return Err(String::new()),
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            _ if root.is_some() => return Err(format!("unexpected argument {arg}")),
            _ => root = Some(PathBuf::from(arg)),
        }
    }
    opts.root = root.ok_or("missing <share-root>")?;
    Ok(opts)
}

fn parse_threads(n: &str) -> Result<usize, String> {
    match n.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("--threads needs a positive number, not {n:?}")),
    }
}

#[derive(Debug)]
pub enum HasherError {
    /// The root isn't a folder (or can't be read).
    BadRoot(PathBuf, io::Error),
    /// No `.dedupe2/volume-id` and no `--init`.
    NoMarker(PathBuf),
    /// The marker exists but can't be read or isn't a UUID (never
    /// overwritten), or can't be created.
    Marker(io::Error),
    /// The database belongs to another share id.
    WrongDatabase {
        db: PathBuf,
        found: String,
        want: String,
    },
    Walk(String),
    Store(StoreError),
    Threads(String),
}

impl std::fmt::Display for HasherError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadRoot(root, e) => write!(f, "{} is not a readable folder: {e}", root.display()),
            Self::NoMarker(root) => write!(
                f,
                "{root} has no share id ({root}/.dedupe2/volume-id).\n\
                 The share id lets the Mac recognise this share and use these results. \
                 Run once with --init to create it (it only writes {root}/.dedupe2/):\n  \
                 dedupe2-hasher {root} --init",
                root = root.display()
            ),
            Self::Marker(e) => write!(f, "share id: {e}"),
            Self::WrongDatabase { db, found, want } => write!(
                f,
                "{} belongs to share {found}, but this share is {want}; \
                 move it aside to start over",
                db.display()
            ),
            Self::Walk(e) => write!(f, "listing files: {e}"),
            Self::Store(e) => write!(f, "{e}"),
            Self::Threads(e) => write!(f, "starting worker threads: {e}"),
        }
    }
}

impl std::error::Error for HasherError {}

impl From<StoreError> for HasherError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

/// What a run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HasherSummary {
    /// Media files found.
    pub files: usize,
    /// Files whose results were already stored (nothing read).
    pub reused: usize,
    /// Files read and hashed in this run.
    pub computed: usize,
    /// Files that couldn't be read (or vanished or changed mid-read).
    pub unreadable: usize,
    /// Files with a capture date (stored or found now).
    pub dated: usize,
    /// Bytes of the files hashed in this run.
    pub bytes: u64,
    pub elapsed: Duration,
}

impl HasherSummary {
    fn line(&self) -> String {
        format!(
            "done: {} files, {} reused, {} computed, {} unreadable, {} dated; {} read in {} ({})",
            self.files,
            self.reused,
            self.computed,
            self.unreadable,
            self.dated,
            mb(self.bytes),
            secs(self.elapsed),
            rate(self.bytes, self.elapsed)
        )
    }
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1e6)
}

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

fn rate(bytes: u64, elapsed: Duration) -> String {
    let s = elapsed.as_secs_f64();
    if s <= 0.0 {
        return "- MB/s".into();
    }
    format!("{:.1} MB/s", bytes as f64 / 1e6 / s)
}

/// The share id: the existing marker, or (with `init`) a new one.
fn share_id(root: &Path, init: bool) -> Result<VolumeId, HasherError> {
    match read_share_marker(root) {
        Ok(Some(id)) => Ok(id),
        Ok(None) if init => create_share_marker(root).map_err(HasherError::Marker),
        Ok(None) => Err(HasherError::NoMarker(root.to_path_buf())),
        Err(e) => Err(HasherError::Marker(e)),
    }
}

/// Open the share's database and check (or record) whose it is.
fn open_store(root: &Path, share: &VolumeId) -> Result<Store, HasherError> {
    let db = share_db_path(root);
    let store = Store::open(&db)?;
    match store.meta(META_SHARE_ID)? {
        Some(found) if found != share.as_str() => {
            return Err(HasherError::WrongDatabase {
                db,
                found,
                want: share.as_str().to_string(),
            })
        }
        Some(_) => {}
        None => store.set_meta(META_SHARE_ID, share.as_str())?,
    }
    Ok(store)
}

/// Per-run counters shared by the workers.
#[derive(Default)]
struct Counters {
    done: AtomicUsize,
    reused: AtomicUsize,
    computed: AtomicUsize,
    unreadable: AtomicUsize,
    dated: AtomicUsize,
    bytes: AtomicU64,
}

/// Hash the share at `opts.root`. Progress and the summary go to `log`
/// (stderr in the binary). Per-file problems are counted, not fatal; a
/// database error stops the run with an error.
pub fn run(
    opts: &HasherOptions,
    log: &(dyn Fn(&str) + Sync),
) -> Result<HasherSummary, HasherError> {
    let started = Instant::now();
    let root = &opts.root;
    match std::fs::metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(HasherError::BadRoot(
                root.clone(),
                io::Error::new(io::ErrorKind::InvalidInput, "not a folder"),
            ))
        }
        Err(e) => return Err(HasherError::BadRoot(root.clone(), e)),
    }
    let share = share_id(root, opts.init)?;
    let identity = Identity::with_root(root, share.clone())
        .map_err(|e| HasherError::BadRoot(root.clone(), e))?;
    let store = open_store(root, &share)?;
    let service = HashService::with_identity(store, identity);
    log(&format!(
        "hashing {} as {} into {}",
        root.display(),
        share.as_str(),
        share_db_path(root).display()
    ));

    let files = collect_image_files(root).map_err(|e| HasherError::Walk(e.to_string()))?;
    let total = files.len();
    log(&format!("{total} media files"));

    let pool = {
        let mut builder = rayon::ThreadPoolBuilder::new();
        if let Some(n) = opts.threads {
            builder = builder.num_threads(n);
        }
        builder
            .build()
            .map_err(|e| HasherError::Threads(e.to_string()))?
    };

    let counters = Counters::default();
    let fatal: Mutex<Option<StoreError>> = Mutex::new(None);
    let stop = AtomicBool::new(false);
    let (finished, wait) = mpsc::channel::<()>();
    let progress = |counters: &Counters| {
        let bytes = counters.bytes.load(Ordering::Relaxed);
        let elapsed = started.elapsed();
        let done = counters.done.load(Ordering::Relaxed);
        log(&format!(
            "{done}/{total} files ({:.0}%), {} computed, {} reused, {} unreadable, {} read, {}",
            if total == 0 {
                100.0
            } else {
                done as f64 * 100.0 / total as f64
            },
            counters.computed.load(Ordering::Relaxed),
            counters.reused.load(Ordering::Relaxed),
            counters.unreadable.load(Ordering::Relaxed),
            mb(bytes),
            rate(bytes, elapsed)
        ));
    };

    std::thread::scope(|scope| {
        let (progress, counters) = (&progress, &counters);
        scope.spawn(move || {
            // Report every `progress_every` until the workers finish.
            while let Err(mpsc::RecvTimeoutError::Timeout) = wait.recv_timeout(opts.progress_every)
            {
                progress(counters);
            }
        });
        pool.install(|| {
            files.par_iter().for_each(|path| {
                if !stop.load(Ordering::Relaxed) {
                    hash_one(&service, path, opts.shallow_only, counters, log, |e| {
                        stop.store(true, Ordering::Relaxed);
                        fatal
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get_or_insert(e);
                    });
                }
                counters.done.fetch_add(1, Ordering::Relaxed);
            });
        });
        drop(finished);
    });

    // Leave one self-contained file for the Mac, even after a fatal error
    // (what was stored is valid).
    let tidy = service.store().finish_as_single_file();
    if let Some(e) = fatal.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(HasherError::Store(e));
    }
    tidy?;

    let summary = HasherSummary {
        files: total,
        reused: counters.reused.into_inner(),
        computed: counters.computed.into_inner(),
        unreadable: counters.unreadable.into_inner(),
        dated: counters.dated.into_inner(),
        bytes: counters.bytes.into_inner(),
        elapsed: started.elapsed(),
    };
    log(&summary.line());
    Ok(summary)
}

/// Hash one file: the main stage, then its capture date (in-process
/// readers only). Database errors go to `fatal`.
fn hash_one(
    service: &HashService,
    path: &Path,
    shallow_only: bool,
    counters: &Counters,
    log: &(dyn Fn(&str) + Sync),
    fatal: impl FnOnce(StoreError),
) {
    let result = if shallow_only {
        service
            .shallow(path)
            .map(|s| (s.reused, s.located.stat.size))
    } else {
        service.full(path).map(|f| (f.reused, f.located.stat.size))
    };
    match result {
        Ok((true, _)) => {
            counters.reused.fetch_add(1, Ordering::Relaxed);
        }
        Ok((false, size)) => {
            counters.computed.fetch_add(1, Ordering::Relaxed);
            counters.bytes.fetch_add(size, Ordering::Relaxed);
        }
        Err(ServiceError::Store(e)) => return fatal(e),
        Err(e) => {
            let n = counters.unreadable.fetch_add(1, Ordering::Relaxed);
            if n < REPORT_UNREADABLE {
                log(&format!("unreadable: {}: {e}", path.display()));
            } else if n == REPORT_UNREADABLE {
                log("(more unreadable files are only counted)");
            }
            return;
        }
    }
    match service.capture_date_in_process(path) {
        Ok(Some(_)) => {
            counters.dated.fetch_add(1, Ordering::Relaxed);
        }
        Ok(None) => {}
        Err(ServiceError::Store(e)) => fatal(e),
        Err(_) => {} // the file changed or vanished: the next run sees it
    }
}
