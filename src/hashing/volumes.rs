//! Explicit, volume-scoped media refresh. No file operations beyond reads.
use super::{
    identity::{normalize_rel_path, path_below, Located, VolumeId},
    HashService,
};
use crate::image_reader::{
    collect_filtered, is_skipped_dir, is_supported_image, skipped_name, ImageReaderError,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

#[derive(serde::Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    Refresh,
    Shallow,
    Deep,
    Retry,
}

#[derive(Default, serde::Serialize)]
pub(crate) struct Refresh {
    pub scanned: usize,
    pub recovered: usize,
    pub retry: bool,
    pub reused: usize,
    pub failed: usize,
    pub missing: usize,
    pub excluded_paths: usize,
    pub errors: Vec<String>,
}

impl Refresh {
    fn skip(&mut self, error: String) {
        self.failed += 1;
        if self.errors.len() < 100 {
            self.errors.push(error);
        }
    }
}

// Each discovered file consumes its prior cache entry immediately. Only
// unmatched paths need an explicit existence check after the walk.
struct CachedPaths {
    unseen: HashSet<String>,
    total: usize,
    excluded: usize,
}

impl CachedPaths {
    fn seen(&mut self, folder: &Path, prefix: &str, path: &Path) {
        if self.unseen.is_empty() {
            return;
        }
        if let Some(relative) = path.strip_prefix(folder).ok().and_then(normalize_rel_path) {
            if prefix.is_empty() {
                self.unseen.remove(&relative);
            } else {
                self.unseen.remove(&format!("{prefix}/{relative}"));
            }
        }
    }

    fn done(&self) -> usize {
        self.total - self.unseen.len()
    }
}

impl HashService {
    pub(crate) fn refresh_volume(
        &self,
        id: &VolumeId,
        folder: &Path,
        mode: Mode,
        mut progress: impl FnMut(&str, usize, usize, usize, &Path),
    ) -> Result<Refresh, String> {
        let folder = folder.canonicalize().map_err(|e| e.to_string())?;
        if !folder.is_dir() {
            return Err("Choose a mounted directory.".into());
        }
        let location = self.identity().locate(&folder).map_err(|e| e.to_string())?;
        if &location.file.volume != id {
            return Err("The folder is no longer on the selected volume. Reload Volumes.".into());
        }
        if self.options.excludes_tree(&folder) {
            return Err("The selected folder is inside an ignored library or app.".into());
        }
        self.note_volume(&folder);
        if matches!(mode, Mode::Retry) {
            return self.retry_failures(id, &folder, &location.file.rel_path, progress);
        }
        let mut report = Refresh::default();
        progress("Loading cached paths", 0, 0, 0, &folder);
        let mut cached = self.cached_paths(&location)?;
        report.excluded_paths = cached.excluded;
        let mut last = std::time::Instant::now();
        progress("Scanning", 0, cached.total, 0, &folder);
        for entry in WalkDir::new(&folder)
            .same_file_system(true)
            .into_iter()
            .filter_entry(|entry| {
                !is_skipped_dir(entry)
                    && !(entry.file_type().is_dir() && self.options.excludes_dir(entry.path()))
            })
        {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if e.depth() == 0 => return Err(e.to_string()),
                Err(e) => {
                    report.skip(e.to_string());
                    continue;
                }
            };
            let path = entry.path();
            let media = entry.file_type().is_file() && is_supported_image(path);
            if (media && report.scanned == 0 && report.failed == 0)
                || last.elapsed().as_millis() >= 250
            {
                progress(
                    "Scanning",
                    cached.done(),
                    cached.total,
                    report.scanned,
                    path,
                );
                last = std::time::Instant::now();
            }
            if media {
                cached.seen(&folder, &location.file.rel_path, path);
                match self.refresh_file(path, id, mode) {
                    Ok(_) => report.scanned += 1,
                    Err(e) => report.skip(format!("{}: {e}", path.display())),
                }
            }
        }
        let matched = cached.done();
        let total = cached.total;
        report.missing = self.check_missing(&folder, &location, cached.unseen, |index, path| {
            if index == 0 || last.elapsed().as_millis() >= 250 {
                progress(
                    "Verifying missing files",
                    matched + index,
                    total,
                    report.scanned,
                    path,
                );
                last = std::time::Instant::now();
            }
        })?;
        progress("Finishing", total, total, report.scanned, &folder);
        report.reused = self.stats().reused;
        Ok(report)
    }

    fn retry_failures(
        &self,
        id: &VolumeId,
        folder: &Path,
        prefix: &str,
        mut progress: impl FnMut(&str, usize, usize, usize, &Path),
    ) -> Result<Refresh, String> {
        let mut report = Refresh {
            retry: true,
            ..Default::default()
        };
        let mut failures = self
            .store()
            .media_failures(Some(id))
            .map_err(|e| e.to_string())?
            .remove(id)
            .unwrap_or_default();
        failures.retain(|item| {
            let path = Path::new(&item.path);
            path.starts_with(prefix) && !self.options.excludes_tree(path)
        });
        let total = failures.len();
        let mut last = std::time::Instant::now();
        for (i, item) in failures.into_iter().enumerate() {
            if i == 0 || last.elapsed().as_millis() > 150 {
                progress("Retrying failures", i, total, i, Path::new(&item.path));
                last = std::time::Instant::now();
            }
            let attempt = (|| {
                let path = self.failure_path(id, folder, &item)?;
                let outcome = self.refresh_file(
                    &path,
                    id,
                    if item.deep { Mode::Deep } else { Mode::Shallow },
                );
                if !outcome.map_err(|e| e.to_string())? {
                    return Err(super::diagnostics::explain(&path, &item));
                }
                Ok::<_, String>(())
            })();
            report.scanned += 1;
            match attempt {
                Ok(()) => report.recovered += 1,
                Err(e) => report.skip(format!("{} — {e}", item.path)),
            }
        }
        progress("Finished retry", total, total, total, folder);
        Ok(report)
    }

    pub(crate) fn scan_files(&self, root: &Path) -> Result<Vec<PathBuf>, ImageReaderError> {
        let location = if self.options.refresh {
            Some(
                self.identity()
                    .locate(root)
                    .map_err(|e| ImageReaderError::new(e.to_string()))?,
            )
        } else {
            None
        };
        let paths = collect_filtered(root, self.options)?;
        if let Some(location) = location {
            let mut cached = self
                .cached_paths(&location)
                .map_err(ImageReaderError::new)?;
            for path in &paths {
                cached.seen(root, &location.file.rel_path, path);
            }
            self.check_missing(root, &location, cached.unseen, |_, _| {})
                .map_err(ImageReaderError::new)?;
        }
        Ok(paths)
    }

    fn cached_paths(&self, location: &Located) -> Result<CachedPaths, String> {
        let prefix = &location.file.rel_path;
        let mut unseen = self
            .store()
            .present_paths(&location.file.volume, prefix)
            .map_err(|e| e.to_string())?;
        let mut excluded = 0;
        unseen.retain(|rel| {
            let path = Path::new(rel);
            let Ok(tail) = path.strip_prefix(prefix) else {
                return false;
            };
            if path
                .parent()
                .is_some_and(|dir| self.options.excludes_tree(dir))
                || tail
                    .parent()
                    .is_some_and(|dir| dir.iter().any(skipped_name))
            {
                excluded += 1;
                return false;
            }
            is_supported_image(path)
        });
        Ok(CachedPaths {
            total: unseen.len(),
            unseen,
            excluded,
        })
    }

    // An incomplete walk alone is never evidence of a deletion.
    fn check_missing(
        &self,
        folder: &Path,
        location: &Located,
        unseen: HashSet<String>,
        mut progress: impl FnMut(usize, &Path),
    ) -> Result<usize, String> {
        let id = &location.file.volume;
        let prefix = &location.file.rel_path;
        let mut missing = Vec::new();
        for (index, rel) in unseen.into_iter().enumerate() {
            if normalize_rel_path(Path::new(&rel)).as_ref() != Some(&rel) {
                continue;
            }
            let Ok(tail) = Path::new(&rel).strip_prefix(prefix) else {
                continue;
            };
            let Some(tail) = tail.to_str() else {
                continue;
            };
            let direct = folder.join(tail);
            progress(index, &direct);
            // Avoid enumerating the whole parent for every deleted file.
            // Only non-ASCII paths need the Unicode normalization fallback.
            let path = if tail.is_ascii() {
                direct
            } else {
                path_below(folder, tail)
            };
            if std::fs::symlink_metadata(&path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                missing.push(rel);
            }
        }
        if !missing.is_empty() {
            let now = self.identity().locate(folder).map_err(|e| e.to_string())?;
            if now.file != location.file || now.stat.dev != location.stat.dev {
                return Err("The volume changed during refresh.".into());
            }
            return self
                .store()
                .mark_missing(id, &missing)
                .map_err(|e| e.to_string());
        }
        Ok(0)
    }
}
