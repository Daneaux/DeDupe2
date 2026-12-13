//! The hashing service: every question about a file's content goes through
//! here, and every answer is computed at most once per unchanged file.
//!
//! Each call `stat`s the file, looks up its location in the [`Store`], and
//! either returns the stored result or computes it with [`extract`] and
//! stores it. A file that changes while it is being read is not stored (the
//! next call re-reads it).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use super::extract::{self, FullRecord, ShallowRecord};
use super::identity::{FileStat, Identity, Located};
use super::store::{
    ContentId, ContentRow, DecodedRecord, LocationId, LocationRow, Store, StoreError,
};
use crate::Progress;

#[derive(Debug)]
pub enum ServiceError {
    Io(io::Error),
    Store(StoreError),
    /// The file couldn't be read; the message is stored with the location.
    Unreadable(String),
    /// The file changed while it was being read; nothing was stored.
    Changed(PathBuf),
}

impl std::fmt::Display for ServiceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "{e}"),
            Self::Store(e) => write!(f, "{e}"),
            Self::Unreadable(why) => write!(f, "unreadable: {why}"),
            Self::Changed(p) => write!(f, "changed while being read: {}", p.display()),
        }
    }
}

impl std::error::Error for ServiceError {}

impl From<io::Error> for ServiceError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<StoreError> for ServiceError {
    fn from(e: StoreError) -> Self {
        Self::Store(e)
    }
}

pub type Result<T> = std::result::Result<T, ServiceError>;

/// A file's shallow result.
#[derive(Clone, Debug, PartialEq)]
pub struct Shallow {
    pub located: Located,
    pub location: LocationId,
    pub record: ShallowRecord,
    /// Whether the result came from the store (no bytes read).
    pub reused: bool,
}

/// A file's full result.
#[derive(Clone, Debug, PartialEq)]
pub struct Full {
    pub located: Located,
    pub location: LocationId,
    pub content: ContentRow,
    pub reused: bool,
}

/// Whether two files hold the same content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof {
    /// Identical bytes, or identical image data (metadata may differ).
    Same,
    /// Different content.
    Different,
}

/// Bytes-read accounting for a batch, surfaced in the UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BatchStats {
    pub files: usize,
    pub reused: usize,
    pub computed: usize,
    pub unreadable: usize,
}

pub struct HashService {
    store: Store,
    identity: Identity,
}

impl HashService {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            identity: Identity::new(),
        }
    }

    /// A service over a throwaway in-memory store.
    pub fn in_memory() -> Result<Self> {
        Ok(Self::new(Store::open_in_memory()?))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// `stat` the file and record it; returns where it is and its row.
    pub fn observe(&self, path: &Path) -> Result<(Located, LocationRow)> {
        let located = self.identity.locate(path)?;
        if !std::fs::metadata(path)?.is_file() {
            return Err(ServiceError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a file: {}", path.display()),
            )));
        }
        let row = self.store.observe(&located.file, &located.stat)?;
        Ok((located, row))
    }

    /// The shallow stage: the stored result, or headers + 64 KB read now.
    pub fn shallow(&self, path: &Path) -> Result<Shallow> {
        let (located, row) = self.observe(path)?;
        if let Some(record) = row.shallow {
            return Ok(Shallow {
                located,
                location: row.id,
                record,
                reused: true,
            });
        }
        if let Some(why) = row.unreadable {
            return Err(ServiceError::Unreadable(why));
        }
        let record = match extract::shallow(path) {
            Ok(record) => record,
            Err(e) => return Err(self.unreadable(&row, e)),
        };
        self.ensure_unchanged(&located)?;
        self.store.set_shallow(row.id, &record)?;
        Ok(Shallow {
            located,
            location: row.id,
            record,
            reused: false,
        })
    }

    /// The full stage: the stored content, or one full read now.
    pub fn full(&self, path: &Path) -> Result<Full> {
        let (located, row) = self.observe(path)?;
        if let Some(content) = row.content {
            if let Some(content) = self.store.content(content)? {
                return Ok(Full {
                    located,
                    location: row.id,
                    content,
                    reused: true,
                });
            }
        }
        if let Some(why) = row.unreadable {
            return Err(ServiceError::Unreadable(why));
        }
        let record: FullRecord = match extract::full(path) {
            Ok(record) => record,
            Err(e) => return Err(self.unreadable(&row, e)),
        };
        self.ensure_unchanged(&located)?;
        let id = self.store.set_full(row.id, &record)?;
        let content = self.content_row(id)?;
        Ok(Full {
            located,
            location: row.id,
            content,
            reused: false,
        })
    }

    /// The capture date embedded in the file (`None` when it has none), read
    /// once per unchanged file. Folder-name fallbacks are not stored: they
    /// depend on where the file is, and are cheap to recompute.
    pub fn capture_date(&self, path: &Path) -> Result<Option<String>> {
        let (located, row) = self.observe(path)?;
        if let Some(stored) = row.capture_date {
            return Ok(stored);
        }
        let date = crate::exif::embedded_capture_date(path).map(|d| d.to_string());
        self.ensure_unchanged(&located)?;
        self.store.set_capture_date(row.id, date.as_deref())?;
        Ok(date)
    }

    /// Perceptual data for the Similar tab: one decode per unchanged file,
    /// stored. `None` when the image can't be decoded (not stored, so a
    /// newer decoder gets another chance).
    pub fn decoded(&self, path: &Path) -> Result<Option<DecodedRecord>> {
        let (located, row) = self.observe(path)?;
        if let Some(decoded) = row.decoded {
            return Ok(Some(decoded));
        }
        let Some(record) = decode(path) else {
            return Ok(None);
        };
        self.ensure_unchanged(&located)?;
        self.store.set_decoded(row.id, &record)?;
        Ok(Some(record))
    }

    /// Prove two full results the same or different, from stored digests
    /// only (see [`Store::same_picture`]). No file is read.
    pub fn prove(&self, a: &Full, b: &Full) -> Result<Proof> {
        Ok(if self.store.same_picture(a.content.id, b.content.id)? {
            Proof::Same
        } else {
            Proof::Different
        })
    }

    /// Whether a stored location still describes the file on disk: it is
    /// mounted, exists, and has the stored size and mtime.
    pub fn unchanged_on_disk(&self, row: &LocationRow) -> bool {
        let Some(path) = self.identity.resolve(&row.file) else {
            return false;
        };
        std::fs::metadata(&path)
            .map(|meta| meta.is_file() && FileStat::of(&meta).unchanged_since(&row.stat))
            .unwrap_or(false)
    }

    /// [`HashService::shallow`] for many files in parallel, in input order.
    pub fn shallow_batch(&self, paths: &[PathBuf], progress: Progress) -> Vec<Result<Shallow>> {
        self.batch(paths, progress, |path| self.shallow(path))
    }

    /// [`HashService::full`] for many files in parallel, in input order.
    pub fn full_batch(&self, paths: &[PathBuf], progress: Progress) -> Vec<Result<Full>> {
        self.batch(paths, progress, |path| self.full(path))
    }

    /// [`HashService::capture_date`] for many files in parallel.
    pub fn capture_dates(
        &self,
        paths: &[PathBuf],
        progress: Progress,
    ) -> Vec<Result<Option<String>>> {
        self.batch(paths, progress, |path| self.capture_date(path))
    }

    fn batch<T: Send>(
        &self,
        paths: &[PathBuf],
        progress: Progress,
        work: impl Fn(&Path) -> Result<T> + Sync,
    ) -> Vec<Result<T>> {
        let done = AtomicUsize::new(0);
        let total = paths.len();
        paths
            .par_iter()
            .map(|path| {
                let result = work(path);
                progress(done.fetch_add(1, Ordering::SeqCst) + 1, total);
                result
            })
            .collect()
    }

    fn content_row(&self, id: ContentId) -> Result<ContentRow> {
        self.store
            .content(id)?
            .ok_or_else(|| ServiceError::Store(StoreError::NotFound(format!("content {id}"))))
    }

    /// Record an unreadable file (unless it vanished, which isn't a
    /// property of the file) and turn the error into a service error.
    fn unreadable(&self, row: &LocationRow, error: io::Error) -> ServiceError {
        if error.kind() == io::ErrorKind::NotFound {
            return ServiceError::Io(error);
        }
        let why = error.to_string();
        if let Err(e) = self.store.set_unreadable(row.id, &why) {
            return ServiceError::Store(e);
        }
        ServiceError::Unreadable(why)
    }

    /// Refuse to store a result if the file changed while it was read.
    fn ensure_unchanged(&self, before: &Located) -> Result<()> {
        let now = std::fs::metadata(&before.path)
            .map(|meta| FileStat::of(&meta))
            .map_err(ServiceError::Io)?;
        if now.unchanged_since(&before.stat) {
            Ok(())
        } else {
            Err(ServiceError::Changed(before.path.clone()))
        }
    }
}

/// Decode once and derive the perceptual data; decoder panics count as
/// "can't decode".
fn decode(path: &Path) -> Option<DecodedRecord> {
    use crate::image_reader::{gradient_hash_of, mean_chroma, phash_of, read_image};

    let image = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| read_image(path)))
        .ok()?
        .ok()?;
    Some(DecodedRecord {
        phash: phash_of(&image)?,
        chroma: mean_chroma(&image),
        dhash: gradient_hash_of(&image),
    })
}
