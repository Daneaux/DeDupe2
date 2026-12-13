use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

use super::journal::{op_for, Journal};
use super::naming::NameRegistry;
use super::{DuplicateStrategy, FileMoverError, Operation};
use crate::hashing::extract::ShallowRecord;
use crate::hashing::moves::MoveOp;
use crate::hashing::service::Full;
use crate::hashing::{HashService, Proof};

/// Move or copy every file under `src` to the same relative path under
/// `dst` (journaled transfers). Stops at the first failure.
pub fn relocate_tree(
    src: &Path,
    dst: &Path,
    op: Operation,
    hashing: &HashService,
) -> Result<(), FileMoverError> {
    let journal = Journal::new(hashing, "relocate-tree");
    for entry in WalkDir::new(src) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(src)
            .map_err(|e| FileMoverError::Other(e.to_string()))?;
        let target = dst.join(rel);
        journal.place(
            entry.path(),
            &target,
            op_for(op, MoveOp::Transfer),
            None,
            "relocate tree",
        )?;
    }
    Ok(())
}

/// Groups (of two or more) of files with the same content: the shallow
/// hash nominates, the full results confirm. [`DuplicateStrategy::ExactHash`]
/// requires identical bytes; [`DuplicateStrategy::ImageData`] identical
/// image data ([`HashService::prove`]). A file that can't be read is an
/// error.
pub fn find_duplicates(
    paths: &[PathBuf],
    strategy: DuplicateStrategy,
    hashing: &HashService,
) -> Result<Vec<Vec<PathBuf>>, FileMoverError> {
    let read_error = |path: &Path, e: crate::hashing::ServiceError| {
        FileMoverError::Other(format!("{}: {e}", path.display()))
    };
    let mut buckets: HashMap<ShallowRecord, Vec<&PathBuf>> = HashMap::new();
    for path in paths {
        let shallow = hashing.shallow(path).map_err(|e| read_error(path, e))?;
        buckets.entry(shallow.record).or_default().push(path);
    }

    let mut groups = Vec::new();
    for bucket in buckets.into_values().filter(|b| b.len() >= 2) {
        let mut clusters: Vec<(Full, Vec<PathBuf>)> = Vec::new();
        for path in bucket {
            let full = hashing.full(path).map_err(|e| read_error(path, e))?;
            let mut home = None;
            for (i, (first, _)) in clusters.iter().enumerate() {
                if same_content(hashing, strategy, first, &full)? {
                    home = Some(i);
                    break;
                }
            }
            match home {
                Some(i) => clusters[i].1.push(path.clone()),
                None => clusters.push((full, vec![path.clone()])),
            }
        }
        groups.extend(
            clusters
                .into_iter()
                .map(|(_, members)| members)
                .filter(|members| members.len() >= 2),
        );
    }
    Ok(groups)
}

fn same_content(
    hashing: &HashService,
    strategy: DuplicateStrategy,
    a: &Full,
    b: &Full,
) -> Result<bool, FileMoverError> {
    Ok(match strategy {
        // Content rows are keyed by the whole-file digest: identical
        // bytes share one row.
        DuplicateStrategy::ExactHash => a.content.id == b.content.id,
        DuplicateStrategy::ImageData => {
            hashing
                .prove(a, b)
                .map_err(|e| FileMoverError::Other(e.to_string()))?
                == Proof::Same
        }
    })
}

/// Bring the files directly inside `dir_a` and `dir_b` together in `dst`:
/// of each group of duplicates ([`find_duplicates`]) only the best copy
/// (the biggest, then the shortest name) is transferred; the others stay
/// where they are.
pub fn merge_dirs(
    dir_a: &Path,
    dir_b: &Path,
    dst: &Path,
    op: Operation,
    strategy: DuplicateStrategy,
    hashing: &HashService,
) -> Result<(), FileMoverError> {
    let mut files: Vec<PathBuf> = Vec::new();
    collect_shallow(dir_a, &mut files)?;
    collect_shallow(dir_b, &mut files)?;

    let dupes = find_duplicates(&files, strategy, hashing)?;

    let mut discarded: HashSet<PathBuf> = HashSet::new();
    for set in &dupes {
        let best = select_best(set)?;
        for path in set {
            if *path != *best {
                discarded.insert(path.clone());
            }
        }
    }

    let journal = Journal::new(hashing, "merge-dirs");
    let mut names = NameRegistry::new();
    for path in &files {
        if discarded.contains(path) {
            continue;
        }
        let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        let unique = names.claim(dst, filename);

        let target = dst.join(unique);
        journal.place(
            path,
            &target,
            op_for(op, MoveOp::Transfer),
            None,
            "merge folders",
        )?;
    }

    Ok(())
}

fn select_best(paths: &[PathBuf]) -> Result<&PathBuf, FileMoverError> {
    let mut best = &paths[0];
    let mut best_size = std::fs::metadata(best)?.len();
    let mut best_name_len = best.file_name().map(|n| n.len()).unwrap_or(usize::MAX);

    for p in &paths[1..] {
        let size = std::fs::metadata(p)?.len();
        let name_len = p.file_name().map(|n| n.len()).unwrap_or(usize::MAX);
        if size > best_size || (size == best_size && name_len < best_name_len) {
            best = p;
            best_size = size;
            best_name_len = name_len;
        }
    }

    Ok(best)
}

fn collect_shallow(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), FileMoverError> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.push(entry.path());
        }
    }
    Ok(())
}
