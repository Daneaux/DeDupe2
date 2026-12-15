//! Merge unchanged backups by basename and length. Only a cross-volume
//! transfer needs to read file contents, to verify the new copy.
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use walkdir::WalkDir;

use crate::hashing::{
    identity::{FileStat, MARKER_DIR},
    moves::new_run,
    HashService,
};

#[derive(Serialize)]
pub struct Entry {
    source: PathBuf,
    root_index: usize,
    target: PathBuf,
    bytes: u64,
}

#[derive(Serialize, Default)]
pub struct Plan {
    roots: Vec<PathBuf>,
    authority_files: usize,
    already_present: usize,
    repeated: usize,
    entries: Vec<Entry>,
    skipped: Vec<String>,
    token: String,
}

#[derive(Clone, Serialize)]
#[serde(tag = "phase", rename_all = "lowercase")]
pub enum Progress {
    Scanning {
        side: usize,
        directory: String,
        files: usize,
        folders: usize,
        skipped: usize,
        fraction: f64,
        done: bool,
    },
    Rechecking {
        checked: usize,
    },
    Planning {
        checked: usize,
        total: usize,
    },
    Moving {
        completed: usize,
        moved: usize,
        failed: usize,
        total: usize,
        source: PathBuf,
        bytes: u64,
    },
}

#[derive(Clone, Serialize, Default)]
pub struct Outcome {
    moved: usize,
    errors: Vec<String>,
    skipped: Vec<String>,
}

fn root(path: &Path) -> Result<PathBuf, String> {
    let dir = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !dir.is_dir() || dir.components().any(|c| c.as_os_str() == MARKER_DIR) {
        return Err(format!("Choose a backup folder: {}", dir.display()));
    }
    Ok(dir)
}

type Key = (OsString, u64);

// Split each directory's share of the progress bar among its children.
// This gives a monotonic estimate without a second pass over a network tree.
fn visit(
    options: crate::image_reader::ScanOptions,
    dir: &Path,
    side: usize,
    skipped: &mut Vec<String>,
    report: &mut impl FnMut(Progress),
    mut file: impl FnMut(&Path, Key) -> Result<(), String>,
) -> Result<(), String> {
    let mut files = 0;
    let mut folders = 0;
    let initial_skips = skipped.len();
    let mut last = std::time::Instant::now();
    let mut pending = vec![(dir.to_owned(), 0.0, 1.0)];
    while let Some((path, start, weight)) = pending.pop() {
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) if path == dir && !meta.is_dir() => {
                return Err(format!("Folder changed during scan: {}", dir.display()));
            }
            Ok(meta) => meta,
            Err(e) if side == 0 && path == dir => {
                return Err(format!("Cannot read authority {}: {e}", path.display()))
            }
            Err(e) => {
                skipped.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        if meta.is_dir() && options.excludes_dir(&path) {
            continue;
        }
        if path == dir || last.elapsed().as_millis() >= 150 {
            let current = if meta.is_dir() {
                &path
            } else {
                path.parent().unwrap_or(dir)
            };
            report(Progress::Scanning {
                side,
                directory: current.display().to_string(),
                files,
                folders,
                skipped: skipped.len() - initial_skips,
                fraction: start,
                done: false,
            });
            last = std::time::Instant::now();
        }
        if meta.is_file() {
            files += 1;
            if path.to_str().is_none() {
                skipped.push(format!("{}: unsupported filename encoding", path.display()));
                continue;
            }
            if let Err(e) = file(&path, (path.file_name().unwrap().to_owned(), meta.len())) {
                skipped.push(format!("{}: {e}", path.display()));
            }
        } else if meta.is_dir() {
            let entries = match fs::read_dir(&path) {
                Ok(entries) => entries,
                Err(e) if side == 0 && path == dir => {
                    return Err(format!("Cannot read authority {}: {e}", path.display()))
                }
                Err(e) => {
                    skipped.push(format!("{}: {e}", path.display()));
                    continue;
                }
            };
            folders += 1;
            let mut children = Vec::new();
            for entry in entries {
                match entry {
                    Ok(entry) => {
                        let name = entry.file_name();
                        if ![
                            ".DS_Store",
                            MARKER_DIR,
                            ".Trashes",
                            ".Trash",
                            ".Spotlight-V100",
                            "#recycle",
                        ]
                        .iter()
                        .any(|ignored| name == *ignored)
                        {
                            children.push(entry.path());
                        }
                    }
                    Err(e) => skipped.push(format!("{}: {e}", path.display())),
                }
            }
            children.sort_unstable();
            let share = weight / children.len().max(1) as f64;
            for (i, child) in children.into_iter().enumerate().rev() {
                pending.push((child, start + share * i as f64, share));
            }
        }
    }
    report(Progress::Scanning {
        side,
        directory: dir.display().to_string(),
        files,
        folders,
        skipped: skipped.len() - initial_skips,
        fraction: 1.0,
        done: true,
    });
    Ok(())
}

// Reserve both files and directories so a file in one backup can be a
// directory in another. Never route a move through a symlink.
#[derive(Default)]
struct Targets {
    files: HashSet<PathBuf>,
    dirs: HashSet<PathBuf>,
}

impl Targets {
    fn available(&mut self, authority: &Path, target: &Path) -> Result<bool, String> {
        let mut parent = authority.to_owned();
        for part in target.parent().unwrap().strip_prefix(authority).unwrap() {
            parent.push(part);
            if self.files.contains(&parent) {
                return Ok(false);
            }
            if self.dirs.contains(&parent) {
                continue;
            }
            match fs::symlink_metadata(&parent) {
                Ok(m) if !m.is_dir() => return Ok(false),
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("{}: {e}", parent.display()))
                }
                _ => {}
            }
            self.dirs.insert(parent.clone());
        }
        if self.files.contains(target) || self.dirs.contains(target) {
            return Ok(false);
        }
        match fs::symlink_metadata(target) {
            Ok(_) => Ok(false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(format!("{}: {e}", target.display())),
        }
    }

    fn reserve(&mut self, authority: &Path, relative: &Path) -> Result<PathBuf, String> {
        let mut target = authority.join(relative);
        let mut n = 0;
        while !self.available(authority, &target)? {
            // Keep the original basename so subsequent scans still match.
            n += 1;
            target = authority
                .join(format!("Backup conflicts {n}"))
                .join(relative.file_name().unwrap());
        }
        self.files.insert(target.clone());
        Ok(target)
    }
}

// Each selected branch maps to the first folder to keep. Only derive
// destinations from actual source components, never from submitted paths.
pub type Layout = HashMap<PathBuf, PathBuf>;

fn relative_target<'a>(source: &'a Path, root: &Path, layout: &Layout) -> Result<&'a Path, String> {
    for branch in source
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(root))
    {
        if let Some(start) = layout.get(branch) {
            let anchor = branch
                .ancestors()
                .find(|p| *p == start && (branch == root || *p == branch))
                .and_then(Path::parent)
                .ok_or_else(|| format!("Invalid folder selection for {}", branch.display()))?;
            return Ok(source.strip_prefix(anchor).unwrap());
        }
    }
    Ok(source.strip_prefix(root).unwrap())
}

pub fn preview(authority: &Path, sources: &[PathBuf], layout: &Layout) -> Result<Plan, String> {
    plan_moves(authority, sources, layout, Default::default(), &mut |_| {})
}

fn checked_roots(authority: &Path, sources: &[PathBuf]) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let authority = root(authority)?;
    if sources.is_empty() {
        return Err("Enter at least one source folder.".into());
    }
    let mut roots = vec![authority.clone()];
    for path in sources {
        let dir = root(path)?;
        if roots
            .iter()
            .any(|p| p.starts_with(&dir) || dir.starts_with(p))
        {
            return Err(format!(
                "Folders must be separate and cannot overlap: {}",
                dir.display()
            ));
        }
        roots.push(dir);
    }

    Ok((authority, roots.split_off(1)))
}

pub(crate) fn plan_moves(
    authority: &Path,
    sources: &[PathBuf],
    layout: &Layout,
    options: crate::image_reader::ScanOptions,
    report: &mut impl FnMut(Progress),
) -> Result<Plan, String> {
    let (authority, roots) = checked_roots(authority, sources)?;
    if options.excludes_tree(&authority) || roots.iter().any(|root| options.excludes_tree(root)) {
        return Err("A selected folder is inside an ignored library or app.".into());
    }
    let mut plan = Plan::default();
    let mut existing = HashSet::new();
    visit(
        options,
        &authority,
        0,
        &mut plan.skipped,
        report,
        |_, key| {
            plan.authority_files += 1;
            existing.insert(key);
            Ok(())
        },
    )?;
    let mut selected = HashSet::new();
    plan.roots = roots;
    for (root_index, dir) in plan.roots.iter().enumerate() {
        visit(
            options,
            dir,
            root_index + 1,
            &mut plan.skipped,
            report,
            |path, key| {
                let bytes = key.1;
                if existing.contains(&key) {
                    plan.already_present += 1;
                } else if selected.contains(&key) {
                    plan.repeated += 1;
                } else {
                    // Check the candidate can be opened without reading its contents.
                    // An unreadable first copy must not hide a later usable copy.
                    fs::File::open(path).map_err(|e| e.to_string())?;
                    selected.insert(key);
                    plan.entries.push(Entry {
                        source: path.to_owned(),
                        root_index,
                        target: PathBuf::new(),
                        bytes,
                    });
                }
                Ok(())
            },
        )?;
    }
    let mut targets = Targets::default();
    // Fingerprint only the proposed paths and sizes, never file contents.
    let mut token = blake3::Hasher::new();
    let total = plan.entries.len();
    let mut ready = Vec::with_capacity(total);
    for (checked, mut entry) in plan.entries.into_iter().enumerate() {
        if checked % 100 == 0 {
            report(Progress::Planning { checked, total });
        }
        let relative = relative_target(&entry.source, &plan.roots[entry.root_index], layout)?;
        match targets.reserve(&authority, relative) {
            Ok(target) => entry.target = target,
            Err(e) => {
                plan.skipped
                    .push(format!("{} → {e}", entry.source.display()));
                continue;
            }
        }
        serde_json::to_writer(&mut token, &entry).map_err(|e| e.to_string())?;
        ready.push(entry);
    }
    plan.entries = ready;
    plan.token = token.finalize().to_hex().to_string();
    Ok(plan)
}

pub fn run(
    authority: &Path,
    sources: &[PathBuf],
    layout: &Layout,
    token: &str,
    hashing: &HashService,
    verify_hash: bool,
    mut report: impl FnMut(Progress),
) -> Result<Outcome, String> {
    let plan = plan_moves(authority, sources, layout, hashing.options, &mut report)?;
    if token != plan.token {
        return Err("The list of moves changed. Preview again before moving files.".into());
    }
    let run = new_run("backups");
    let mut outcome = Outcome {
        skipped: plan.skipped,
        ..Outcome::default()
    };
    let total = plan.entries.len();
    for (completed, entry) in plan.entries.into_iter().enumerate() {
        report(Progress::Moving {
            completed,
            moved: outcome.moved,
            failed: outcome.errors.len(),
            total,
            source: entry.source.clone(),
            bytes: entry.bytes,
        });
        let src = &entry.source;
        if !fs::symlink_metadata(src).is_ok_and(|m| m.is_file() && m.len() == entry.bytes) {
            outcome
                .skipped
                .push(format!("Source changed or unavailable: {}", src.display()));
            continue;
        }
        match hashing.move_backup(src, &entry.target, &run, verify_hash) {
            Ok(_) => outcome.moved += 1,
            Err(
                e @ crate::hashing::moves::MoveError::Transfer(
                    super::TransferError::SourceUnreadable(_) | super::TransferError::SourceHash(_),
                ),
            ) => outcome.skipped.push(format!("{}: {e}", src.display())),
            Err(e) => outcome.errors.push(format!(
                "{} → {}: {e}",
                src.display(),
                entry.target.display()
            )),
        }
    }
    Ok(outcome)
}

impl Plan {
    pub(crate) fn record_volumes(&self, hashing: &HashService, authority: &Path) {
        hashing.note_volume(authority);
        for root in &self.roots {
            hashing.note_volume(root);
        }
    }

    pub(crate) fn contains_folder(&self, folder: &Path, token: &str) -> bool {
        self.token == token
            && self
                .entries
                .iter()
                .any(|entry| entry.source.starts_with(folder))
    }
}

#[derive(Serialize)]
pub struct Removal {
    folder: PathBuf,
    items: usize,
    bytes: u64,
    pub(crate) confirmation: String,
}

/// Inventory the entire folder, including hidden and duplicate files excluded
/// from the move table. Never follow links or cross a filesystem boundary.
pub fn review_removal(
    authority: &Path,
    sources: &[PathBuf],
    folder: &Path,
    protected: &[PathBuf],
) -> Result<Removal, String> {
    review_filtered(authority, sources, folder, protected, Default::default())
}

pub(crate) fn review_filtered(
    authority: &Path,
    sources: &[PathBuf],
    folder: &Path,
    protected: &[PathBuf],
    options: crate::image_reader::ScanOptions,
) -> Result<Removal, String> {
    let (authority, roots) = checked_roots(authority, sources)?;
    let actual = root(folder)?;
    if actual != folder || !roots.iter().any(|dir| actual.starts_with(dir)) {
        return Err("Choose a real folder within a source tree.".into());
    }
    if protected.iter().any(|p| p.starts_with(&actual)) {
        return Err("This folder contains files used by DeDupe2.".into());
    }
    let parent = actual.parent().ok_or("Cannot remove a filesystem root.")?;
    let device = FileStat::of(&fs::metadata(parent).map_err(|e| e.to_string())?).dev;
    let mut stamp = blake3::Hasher::new();
    serde_json::to_writer(&mut stamp, &(authority, roots)).map_err(|e| e.to_string())?;
    let mut items = 0;
    let mut bytes = 0;
    for entry in WalkDir::new(&actual)
        .follow_root_links(false)
        .sort_by_file_name()
    {
        let entry = entry.map_err(|e| e.to_string())?;
        let meta = entry.metadata().map_err(|e| e.to_string())?;
        let stat = FileStat::of(&meta);
        if meta.is_dir() && options.excludes_dir(entry.path()) {
            return Err(
                "This folder contains an ignored library or app. Choose a smaller folder.".into(),
            );
        }
        if stat.dev != device
            || entry.file_name() == MARKER_DIR
            || (entry.depth() == 0 && !meta.is_dir())
        {
            return Err(
                "Cannot remove a mounted volume, a folder containing one, or a DeDupe2 marker."
                    .into(),
            );
        }
        if entry.depth() > 0 {
            items += 1;
        }
        if meta.is_file() {
            bytes += meta.len();
        }
        serde_json::to_writer(
            &mut stamp,
            &(
                entry.path(),
                meta.is_dir(),
                meta.is_symlink(),
                stat.dev,
                stat.file_id,
                stat.size,
                stat.mtime_ns,
            ),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(Removal {
        folder: actual,
        items,
        bytes,
        confirmation: stamp.finalize().to_hex().to_string(),
    })
}

impl Removal {
    pub fn apply(
        self,
        confirmation: &str,
        permanent: bool,
        hashing: &HashService,
    ) -> Result<(), String> {
        if confirmation != self.confirmation {
            return Err("The folder changed. Review its contents again before deleting.".into());
        }
        let name = hashing
            .identity()
            .name(&self.folder)
            .map_err(|e| e.to_string())?;
        if name.rel_path.is_empty() || root(&self.folder)? != self.folder {
            return Err("The selected folder changed or is a volume root.".into());
        }
        super::safe_fs::remove_backup_folder(&self.folder, permanent)?;
        if let Err(e) = hashing
            .store()
            .mark_folder_gone(&name.volume, &name.rel_path)
        {
            tracing::warn!("could not mark removed backup folder as gone: {e}");
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn skips_links_and_share_markers_and_never_moves_through_a_link() {
        let temp = tempfile::tempdir().unwrap();
        let library = temp.path().join("library");
        let backup = temp.path().join("backup");
        let outside = temp.path().join("outside");
        fs::create_dir(&library).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::create_dir_all(backup.join("sub")).unwrap();
        fs::create_dir(backup.join(MARKER_DIR)).unwrap();
        fs::write(backup.join(".dedupe2/volume-id"), b"id").unwrap();
        fs::write(backup.join("sub/new"), b"data").unwrap();
        fs::write(outside.join("other"), b"other").unwrap();
        symlink(&outside, backup.join("link")).unwrap();
        symlink(&outside, library.join("sub")).unwrap();

        let sources = [backup];
        let plan = preview(&library, &sources, &Layout::new()).unwrap();
        assert_eq!(plan.entries.len(), 1);
        let hashing = HashService::in_memory().unwrap();
        let outcome = run(
            &library,
            &sources,
            &Layout::new(),
            &plan.token,
            &hashing,
            true,
            |_| {},
        )
        .unwrap();
        assert_eq!(outcome.moved, 1);
        assert!(library.join("Backup conflicts 1/new").exists());
        assert!(!outside.join("new").exists());
    }
}
