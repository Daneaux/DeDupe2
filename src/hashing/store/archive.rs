//! Complete local database snapshots. SQLite includes committed WAL pages
//! and restores into the current connection without swapping live files.
use super::{refused, schema, Connection, Path, PathBuf, Result, Store, StoreError, META_SHARE_ID};
use rusqlite::{
    backup::{Backup, StepResult},
    OpenFlags,
};

fn filename(prefix: &str) -> String {
    format!(
        "{prefix}-{}.sqlite",
        chrono::Utc::now().format("%Y%m%d-%H%M%S-%fZ")
    )
}

fn settled(conn: &Connection) -> Result<()> {
    if conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE status='pending')",
        [],
        |row| row.get::<_, bool>(0),
    )? {
        return refused("The database has unfinished transfers. Resolve them first.");
    }
    Ok(())
}

fn definitions(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT sql FROM sqlite_schema
         WHERE name NOT LIKE 'sqlite_%' AND sql IS NOT NULL ORDER BY type, name",
    )?;
    let rows = stmt.query_map([], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Store {
    pub fn archive(&self, folder: &Path) -> Result<PathBuf> {
        if !folder.is_absolute() {
            return refused("Enter an absolute backup folder path.");
        }
        let path = folder.join(filename("dedupe2"));
        let conn = self.lock();
        settled(&conn)?;
        Self::snapshot(&conn, &path)?;
        Ok(path)
    }

    /// Return the recovery snapshot path. Hold the store lock from the
    /// safety snapshot through SQLite's atomic commit or rollback.
    pub fn restore_archive(&self, path: &Path) -> Result<PathBuf> {
        if !path.is_absolute() || !path.is_file() {
            return refused("Choose an existing backup file by its absolute path.");
        }
        let mut active = self.lock();
        let current = active.path().filter(|p| !p.is_empty()).map(PathBuf::from);
        if current
            .as_ref()
            .is_some_and(|p| p.canonicalize().ok() == path.canonicalize().ok())
        {
            return refused("This is the current database. Choose a separate backup.");
        }
        let mut input = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // Pin one source snapshot during validation and restore.
        let source = input.transaction()?;
        let version: i64 = source.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != schema::VERSION || definitions(&source)? != definitions(&active)? {
            return refused("Choose a compatible DeDupe2 database backup.");
        }
        if source.query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
            [META_SHARE_ID],
            |r| r.get::<_, bool>(0),
        )? {
            return refused("This is a NAS share cache. Choose a local DeDupe2 backup.");
        }
        if source.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0))? != "ok"
            || source.prepare("PRAGMA foreign_key_check")?.exists([])?
        {
            return refused("The backup failed SQLite integrity checks.");
        }
        settled(&source)?;
        settled(&active)?;
        let recovery = current
            .as_deref()
            .unwrap_or(path)
            .with_file_name(filename("dedupe2-before-restore"));
        Self::snapshot(&active, &recovery)?;
        let result = Backup::new(&source, &mut active).and_then(|backup| backup.step(-1));
        match result {
            Ok(StepResult::Done) => Ok(recovery),
            Ok(_) => refused("The database is busy. Restore did not complete."),
            Err(e) => Err(StoreError::Sqlite(e)),
        }
    }
}
