//! The hashing service: every question about a file's content goes through
//! here, and every answer is computed at most once per unchanged file.
//!
//! Each call `stat`s the file, looks up its location in the [`Store`], and
//! either returns the stored result or computes it with [`extract`] and
//! stores it. A file that changes while it is being read is not stored (the
//! next call re-reads it).

use crate::image_reader::ScanOptions;
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rayon::prelude::*;

use super::extract::{self, FullRecord, ShallowRecord};
use super::identity::{FileStat, Identity, Located, VolumeId};
use super::store::{
    ContentId, ContentRow, DecodedRecord, LocationId, LocationRow, Store, StoreError,
};
use crate::exif::CreationDate;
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

/// Running totals of answers served from the store (`reused`) and
/// answers that had to read the file (`computed`), over every stage, since
/// the service was created. Pages diff two snapshots to show what one scan
/// reused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServiceStats {
    pub reused: usize,
    pub computed: usize,
}

impl ServiceStats {
    /// What happened between `earlier` and `self`.
    pub fn since(&self, earlier: &ServiceStats) -> ServiceStats {
        ServiceStats {
            reused: self.reused.saturating_sub(earlier.reused),
            computed: self.computed.saturating_sub(earlier.computed),
        }
    }
}

pub struct HashService {
    store: Arc<Store>,
    identity: Arc<Identity>,
    pub(crate) options: ScanOptions,
    sightings: Mutex<HashMap<VolumeId, Instant>>,
    // Retry old TIFF and JPEG raw-prefix fallbacks once per unchanged file per
    // service. Successful retries persist in the normal decoded cache.
    checked_fallbacks: Arc<Mutex<HashMap<LocationId, FileStat>>>,
    reused: AtomicUsize,
    computed: AtomicUsize,
}

fn retryable_format(path: &Path) -> bool {
    path.extension().is_some_and(|ext| {
        ["tif", "tiff", "jpg", "jpeg"]
            .iter()
            .any(|suffix| ext.eq_ignore_ascii_case(suffix))
    })
}

impl HashService {
    pub fn new(store: Store) -> Self {
        Self::with_identity(store, Identity::new())
    }

    /// A service naming files with `identity`, e.g. one bound to a share
    /// root with [`Identity::with_root`] (the Synology hasher).
    pub fn with_identity(store: Store, identity: Identity) -> Self {
        Self {
            store: Arc::new(store),
            identity: Arc::new(identity),
            options: ScanOptions::default(),
            sightings: Mutex::default(),
            checked_fallbacks: Default::default(),
            reused: AtomicUsize::new(0),
            computed: AtomicUsize::new(0),
        }
    }

    /// Share the database and mount probes, but isolate one request's options and counters.
    pub(crate) fn for_scan(&self, options: ScanOptions) -> Self {
        Self {
            store: self.store.clone(),
            identity: self.identity.clone(),
            options,
            sightings: Mutex::default(),
            checked_fallbacks: self.checked_fallbacks.clone(),
            reused: AtomicUsize::new(0),
            computed: AtomicUsize::new(0),
        }
    }

    /// See [`ServiceStats`].
    pub fn stats(&self) -> ServiceStats {
        ServiceStats {
            reused: self.reused.load(Ordering::Relaxed),
            computed: self.computed.load(Ordering::Relaxed),
        }
    }

    fn count(&self, reused: bool) {
        let counter = if reused { &self.reused } else { &self.computed };
        counter.fetch_add(1, Ordering::Relaxed);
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

    /// Also called for name-only scans, which create no file cache rows.
    pub(crate) fn note_volume(&self, path: &Path) {
        if let Ok(Some((id, root))) = self.identity.volume_root(path) {
            if let Err(e) = self.store.record_volume(&id, &root) {
                tracing::warn!("Cannot record volume sighting: {e}");
            }
        }
    }

    /// `stat` the file and record it; returns where it is and its row.
    pub fn observe(&self, path: &Path) -> Result<(Located, LocationRow)> {
        self.observe_on(path, None)
    }

    fn observe_on(
        &self,
        path: &Path,
        expected: Option<&VolumeId>,
    ) -> Result<(Located, LocationRow)> {
        let located = self.identity.locate_file(path)?;
        if expected.is_some_and(|volume| volume != &located.file.volume) {
            return Err(ServiceError::Changed(path.to_owned()));
        }
        // Limit extra mount probes and SQLite writes during parallel scans.
        let mut seen = self.sightings.lock().unwrap_or_else(|e| e.into_inner());
        let update = seen
            .get(&located.file.volume)
            .is_none_or(|t| t.elapsed().as_secs() >= 60);
        if update {
            seen.insert(located.file.volume.clone(), Instant::now());
        }
        drop(seen);
        if update {
            self.note_volume(&located.path);
        }
        let row = self.store.observe(&located.file, &located.stat)?;
        Ok((located, row))
    }

    fn retry_fallback(&self, located: &Located, row: &LocationRow) -> bool {
        if !row.shallow.is_some_and(|s| !s.decoded)
            || !retryable_format(&located.path)
            || self.checked_fallbacks.lock().unwrap().get(&row.id) == Some(&located.stat)
        {
            return false;
        }
        if located
            .path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg"))
            && !crate::image_reader::is_wrapped_jpeg(&located.path)
        {
            // A cached raw JPEG hash can only improve if the new reader
            // recognizes its prefix. Avoid rehashing unrelated failures.
            self.checked_fallbacks
                .lock()
                .unwrap()
                .insert(row.id, located.stat);
            return false;
        }
        true
    }

    /// The shallow stage: the stored result, or headers + 64 KB read now.
    pub fn shallow(&self, path: &Path) -> Result<Shallow> {
        let (located, row) = self.observe(path)?;
        self.shallow_observed(located, row)
    }

    fn shallow_observed(&self, located: Located, row: LocationRow) -> Result<Shallow> {
        if self.retry_fallback(&located, &row) {
            return self.read_shallow(located, row);
        }
        if let Some(record) = row.shallow {
            self.count(true);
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
        self.read_shallow(located, row)
    }

    fn read_shallow(&self, located: Located, row: LocationRow) -> Result<Shallow> {
        let record = match guarded(|| extract::shallow(&located.path)) {
            Ok(record) => record,
            Err(e) => return Err(self.unreadable(&row, e)),
        };
        self.ensure_unchanged(&located)?;
        self.store.set_shallow(row.id, &record)?;
        if !record.decoded && retryable_format(&located.path) {
            self.checked_fallbacks
                .lock()
                .unwrap()
                .insert(row.id, located.stat);
        }
        self.count(false);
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
        if self.retry_fallback(&located, &row) {
            return self.read_full(located, row);
        }
        if let Some(content) = row.content {
            // Imported SeaHash-only results can disagree with a current
            // read of identical bytes. Upgrade on demand before grouping.
            if let Some(content) = self.store.content(content)?.filter(|c| c.bytes.is_some()) {
                self.count(true);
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
        self.read_full(located, row)
    }

    /// Quick refresh reuses unchanged files. All modes retry read errors.
    /// Return whether the requested media stream could be extracted.
    pub(crate) fn refresh_file(
        &self,
        path: &Path,
        volume: &VolumeId,
        mode: super::volumes::Mode,
    ) -> Result<bool> {
        let (located, row) = self.observe_on(path, Some(volume))?;
        use super::volumes::Mode;
        match mode {
            Mode::Refresh
                if row.shallow.is_some()
                    && row.unreadable.is_none()
                    && !self.retry_fallback(&located, &row) =>
            {
                self.count(true);
                Ok(row.shallow.is_some_and(|s| s.decoded))
            }
            Mode::Deep => self
                .read_full(located, row)
                .map(|f| f.content.image_data.is_some()),
            _ => self.read_shallow(located, row).map(|s| s.record.decoded),
        }
    }

    fn read_full(&self, located: Located, row: LocationRow) -> Result<Full> {
        let record: FullRecord = match guarded(|| extract::full(&located.path)) {
            Ok(record) => record,
            Err(e) => return Err(self.unreadable(&row, e)),
        };
        self.ensure_unchanged(&located)?;
        let id = self.store.set_full(row.id, &record)?;
        if !record.shallow.decoded && retryable_format(&located.path) {
            self.checked_fallbacks
                .lock()
                .unwrap()
                .insert(row.id, located.stat);
        }
        let content = self.content_row(id)?;
        self.count(false);
        Ok(Full {
            located,
            location: row.id,
            content,
            reused: false,
        })
    }

    /// The capture date embedded in the file (`None` when it has none):
    /// see [`HashService::capture_dates`].
    pub fn capture_date(&self, path: &Path) -> Result<Option<String>> {
        self.capture_dates(&[path.to_path_buf()], &|_, _| {})
            .pop()
            .expect("one result per path")
    }

    /// The capture date from the in-process readers only (EXIF, CIFF, RAW,
    /// XMP; never exiftool), for machines without exiftool such as the
    /// NAS. A date found is stored; "no date" is not, because exiftool
    /// might still find one later (on the Mac).
    pub fn capture_date_in_process(&self, path: &Path) -> Result<Option<String>> {
        let (located, row) = self.observe(path)?;
        if let Some(stored) = row.capture_date {
            self.count(true);
            return Ok(stored);
        }
        let Some(date) = crate::exif::embedded_capture_date(&located.path) else {
            return Ok(None);
        };
        let date = date.to_string();
        self.ensure_unchanged(&located)?;
        self.store.set_capture_date(row.id, Some(&date))?;
        self.count(false);
        Ok(Some(date))
    }

    /// The capture dates embedded in the files, each worked out once per
    /// unchanged file and stored:
    /// 1. the in-process readers (EXIF, CIFF, RAW, XMP), per file, in
    ///    parallel, each with a time limit;
    /// 2. ONE batched exiftool run for every file they couldn't date.
    ///
    /// "No date" is stored too, but only once exiftool actually ran: if it
    /// is missing or times out, undated files are asked again next time.
    /// Folder-name fallbacks are never stored (they depend on where the
    /// file is); see [`HashService::creation_dates`].
    pub fn capture_dates(
        &self,
        paths: &[PathBuf],
        progress: Progress,
    ) -> Vec<Result<Option<String>>> {
        enum Step {
            Done(Option<String>),
            /// The readers found nothing: ask exiftool.
            Ask(Located, LocationId),
        }
        let steps: Vec<Result<Step>> = self.batch(paths, progress, |path| {
            let (located, row) = self.observe(path)?;
            if let Some(stored) = row.capture_date {
                self.count(true);
                return Ok(Step::Done(stored));
            }
            match crate::exif::embedded_capture_date(&located.path) {
                Some(date) => {
                    let date = date.to_string();
                    self.ensure_unchanged(&located)?;
                    self.store.set_capture_date(row.id, Some(&date))?;
                    self.count(false);
                    Ok(Step::Done(Some(date)))
                }
                None => Ok(Step::Ask(located, row.id)),
            }
        });

        let ask: Vec<PathBuf> = steps
            .iter()
            .filter_map(|step| match step {
                Ok(Step::Ask(located, _)) => Some(located.path.clone()),
                _ => None,
            })
            .collect();
        let answers = if ask.is_empty() {
            Ok(Default::default())
        } else {
            crate::exif::exiftool_dates_batch_with_timeout(&ask)
        };

        steps
            .into_iter()
            .map(|step| match step? {
                Step::Done(date) => Ok(date),
                Step::Ask(located, location) => {
                    let Ok(answers) = &answers else {
                        return Ok(None); // exiftool didn't run: store nothing
                    };
                    let date = answers.get(&located.path).map(|d| d.to_string());
                    self.ensure_unchanged(&located)?;
                    self.store.set_capture_date(location, date.as_deref())?;
                    self.count(false);
                    Ok(date)
                }
            })
            .collect()
    }

    /// The date each file was taken, as the dating workflows use it: the
    /// stored or extracted capture date ([`HashService::capture_dates`]),
    /// else the date its folder name implies, else `Unknown`.
    pub fn creation_dates(&self, paths: &[PathBuf], progress: Progress) -> Vec<CreationDate> {
        self.capture_dates(paths, progress)
            .into_iter()
            .zip(paths)
            .map(|(date, path)| match date {
                Ok(Some(date)) => CreationDate::DateCreated(date),
                _ => crate::exif::folder_proxy_date(path).unwrap_or(CreationDate::Unknown),
            })
            .collect()
    }

    /// Perceptual data for the Similar tab: one decode per unchanged file,
    /// stored. `None` when the image can't be decoded (not stored, so a
    /// newer decoder gets another chance).
    pub fn decoded(&self, path: &Path) -> Result<Option<DecodedRecord>> {
        let (located, row) = self.observe(path)?;
        self.decoded_observed(&located, &row)
    }

    /// Similar needs both signatures and the size. Use one stat and cache
    /// lookup, retaining a usable visual fingerprint if the shallow read fails.
    pub(crate) fn similar_features(
        &self,
        path: &Path,
    ) -> Option<(DecodedRecord, u64, Option<ShallowRecord>)> {
        let (located, row) = self.observe(path).ok()?;
        let decoded = self.decoded_observed(&located, &row).ok()??;
        let size = located.stat.size;
        let shallow = self
            .shallow_observed(located, row)
            .ok()
            .map(|s| s.record)
            .filter(|r| r.decoded);
        Some((decoded, size, shallow))
    }

    fn decoded_observed(
        &self,
        located: &Located,
        row: &LocationRow,
    ) -> Result<Option<DecodedRecord>> {
        if let Some(decoded) = row.decoded {
            self.count(true);
            return Ok(Some(decoded));
        }
        let Some(record) = decode(&located.path) else {
            return Ok(None);
        };
        self.ensure_unchanged(located)?;
        self.store.set_decoded(row.id, &record)?;
        self.count(false);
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

/// Run a reader, turning a panic (a parser bug on a malformed file) into an
/// error, so one bad file never takes a whole batch down.
fn guarded<T>(read: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
        .unwrap_or_else(|_| Err(io::Error::other("the reader crashed on this file")))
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn fixture(rel: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/TestImages")
            .join(rel)
    }

    fn copy_to(dir: &Path, rel: &str, name: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::copy(fixture(rel), &path).unwrap();
        path
    }

    fn no_progress(_: usize, _: usize) {}

    #[test]
    fn shallow_is_computed_once_then_reused() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let service = HashService::in_memory().unwrap();

        let first = service.shallow(&photo).unwrap();
        let second = service.shallow(&photo).unwrap();
        assert!(!first.reused);
        assert!(second.reused);
        assert_eq!(first.record, second.record);
        assert_eq!(first.record, extract::shallow(&photo).unwrap());
        assert!(first.record.decoded);
        assert_eq!(first.location, second.location);
    }

    #[test]
    fn full_is_computed_once_and_also_answers_shallow() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let service = HashService::in_memory().unwrap();

        let first = service.full(&photo).unwrap();
        let second = service.full(&photo).unwrap();
        assert!(!first.reused);
        assert!(second.reused);
        assert_eq!(first.content, second.content);
        let record = extract::full(&photo).unwrap();
        assert_eq!(first.content.bytes, Some(record.bytes));
        assert_eq!(first.content.bytes_sea, record.bytes_sea);
        assert_eq!(first.content.image_data, record.image_data);

        let shallow = service.shallow(&photo).unwrap();
        assert!(shallow.reused, "the full pass stored the shallow record");
        assert_eq!(shallow.record, record.shallow);
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let service = HashService::in_memory().unwrap();
        let before = service.full(&photo).unwrap();

        std::fs::copy(fixture("png/IMG_5526.PNG"), &photo).unwrap();
        let after = service.full(&photo).unwrap();
        assert!(!after.reused);
        assert_ne!(after.content.bytes, before.content.bytes);
        assert_eq!(after.location, before.location, "same file instance");
    }

    #[test]
    fn missing_paths_and_folders_are_errors_and_store_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let service = HashService::in_memory().unwrap();
        assert!(matches!(
            service.shallow(&dir.path().join("missing.jpg")),
            Err(ServiceError::Io(_))
        ));
        assert!(matches!(service.full(dir.path()), Err(ServiceError::Io(_))));
        let volume = service.identity().locate(dir.path()).unwrap().file;
        assert!(service
            .store()
            .locations_under(&volume.volume, &volume.rel_path)
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_files_are_remembered_until_they_change() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "locked.jpg");
        std::fs::set_permissions(&photo, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&photo).is_ok() {
            return; // running as root: permissions aren't enforced
        }
        let service = HashService::in_memory().unwrap();

        assert!(matches!(
            service.shallow(&photo),
            Err(ServiceError::Unreadable(_))
        ));
        assert!(matches!(
            service.full(&photo),
            Err(ServiceError::Unreadable(_))
        ));
        let (_, row) = service.observe(&photo).unwrap();
        assert!(row.unreadable.is_some());

        // Fixing it and changing it clears the verdict.
        std::fs::set_permissions(&photo, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&photo, b"now readable").unwrap();
        assert!(service.shallow(&photo).is_ok());
    }

    #[test]
    fn proofs_come_from_stored_digests() {
        let dir = tempfile::tempdir().unwrap();
        let original = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let copy = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "b.jpg");
        let variant = copy_to(dir.path(), "jpg-exif-mod/image1-exif.JPG", "c.jpg");
        let other = copy_to(dir.path(), "png/IMG_5526.PNG", "d.png");
        let lookalike = dir.path().join("e.jpg");
        let mut bytes = std::fs::read(&original).unwrap();
        let mut at = bytes.len() - 200;
        while bytes[at] == 0xFF || bytes[at - 1] == 0xFF || bytes[at] == 0xFE {
            at -= 1;
        }
        bytes[at] ^= 0x01;
        std::fs::write(&lookalike, bytes).unwrap();

        let service = HashService::in_memory().unwrap();
        let full = |p: &Path| service.full(p).unwrap();
        let (a, b, c, d, e) = (
            full(&original),
            full(&copy),
            full(&variant),
            full(&other),
            full(&lookalike),
        );

        assert_eq!(service.prove(&a, &b).unwrap(), Proof::Same, "byte copy");
        assert_eq!(a.content.id, b.content.id, "copies share one content row");
        assert_eq!(
            service.prove(&a, &c).unwrap(),
            Proof::Same,
            "metadata-only variant"
        );
        assert_ne!(a.content.id, c.content.id);
        assert_eq!(service.prove(&a, &d).unwrap(), Proof::Different);
        assert_eq!(
            service.prove(&a, &e).unwrap(),
            Proof::Different,
            "lookalike"
        );
        assert_eq!(
            service.shallow(&lookalike).unwrap().record,
            service.shallow(&original).unwrap().record,
            "the lookalike does collide on the 64 KB hash"
        );
    }

    #[test]
    fn capture_dates_are_read_once_including_none() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let blank = dir.path().join("blank.jpg");
        std::fs::write(&blank, b"no metadata").unwrap();
        let service = HashService::in_memory().unwrap();

        let date = service.capture_date(&photo).unwrap();
        assert!(
            date.as_deref().is_some_and(|d| d.starts_with("2022-08-17")),
            "{date:?}"
        );
        let (_, row) = service.observe(&photo).unwrap();
        assert_eq!(row.capture_date, Some(date.clone()));

        assert_eq!(service.capture_date(&blank).unwrap(), None);
        let (_, row) = service.observe(&blank).unwrap();
        if exiftool_available() {
            assert_eq!(
                row.capture_date,
                Some(None),
                "\"no date\" is remembered once exiftool has answered"
            );
            let before = service.stats();
            assert_eq!(service.capture_date(&blank).unwrap(), None);
            assert_eq!(service.stats().since(&before).reused, 1, "served stored");
        } else {
            assert_eq!(
                row.capture_date, None,
                "without exiftool, \"no date\" is not stored"
            );
            let before = service.stats();
            assert_eq!(service.capture_date(&blank).unwrap(), None);
            assert_eq!(
                service.stats().since(&before),
                ServiceStats::default(),
                "asked again, nothing stored"
            );
            let (_, row) = service.observe(&blank).unwrap();
            assert_eq!(row.capture_date, None);
        }
    }

    /// Whether an `exiftool` binary runs here (CI images may lack it).
    fn exiftool_available() -> bool {
        std::process::Command::new("exiftool")
            .arg("-ver")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[test]
    fn in_process_dates_store_found_dates_and_never_store_no_date() {
        // The hasher's mode (no exiftool on the NAS): same result whether or
        // not exiftool is installed, because it is never asked.
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let blank = dir.path().join("blank.jpg");
        std::fs::write(&blank, b"no metadata").unwrap();
        let service = HashService::in_memory().unwrap();

        let date = service.capture_date_in_process(&photo).unwrap();
        assert!(
            date.as_deref().is_some_and(|d| d.starts_with("2022-08-17")),
            "{date:?}"
        );
        let (_, row) = service.observe(&photo).unwrap();
        assert_eq!(
            row.capture_date,
            Some(date.clone()),
            "a found date is stored"
        );
        let before = service.stats();
        assert_eq!(service.capture_date_in_process(&photo).unwrap(), date);
        assert_eq!(service.stats().since(&before).reused, 1);

        for _ in 0..2 {
            let before = service.stats();
            assert_eq!(service.capture_date_in_process(&blank).unwrap(), None);
            assert_eq!(
                service.stats().since(&before),
                ServiceStats::default(),
                "\"no date\" is asked again each time"
            );
            let (_, row) = service.observe(&blank).unwrap();
            assert_eq!(row.capture_date, None, "and never stored");
        }
    }

    #[test]
    fn decoded_data_is_stored_and_undecodable_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let junk = dir.path().join("junk.jpg");
        std::fs::write(&junk, b"not an image").unwrap();
        let service = HashService::in_memory().unwrap();

        let first = service.decoded(&photo).unwrap().unwrap();
        let (_, row) = service.observe(&photo).unwrap();
        assert_eq!(row.decoded, Some(first));
        assert_eq!(service.decoded(&photo).unwrap(), Some(first));

        assert_eq!(service.decoded(&junk).unwrap(), None);
        let (_, row) = service.observe(&junk).unwrap();
        assert_eq!(row.decoded, None);
    }

    #[test]
    fn batches_keep_order_report_progress_and_isolate_failures() {
        let dir = tempfile::tempdir().unwrap();
        let paths = vec![
            copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg"),
            dir.path().join("missing.jpg"),
            copy_to(dir.path(), "png/IMG_5526.PNG", "b.png"),
        ];
        let service = HashService::in_memory().unwrap();
        let calls = Mutex::new(Vec::new());
        let progress = |done: usize, total: usize| calls.lock().unwrap().push((done, total));

        let results = service.full_batch(&paths, &progress);
        assert_eq!(results.len(), 3);
        assert_eq!(
            results[0].as_ref().unwrap().located.path,
            std::fs::canonicalize(&paths[0]).unwrap()
        );
        assert!(results[1].is_err());
        assert!(results[2].is_ok());
        let mut seen = calls.into_inner().unwrap();
        seen.sort();
        assert_eq!(seen, vec![(1, 3), (2, 3), (3, 3)]);

        let again = service.full_batch(&paths, &no_progress);
        assert!(again[0].as_ref().unwrap().reused && again[2].as_ref().unwrap().reused);
    }

    #[test]
    fn on_disk_change_detection() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let service = HashService::in_memory().unwrap();
        service.full(&photo).unwrap();
        let (_, row) = service.observe(&photo).unwrap();
        assert!(service.unchanged_on_disk(&row));

        std::fs::write(&photo, b"rewritten").unwrap();
        assert!(!service.unchanged_on_disk(&row));
        std::fs::remove_file(&photo).unwrap();
        assert!(!service.unchanged_on_disk(&row));
    }

    #[test]
    fn results_are_not_stored_when_the_file_changed_while_read() {
        let dir = tempfile::tempdir().unwrap();
        let photo = copy_to(dir.path(), "jpg-exif-mod/image1.JPG", "a.jpg");
        let service = HashService::in_memory().unwrap();
        let located = service.identity().locate(&photo).unwrap();

        std::fs::write(&photo, b"changed meanwhile").unwrap();
        assert!(matches!(
            service.ensure_unchanged(&located),
            Err(ServiceError::Changed(_))
        ));
    }
}
