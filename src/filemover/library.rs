use std::collections::HashMap;
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::duplicates::confirmed_groups;
use super::journal::{op_for, Journal};
use super::naming::{file_name, NameRegistry};
use super::{FileMoverError, Operation, Progress};
use crate::hashing::moves::MoveOp;
use crate::hashing::HashService;
use crate::image_reader::is_supported_image;

#[derive(Debug)]
pub struct MergeOutcome {
    pub kept: Vec<PathBuf>,
    pub purged: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct MovePlan {
    pub source: PathBuf,
    pub target: PathBuf,
    /// For a duplicate headed to purgatory: where its proven-identical
    /// keeper will be once the plan's other moves are done.
    pub keeper: Option<PathBuf>,
}

#[derive(Debug)]
pub struct DuplicateGroup {
    pub kept: MovePlan,
    pub purged: Vec<MovePlan>,
}

#[derive(Debug)]
pub struct MergePlan {
    pub destination: PathBuf,
    pub purgatory: PathBuf,
    pub duplicate_groups: Vec<DuplicateGroup>,
    pub uniques: Vec<MovePlan>,
}

struct SourceFile {
    path: PathBuf,
    rel: PathBuf,
}

/// What [`merge_libraries`] would do, without touching any file.
pub fn preview_merge(
    sources: &[PathBuf],
    destination: &Path,
    purgatory: Option<&Path>,
    hashing: &HashService,
    progress: Progress,
) -> Result<MergePlan, FileMoverError> {
    plan_merge(sources, destination, purgatory, hashing, progress)
}

/// Merge the libraries: each group's keeper and every unique file go to
/// the destination (journaled transfers), the keeper's proven duplicates go
/// to purgatory (journaled purges naming the keeper at its new place).
/// With [`Operation::Copy`] everything is copied instead.
pub fn merge_libraries(
    sources: &[PathBuf],
    destination: &Path,
    purgatory: Option<&Path>,
    op: Operation,
    hashing: &HashService,
    progress: Progress,
) -> Result<MergeOutcome, FileMoverError> {
    let plan = plan_merge(sources, destination, purgatory, hashing, progress)?;
    let journal = Journal::new(hashing, "merge-libraries");

    let moved_total = plan.duplicate_groups.len()
        + plan
            .duplicate_groups
            .iter()
            .map(|g| g.purged.len())
            .sum::<usize>()
        + plan.uniques.len();

    let mut kept = Vec::new();
    let mut purged = Vec::new();
    let mut done = 0usize;
    let transfer = op_for(op, MoveOp::Transfer);

    for group in &plan.duplicate_groups {
        journal.place(
            &group.kept.source,
            &group.kept.target,
            transfer,
            None,
            "library merge: keeper",
        )?;
        done += 1;
        progress(done, moved_total);
        kept.push(group.kept.target.clone());
        for p in &group.purged {
            let keeper = (op == Operation::Move).then_some(group.kept.target.as_path());
            let reason = format!("proven duplicate of {}", group.kept.target.display());
            journal.place(
                &p.source,
                &p.target,
                op_for(op, MoveOp::Purge),
                keeper,
                &reason,
            )?;
            done += 1;
            progress(done, moved_total);
            purged.push(p.target.clone());
        }
    }
    for u in &plan.uniques {
        journal.place(
            &u.source,
            &u.target,
            transfer,
            None,
            "library merge: unique",
        )?;
        done += 1;
        progress(done, moved_total);
        kept.push(u.target.clone());
    }

    Ok(MergeOutcome { kept, purged })
}

fn plan_merge(
    sources: &[PathBuf],
    destination: &Path,
    purgatory: Option<&Path>,
    hashing: &HashService,
    progress: Progress,
) -> Result<MergePlan, FileMoverError> {
    let purgatory = match purgatory {
        Some(p) => p.to_path_buf(),
        None => default_purgatory(sources),
    };

    let mut all: Vec<SourceFile> = Vec::new();
    for source in sources {
        collect_files(source, &mut all)?;
    }
    all.retain(|f| split_event(&f.rel).is_some());

    let paths: Vec<PathBuf> = all.iter().map(|f| f.path.clone()).collect();
    // Only files with proven-identical content form a duplicate group.
    let groups = confirmed_groups(&paths, hashing, progress);

    let canonical = canonical_folders(&all);

    let mut dest_names = NameRegistry::new();
    let mut purg_names = NameRegistry::new();

    let mut duplicate_groups = Vec::new();
    let mut uniques = Vec::new();

    for group in &groups {
        let kept_index = group[0];
        let kept_source = all[kept_index].path.clone();
        let kept_target = dest_target(&all[kept_index], &canonical, destination, &mut dest_names)?;

        if group.len() == 1 {
            uniques.push(MovePlan {
                source: kept_source,
                target: kept_target,
                keeper: None,
            });
        } else {
            let purged = group[1..]
                .iter()
                .map(|&i| MovePlan {
                    source: all[i].path.clone(),
                    target: purg_target(&all[i], &purgatory, &mut purg_names),
                    keeper: Some(kept_target.clone()),
                })
                .collect();
            duplicate_groups.push(DuplicateGroup {
                kept: MovePlan {
                    source: kept_source,
                    target: kept_target,
                    keeper: None,
                },
                purged,
            });
        }
    }

    Ok(MergePlan {
        destination: destination.to_path_buf(),
        purgatory,
        duplicate_groups,
        uniques,
    })
}

/// Default purge location: a `purgatory` folder at the shared root (common
/// parent) of the source trees.
pub fn default_purgatory(sources: &[PathBuf]) -> PathBuf {
    let mut common = match sources.iter().find_map(|s| s.parent()) {
        Some(p) => p.to_path_buf(),
        None => return PathBuf::from("purgatory"),
    };

    for source in sources {
        let s = source.as_path();
        while !s.starts_with(&common) {
            match common.parent() {
                Some(p) => common = p.to_path_buf(),
                None => return PathBuf::from("purgatory"),
            }
        }
    }

    common.join("purgatory")
}

fn collect_files(source: &Path, out: &mut Vec<SourceFile>) -> Result<(), FileMoverError> {
    for entry in WalkDir::new(source)
        .into_iter()
        .filter_entry(|e| !crate::image_reader::is_skipped_dir(e))
    {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.into_path();
        if !is_supported_image(&path) {
            continue;
        }
        let rel = path
            .strip_prefix(source)
            .map_err(|e| FileMoverError::Other(e.to_string()))?
            .to_path_buf();
        out.push(SourceFile { path, rel });
    }
    Ok(())
}

fn split_event(rel: &Path) -> Option<(String, String, String)> {
    let file = file_name(rel);
    let parent = rel.parent()?;
    let mut comps = parent.components();
    let year = comps.next()?.as_os_str().to_string_lossy().into_owned();
    let event = comps.next()?.as_os_str().to_string_lossy().into_owned();
    if event.is_empty() {
        return None;
    }
    Some((year, event, file))
}

fn canonical_folders(all: &[SourceFile]) -> HashMap<(String, String), String> {
    let mut map: HashMap<(String, String), String> = HashMap::new();
    for file in all {
        if let Some((year, event, _)) = split_event(&file.rel) {
            let mmdd: String = event.chars().take(5).collect();
            map.entry((year, mmdd))
                .and_modify(|name| {
                    if event.len() > name.len() {
                        *name = event.clone();
                    }
                })
                .or_insert(event);
        }
    }
    map
}

fn destination_folder(
    rel: &Path,
    canonical: &HashMap<(String, String), String>,
) -> Option<PathBuf> {
    let (year, event, _) = split_event(rel)?;
    let mmdd: String = event.chars().take(5).collect();
    let name = canonical
        .get(&(year.clone(), mmdd))
        .cloned()
        .unwrap_or(event);
    Some(Path::new(&year).join(name))
}

fn dest_target(
    file: &SourceFile,
    canonical: &HashMap<(String, String), String>,
    destination: &Path,
    names: &mut NameRegistry,
) -> Result<PathBuf, FileMoverError> {
    let folder = destination_folder(&file.rel, canonical).ok_or_else(|| {
        FileMoverError::Other(format!(
            "no year/event structure for {}",
            file.path.display()
        ))
    })?;
    let dir = destination.join(folder);
    let unique = names.claim(&dir, &file_name(&file.rel));
    Ok(dir.join(unique))
}

fn purg_target(file: &SourceFile, purgatory: &Path, names: &mut NameRegistry) -> PathBuf {
    let parent = file.rel.parent().unwrap_or_else(|| Path::new(""));
    let dir = purgatory.join(parent);
    let unique = names.claim(&dir, &file_name(&file.rel));
    dir.join(unique)
}
