//! The SQLite store: contents (keyed by digest), locations (file
//! instances), roots, and the append-only event journal. See "Database
//! model" in issue 2 of `issues.md`.
//!
//! SKELETON (WP1 phase 1): types and signatures are final; bodies marked
//! `todo!()` are implemented by the store work package.

use std::path::Path;

use super::digest::Digest;
use super::extract::{FullRecord, ShallowRecord};
use super::identity::{FileRef, FileStat, VolumeId};
use crate::image_reader::Phash;

pub type LocationId = i64;
pub type ContentId = i64;
pub type EventId = i64;

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    /// A request that would break a store rule (e.g. purging without a
    /// keeper); the message says which.
    Refused(String),
    NotFound(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(e) => write!(f, "database error: {e}"),
            Self::Refused(why) => write!(f, "refused: {why}"),
            Self::NotFound(what) => write!(f, "not found: {what}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocationState {
    Present,
    /// Moved to purgatory as a proven duplicate of `keeper`.
    Purgatory,
    /// Not found on disk at the last look (not deleted by us).
    Gone,
    /// Deleted by us from purgatory (kept for history).
    Deleted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootRole {
    /// The user's library: its copies are the keepers.
    Authority,
    /// A tree being merged in.
    Candidate,
}

/// A file instance.
#[derive(Clone, Debug, PartialEq)]
pub struct LocationRow {
    pub id: LocationId,
    pub file: FileRef,
    pub stat: FileStat,
    pub state: LocationState,
    pub shallow: Option<ShallowRecord>,
    /// Why the file could not be read, when it couldn't.
    pub unreadable: Option<String>,
    pub content: Option<ContentId>,
    /// For purgatory rows: the proven-identical location that stays.
    pub keeper: Option<LocationId>,
}

/// Decoded-image data for the Similar tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DecodedRecord {
    pub phash: Phash,
    pub chroma: Option<u8>,
    pub dhash: Option<u64>,
}

/// A distinct file content.
#[derive(Clone, Debug, PartialEq)]
pub struct ContentRow {
    pub id: ContentId,
    pub size: u64,
    pub bytes: Digest,
    pub image_data: Option<Digest>,
    /// `None`: not extracted yet. `Some(None)`: the file carries no date.
    pub capture_date: Option<Option<String>>,
    pub decoded: Option<DecodedRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MoveOp {
    /// Proven duplicate into purgatory; requires a keeper.
    Purge,
    /// An original into the authority tree (or any verified transfer).
    Transfer,
    /// A misfiled file to its dated folder.
    Rehome,
    /// Back out of purgatory.
    Restore,
    /// A copy: the source stays, a new location shares the content.
    Copy,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MoveIntent {
    /// Groups the events of one user action.
    pub run: Option<String>,
    pub op: MoveOp,
    pub location: LocationId,
    pub from: FileRef,
    pub to: FileRef,
    pub keeper: Option<LocationId>,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventStatus {
    Pending,
    Done,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    Move(MoveOp),
    /// A purgatory file deleted from disk.
    Delete,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EventRow {
    pub id: EventId,
    pub run: Option<String>,
    /// Seconds since the Unix epoch.
    pub at: i64,
    pub kind: EventKind,
    pub status: EventStatus,
    pub location: LocationId,
    pub content: Option<ContentId>,
    pub from: FileRef,
    /// `None` for deletes.
    pub to: Option<FileRef>,
    pub keeper: Option<LocationId>,
    pub reason: String,
    pub error: Option<String>,
}

/// Counts of live (not deleted) locations under a folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct Coverage {
    pub files: usize,
    pub shallow: usize,
    pub full: usize,
    pub dated: usize,
    pub decoded: usize,
}

/// The store-level verdict on deleting a purgatory file. The caller must
/// still confirm on disk that the keeper's size and mtime match
/// `keeper.stat` before deleting.
#[derive(Clone, Debug, PartialEq)]
pub enum DeleteCheck {
    /// Safe as far as the database knows.
    Allowed { keeper: LocationRow },
    /// Not deletable; the reason is user-facing.
    Refused(String),
}

/// Thread-safe handle (internally a mutex-guarded connection in WAL mode).
pub struct Store {
    _private: (),
}

impl Store {
    /// Open (creating or migrating) the database at `path`.
    pub fn open(path: &Path) -> Result<Store> {
        let _ = path;
        todo!("store WP")
    }

    /// A private in-memory database (tests, throwaway runs).
    pub fn open_in_memory() -> Result<Store> {
        todo!("store WP")
    }

    // ---- locations -------------------------------------------------------

    /// The live (not deleted) location at `file`, if any.
    pub fn location(&self, file: &FileRef) -> Result<Option<LocationRow>> {
        let _ = file;
        todo!("store WP")
    }

    pub fn location_by_id(&self, id: LocationId) -> Result<Option<LocationRow>> {
        let _ = id;
        todo!("store WP")
    }

    /// Record that `file` exists with `stat`. Inserts a new location; or,
    /// for an existing one, updates the stat. If the change stamp differs
    /// ([`FileStat::unchanged_since`] is false) the derived results
    /// (shallow, unreadable, content link) are cleared. A `Gone` row becomes
    /// `Present`; purgatory rows keep their state.
    pub fn observe(&self, file: &FileRef, stat: &FileStat) -> Result<LocationRow> {
        let _ = (file, stat);
        todo!("store WP")
    }

    pub fn set_shallow(&self, location: LocationId, record: &ShallowRecord) -> Result<()> {
        let _ = (location, record);
        todo!("store WP")
    }

    pub fn set_unreadable(&self, location: LocationId, reason: &str) -> Result<()> {
        let _ = (location, reason);
        todo!("store WP")
    }

    /// Store a full record: upsert the content row by `record.bytes` (size
    /// and image-data digest must agree with an existing row, else
    /// `Refused`), link the location to it, and set its shallow record.
    pub fn set_full(&self, location: LocationId, record: &FullRecord) -> Result<ContentId> {
        let _ = (location, record);
        todo!("store WP")
    }

    pub fn mark_gone(&self, location: LocationId) -> Result<()> {
        let _ = location;
        todo!("store WP")
    }

    /// Live locations whose path is `prefix` or lies under it (`""` = the
    /// whole volume).
    pub fn locations_under(&self, volume: &VolumeId, prefix: &str) -> Result<Vec<LocationRow>> {
        let _ = (volume, prefix);
        todo!("store WP")
    }

    // ---- contents --------------------------------------------------------

    pub fn content(&self, id: ContentId) -> Result<Option<ContentRow>> {
        let _ = id;
        todo!("store WP")
    }

    /// `date`: `None` records that the file carries no embedded date.
    pub fn set_capture_date(&self, content: ContentId, date: Option<&str>) -> Result<()> {
        let _ = (content, date);
        todo!("store WP")
    }

    pub fn set_decoded(&self, content: ContentId, record: &DecodedRecord) -> Result<()> {
        let _ = (content, record);
        todo!("store WP")
    }

    /// Locations holding this content in the given states.
    pub fn locations_of(
        &self,
        content: ContentId,
        states: &[LocationState],
    ) -> Result<Vec<LocationRow>> {
        let _ = (content, states);
        todo!("store WP")
    }

    // ---- roots -----------------------------------------------------------

    pub fn set_root(&self, folder: &FileRef, role: RootRole) -> Result<()> {
        let _ = (folder, role);
        todo!("store WP")
    }

    pub fn roots(&self) -> Result<Vec<(FileRef, RootRole)>> {
        todo!("store WP")
    }

    // ---- maintenance -----------------------------------------------------

    pub fn coverage(&self, volume: &VolumeId, prefix: &str) -> Result<Coverage> {
        let _ = (volume, prefix);
        todo!("store WP")
    }

    /// Clear derived results under a folder so they are recomputed (the
    /// locations and their history stay). Returns how many were cleared.
    pub fn invalidate_under(&self, volume: &VolumeId, prefix: &str) -> Result<usize> {
        let _ = (volume, prefix);
        todo!("store WP")
    }

    // ---- journal ---------------------------------------------------------

    /// Log a move as `Pending` before touching the disk. Refuses:
    /// - `from` that isn't the location's current path;
    /// - `Purge` without a keeper, with a keeper that is the location
    ///   itself, isn't `Present`, or whose content differs (both must have
    ///   content);
    /// - a destination already held by another live location.
    pub fn begin_move(&self, intent: &MoveIntent) -> Result<EventId> {
        let _ = intent;
        todo!("store WP")
    }

    /// The move happened: in one transaction mark the event `Done` and
    /// update the location (path = `to`, stat = `new_stat`, state
    /// `Purgatory` + keeper for `Purge`, `Present` otherwise, keeper cleared
    /// for `Restore`). For `Copy`, insert a new location at `to` sharing the
    /// content and leave the source untouched. Returns the location now at
    /// `to`.
    pub fn complete_move(&self, event: EventId, new_stat: &FileStat) -> Result<LocationId> {
        let _ = (event, new_stat);
        todo!("store WP")
    }

    pub fn fail_event(&self, event: EventId, error: &str) -> Result<()> {
        let _ = (event, error);
        todo!("store WP")
    }

    /// Events still `Pending` (an interrupted run), oldest first.
    pub fn pending_events(&self) -> Result<Vec<EventRow>> {
        todo!("store WP")
    }

    /// History of one location, oldest first.
    pub fn events_for(&self, location: LocationId) -> Result<Vec<EventRow>> {
        let _ = location;
        todo!("store WP")
    }

    // ---- safe delete -----------------------------------------------------

    /// Whether a purgatory location may be deleted, from the database's
    /// point of view. Refused when: it isn't in purgatory; it has no
    /// content; its keeper is missing, isn't `Present`, or holds different
    /// content; or no other `Present` location holds the content (never
    /// delete the last copy).
    pub fn delete_check(&self, location: LocationId) -> Result<DeleteCheck> {
        let _ = location;
        todo!("store WP")
    }

    /// Log a delete as `Pending` (after [`Store::delete_check`] allowed it).
    pub fn begin_delete(&self, location: LocationId, reason: &str) -> Result<EventId> {
        let _ = (location, reason);
        todo!("store WP")
    }

    /// The file is gone from disk: event `Done`, location `Deleted`.
    pub fn complete_delete(&self, event: EventId) -> Result<()> {
        let _ = event;
        todo!("store WP")
    }

    /// Drop everything (the Settings tab's "clear").
    pub fn clear(&self) -> Result<()> {
        todo!("store WP")
    }
}
