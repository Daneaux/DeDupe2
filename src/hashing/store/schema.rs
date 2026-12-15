//! Schema creation and migration, versioned by `PRAGMA user_version`.

use rusqlite::Connection;

use super::{Result, StoreError};

/// The schema version this code writes.
pub(super) const VERSION: i64 = 3;

/// Volume sightings persist even when no files were hashed. Only actual
/// observations carry dates. File mtimes do not tell us when a disk was seen.
const V3: &str = "
CREATE TABLE volumes (
    signature TEXT PRIMARY KEY,
    mount TEXT NOT NULL,
    seen INTEGER NOT NULL
);
";

/// Version 2: `meta` (key/value facts about the database itself, e.g. the
/// share id of a database the Synology hasher wrote) and `share_imports`
/// (which share databases the Mac has imported, by size and mtime).
const V2: &str = "
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE share_imports (
    volume      TEXT NOT NULL,
    -- The folder imported ('' = the whole share).
    prefix      TEXT NOT NULL,
    db_size     INTEGER NOT NULL,
    db_mtime_ns INTEGER NULL,
    at          INTEGER NOT NULL,
    PRIMARY KEY (volume, prefix)
);
";

/// Version 1: contents, locations, roots, events, legacy_imports.
pub(super) const V1: &str = "
CREATE TABLE contents (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    size         INTEGER NOT NULL,
    -- 64-bit values are stored bit-for-bit as signed integers.
    bytes_sea    INTEGER NOT NULL,
    -- NULL for rows imported from the legacy cache until a full read.
    bytes_blake3 BLOB NULL UNIQUE CHECK (bytes_blake3 IS NULL OR length(bytes_blake3) = 32),
    image_sea    INTEGER NULL,
    image_blake3 BLOB NULL CHECK (image_blake3 IS NULL OR length(image_blake3) = 32)
);
CREATE INDEX contents_sea ON contents (size, bytes_sea);
CREATE INDEX contents_image_sea ON contents (image_sea);
CREATE INDEX contents_image_blake3 ON contents (image_blake3);

CREATE TABLE locations (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    volume          TEXT NOT NULL,
    rel_path        TEXT NOT NULL,
    size            INTEGER NOT NULL,
    mtime_ns        INTEGER NULL,
    file_id         INTEGER NULL,
    dev             INTEGER NOT NULL,
    state           TEXT NOT NULL
                    CHECK (state IN ('present', 'purgatory', 'gone', 'deleted')),
    shallow_hash    INTEGER NULL,
    shallow_decoded INTEGER NULL,
    unreadable      TEXT NULL,
    -- Capture date tri-state: date_known = 0 -> not extracted yet;
    -- date_known = 1 and capture_date NULL -> the file carries no date.
    date_known      INTEGER NOT NULL DEFAULT 0,
    capture_date    TEXT NULL,
    decoded         TEXT NULL, -- DecodedRecord as JSON
    content_id      INTEGER NULL REFERENCES contents(id),
    keeper_id       INTEGER NULL REFERENCES locations(id)
);

-- At most one live (not deleted) location per path.
CREATE UNIQUE INDEX locations_live_path
    ON locations (volume, rel_path) WHERE state <> 'deleted';
CREATE INDEX locations_path ON locations (volume, rel_path);
CREATE INDEX locations_content ON locations (content_id);
CREATE INDEX locations_keeper ON locations (keeper_id);

CREATE TABLE roots (
    id       INTEGER PRIMARY KEY AUTOINCREMENT,
    volume   TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    role     TEXT NOT NULL CHECK (role IN ('authority', 'candidate')),
    UNIQUE (volume, rel_path)
);

CREATE TABLE events (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    run         TEXT NULL,
    at          INTEGER NOT NULL,
    kind        TEXT NOT NULL
                CHECK (kind IN ('purge', 'transfer', 'rehome', 'restore', 'copy', 'delete')),
    status      TEXT NOT NULL CHECK (status IN ('pending', 'done', 'failed')),
    location_id INTEGER NOT NULL REFERENCES locations(id),
    content_id  INTEGER NULL REFERENCES contents(id),
    from_volume TEXT NOT NULL,
    from_path   TEXT NOT NULL,
    to_volume   TEXT NULL,
    to_path     TEXT NULL,
    keeper_id   INTEGER NULL REFERENCES locations(id),
    reason      TEXT NOT NULL,
    error       TEXT NULL
);

CREATE INDEX events_location ON events (location_id);
CREATE INDEX events_pending ON events (status) WHERE status = 'pending';
CREATE INDEX events_from ON events (from_volume, from_path);

-- Legacy caches already imported, by source key.
CREATE TABLE legacy_imports (
    source_key TEXT PRIMARY KEY,
    at         INTEGER NOT NULL
);
";

/// Connection settings, then create or migrate the schema.
pub(super) fn prepare(conn: &mut Connection) -> Result<()> {
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    // In-memory databases answer "memory"; that's fine.
    let _mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
    migrate(conn)
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if current > VERSION {
        return Err(StoreError::Refused(format!(
            "the database uses schema version {current}, newer than this program \
             understands ({VERSION}); please update DeDupe2"
        )));
    }
    if current < 1 {
        tx.execute_batch(V1)?;
    }
    if current < 2 {
        tx.execute_batch(V2)?;
    }
    if current < 3 {
        tx.execute_batch(V3)?;
    }
    tx.pragma_update(None, "user_version", VERSION)?;
    tx.commit()?;
    Ok(())
}
