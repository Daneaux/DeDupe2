use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::dates::is_event_name;
use super::duplicates::confirmed_groups;
use super::journal::Journal;
use super::library::MovePlan;
use super::naming::NameRegistry;
use super::safe_fs::remove_if_empty;
use super::{FileMoverError, Progress};
use crate::hashing::moves::MoveOp;
use crate::hashing::HashService;

#[derive(Debug)]
pub struct ConsolidationOutcome {
    pub folded_groups: usize,
    pub purged_files: usize,
    pub moved_files: usize,
}

#[derive(Debug)]
pub struct ConsolidationPlan {
    pub purgatory: PathBuf,
    pub entries: Vec<ConsolidationEntry>,
}

#[derive(Debug)]
pub struct ConsolidationEntry {
    pub keeper: String,
    pub folded: Vec<String>,
    pub moved: Vec<MovePlan>,
    pub purged: Vec<MovePlan>,
}

struct EventFolder {
    path: PathBuf,
    name: String,
}

/// What [`consolidate_events`] would do, without touching any file.
pub fn preview_consolidate_events(
    dir: &Path,
    purgatory: Option<&Path>,
    hashing: &HashService,
    progress: Progress,
) -> Result<ConsolidationPlan, FileMoverError> {
    consolidate_plan(dir, purgatory, hashing, progress)
}

/// Fold same-day event folders into one: unique files move into the
/// keeper folder (journaled transfers), proven duplicates go to purgatory
/// (journaled purges naming their keeper), emptied folders are removed.
pub fn consolidate_events(
    dir: &Path,
    purgatory: Option<&Path>,
    hashing: &HashService,
    progress: Progress,
) -> Result<ConsolidationOutcome, FileMoverError> {
    let plan = consolidate_plan(dir, purgatory, hashing, progress)?;
    let journal = Journal::new(hashing, "consolidate");

    let moves_total: usize = plan
        .entries
        .iter()
        .map(|e| e.moved.len() + e.purged.len())
        .sum();

    let mut outcome = ConsolidationOutcome {
        folded_groups: 0,
        purged_files: 0,
        moved_files: 0,
    };
    let mut done = 0usize;

    for entry in &plan.entries {
        for m in &entry.moved {
            journal.place(
                &m.source,
                &m.target,
                MoveOp::Transfer,
                None,
                "consolidate same-day events",
            )?;
            outcome.moved_files += 1;
            done += 1;
            progress(done, moves_total);
        }
        for m in &entry.purged {
            let keeper = m.keeper.as_deref();
            let reason = match keeper {
                Some(keeper) => format!("proven duplicate of {}", keeper.display()),
                None => "proven duplicate".to_string(),
            };
            journal.place(&m.source, &m.target, MoveOp::Purge, keeper, &reason)?;
            outcome.purged_files += 1;
            done += 1;
            progress(done, moves_total);
        }
        for name in &entry.folded {
            remove_if_empty(&dir.join(name));
        }
        outcome.folded_groups += 1;
    }

    Ok(outcome)
}

fn consolidate_plan(
    dir: &Path,
    purgatory: Option<&Path>,
    hashing: &HashService,
    progress: Progress,
) -> Result<ConsolidationPlan, FileMoverError> {
    let purgatory = match purgatory {
        Some(p) => p.to_path_buf(),
        None => default_event_purgatory(dir),
    };

    let groups = group_event_folders(dir)?;
    let mut entries = Vec::new();

    for mut group in groups {
        group.retain(|event| !hashing.options.excludes_tree(&event.path));
        if group.len() < 2 {
            continue;
        }

        group.sort_by(|a, b| {
            b.name
                .len()
                .cmp(&a.name.len())
                .then_with(|| a.name.cmp(&b.name))
        });
        let keeper = &group[0];

        let mut files: Vec<(PathBuf, usize)> = Vec::new();
        for (idx, folder) in group.iter().enumerate() {
            for p in hashing
                .scan_files(&folder.path)
                .map_err(|e| FileMoverError::Other(e.to_string()))?
            {
                files.push((p, idx));
            }
        }

        let abs: Vec<PathBuf> = files.iter().map(|(p, _)| p.clone()).collect();
        // Purge only files whose full content matches the group's keeper;
        // each purged file remembers its keeper (by index).
        let mut keeper_of: HashMap<usize, usize> = HashMap::new();
        for content_group in confirmed_groups(&abs, hashing, progress) {
            for &dup in &content_group[1..] {
                keeper_of.insert(dup, content_group[0]);
            }
        }

        let mut keep_names = NameRegistry::new();
        let mut purge_names = NameRegistry::new();

        let filename = |path: &Path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string()
        };

        // Where every kept file ends up: its own folder, or the keeper
        // folder it is moved into.
        let mut moved = Vec::new();
        let mut final_path: HashMap<usize, PathBuf> = HashMap::new();
        for (i, (path, origin)) in files.iter().enumerate() {
            if keeper_of.contains_key(&i) {
                continue;
            }
            if *origin == 0 {
                final_path.insert(i, path.clone());
            } else {
                let unique = keep_names.claim(&keeper.path, &filename(path));
                let target = keeper.path.join(&unique);
                final_path.insert(i, target.clone());
                moved.push(MovePlan {
                    source: path.clone(),
                    target,
                    keeper: None,
                });
            }
        }

        let mut purged_plans = Vec::new();
        for (i, (path, origin)) in files.iter().enumerate() {
            let Some(keeper_index) = keeper_of.get(&i) else {
                continue;
            };
            let dest_dir = purgatory.join(&group[*origin].name);
            let unique = purge_names.claim(&dest_dir, &filename(path));
            purged_plans.push(MovePlan {
                source: path.clone(),
                target: dest_dir.join(&unique),
                keeper: final_path.get(keeper_index).cloned(),
            });
        }

        let folded: Vec<String> = group[1..].iter().map(|f| f.name.clone()).collect();
        entries.push(ConsolidationEntry {
            keeper: keeper.name.clone(),
            folded,
            moved,
            purged: purged_plans,
        });
    }

    Ok(ConsolidationPlan { purgatory, entries })
}

pub fn default_event_purgatory(dir: &Path) -> PathBuf {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("photos");
    dir.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{name}-purgatory"))
}

fn group_event_folders(dir: &Path) -> Result<Vec<Vec<EventFolder>>, FileMoverError> {
    let mut groups: HashMap<String, Vec<EventFolder>> = HashMap::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_event_name(&name) {
            continue;
        }
        let key = name[..5].to_string();
        groups.entry(key).or_default().push(EventFolder {
            path: entry.path(),
            name,
        });
    }

    let mut list: Vec<Vec<EventFolder>> = groups.into_values().collect();
    list.sort_by(|a, b| a[0].name.cmp(&b[0].name));
    Ok(list)
}
