//! The SQLite store: contents (keyed by digest), locations (file
//! instances), roots, and the append-only event journal. See "Database
//! model" in issue 2 of `issues.md`.
//!
//! Integers that are `u64` in Rust (sizes, file ids, device ids) are
//! stored bit-for-bit as SQLite's signed 64-bit integers.

mod archive;
mod schema;
mod share;
mod volumes;
pub(crate) use volumes::MediaFailure;
pub use volumes::VolumeSummary;
#[cfg(test)]
mod tests;

pub use share::{
    read_share_db, ShareDb, ShareEntry, ShareImportStats, ShareRow, ShareStamp, META_SHARE_ID,
};

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::{params, Connection, OptionalExtension, Row, Transaction};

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
    /// Embedded capture date. `None`: not extracted yet. `Some(None)`: the
    /// file carries no date.
    pub capture_date: Option<Option<String>>,
    /// Decoded-image data (Similar tab), when computed.
    pub decoded: Option<DecodedRecord>,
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

/// A distinct file content. Rows imported from the legacy cache carry
/// only the 64-bit seahash values until a full read fills in BLAKE3.
#[derive(Clone, Debug, PartialEq)]
pub struct ContentRow {
    pub id: ContentId,
    pub size: u64,
    /// BLAKE3 of the whole file; `None` for legacy-only rows.
    pub bytes: Option<Digest>,
    /// Legacy-compatible seahash of the whole file.
    pub bytes_sea: u64,
    pub image_data: Option<Digest>,
    pub image_sea: Option<u64>,
}

/// One file from the legacy (seahash) cache, for [`Store::import_legacy`].
#[derive(Clone, Debug, PartialEq)]
pub struct LegacyEntry {
    pub file: FileRef,
    pub stat: FileStat,
    pub shallow: Option<ShallowRecord>,
    pub bytes_sea: Option<u64>,
    pub image_sea: Option<u64>,
    pub capture_date: Option<Option<String>>,
    pub decoded: Option<DecodedRecord>,
}

/// What [`Store::import_legacy`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportStats {
    /// New locations inserted.
    pub imported: usize,
    /// Entries skipped: the store already knows the path (fresher data), or
    /// the entry's hashes conflict with a stored content row.
    pub skipped_existing: usize,
    /// Imported locations linked to a content row.
    pub contents_linked: usize,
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

/// Row counts (see [`Store::counts`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreCounts {
    /// Live (not deleted) locations.
    pub locations: usize,
    pub contents: usize,
    pub events: usize,
    /// Events of an interrupted run, not yet reconciled.
    pub pending: usize,
}

/// The store-level verdict on deleting a purgatory file. The caller must
/// still confirm on disk that the keeper's size and mtime match
/// `keeper.stat` before deleting.
#[derive(Clone, Debug, PartialEq)]
// Rare and short-lived; boxing the keeper would only complicate callers.
#[allow(clippy::large_enum_variant)]
pub enum DeleteCheck {
    /// Safe as far as the database knows.
    Allowed { keeper: LocationRow },
    /// Not deletable; the reason is user-facing.
    Refused(String),
}

/// Thread-safe handle (internally a mutex-guarded connection in WAL mode).
pub struct Store {
    conn: Mutex<Connection>,
}

// ---- column lists and row mapping ---------------------------------------

const LOCATION_COLS: &str = "id, volume, rel_path, size, mtime_ns, file_id, dev, state, \
     shallow_hash, shallow_decoded, unreadable, date_known, capture_date, content_id, keeper_id, \
     decoded";

const CONTENT_COLS: &str = "id, size, bytes_blake3, bytes_sea, image_blake3, image_sea";

const EVENT_COLS: &str = "id, run, at, kind, status, location_id, content_id, from_volume, \
     from_path, to_volume, to_path, keeper_id, reason, error";

fn bad_column(col: usize, what: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, what.into())
}

fn digest_col(row: &Row, col: usize) -> rusqlite::Result<Option<Digest>> {
    let blob: Option<Vec<u8>> = row.get(col)?;
    blob.map(|b| {
        Digest::from_slice(&b)
            .ok_or_else(|| bad_column(col, format!("digest of {} bytes", b.len())))
    })
    .transpose()
}

fn state_str(state: LocationState) -> &'static str {
    match state {
        LocationState::Present => "present",
        LocationState::Purgatory => "purgatory",
        LocationState::Gone => "gone",
        LocationState::Deleted => "deleted",
    }
}

fn parse_state(text: &str) -> Option<LocationState> {
    Some(match text {
        "present" => LocationState::Present,
        "purgatory" => LocationState::Purgatory,
        "gone" => LocationState::Gone,
        "deleted" => LocationState::Deleted,
        _ => return None,
    })
}

fn role_str(role: RootRole) -> &'static str {
    match role {
        RootRole::Authority => "authority",
        RootRole::Candidate => "candidate",
    }
}

fn kind_str(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Move(MoveOp::Purge) => "purge",
        EventKind::Move(MoveOp::Transfer) => "transfer",
        EventKind::Move(MoveOp::Rehome) => "rehome",
        EventKind::Move(MoveOp::Restore) => "restore",
        EventKind::Move(MoveOp::Copy) => "copy",
        EventKind::Delete => "delete",
    }
}

fn parse_kind(text: &str) -> Option<EventKind> {
    Some(match text {
        "purge" => EventKind::Move(MoveOp::Purge),
        "transfer" => EventKind::Move(MoveOp::Transfer),
        "rehome" => EventKind::Move(MoveOp::Rehome),
        "restore" => EventKind::Move(MoveOp::Restore),
        "copy" => EventKind::Move(MoveOp::Copy),
        "delete" => EventKind::Delete,
        _ => return None,
    })
}

fn parse_status(text: &str) -> Option<EventStatus> {
    Some(match text {
        "pending" => EventStatus::Pending,
        "done" => EventStatus::Done,
        "failed" => EventStatus::Failed,
        _ => return None,
    })
}

fn location_from_row(row: &Row) -> rusqlite::Result<LocationRow> {
    let state: String = row.get(7)?;
    let state = parse_state(&state).ok_or_else(|| bad_column(7, format!("state {state:?}")))?;
    let shallow = match row.get::<_, Option<i64>>(8)? {
        Some(hash) => Some(ShallowRecord {
            hash: hash as u64,
            decoded: row.get::<_, Option<bool>>(9)?.unwrap_or(false),
        }),
        None => None,
    };
    let decoded: Option<String> = row.get(15)?;
    let decoded = decoded
        .map(|json| serde_json::from_str(&json).map_err(|e| bad_column(15, e.to_string())))
        .transpose()?;
    let date_known: bool = row.get(11)?;
    let capture_date = if date_known {
        Some(row.get::<_, Option<String>>(12)?)
    } else {
        None
    };
    Ok(LocationRow {
        id: row.get(0)?,
        file: FileRef {
            volume: VolumeId::new(row.get::<_, String>(1)?),
            rel_path: row.get(2)?,
        },
        stat: FileStat {
            size: row.get::<_, i64>(3)? as u64,
            mtime_ns: row.get(4)?,
            file_id: row.get::<_, Option<i64>>(5)?.map(|v| v as u64),
            dev: row.get::<_, i64>(6)? as u64,
        },
        state,
        shallow,
        unreadable: row.get(10)?,
        capture_date,
        decoded,
        content: row.get(13)?,
        keeper: row.get(14)?,
    })
}

fn content_from_row(row: &Row) -> rusqlite::Result<ContentRow> {
    Ok(ContentRow {
        id: row.get(0)?,
        size: row.get::<_, i64>(1)? as u64,
        bytes: digest_col(row, 2)?,
        bytes_sea: row.get::<_, i64>(3)? as u64,
        image_data: digest_col(row, 4)?,
        image_sea: row.get::<_, Option<i64>>(5)?.map(|v| v as u64),
    })
}

fn blob(digest: &Digest) -> &[u8] {
    digest.as_bytes().as_slice()
}

fn encode_decoded(record: &DecodedRecord) -> Result<String> {
    serde_json::to_string(record)
        .map_err(|e| StoreError::Refused(format!("can't encode decoded data: {e}")))
}

fn event_from_row(row: &Row) -> rusqlite::Result<EventRow> {
    let kind: String = row.get(3)?;
    let kind = parse_kind(&kind).ok_or_else(|| bad_column(3, format!("kind {kind:?}")))?;
    let status: String = row.get(4)?;
    let status =
        parse_status(&status).ok_or_else(|| bad_column(4, format!("status {status:?}")))?;
    let to_volume: Option<String> = row.get(9)?;
    let to_path: Option<String> = row.get(10)?;
    Ok(EventRow {
        id: row.get(0)?,
        run: row.get(1)?,
        at: row.get(2)?,
        kind,
        status,
        location: row.get(5)?,
        content: row.get(6)?,
        from: FileRef {
            volume: VolumeId::new(row.get::<_, String>(7)?),
            rel_path: row.get(8)?,
        },
        to: match (to_volume, to_path) {
            (Some(volume), Some(rel_path)) => Some(FileRef {
                volume: VolumeId::new(volume),
                rel_path,
            }),
            _ => None,
        },
        keeper: row.get(11)?,
        reason: row.get(12)?,
        error: row.get(13)?,
    })
}

/// SQL condition for "`prefix` as a folder" on the table aliased `l`:
/// the path itself or anything below it, `""` meaning the whole volume.
/// Parameters `?1`..`?4` come from [`under_params`]. Byte-range
/// comparisons (`'0'` is the byte after `'/'`) instead of LIKE, so `%` and
/// `_` in names are harmless and `a/b` doesn't match `a/bc`.
const UNDER: &str = "l.volume = ?1 AND (?2 = '' OR l.rel_path = ?2 \
     OR (l.rel_path >= ?3 AND l.rel_path < ?4))";

fn under_params(volume: &VolumeId, prefix: &str) -> [String; 4] {
    let prefix = prefix.trim_end_matches('/');
    [
        volume.as_str().to_owned(),
        prefix.to_owned(),
        format!("{prefix}/"),
        format!("{prefix}0"),
    ]
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(StoreError::Refused(why.into()))
}

fn show(file: &FileRef) -> String {
    format!("{}:{}", file.volume.as_str(), file.rel_path)
}

fn stat_params(stat: &FileStat) -> (i64, Option<i64>, Option<i64>, i64) {
    (
        stat.size as i64,
        stat.mtime_ns,
        stat.file_id.map(|v| v as i64),
        stat.dev as i64,
    )
}

// ---- queries shared inside transactions ----------------------------------

fn live_location(conn: &Connection, file: &FileRef) -> Result<Option<LocationRow>> {
    let sql = format!(
        "SELECT {LOCATION_COLS} FROM locations \
         WHERE volume = ?1 AND rel_path = ?2 AND state <> 'deleted'"
    );
    Ok(conn
        .query_row(
            &sql,
            params![file.volume.as_str(), file.rel_path],
            location_from_row,
        )
        .optional()?)
}

fn location_by_id(conn: &Connection, id: LocationId) -> Result<Option<LocationRow>> {
    let sql = format!("SELECT {LOCATION_COLS} FROM locations WHERE id = ?1");
    Ok(conn.query_row(&sql, [id], location_from_row).optional()?)
}

fn require_location(conn: &Connection, id: LocationId) -> Result<LocationRow> {
    location_by_id(conn, id)?.ok_or_else(|| StoreError::NotFound(format!("location {id}")))
}

fn event_by_id(conn: &Connection, id: EventId) -> Result<EventRow> {
    let sql = format!("SELECT {EVENT_COLS} FROM events WHERE id = ?1");
    conn.query_row(&sql, [id], event_from_row)
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("event {id}")))
}

fn has_pending_event(conn: &Connection, location: LocationId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM events WHERE location_id = ?1 AND status = 'pending' LIMIT 1",
            [location],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// `UPDATE locations SET <set> WHERE id = ?1` with `value` as `?2`;
/// `NotFound` when the row doesn't exist.
fn update_location(
    conn: &Connection,
    id: LocationId,
    set: &str,
    value: &dyn rusqlite::ToSql,
) -> Result<()> {
    let sql = format!("UPDATE locations SET {set} WHERE id = ?1");
    match conn.execute(&sql, params![id, value])? {
        0 => Err(StoreError::NotFound(format!("location {id}"))),
        _ => Ok(()),
    }
}

/// The store-level delete verdict (see [`Store::delete_check`]).
fn check_delete(conn: &Connection, location: LocationId) -> Result<DeleteCheck> {
    let row = require_location(conn, location)?;
    let path = show(&row.file);
    if row.state != LocationState::Purgatory {
        return Ok(DeleteCheck::Refused(format!(
            "{path} is not in purgatory ({:?})",
            row.state
        )));
    }
    let Some(content) = row.content else {
        return Ok(DeleteCheck::Refused(format!(
            "{path} has no full digest, so it is not proven identical to anything"
        )));
    };
    if !has_other_present_copy(conn, content, row.id)? {
        return Ok(DeleteCheck::Refused(format!(
            "{path} holds the last present copy of its picture"
        )));
    }
    let Some(keeper_id) = row.keeper else {
        return Ok(DeleteCheck::Refused(format!("{path} has no keeper")));
    };
    let Some(keeper) = location_by_id(conn, keeper_id)? else {
        return Ok(DeleteCheck::Refused(format!(
            "the keeper of {path} (location {keeper_id}) is missing"
        )));
    };
    if keeper.state != LocationState::Present {
        return Ok(DeleteCheck::Refused(format!(
            "the keeper of {path}, {}, is not present ({:?})",
            show(&keeper.file),
            keeper.state
        )));
    }
    let same = match keeper.content {
        Some(kc) => same_picture(conn, content, kc)?,
        None => false,
    };
    if !same {
        return Ok(DeleteCheck::Refused(format!(
            "the keeper of {path}, {}, is no longer proven to hold the same picture",
            show(&keeper.file)
        )));
    }
    Ok(DeleteCheck::Allowed { keeper })
}

fn require_content(conn: &Connection, id: ContentId) -> Result<ContentRow> {
    let sql = format!("SELECT {CONTENT_COLS} FROM contents WHERE id = ?1");
    conn.query_row(&sql, [id], content_from_row)
        .optional()?
        .ok_or_else(|| StoreError::NotFound(format!("content {id}")))
}

/// See [`Store::same_picture`].
fn same_picture(conn: &Connection, a: ContentId, b: ContentId) -> Result<bool> {
    if a == b {
        return Ok(true);
    }
    let (ra, rb) = (require_content(conn, a)?, require_content(conn, b)?);
    Ok(contents_same_picture(&ra, &rb))
}

/// The proof rule on two content rows (BLAKE3 decides when both sides
/// have it, the legacy seahash otherwise).
pub(crate) fn contents_same_picture(a: &ContentRow, b: &ContentRow) -> bool {
    if a.id == b.id {
        return true;
    }
    if let (Some(x), Some(y)) = (a.bytes, b.bytes) {
        if x == y {
            return true;
        }
    }
    match (a.image_data, b.image_data) {
        (Some(x), Some(y)) => x == y,
        _ => matches!((a.image_sea, b.image_sea), (Some(x), Some(y)) if x == y),
    }
}

/// Whether a `Present` location other than `except` holds the same
/// picture as `content` (its own content row or a same-picture one).
fn has_other_present_copy(
    conn: &Connection,
    content: ContentId,
    except: LocationId,
) -> Result<bool> {
    let row = require_content(conn, content)?;
    // Candidate rows: this one, and those sharing an image digest.
    let sql = format!(
        "SELECT {CONTENT_COLS} FROM contents WHERE id = ?1 \
         OR (?2 IS NOT NULL AND image_blake3 = ?2) OR (?3 IS NOT NULL AND image_sea = ?3)"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let candidates = stmt
        .query_map(
            params![
                content,
                row.image_data.as_ref().map(blob),
                row.image_sea.map(|v| v as i64)
            ],
            content_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut present = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM locations \
         WHERE content_id = ?1 AND state = 'present' AND id <> ?2)",
    )?;
    for candidate in candidates {
        if contents_same_picture(&row, &candidate)
            && present.query_row(params![candidate.id, except], |r| r.get::<_, bool>(0))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The `Purge`-specific checks of [`Store::begin_move`].
fn check_purge(conn: &Connection, loc: &LocationRow, keeper: Option<LocationId>) -> Result<()> {
    let here = show(&loc.file);
    let Some(keeper_id) = keeper else {
        return refused(format!("{here} can't be purged without a keeper"));
    };
    if keeper_id == loc.id {
        return refused(format!("{here} can't be its own keeper"));
    }
    let Some(keeper) = location_by_id(conn, keeper_id)? else {
        return refused(format!(
            "the keeper for {here} (location {keeper_id}) does not exist"
        ));
    };
    let there = show(&keeper.file);
    if keeper.state != LocationState::Present {
        return refused(format!(
            "the keeper for {here}, {there}, is not present ({:?})",
            keeper.state
        ));
    }
    match (loc.content, keeper.content) {
        (None, _) => refused(format!(
            "{here} has no full digest, so it isn't proven a duplicate"
        )),
        (_, None) => refused(format!(
            "the keeper {there} has no full digest, so {here} isn't proven a duplicate"
        )),
        (Some(a), Some(b)) => {
            if same_picture(conn, a, b)? {
                Ok(())
            } else {
                refused(format!(
                    "{here} and its keeper {there} are not proven duplicates: neither their \
                     bytes nor their image data match"
                ))
            }
        }
    }
}

/// The content-row choice of [`Store::set_full`].
fn upsert_full(conn: &Connection, record: &FullRecord) -> Result<ContentId> {
    let sql = format!("SELECT {CONTENT_COLS} FROM contents WHERE bytes_blake3 = ?1");
    let by_blake3 = conn
        .query_row(&sql, [blob(&record.bytes)], content_from_row)
        .optional()?;
    if let Some(row) = by_blake3 {
        // A newer reader can locate image data in previously unrecognized
        // bytes. Only fill missing digests after both whole-file hashes and
        // the size agree. Never replace a conflicting image digest.
        if row.size == record.size
            && row.bytes_sea == record.bytes_sea
            && row.image_data.is_none()
            && row.image_sea.is_none()
            && record.image_data.is_some()
            && record.image_sea.is_some()
        {
            conn.execute(
                "UPDATE contents SET image_blake3 = ?2, image_sea = ?3 WHERE id = ?1",
                params![
                    row.id,
                    record.image_data.as_ref().map(blob),
                    record.image_sea.map(|v| v as i64)
                ],
            )?;
            return Ok(row.id);
        }
        if row.size != record.size
            || row.bytes_sea != record.bytes_sea
            || row.image_data != record.image_data
            || row.image_sea != record.image_sea
        {
            return refused(format!(
                "content {} is stored as (size {}, seahash {:#x}, image {:?} / {:?}) but a \
                 new read says (size {}, seahash {:#x}, image {:?} / {:?}): the database or \
                 the reader is inconsistent",
                record.bytes,
                row.size,
                row.bytes_sea,
                row.image_data,
                row.image_sea,
                record.size,
                record.bytes_sea,
                record.image_data,
                record.image_sea
            ));
        }
        return Ok(row.id);
    }
    let sql = format!(
        "SELECT {CONTENT_COLS} FROM contents \
         WHERE size = ?1 AND bytes_sea = ?2 AND bytes_blake3 IS NULL ORDER BY id LIMIT 1"
    );
    let legacy = conn
        .query_row(
            &sql,
            params![record.size as i64, record.bytes_sea as i64],
            content_from_row,
        )
        .optional()?;
    if let Some(row) = legacy {
        if row.image_sea.is_some() && row.image_sea != record.image_sea {
            return refused(format!(
                "legacy content {} (size {}, seahash {:#x}) has image seahash {:?}, but a new \
                 read of {} says {:?}",
                row.id, row.size, row.bytes_sea, row.image_sea, record.bytes, record.image_sea
            ));
        }
        conn.execute(
            "UPDATE contents SET bytes_blake3 = ?2, image_blake3 = ?3, image_sea = ?4 \
             WHERE id = ?1",
            params![
                row.id,
                blob(&record.bytes),
                record.image_data.as_ref().map(blob),
                record.image_sea.map(|v| v as i64)
            ],
        )?;
        return Ok(row.id);
    }
    conn.execute(
        "INSERT INTO contents (size, bytes_blake3, bytes_sea, image_blake3, image_sea) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            record.size as i64,
            blob(&record.bytes),
            record.bytes_sea as i64,
            record.image_data.as_ref().map(blob),
            record.image_sea.map(|v| v as i64)
        ],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Entries per transaction in [`Store::import_legacy`].
pub const IMPORT_BATCH: usize = 10_000;

/// One entry of [`Store::import_legacy`].
fn import_one(conn: &Connection, entry: &LegacyEntry, stats: &mut ImportStats) -> Result<()> {
    let file = &entry.file;
    let known: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM locations WHERE volume = ?1 AND rel_path = ?2) \
             OR EXISTS (SELECT 1 FROM events WHERE from_volume = ?1 AND from_path = ?2)",
        )?
        .query_row(params![file.volume.as_str(), file.rel_path], |r| r.get(0))?;
    if known {
        stats.skipped_existing += 1;
        return Ok(());
    }
    let content = match entry.bytes_sea {
        None => None,
        Some(sea) => match legacy_content(conn, entry.stat.size, sea, entry.image_sea)? {
            Some(id) => Some(id),
            None => {
                stats.skipped_existing += 1;
                return Ok(());
            }
        },
    };
    let decoded = entry.decoded.as_ref().map(encode_decoded).transpose()?;
    let (size, mtime, file_id, dev) = stat_params(&entry.stat);
    conn.prepare_cached(
        "INSERT INTO locations (volume, rel_path, size, mtime_ns, file_id, dev, state, \
         shallow_hash, shallow_decoded, date_known, capture_date, decoded, content_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'present', ?7, ?8, ?9, ?10, ?11, ?12)",
    )?
    .execute(params![
        file.volume.as_str(),
        file.rel_path,
        size,
        mtime,
        file_id,
        dev,
        entry.shallow.map(|s| s.hash as i64),
        entry.shallow.map(|s| s.decoded),
        entry.capture_date.is_some(),
        entry.capture_date.clone().flatten(),
        decoded,
        content
    ])?;
    stats.imported += 1;
    if content.is_some() {
        stats.contents_linked += 1;
    }
    Ok(())
}

/// The content row for a legacy (size, seahash), created if missing.
/// `None` when the entry conflicts: its `image_sea` differs from the row's,
/// or several rows (with different BLAKE3 values) share the seahash.
fn legacy_content(
    conn: &Connection,
    size: u64,
    bytes_sea: u64,
    image_sea: Option<u64>,
) -> Result<Option<ContentId>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, image_sea FROM contents WHERE size = ?1 AND bytes_sea = ?2 LIMIT 2",
    )?;
    let rows = stmt
        .query_map(params![size as i64, bytes_sea as i64], |r| {
            Ok((r.get::<_, ContentId>(0)?, r.get::<_, Option<i64>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match rows.as_slice() {
        [] => {
            conn.prepare_cached(
                "INSERT INTO contents (size, bytes_sea, image_sea) VALUES (?1, ?2, ?3)",
            )?
            .execute(params![
                size as i64,
                bytes_sea as i64,
                image_sea.map(|v| v as i64)
            ])?;
            Ok(Some(conn.last_insert_rowid()))
        }
        [(id, stored)] => match (stored.map(|v| v as u64), image_sea) {
            (Some(stored), Some(new)) if stored != new => Ok(None),
            (None, Some(new)) => {
                conn.prepare_cached("UPDATE contents SET image_sea = ?2 WHERE id = ?1")?
                    .execute(params![id, new as i64])?;
                Ok(Some(*id))
            }
            _ => Ok(Some(*id)),
        },
        _ => Ok(None),
    }
}

impl Store {
    /// Open (creating or migrating) the database at `path`.
    pub fn open(path: &Path) -> Result<Store> {
        Self::with(Connection::open(path)?)
    }

    /// A private in-memory database (tests, throwaway runs).
    pub fn open_in_memory() -> Result<Store> {
        Self::with(Connection::open_in_memory()?)
    }

    fn with(mut conn: Connection) -> Result<Store> {
        schema::prepare(&mut conn)?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        // A panic while holding the lock can't leave a half-applied
        // transaction (it rolls back on drop), so the connection is usable.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Run `f` in an immediate (write-locking) transaction, committing on
    /// success and rolling back on any error.
    fn write<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    // ---- locations -------------------------------------------------------

    /// The live (not deleted) location at `file`, if any.
    pub fn location(&self, file: &FileRef) -> Result<Option<LocationRow>> {
        live_location(&self.lock(), file)
    }

    pub fn location_by_id(&self, id: LocationId) -> Result<Option<LocationRow>> {
        location_by_id(&self.lock(), id)
    }

    /// Record that `file` exists with `stat`. Inserts a new location; or,
    /// for an existing one, updates the stat. If the change stamp differs
    /// ([`FileStat::unchanged_since`] is false) the derived results
    /// (shallow, unreadable, capture date, content link) are cleared. A
    /// `Gone` row becomes `Present`; purgatory rows keep their state.
    pub fn observe(&self, file: &FileRef, stat: &FileStat) -> Result<LocationRow> {
        let (size, mtime, file_id, dev) = stat_params(stat);
        self.write(|tx| {
            let id = match live_location(tx, file)? {
                None => {
                    tx.execute(
                        "INSERT INTO locations \
                         (volume, rel_path, size, mtime_ns, file_id, dev, state) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'present')",
                        params![
                            file.volume.as_str(),
                            file.rel_path,
                            size,
                            mtime,
                            file_id,
                            dev
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
                Some(row) => {
                    let state = match row.state {
                        LocationState::Gone => LocationState::Present,
                        other => other,
                    };
                    tx.execute(
                        "UPDATE locations SET size = ?2, mtime_ns = ?3, file_id = ?4, dev = ?5, \
                         state = ?6 WHERE id = ?1",
                        params![row.id, size, mtime, file_id, dev, state_str(state)],
                    )?;
                    if !stat.unchanged_since(&row.stat) {
                        tx.execute(
                            "UPDATE locations SET shallow_hash = NULL, shallow_decoded = NULL, \
                             unreadable = NULL, date_known = 0, capture_date = NULL, \
                             decoded = NULL, content_id = NULL WHERE id = ?1",
                            [row.id],
                        )?;
                    }
                    row.id
                }
            };
            require_location(tx, id)
        })
    }

    /// Store the shallow record (a successful read also clears
    /// `unreadable`).
    pub fn set_shallow(&self, location: LocationId, record: &ShallowRecord) -> Result<()> {
        self.write(|tx| {
            let row = require_location(tx, location)?;
            // A forced refresh can expose changes even with identical size and mtime.
            if row.shallow.is_some_and(|old| old != *record) {
                tx.execute(
                    "UPDATE locations SET content_id=NULL, decoded=NULL, date_known=0,
                     capture_date=NULL WHERE id=?1",
                    [location],
                )?;
            }
            tx.execute(
                "UPDATE locations SET shallow_hash = ?2, shallow_decoded = ?3, \
                 unreadable = NULL WHERE id = ?1",
                params![location, record.hash as i64, record.decoded],
            )?;
            Ok(())
        })
    }

    pub fn set_unreadable(&self, location: LocationId, reason: &str) -> Result<()> {
        self.write(|tx| update_location(tx, location, "unreadable = ?2", &reason))
    }

    /// Store a full record and link the location to its content row,
    /// chosen as:
    /// - the row with the same BLAKE3 (`record.bytes`); its size and
    ///   seahash/image values must agree, else `Refused` (a corruption or
    ///   reader bug, never overwritten);
    /// - else a legacy row with the same (size, seahash) and no BLAKE3 yet,
    ///   whose BLAKE3 values are filled in (`Refused` if its `image_sea`
    ///   disagrees);
    /// - else a new row.
    ///
    /// Rows with different BLAKE3 values are never merged. Also sets the
    /// location's shallow record and clears `unreadable`.
    pub fn set_full(&self, location: LocationId, record: &FullRecord) -> Result<ContentId> {
        self.write(|tx| {
            let row = require_location(tx, location)?;
            let content = upsert_full(tx, record)?;
            if row.content.is_some_and(|old| old != content)
                || row.shallow.is_some_and(|old| old.hash != record.shallow.hash)
            {
                tx.execute(
                    "UPDATE locations SET decoded=NULL, date_known=0, capture_date=NULL WHERE id=?1",
                    [location],
                )?;
            }
            tx.execute(
                "UPDATE locations SET content_id = ?2, shallow_hash = ?3, \
                 shallow_decoded = ?4, unreadable = NULL WHERE id = ?1",
                params![
                    location,
                    content,
                    record.shallow.hash as i64,
                    record.shallow.decoded
                ],
            )?;
            Ok(content)
        })
    }

    /// The file wasn't found on disk. Refused for deleted rows (their
    /// history is final).
    pub fn mark_gone(&self, location: LocationId) -> Result<()> {
        self.write(|tx| {
            let row = require_location(tx, location)?;
            if row.state == LocationState::Deleted {
                return refused(format!(
                    "{} was deleted by DeDupe2; it can't be marked gone",
                    show(&row.file)
                ));
            }
            update_location(tx, location, "state = ?2", &state_str(LocationState::Gone))
        })
    }

    /// Reflect a removed backup folder in one transaction, without loading
    /// every cached photo or changing the history of deleted locations.
    pub(crate) fn mark_folder_gone(&self, volume: &VolumeId, prefix: &str) -> Result<()> {
        if prefix.is_empty() {
            return refused("Cannot mark a whole volume gone");
        }
        self.write(|tx| {
            let sql = format!(
                "UPDATE locations AS l SET state = 'gone' WHERE {UNDER} AND l.state NOT IN ('deleted', 'gone')"
            );
            tx.execute(&sql, under_params(volume, prefix))?;
            Ok(())
        })
    }

    /// Live locations whose path is `prefix` or lies under it (`""` = the
    /// whole volume), ordered by path.
    pub fn locations_under(&self, volume: &VolumeId, prefix: &str) -> Result<Vec<LocationRow>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {LOCATION_COLS} FROM locations l WHERE {UNDER} AND l.state <> 'deleted' \
             ORDER BY l.rel_path"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(under_params(volume, prefix), location_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The location's embedded capture date. `date`: `None` records that
    /// the file carries no embedded date.
    pub fn set_capture_date(&self, location: LocationId, date: Option<&str>) -> Result<()> {
        self.write(|tx| update_location(tx, location, "date_known = 1, capture_date = ?2", &date))
    }

    // ---- contents --------------------------------------------------------

    pub fn content(&self, id: ContentId) -> Result<Option<ContentRow>> {
        let sql = format!("SELECT {CONTENT_COLS} FROM contents WHERE id = ?1");
        Ok(self
            .lock()
            .query_row(&sql, [id], content_from_row)
            .optional()?)
    }

    /// The location's decoded-image data (stored as JSON).
    pub fn set_decoded(&self, location: LocationId, record: &DecodedRecord) -> Result<()> {
        let json = encode_decoded(record)?;
        self.write(|tx| update_location(tx, location, "decoded = ?2", &json))
    }

    /// Whether two content rows are proven to hold the same picture:
    /// - the same row, or equal whole-file BLAKE3; or
    /// - equal image data: by BLAKE3 when both rows have it (a BLAKE3
    ///   mismatch means different, whatever the seahash says), else by the
    ///   legacy image seahash when both have it.
    ///
    /// This is the proof used for purge and delete. `NotFound` for an
    /// unknown id.
    pub fn same_picture(&self, a: ContentId, b: ContentId) -> Result<bool> {
        same_picture(&self.lock(), a, b)
    }

    /// Locations holding this content in the given states, by id.
    pub fn locations_of(
        &self,
        content: ContentId,
        states: &[LocationState],
    ) -> Result<Vec<LocationRow>> {
        let conn = self.lock();
        let sql =
            format!("SELECT {LOCATION_COLS} FROM locations WHERE content_id = ?1 ORDER BY id");
        let mut stmt = conn.prepare(&sql)?;
        let mut out = Vec::new();
        for row in stmt.query_map([content], location_from_row)? {
            let row = row?;
            if states.contains(&row.state) {
                out.push(row);
            }
        }
        Ok(out)
    }

    // ---- roots -----------------------------------------------------------

    /// Mark a folder as a root, replacing any earlier role for it.
    pub fn set_root(&self, folder: &FileRef, role: RootRole) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO roots (volume, rel_path, role) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (volume, rel_path) DO UPDATE SET role = excluded.role",
                params![folder.volume.as_str(), folder.rel_path, role_str(role)],
            )?;
            Ok(())
        })
    }

    /// All roots, ordered by volume and path.
    pub fn roots(&self) -> Result<Vec<(FileRef, RootRole)>> {
        let conn = self.lock();
        let mut stmt =
            conn.prepare("SELECT volume, rel_path, role FROM roots ORDER BY volume, rel_path")?;
        let rows = stmt.query_map([], |r| {
            let role: String = r.get(2)?;
            let role = match role.as_str() {
                "authority" => RootRole::Authority,
                "candidate" => RootRole::Candidate,
                _ => return Err(bad_column(2, format!("role {role:?}"))),
            };
            Ok((
                FileRef {
                    volume: VolumeId::new(r.get::<_, String>(0)?),
                    rel_path: r.get(1)?,
                },
                role,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- maintenance -----------------------------------------------------

    /// Counts over live locations under a folder: `shallow` those with a
    /// shallow record, `full` those linked to a content row, `dated` those
    /// with a capture-date result (a date or "no date"), `decoded` those
    /// with decoded-image data.
    pub fn coverage(&self, volume: &VolumeId, prefix: &str) -> Result<Coverage> {
        let conn = self.lock();
        let sql = format!(
            "SELECT count(*), count(l.shallow_hash), count(l.content_id), \
             coalesce(sum(l.date_known), 0), count(l.decoded) \
             FROM locations l WHERE {UNDER} AND l.state IN ('present', 'purgatory')"
        );
        let counts = conn.query_row(&sql, under_params(volume, prefix), |r| {
            let n = |i: usize| r.get::<_, i64>(i).map(|v| v as usize);
            Ok(Coverage {
                files: n(0)?,
                shallow: n(1)?,
                full: n(2)?,
                dated: n(3)?,
                decoded: n(4)?,
            })
        })?;
        Ok(counts)
    }

    /// Clear derived results under a folder so they are recomputed (the
    /// locations and their history stay; content rows are untouched).
    /// Returns how many were cleared: live locations that had any derived
    /// result (shallow, unreadable, capture date, decoded, content link).
    pub fn invalidate_under(&self, volume: &VolumeId, prefix: &str) -> Result<usize> {
        self.write(|tx| Self::invalidate(tx, volume, prefix))
    }

    fn invalidate(tx: &Transaction, volume: &VolumeId, prefix: &str) -> Result<usize> {
        let sql = format!(
            "UPDATE locations AS l SET shallow_hash = NULL, shallow_decoded = NULL, \
                 unreadable = NULL, date_known = 0, capture_date = NULL, decoded = NULL, \
                 content_id = NULL \
                 WHERE {UNDER} AND l.state <> 'deleted' AND (l.shallow_hash IS NOT NULL \
                 OR l.unreadable IS NOT NULL OR l.date_known <> 0 OR l.decoded IS NOT NULL \
                 OR l.content_id IS NOT NULL)"
        );
        Ok(tx.execute(&sql, under_params(volume, prefix))?)
    }

    // ---- journal ---------------------------------------------------------

    /// Log a move as `Pending` before touching the disk. Refuses:
    /// - a deleted location, or one with an unfinished (pending) event;
    /// - `from` that isn't the location's current path, or `to == from`;
    /// - `Restore` of a location not in purgatory; any other op on a
    ///   location that isn't `Present`;
    /// - `Purge` without a keeper, with a keeper that is the location
    ///   itself, isn't `Present`, or that isn't [`Store::same_picture`] as
    ///   the location (both must have content);
    /// - a destination already held by another live location, or the
    ///   destination of another pending move.
    pub fn begin_move(&self, intent: &MoveIntent) -> Result<EventId> {
        self.begin_move_with_verification(intent, true)
    }

    pub(super) fn begin_move_with_verification(
        &self,
        intent: &MoveIntent,
        verify_hash: bool,
    ) -> Result<EventId> {
        self.write(|tx| {
            let loc = require_location(tx, intent.location)?;
            let here = show(&loc.file);
            if loc.state == LocationState::Deleted {
                return refused(format!("{here} was deleted; it can't be moved"));
            }
            if loc.file != intent.from {
                return refused(format!(
                    "location {} is at {here}, not at {}",
                    loc.id,
                    show(&intent.from)
                ));
            }
            if intent.to == intent.from {
                return refused(format!("{here} would be moved onto itself"));
            }
            if has_pending_event(tx, loc.id)? {
                return refused(format!(
                    "{here} has an unfinished move or delete; reconcile it first"
                ));
            }
            match intent.op {
                MoveOp::Restore if loc.state != LocationState::Purgatory => {
                    return refused(format!("{here} is not in purgatory ({:?})", loc.state));
                }
                MoveOp::Restore => {}
                _ if loc.state != LocationState::Present => {
                    return refused(format!("{here} is not present ({:?})", loc.state));
                }
                _ => {}
            }
            if intent.op == MoveOp::Purge {
                check_purge(tx, &loc, intent.keeper)?;
            }
            if let Some(holder) = live_location(tx, &intent.to)? {
                return refused(format!(
                    "{} is already held by location {}",
                    show(&intent.to),
                    holder.id
                ));
            }
            let racing: Option<EventId> = tx
                .query_row(
                    "SELECT id FROM events WHERE status = 'pending' AND to_volume = ?1 \
                     AND to_path = ?2 LIMIT 1",
                    params![intent.to.volume.as_str(), intent.to.rel_path],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(other) = racing {
                return refused(format!(
                    "{} is the destination of unfinished event {other}",
                    show(&intent.to)
                ));
            }
            // A size-only transfer cannot carry proof of the source's bytes
            // to a new location. Clear it atomically with the pending event
            // so crash recovery cannot rely on it either.
            if !verify_hash {
                if intent.op != MoveOp::Transfer {
                    return refused("Only backup transfers may skip hashing".to_string());
                }
                tx.execute(
                    "UPDATE locations SET shallow_hash = NULL, shallow_decoded = NULL, \
                     unreadable = NULL, date_known = 0, capture_date = NULL, \
                     decoded = NULL, content_id = NULL WHERE id = ?1",
                    [loc.id],
                )?;
            }
            tx.execute(
                "INSERT INTO events (run, at, kind, status, location_id, content_id, \
                 from_volume, from_path, to_volume, to_path, keeper_id, reason) \
                 VALUES (?1, ?2, ?3, 'pending', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    intent.run,
                    now_secs(),
                    kind_str(EventKind::Move(intent.op)),
                    loc.id,
                    if verify_hash { loc.content } else { None },
                    intent.from.volume.as_str(),
                    intent.from.rel_path,
                    intent.to.volume.as_str(),
                    intent.to.rel_path,
                    intent.keeper,
                    intent.reason
                ],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }

    /// The move happened: in one transaction mark the event `Done` and
    /// update the location (path = `to`, stat = `new_stat`, state
    /// `Purgatory` + keeper for `Purge`, `Present` with the keeper cleared
    /// otherwise). Derived results (shallow, capture date, decoded data,
    /// content) are kept: a move doesn't change the bytes. For `Copy`, insert a new
    /// location at `to` carrying the source's derived results and leave the
    /// source untouched. Returns the location now at `to`. Refused when the
    /// event isn't a pending move, the location left its `from` path, or
    /// `to` has meanwhile been taken by a live location.
    pub fn complete_move(&self, event: EventId, new_stat: &FileStat) -> Result<LocationId> {
        let (size, mtime, file_id, dev) = stat_params(new_stat);
        self.write(|tx| {
            let ev = event_by_id(tx, event)?;
            let EventKind::Move(op) = ev.kind else {
                return refused(format!("event {event} is a delete, not a move"));
            };
            if ev.status != EventStatus::Pending {
                return refused(format!("event {event} is already {:?}", ev.status));
            }
            let Some(to) = ev.to.clone() else {
                return refused(format!("event {event} has no destination"));
            };
            let loc = require_location(tx, ev.location)?;
            if loc.file != ev.from || loc.state == LocationState::Deleted {
                return refused(format!(
                    "location {} is no longer at {} (now {}, {:?})",
                    loc.id,
                    show(&ev.from),
                    show(&loc.file),
                    loc.state
                ));
            }
            if let Some(holder) = live_location(tx, &to)? {
                return refused(format!(
                    "{} has meanwhile been taken by location {}",
                    show(&to),
                    holder.id
                ));
            }
            let at = if op == MoveOp::Copy {
                tx.execute(
                    "INSERT INTO locations (volume, rel_path, size, mtime_ns, file_id, dev, \
                     state, shallow_hash, shallow_decoded, date_known, capture_date, \
                     decoded, content_id) \
                     SELECT ?2, ?3, ?4, ?5, ?6, ?7, 'present', shallow_hash, \
                     shallow_decoded, date_known, capture_date, decoded, content_id \
                     FROM locations WHERE id = ?1",
                    params![
                        loc.id,
                        to.volume.as_str(),
                        to.rel_path,
                        size,
                        mtime,
                        file_id,
                        dev
                    ],
                )?;
                tx.last_insert_rowid()
            } else {
                let (state, keeper) = match op {
                    MoveOp::Purge => (LocationState::Purgatory, ev.keeper),
                    _ => (LocationState::Present, None),
                };
                tx.execute(
                    "UPDATE locations SET volume = ?2, rel_path = ?3, size = ?4, mtime_ns = ?5, \
                     file_id = ?6, dev = ?7, state = ?8, keeper_id = ?9 WHERE id = ?1",
                    params![
                        loc.id,
                        to.volume.as_str(),
                        to.rel_path,
                        size,
                        mtime,
                        file_id,
                        dev,
                        state_str(state),
                        keeper
                    ],
                )?;
                loc.id
            };
            tx.execute("UPDATE events SET status = 'done' WHERE id = ?1", [event])?;
            Ok(at)
        })
    }

    /// The operation failed (nothing changed on disk, or it was rolled
    /// back): the event becomes `Failed` with `error`. Only pending events.
    pub fn fail_event(&self, event: EventId, error: &str) -> Result<()> {
        self.write(|tx| {
            let ev = event_by_id(tx, event)?;
            if ev.status != EventStatus::Pending {
                return refused(format!("event {event} is already {:?}", ev.status));
            }
            tx.execute(
                "UPDATE events SET status = 'failed', error = ?2 WHERE id = ?1",
                params![event, error],
            )?;
            Ok(())
        })
    }

    fn events_where(&self, condition: &str, location: Option<LocationId>) -> Result<Vec<EventRow>> {
        let conn = self.lock();
        let sql = format!("SELECT {EVENT_COLS} FROM events WHERE {condition} ORDER BY id");
        let mut stmt = conn.prepare(&sql)?;
        let rows: rusqlite::Result<Vec<EventRow>> = match location {
            Some(id) => stmt.query_map([id], event_from_row)?.collect(),
            None => stmt.query_map([], event_from_row)?.collect(),
        };
        Ok(rows?)
    }

    /// Events still `Pending` (an interrupted run), oldest first.
    pub fn pending_events(&self) -> Result<Vec<EventRow>> {
        self.events_where("status = 'pending'", None)
    }

    /// History of one location, oldest first.
    pub fn events_for(&self, location: LocationId) -> Result<Vec<EventRow>> {
        self.events_where("location_id = ?1", Some(location))
    }

    // ---- safe delete -----------------------------------------------------

    /// Whether a purgatory location may be deleted, from the database's
    /// point of view. Refused when: it isn't in purgatory; it has no
    /// content; no other `Present` location holds the same picture (see
    /// [`Store::same_picture`]; never delete the last copy); or its keeper
    /// is missing, isn't `Present`, or isn't proven the same picture.
    /// `NotFound` for an unknown location.
    pub fn delete_check(&self, location: LocationId) -> Result<DeleteCheck> {
        check_delete(&self.lock(), location)
    }

    /// Log a delete as `Pending` (after [`Store::delete_check`] allowed it;
    /// the check is repeated here, and a refusal is `Refused`).
    pub fn begin_delete(&self, location: LocationId, reason: &str) -> Result<EventId> {
        self.write(|tx| {
            if let DeleteCheck::Refused(why) = check_delete(tx, location)? {
                return refused(why);
            }
            if has_pending_event(tx, location)? {
                return refused(format!(
                    "location {location} has an unfinished move or delete; reconcile it first"
                ));
            }
            let loc = require_location(tx, location)?;
            tx.execute(
                "INSERT INTO events (at, kind, status, location_id, content_id, from_volume, \
                 from_path, keeper_id, reason) \
                 VALUES (?1, 'delete', 'pending', ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    now_secs(),
                    loc.id,
                    loc.content,
                    loc.file.volume.as_str(),
                    loc.file.rel_path,
                    loc.keeper,
                    reason
                ],
            )?;
            Ok(tx.last_insert_rowid())
        })
    }

    /// The file is gone from disk: event `Done`, location `Deleted`.
    pub fn complete_delete(&self, event: EventId) -> Result<()> {
        self.write(|tx| {
            let ev = event_by_id(tx, event)?;
            if ev.kind != EventKind::Delete {
                return refused(format!("event {event} is a move, not a delete"));
            }
            if ev.status != EventStatus::Pending {
                return refused(format!("event {event} is already {:?}", ev.status));
            }
            tx.execute("UPDATE events SET status = 'done' WHERE id = ?1", [event])?;
            update_location(
                tx,
                ev.location,
                "state = ?2",
                &state_str(LocationState::Deleted),
            )
        })
    }

    // ---- housekeeping ----------------------------------------------------

    /// Drop the row of a file that vanished from disk without us (its path
    /// is about to be reused by a move), when nothing else refers to it: it
    /// is `Present` or `Gone`, has no events, and is nobody's keeper.
    /// Returns whether the row was dropped; a referenced row is kept.
    pub fn forget(&self, location: LocationId) -> Result<bool> {
        self.write(|tx| {
            let row = require_location(tx, location)?;
            if !matches!(row.state, LocationState::Present | LocationState::Gone) {
                return Ok(false);
            }
            let referenced: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM events WHERE location_id = ?1 OR keeper_id = ?1) \
                 OR EXISTS (SELECT 1 FROM locations WHERE keeper_id = ?1)",
                [location],
                |r| r.get(0),
            )?;
            if referenced {
                return Ok(false);
            }
            tx.execute("DELETE FROM locations WHERE id = ?1", [location])?;
            Ok(true)
        })
    }

    /// Row counts, for the Settings tab.
    pub fn counts(&self) -> Result<StoreCounts> {
        let conn = self.lock();
        let count = |sql: &str| -> Result<usize> {
            Ok(conn.query_row(sql, [], |r| r.get::<_, i64>(0))? as usize)
        };
        Ok(StoreCounts {
            locations: count("SELECT COUNT(*) FROM locations WHERE state <> 'deleted'")?,
            contents: count("SELECT COUNT(*) FROM contents")?,
            events: count("SELECT COUNT(*) FROM events")?,
            pending: count("SELECT COUNT(*) FROM events WHERE status = 'pending'")?,
        })
    }

    /// The database file, `None` for an in-memory store.
    pub fn path(&self) -> Option<PathBuf> {
        self.lock()
            .path()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
    }

    /// Fold the write-ahead log into the database file. Writes are durable
    /// without this; it only tidies the files on disk.
    pub fn checkpoint(&self) -> Result<()> {
        self.lock()
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    /// Write a consistent copy of the whole database to `path`, which must
    /// not exist yet (its folder is created).
    pub fn backup_to(&self, path: &Path) -> Result<()> {
        Self::snapshot(&self.lock(), path)
    }

    fn snapshot(conn: &Connection, path: &Path) -> Result<()> {
        if path.exists() || path.is_symlink() {
            return refused(format!("{} already exists", path.display()));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Refused(format!("{}: {e}", parent.display())))?;
        }
        let target = path
            .to_str()
            .ok_or_else(|| StoreError::Refused(format!("{} is not UTF-8", path.display())))?;
        conn.execute("VACUUM INTO ?1", [target])?;
        Ok(())
    }

    /// Copy the database to `path` ([`Store::backup_to`]) and continue
    /// there: every later read and write uses the copy. The old file is
    /// left as it was.
    pub fn move_to(&self, path: &Path) -> Result<()> {
        self.backup_to(path)?;
        let mut fresh = Connection::open(path)?;
        schema::prepare(&mut fresh)?;
        *self.lock() = fresh;
        Ok(())
    }

    // ---- legacy import --------------------------------------------------

    /// Import entries from the legacy (seahash) cache, in transactions of
    /// [`IMPORT_BATCH`] entries. Never overwrites: an entry is skipped when
    /// the store already knows its path (any location, even a deleted one,
    /// or the source path of a journaled move), so running it again is a
    /// no-op. Otherwise a `Present` location is inserted with the entry's
    /// stat and layers. With `bytes_sea`, it is linked to the content row
    /// with (size, `bytes_sea`), created (without BLAKE3) if missing;
    /// `image_sea` fills that row's missing `image_sea`. An entry whose
    /// `image_sea` conflicts with the row's, or whose (size, seahash) matches
    /// more than one row, is skipped (not fatal).
    pub fn import_legacy(
        &self,
        entries: impl IntoIterator<Item = LegacyEntry>,
    ) -> Result<ImportStats> {
        let mut stats = ImportStats::default();
        let mut entries = entries.into_iter().peekable();
        while entries.peek().is_some() {
            let batch: Vec<LegacyEntry> = entries.by_ref().take(IMPORT_BATCH).collect();
            let mut batch_stats = stats;
            self.write(|tx| {
                for entry in &batch {
                    import_one(tx, entry, &mut batch_stats)?;
                }
                Ok(())
            })?;
            stats = batch_stats;
        }
        Ok(stats)
    }

    /// Whether the legacy cache identified by `source_key` was imported.
    pub fn legacy_done(&self, source_key: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS (SELECT 1 FROM legacy_imports WHERE source_key = ?1)",
            [source_key],
            |r| r.get(0),
        )?)
    }

    /// Record that the legacy cache `source_key` has been imported.
    pub fn mark_legacy_done(&self, source_key: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO legacy_imports (source_key, at) VALUES (?1, ?2)",
                params![source_key, now_secs()],
            )?;
            Ok(())
        })
    }

    /// Drop everything (the Settings tab's "clear"); the schema stays.
    pub fn clear(&self) -> Result<()> {
        self.write(|tx| {
            tx.execute_batch(
                "DELETE FROM events; UPDATE locations SET keeper_id = NULL; \
                 DELETE FROM locations; DELETE FROM contents; DELETE FROM roots; \
                 DELETE FROM legacy_imports; DELETE FROM share_imports; DELETE FROM volumes;",
            )?;
            Ok(())
        })
    }
}
