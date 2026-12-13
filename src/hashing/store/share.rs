//! Share databases: the store the Synology hasher writes inside a share
//! (`<share>/.dedupe2/hashes.sqlite`), reading one without touching it, and
//! importing its results into the Mac's store. See issue 3 in `issues.md`.

use std::path::Path;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::{
    live_location, now_secs, refused, schema, stat_params, under_params, upsert_full, Result,
    Store, StoreError, UNDER,
};
use crate::hashing::digest::Digest;
use crate::hashing::extract::{FullRecord, ShallowRecord};
use crate::hashing::identity::{FileRef, FileStat, VolumeId};

/// `meta` key holding the share id (`share:<uuid>`) of a database the
/// hasher wrote.
pub const META_SHARE_ID: &str = "share_id";

/// The size and mtime of a share database file: it is imported again only
/// when this changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShareStamp {
    pub size: u64,
    pub mtime_ns: Option<i64>,
}

/// One file's results from a share database, ready to import: `stat` is
/// what the Mac sees now (the share's own stat was already matched
/// against it), so later change checks use the Mac's view.
#[derive(Clone, Debug, PartialEq)]
pub struct ShareEntry {
    pub file: FileRef,
    pub stat: FileStat,
    pub shallow: Option<ShallowRecord>,
    pub unreadable: Option<String>,
    /// As [`super::LocationRow::capture_date`].
    pub capture_date: Option<Option<String>>,
    /// The full record, when the share has one with BLAKE3 digests.
    pub full: Option<FullRecord>,
}

/// One row of a share database as the hasher stored it (its own stat).
#[derive(Clone, Debug, PartialEq)]
pub struct ShareRow {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ns: Option<i64>,
    pub shallow: Option<ShallowRecord>,
    pub unreadable: Option<String>,
    pub capture_date: Option<Option<String>>,
    pub full: Option<FullRecord>,
}

/// What [`Store::import_share`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ShareImportStats {
    /// Files the store didn't know, inserted.
    pub imported: usize,
    /// Known files (same size and mtime) that gained results they lacked.
    pub filled: usize,
    /// Known files whose stored row was outdated (the file changed since
    /// the Mac last looked): replaced by the share's results.
    pub replaced: usize,
    /// Known files left alone: the Mac's row already had everything, is
    /// marked unreadable, or isn't a present file (purgatory, deleted).
    pub kept: usize,
    /// Entries refused because they contradict stored results (a shallow
    /// hash or digests that don't match): the Mac's data wins.
    pub conflicts: usize,
}

impl Store {
    /// A `meta` value of this database.
    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2) \
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    /// Leave the database as one self-contained file: fold the write-ahead
    /// log in and switch to rollback-journal mode, so the `-wal` and `-shm`
    /// files are removed. The hasher does this at the end of a run, so the
    /// Mac can read the file over SMB on its own. The next [`Store::open`]
    /// switches back to WAL.
    pub fn finish_as_single_file(&self) -> Result<()> {
        let conn = self.lock();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("delete") && !mode.eq_ignore_ascii_case("memory") {
            return refused(format!("the database stayed in {mode} journal mode"));
        }
        Ok(())
    }

    /// Whether the share database with `stamp` was already imported for
    /// `prefix` of `volume` (or a folder containing it).
    pub fn share_import_done(
        &self,
        volume: &VolumeId,
        prefix: &str,
        stamp: ShareStamp,
    ) -> Result<bool> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT prefix FROM share_imports WHERE volume = ?1 AND db_size = ?2 \
             AND db_mtime_ns IS ?3",
        )?;
        let prefixes = stmt
            .query_map(
                params![volume.as_str(), stamp.size as i64, stamp.mtime_ns],
                |r| r.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(prefixes.iter().any(|p| {
            p.is_empty()
                || prefix == p
                || prefix
                    .strip_prefix(p.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        }))
    }

    /// Remember that the share database with `stamp` was imported for
    /// `prefix` of `volume`. Records of an older database for the volume
    /// are dropped.
    pub fn mark_share_imported(
        &self,
        volume: &VolumeId,
        prefix: &str,
        stamp: ShareStamp,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM share_imports WHERE volume = ?1 \
                 AND (db_size <> ?2 OR db_mtime_ns IS NOT ?3)",
                params![volume.as_str(), stamp.size as i64, stamp.mtime_ns],
            )?;
            tx.execute(
                "INSERT INTO share_imports (volume, prefix, db_size, db_mtime_ns, at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT (volume, prefix) DO UPDATE SET \
                 db_size = excluded.db_size, db_mtime_ns = excluded.db_mtime_ns, at = excluded.at",
                params![
                    volume.as_str(),
                    prefix,
                    stamp.size as i64,
                    stamp.mtime_ns,
                    now_secs()
                ],
            )?;
            Ok(())
        })
    }

    /// Import results from a share database (see [`ShareEntry`]), in
    /// transactions of [`super::IMPORT_BATCH`]. Never overwrites fresher
    /// data. Per entry:
    /// - unknown path: a `Present` location is inserted with the entry's
    ///   stat and results;
    /// - known, `Present` or `Gone`, with the same size and mtime: only
    ///   results the row lacks are filled in (shallow, content, capture
    ///   date), and only when they agree with what it has; a row the Mac
    ///   found unreadable is kept as it is;
    /// - known with a different size or mtime (the Mac's row is outdated):
    ///   its derived results are replaced, as [`Store::observe`] would clear
    ///   them;
    /// - purgatory and deleted rows are never touched.
    ///
    /// A full record goes through the same content-row rules as
    /// [`Store::set_full`]; one that contradicts a stored content row is
    /// refused (counted in `conflicts`) and the entry skipped.
    pub fn import_share(
        &self,
        entries: impl IntoIterator<Item = ShareEntry>,
    ) -> Result<ShareImportStats> {
        let mut stats = ShareImportStats::default();
        let mut entries = entries.into_iter().peekable();
        while entries.peek().is_some() {
            let batch: Vec<ShareEntry> = entries.by_ref().take(super::IMPORT_BATCH).collect();
            let mut batch_stats = stats;
            self.write(|tx| {
                for entry in &batch {
                    import_entry(tx, entry, &mut batch_stats)?;
                }
                Ok(())
            })?;
            stats = batch_stats;
        }
        Ok(stats)
    }
}

/// `upsert_full`, with a refusal turned into `None` (a conflict).
fn content_for(conn: &Connection, full: &FullRecord) -> Result<Option<i64>> {
    match upsert_full(conn, full) {
        Ok(id) => Ok(Some(id)),
        Err(StoreError::Refused(why)) => {
            tracing::warn!("share import: {why}");
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn import_entry(conn: &Connection, entry: &ShareEntry, stats: &mut ShareImportStats) -> Result<()> {
    use super::LocationState::{Gone, Present};

    let (size, mtime, file_id, dev) = stat_params(&entry.stat);
    // The shallow record a full record carries wins over a separate one.
    let shallow = entry.full.map(|f| f.shallow).or(entry.shallow);
    let existing = live_location(conn, &entry.file)?;
    let row = match existing {
        Some(row) if !matches!(row.state, Present | Gone) => {
            stats.kept += 1;
            return Ok(());
        }
        Some(row) if entry.stat.unchanged_since(&row.stat) => row,
        stale => {
            // New, or the Mac's row is outdated: write everything.
            let content = match &entry.full {
                Some(full) => match content_for(conn, full)? {
                    Some(id) => Some(id),
                    None => {
                        stats.conflicts += 1;
                        return Ok(());
                    }
                },
                None => None,
            };
            let unreadable = entry.unreadable.as_deref().filter(|_| shallow.is_none());
            let row_id = stale.as_ref().map(|row| row.id);
            let values = params![
                entry.file.volume.as_str(),
                entry.file.rel_path,
                size,
                mtime,
                file_id,
                dev,
                shallow.map(|s| s.hash as i64),
                shallow.map(|s| s.decoded),
                unreadable,
                entry.capture_date.is_some(),
                entry.capture_date.clone().flatten(),
                content,
                row_id
            ];
            // One parameter list for both statements (`?13` is the row id).
            if row_id.is_none() {
                conn.prepare_cached(
                    "INSERT INTO locations (volume, rel_path, size, mtime_ns, file_id, dev, \
                     state, shallow_hash, shallow_decoded, unreadable, date_known, \
                     capture_date, content_id) \
                     SELECT ?1, ?2, ?3, ?4, ?5, ?6, 'present', ?7, ?8, ?9, ?10, ?11, ?12 \
                     WHERE ?13 IS NULL",
                )?
                .execute(values)?;
                stats.imported += 1;
            } else {
                conn.prepare_cached(
                    "UPDATE locations SET size = ?3, mtime_ns = ?4, file_id = ?5, dev = ?6, \
                     state = 'present', shallow_hash = ?7, shallow_decoded = ?8, \
                     unreadable = ?9, date_known = ?10, capture_date = ?11, \
                     content_id = ?12, decoded = NULL \
                     WHERE id = ?13 AND volume = ?1 AND rel_path = ?2",
                )?
                .execute(values)?;
                stats.replaced += 1;
            }
            return Ok(());
        }
    };

    // Same file, same stamp: fill gaps only.
    if row.unreadable.is_some() {
        stats.kept += 1;
        return Ok(());
    }
    if let (Some(mine), Some(theirs)) = (row.shallow, shallow) {
        if mine != theirs {
            tracing::warn!(
                "share import: {}:{} has shallow hash {mine:?} here but {theirs:?} on the share",
                row.file.volume.as_str(),
                row.file.rel_path
            );
            stats.conflicts += 1;
            return Ok(());
        }
    }
    let mut changed = false;
    if row.content.is_none() {
        if let Some(full) = &entry.full {
            let Some(content) = content_for(conn, full)? else {
                stats.conflicts += 1;
                return Ok(());
            };
            conn.prepare_cached("UPDATE locations SET content_id = ?2 WHERE id = ?1")?
                .execute(params![row.id, content])?;
            changed = true;
        }
    }
    if row.shallow.is_none() {
        if let Some(s) = shallow {
            conn.prepare_cached(
                "UPDATE locations SET shallow_hash = ?2, shallow_decoded = ?3 WHERE id = ?1",
            )?
            .execute(params![row.id, s.hash as i64, s.decoded])?;
            changed = true;
        }
    }
    if row.capture_date.is_none() {
        if let Some(date) = &entry.capture_date {
            conn.prepare_cached(
                "UPDATE locations SET date_known = 1, capture_date = ?2 WHERE id = ?1",
            )?
            .execute(params![row.id, date])?;
            changed = true;
        }
    }
    if row.state == Gone {
        conn.prepare_cached("UPDATE locations SET state = 'present' WHERE id = ?1")?
            .execute([row.id])?;
    }
    if changed {
        stats.filled += 1;
    } else {
        stats.kept += 1;
    }
    Ok(())
}

// ---- reading a share database ---------------------------------------------

/// A share database's contents for one folder, read without changing it.
#[derive(Clone, Debug, PartialEq)]
pub struct ShareDb {
    /// The share id the hasher recorded (`share:<uuid>`).
    pub share_id: VolumeId,
    /// Present files under the folder asked for, by path.
    pub rows: Vec<ShareRow>,
}

/// `file:` URI for `path`, percent-encoding everything but unreserved
/// characters and `/`, with `mode=ro&immutable=1`: SQLite opens it
/// read-only, takes no locks and never creates `-wal`, `-shm` or
/// `-journal` files next to it.
fn immutable_uri(path: &Path) -> Result<String> {
    let text = path
        .to_str()
        .ok_or_else(|| StoreError::Refused(format!("{} is not UTF-8", path.display())))?;
    let mut uri = String::from("file:");
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(b as char)
            }
            _ => uri.push_str(&format!("%{b:02X}")),
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    Ok(uri)
}

/// Read the share database at `path`: its share id and the present files
/// at or under `prefix` (`""` = all). Opened read-only and immutable (see
/// [`immutable_uri`]); never written. Errors for anything that isn't a
/// readable share database of a schema version this program knows.
pub fn read_share_db(path: &Path, prefix: &str) -> Result<ShareDb> {
    let conn = Connection::open_with_flags(
        immutable_uri(path)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !(2..=schema::VERSION).contains(&version) {
        return refused(format!(
            "{} has schema version {version}; this program reads 2 to {}",
            path.display(),
            schema::VERSION
        ));
    }
    let share_id: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            [META_SHARE_ID],
            |r| r.get(0),
        )
        .optional()?;
    let Some(share_id) = share_id.filter(|s| s.starts_with("share:")) else {
        return refused(format!("{} records no share id", path.display()));
    };
    let share_id = VolumeId::new(share_id);
    let sql = format!(
        "SELECT l.rel_path, l.size, l.mtime_ns, l.shallow_hash, l.shallow_decoded, \
         l.unreadable, l.date_known, l.capture_date, \
         c.size, c.bytes_blake3, c.bytes_sea, c.image_blake3, c.image_sea \
         FROM locations l LEFT JOIN contents c ON c.id = l.content_id \
         WHERE {UNDER} AND l.state = 'present' ORDER BY l.rel_path"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(under_params(&share_id, prefix), share_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ShareDb { share_id, rows })
}

fn share_row(r: &rusqlite::Row) -> rusqlite::Result<ShareRow> {
    let size = r.get::<_, i64>(1)? as u64;
    let shallow = match r.get::<_, Option<i64>>(3)? {
        Some(hash) => Some(ShallowRecord {
            hash: hash as u64,
            decoded: r.get::<_, Option<bool>>(4)?.unwrap_or(false),
        }),
        None => None,
    };
    let capture_date = if r.get::<_, bool>(6)? {
        Some(r.get::<_, Option<String>>(7)?)
    } else {
        None
    };
    let digest = |col: usize| -> rusqlite::Result<Option<Digest>> {
        Ok(r.get::<_, Option<Vec<u8>>>(col)?
            .and_then(|b| Digest::from_slice(&b)))
    };
    // Only complete content rows (BLAKE3 present, size agreeing with the
    // location) become full records.
    let full = match (r.get::<_, Option<i64>>(8)?, digest(9)?, shallow) {
        (Some(content_size), Some(bytes), Some(shallow)) if content_size as u64 == size => {
            Some(FullRecord {
                size,
                bytes,
                bytes_sea: r.get::<_, i64>(10)? as u64,
                image_data: digest(11)?,
                image_sea: r.get::<_, Option<i64>>(12)?.map(|v| v as u64),
                shallow,
            })
        }
        _ => None,
    };
    Ok(ShareRow {
        rel_path: r.get(0)?,
        size,
        mtime_ns: r.get(2)?,
        shallow,
        unreadable: r.get(5)?,
        capture_date,
        full,
    })
}
