//! Volume inventory, including older databases without saved mount names.
use super::{now_secs, params, refused, Path, Result, Store, VolumeId};
use std::collections::BTreeMap;

#[derive(Default, Debug)]
pub struct VolumeSummary {
    pub mount: Option<String>,
    pub seen: Option<i64>,
    pub known: usize,
    pub cached: usize,
    pub shallow: usize,
    pub deep: usize,
    pub dated: usize,
    pub decoded: usize,
    pub unreadable: usize,
    pub types: BTreeMap<String, usize>,
}

impl Store {
    pub(crate) fn record_volume(&self, id: &VolumeId, mount: &Path) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO volumes(signature,mount,seen) VALUES (?1,?2,?3)
                ON CONFLICT(signature) DO UPDATE SET mount=excluded.mount, seen=excluded.seen",
                params![id.as_str(), mount.to_string_lossy(), now_secs()],
            )?;
            Ok(())
        })
    }

    pub fn volume_summaries(&self) -> Result<BTreeMap<VolumeId, VolumeSummary>> {
        let conn = self.lock();
        let mut volumes = BTreeMap::new();
        let mut stmt = conn.prepare(
            "WITH sightings(signature, at) AS (
                SELECT signature, seen FROM volumes UNION ALL
                SELECT volume, NULL FROM roots UNION ALL
                SELECT volume, at FROM share_imports UNION ALL
                SELECT from_volume, at FROM events UNION ALL
                SELECT to_volume, at FROM events WHERE to_volume IS NOT NULL
             ) SELECT s.signature, v.mount, max(s.at)
               FROM sightings s LEFT JOIN volumes v ON v.signature=s.signature GROUP BY s.signature")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            volumes.insert(
                VolumeId::new(row.get::<_, String>(0)?),
                VolumeSummary {
                    mount: row.get(1)?,
                    seen: row.get(2)?,
                    ..Default::default()
                },
            );
        }
        // Stream the few columns needed for extension counts, avoiding
        // deserialization of the potentially large perceptual-hash records.
        let mut files = conn.prepare(
            "SELECT volume, rel_path, state, shallow_hash IS NOT NULL,
            content_id IS NOT NULL, date_known, decoded IS NOT NULL, unreadable IS NOT NULL
            FROM locations",
        )?;
        let mut rows = files.query([])?;
        while let Some(row) = rows.next()? {
            let summary = volumes
                .entry(VolumeId::new(row.get::<_, String>(0)?))
                .or_default();
            if !matches!(row.get::<_, String>(2)?.as_str(), "present" | "purgatory") {
                continue;
            }
            summary.known += 1;
            let shallow = row.get::<_, bool>(3)? as usize;
            let deep = row.get::<_, bool>(4)? as usize;
            let dated = row.get::<_, bool>(5)? as usize;
            let decoded = row.get::<_, bool>(6)? as usize;
            summary.unreadable += row.get::<_, bool>(7)? as usize;
            if shallow + deep + dated + decoded == 0 {
                continue;
            }
            summary.cached += 1;
            summary.shallow += shallow;
            summary.deep += deep;
            summary.dated += dated;
            summary.decoded += decoded;
            let path: String = row.get(1)?;
            let ext = Path::new(&path)
                .extension()
                .and_then(|e| e.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("no extension")
                .to_lowercase();
            *summary.types.entry(ext).or_default() += 1;
        }
        Ok(volumes)
    }

    /// Only path strings are needed to detect vanished media during refresh.
    pub(crate) fn present_paths(
        &self,
        volume: &VolumeId,
        prefix: &str,
    ) -> Result<std::collections::HashSet<String>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT rel_path FROM locations l WHERE {} AND state='present'",
            super::UNDER
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(super::under_params(volume, prefix), |r| {
            r.get::<_, String>(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn mark_missing(&self, volume: &VolumeId, missing: &[String]) -> Result<usize> {
        self.write(|tx| {
            let mut update = tx.prepare("UPDATE locations SET state='gone'
                WHERE volume=?1 AND rel_path=?2 AND state='present'
                AND NOT EXISTS(SELECT 1 FROM events WHERE location_id=locations.id AND status='pending')")?;
            let mut count = 0;
            for path in missing { count += update.execute(params![volume.as_str(), path])?; }
            Ok(count)
        })
    }

    /// Keep the journal, location history and content shared by other disks.
    pub fn clear_volume(&self, volume: &VolumeId) -> Result<usize> {
        self.write(|tx| {
            let key = volume.as_str();
            if tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE status='pending'
                AND (from_volume=?1 OR to_volume=?1))",
                [key],
                |r| r.get::<_, bool>(0),
            )? {
                return refused("Finish pending file transfers before clearing this volume.");
            }
            tx.execute("DELETE FROM share_imports WHERE volume=?1", [key])?;
            // Delete unreferenced content only from this volume. Shared
            // hashes and evidence referenced by journal events must survive.
            tx.execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS cleared_contents(id INTEGER PRIMARY KEY);
                DELETE FROM cleared_contents;",
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO cleared_contents
                SELECT content_id FROM locations WHERE volume=?1 AND content_id IS NOT NULL",
                [key],
            )?;
            let count = Self::invalidate(tx, volume, "")?;
            tx.execute_batch(
                "DELETE FROM contents WHERE id IN (SELECT id FROM cleared_contents)
                AND id NOT IN (SELECT content_id FROM locations WHERE content_id IS NOT NULL)
                AND id NOT IN (SELECT content_id FROM events WHERE content_id IS NOT NULL);
                DROP TABLE cleared_contents;",
            )?;
            Ok(count)
        })
    }
}

/// A failed extraction is different from a path never scanned. Legacy
/// records without a full byte digest may simply lack the image field.
#[derive(Debug)]
pub(crate) struct MediaFailure {
    pub id: i64,
    pub path: String,
    pub extension: String,
    pub deep: bool,
    pub stage: &'static str,
    pub reason: String,
}

impl Store {
    pub(crate) fn media_failures(
        &self,
        volume: Option<&VolumeId>,
    ) -> Result<BTreeMap<VolumeId, Vec<MediaFailure>>> {
        let conn = self.lock();
        let mut stmt=conn.prepare(
            "SELECT id,volume,rel_path,size,shallow_decoded,unreadable,content_id IS NOT NULL
             FROM locations WHERE state='present' AND (?1 IS NULL OR volume=?1)
             AND (unreadable IS NOT NULL OR shallow_decoded=0 OR content_id IN
                  (SELECT id FROM contents WHERE bytes_blake3 IS NOT NULL AND image_blake3 IS NULL AND image_sea IS NULL))
             ORDER BY rel_path")?;
        let mut rows = stmt.query([volume.map(VolumeId::as_str)])?;
        let mut by_volume: BTreeMap<_, Vec<_>> = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let path: String = row.get(2)?;
            let ext = Path::new(&path)
                .extension()
                .and_then(|x| x.to_str())
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            let (stage, reason) = if let Some(message) = row.get::<_, Option<String>>(5)? {
                ("Read", message)
            } else if row.get::<_, i64>(3)? == 0 {
                ("Shallow", "Empty file (0 bytes)".into())
            } else if row.get::<_, Option<bool>>(4)? == Some(false) {
                ("Shallow", "Could not locate image or video data".into())
            } else {
                ("Deep", "Full media extraction failed".into())
            };
            by_volume
                .entry(VolumeId::new(row.get::<_, String>(1)?))
                .or_default()
                .push(MediaFailure {
                    id: row.get(0)?,
                    path,
                    extension: ext,
                    stage,
                    reason,
                    deep: row.get(6)?,
                });
        }
        Ok(by_volume)
    }
}
