use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::exif::CreationDate;
use crate::hashing::{HashService, Proof};
use crate::scanner::scan::{scan_trees, TreeSnapshot};
use crate::Progress;

#[derive(Debug)]
pub struct Comparison {
    pub a: PathBuf,
    pub b: PathBuf,
    pub duplicates: Vec<DuplicateGroup>,
    pub a_only: Vec<PathBuf>,
    pub b_only: Vec<PathBuf>,
    /// Candidate-tree (B) files whose decoder failed or panicked. They are
    /// not classified as duplicates or originals; they are listed for
    /// review. Unreadable files in the destination tree are ignored.
    pub unreadable: Vec<PathBuf>,
}

#[derive(Debug)]
pub struct DuplicateGroup {
    pub a: Vec<PathBuf>,
    pub b: Vec<PathBuf>,
}

/// An original from tree B after an EXIF scan.
#[derive(Debug)]
pub struct DatedOriginal {
    pub path: PathBuf,
    pub creation_date: CreationDate,
}

/// Fast scan of two trees: the 64 KB image-data hash only (through the
/// hashing service, so unchanged files are not read again). EXIF is a
/// separate, explicit pass (see [`HashService::creation_dates`]).
pub fn compare_folders(
    a: &Path,
    b: &Path,
    hashing: &HashService,
    progress: Progress,
) -> Result<Comparison, Box<dyn std::error::Error>> {
    let trees = scan_trees(&[a.to_path_buf(), b.to_path_buf()], hashing, progress)?;
    Ok(compare_snapshots(&trees[0], &trees[1]))
}

/// Compare two already-scanned trees: group files by shallow hash and
/// classify duplicate groups, A-only, B-only, and unreadable B files.
/// Walking and hashing happen in `scan`, not here.
pub fn compare_snapshots(a: &TreeSnapshot, b: &TreeSnapshot) -> Comparison {
    let mut by_hash: HashMap<u64, (Vec<PathBuf>, Vec<PathBuf>)> = HashMap::new();
    for file in a.decoded() {
        by_hash
            .entry(file.hash)
            .or_default()
            .0
            .push(file.path.clone());
    }
    let mut unreadable = Vec::new();
    for file in &b.files {
        if file.decoded {
            by_hash
                .entry(file.hash)
                .or_default()
                .1
                .push(file.path.clone());
        } else {
            // Only candidate-tree (B) files are surfaced as unreadable; an
            // unreadable file in the destination library is ignored.
            unreadable.push(file.path.clone());
        }
    }

    let mut duplicates = Vec::new();
    let mut a_only = Vec::new();
    let mut b_only = Vec::new();

    let mut groups: Vec<(Vec<PathBuf>, Vec<PathBuf>)> = by_hash.into_values().collect();
    groups.sort_by_key(|(a, b)| {
        a.first()
            .cloned()
            .or_else(|| b.first().cloned())
            .unwrap_or_default()
    });

    for (a_list, b_list) in groups {
        if !a_list.is_empty() && !b_list.is_empty() {
            duplicates.push(DuplicateGroup {
                a: a_list,
                b: b_list,
            });
        } else if !b_list.is_empty() {
            b_only.extend(b_list);
        } else {
            a_only.extend(a_list);
        }
    }

    a_only.sort();
    b_only.sort();
    unreadable.sort();

    Comparison {
        a: a.root.clone(),
        b: b.root.clone(),
        duplicates,
        a_only,
        b_only,
        unreadable,
    }
}

/// Per-candidate-tree counts against the destination set A and the other
/// candidate trees.
#[derive(Debug)]
pub struct TreeCounts {
    pub root: PathBuf,
    /// All supported media files found in the tree.
    pub total: usize,
    /// Files whose 64kb image-data hash exists in A.
    pub duplicates: usize,
    /// Files not in A and not in any *other* candidate tree either.
    pub unique_to_tree: usize,
    /// Files not in A but present in another candidate tree as well.
    pub shared_with_candidates: usize,
    /// Files that could not be decoded (excluded from the other counts).
    pub unreadable: usize,
}

/// Set differences between one destination tree and N candidate trees,
/// reported as counts only.
#[derive(Debug)]
pub struct SetComparison {
    pub a: PathBuf,
    /// All supported media files found in A.
    pub a_total: usize,
    /// A files not present in any candidate tree.
    pub a_unique: usize,
    /// A files that could not be decoded.
    pub a_unreadable: usize,
    /// Candidate files whose hash exists in A.
    pub duplicates: usize,
    /// Candidate files not present in A (the B+C-only set).
    pub candidates_only: usize,
    /// Per-candidate counts, in the order given.
    pub candidates: Vec<TreeCounts>,
}

pub fn compare_sets(
    a: &Path,
    candidates: &[PathBuf],
    hashing: &HashService,
    progress: Progress,
) -> Result<SetComparison, Box<dyn std::error::Error>> {
    let mut roots = Vec::with_capacity(candidates.len() + 1);
    roots.push(a.to_path_buf());
    roots.extend(candidates.iter().cloned());
    let trees = scan_trees(&roots, hashing, progress)?;
    let a_tree = &trees[0];

    let mut a_set: HashSet<u64> = HashSet::new();
    for file in a_tree.decoded() {
        a_set.insert(file.hash);
    }

    // Per tree: decoded file hashes (files counted individually, so internal
    // duplicates count once per file).
    let mut tree_hashes: Vec<HashSet<u64>> = Vec::new();
    let mut tree_counts = Vec::new();
    let mut duplicates = 0usize;

    for (index, root) in candidates.iter().enumerate() {
        let tree = &trees[index + 1];
        let mut set: HashSet<u64> = HashSet::new();
        let mut dup = 0usize;
        for file in tree.decoded() {
            set.insert(file.hash);
            if a_set.contains(&file.hash) {
                dup += 1;
            }
        }
        duplicates += dup;
        tree_hashes.push(set);
        tree_counts.push(TreeCounts {
            root: root.clone(),
            total: tree.stats.files,
            duplicates: dup,
            unique_to_tree: 0,
            shared_with_candidates: 0,
            unreadable: tree.stats.unreadable,
        });
    }

    // Exclusivity: a candidate file is unique to its tree when its hash is in
    // no other candidate tree (it is already known not to be in A). Every
    // tree was scanned once above, so this is set arithmetic only.
    for (i, counts) in tree_counts.iter_mut().enumerate() {
        let others: HashSet<u64> = tree_hashes
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .flat_map(|(_, s)| s.iter().copied())
            .collect();

        let mut unique = 0usize;
        let mut shared = 0usize;
        for file in trees[i + 1].decoded() {
            if a_set.contains(&file.hash) {
                continue;
            }
            if others.contains(&file.hash) {
                shared += 1;
            } else {
                unique += 1;
            }
        }
        counts.unique_to_tree = unique;
        counts.shared_with_candidates = shared;
    }

    let candidates_only: usize = tree_counts
        .iter()
        .map(|c| c.total - c.duplicates - c.unreadable)
        .sum();

    Ok(SetComparison {
        a: a.to_path_buf(),
        a_total: a_tree.stats.files,
        a_unique: a_set
            .iter()
            .filter(|h| !candidate_union_contains(&tree_hashes, **h))
            .count(),
        a_unreadable: a_tree.stats.unreadable,
        duplicates,
        candidates_only,
        candidates: tree_counts,
    })
}

fn candidate_union_contains(tree_hashes: &[HashSet<u64>], hash: u64) -> bool {
    tree_hashes.iter().any(|s| s.contains(&hash))
}

/// One destination/candidate pair whose duplicate status should be verified
/// with a deep (full) comparison.
#[derive(Debug, Clone)]
pub struct DupPair {
    pub a: PathBuf,
    pub b: PathBuf,
}

/// A pair that deep scanning rejected as NOT proven duplicates, with why
/// ([`CONTENT_DIFFERS`] or [`NOT_PROVEN_UNREADABLE`]).
#[derive(Debug)]
pub struct RemovedPair {
    pub a: PathBuf,
    pub b: PathBuf,
    pub reason: String,
}

/// Outcome of a deep scan: pairs confirmed as duplicates, and false positives
/// (the 64kb head matched but the files are not actually the same image).
/// A false-positive report is only produced for a B file that did NOT match
/// any A file: pairs whose B was confirmed against a *different* A file are
/// shallow-only links, counted in `covered` and suppressed — including from
/// the originals promotion the web layer derives from `removed`.
#[derive(Debug)]
pub struct DeepScanOutcome {
    /// Adjudicated pairs (kept + removed rows actually reported).
    pub checked: usize,
    pub kept: usize,
    /// Shallow pairs that disagreed but whose B is a confirmed duplicate of
    /// some other A file (cross-product leftovers).
    pub covered: usize,
    /// B-side files of confirmed pairs (deduplicated, sorted) — the ones
    /// that already exist in A and can be moved out to purgatory.
    pub confirmed_b: Vec<PathBuf>,
    /// One proven `(A keeper, B duplicate)` pair per entry of `confirmed_b`,
    /// in the same order, so a purge can re-prove each file at move time.
    pub confirmed: Vec<DupPair>,
    pub removed: Vec<RemovedPair>,
}

/// Why a deep scan removes a pair whose files differ.
pub const CONTENT_DIFFERS: &str = "content differs";
/// Why a deep scan removes a pair it could not decide: never confirmed.
pub const NOT_PROVEN_UNREADABLE: &str = "not proven: unreadable";
pub const NOT_PROVEN_MEDIA: &str = "not proven: incomplete media extraction";

// Equal file bytes still prove an exact copy. Different file bytes alone
// cannot establish different pictures if the full media stream was lost.
fn has_media(file: &crate::hashing::service::Full) -> bool {
    file.content.image_data.is_some() || file.content.image_sea.is_some()
}

/// Re-verify each duplicate pair by its full content: the hashing service's
/// full results for both files (one read per file, ever) and its proof
/// ([`HashService::prove`]: identical bytes, or identical image data with
/// only metadata differing). Only a proven match counts: a pair with a file
/// that can't be fully read is removed, never confirmed.
pub fn deep_scan_pairs(
    pairs: &[DupPair],
    hashing: &HashService,
    progress: Progress,
) -> DeepScanOutcome {
    // Every distinct file once, in one parallel batch.
    let mut index: HashMap<&Path, usize> = HashMap::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for pair in pairs {
        for path in [&pair.a, &pair.b] {
            index.entry(path.as_path()).or_insert_with(|| {
                files.push(path.clone());
                files.len() - 1
            });
        }
    }
    let fulls = hashing.full_batch(&files, progress);
    let verdicts: Vec<Option<String>> = pairs
        .iter()
        .map(|pair| {
            let (a, b) = (
                &fulls[index[pair.a.as_path()]],
                &fulls[index[pair.b.as_path()]],
            );
            match (a, b) {
                (Ok(a), Ok(b)) => match hashing.prove(a, b) {
                    Ok(Proof::Same) => None,
                    Ok(Proof::Different) if has_media(a) && has_media(b) => {
                        Some(CONTENT_DIFFERS.to_string())
                    }
                    Ok(Proof::Different) => Some(NOT_PROVEN_MEDIA.to_string()),
                    Err(e) => Some(format!("{NOT_PROVEN_UNREADABLE} ({e})")),
                },
                _ => Some(NOT_PROVEN_UNREADABLE.to_string()),
            }
        })
        .collect();

    let checked = pairs.len();

    // The pairs form the A x B cross product of each 64kb hash bucket, so a
    // single B can sit in several pairs. B files confirmed against some A are
    // fully accounted for; any other pair mentioning that B is a shallow-only
    // link — it must not surface as a false positive (which would demote a
    // true duplicate back into the originals list downstream).
    let mut confirmed: Vec<DupPair> = pairs
        .iter()
        .zip(&verdicts)
        .filter(|(_, reason)| reason.is_none())
        .map(|(pair, _)| pair.clone())
        .collect();
    confirmed.sort_by(|x, y| x.b.cmp(&y.b).then_with(|| x.a.cmp(&y.a)));
    confirmed.dedup_by(|x, y| x.b == y.b);
    let confirmed_b: Vec<PathBuf> = confirmed.iter().map(|pair| pair.b.clone()).collect();
    let confirmed_set: HashSet<&PathBuf> = confirmed_b.iter().collect();

    let mut kept = 0usize;
    let mut covered = 0usize;
    let mut removed = Vec::new();
    for (pair, reason) in pairs.iter().zip(verdicts) {
        match reason {
            None => kept += 1,
            Some(reason) => {
                if confirmed_set.contains(&pair.b) {
                    // B already proved to exist in A via a different pair.
                    covered += 1;
                    continue;
                }
                tracing::warn!(
                    "deep scan removed pair:\n  A: {}\n  B: {}\n  reason: {}",
                    pair.a.display(),
                    pair.b.display(),
                    reason
                );
                removed.push(RemovedPair {
                    a: pair.a.clone(),
                    b: pair.b.clone(),
                    reason,
                });
            }
        }
    }

    DeepScanOutcome {
        checked,
        kept,
        covered,
        confirmed_b,
        confirmed,
        removed,
    }
}

/// Compare the disjoint groups produced by compare_snapshots. Keep each
/// path once and hash in bounded batches, never build A × B path strings.
/// Report one representative failure per unmatched B file.
pub(crate) fn deep_scan_groups(
    groups: &[DuplicateGroup],
    hashing: &HashService,
    progress: Progress,
) -> DeepScanOutcome {
    let total = groups.iter().map(|g| g.a.len() + g.b.len()).sum();
    progress(0, total);
    let mut checked = 0;
    let mut kept = 0;
    let mut covered = 0;
    let mut confirmed = Vec::new();
    let mut removed = Vec::new();
    let mut done = 0;
    let mut remaining = groups;
    while !remaining.is_empty() {
        // Keep groups intact so a match with any keeper covers the B file.
        let mut paths = Vec::new();
        let mut count = 0;
        for g in remaining {
            paths.extend(g.a.iter().chain(&g.b).cloned());
            count += 1;
            if paths.len() >= 4096 {
                break;
            }
        }
        let fulls = hashing.full_batch(&paths, &|n, _| progress(done + n, total));
        done += paths.len();
        let mut files = fulls.as_slice();
        for g in &remaining[..count] {
            let (a_files, rest) = files.split_at(g.a.len());
            let (b_files, rest) = rest.split_at(g.b.len());
            files = rest;
            checked += g.a.len() * g.b.len();
            // Identical A copies need only one proof per distinct B content.
            let mut keepers = HashMap::new();
            for (path, file) in g.a.iter().zip(a_files) {
                if let Ok(full) = file {
                    let (first, _, copies) = keepers
                        .entry(full.content.id)
                        .or_insert((path, full, 0usize));
                    if path < *first {
                        *first = path;
                    }
                    *copies += 1;
                }
            }
            let all_readable = a_files.iter().all(Result::is_ok);
            let complete = a_files.iter().all(|f| f.as_ref().is_ok_and(has_media));
            let mut decisions = HashMap::new();
            for (path, file) in g.b.iter().zip(b_files) {
                let mut reason = NOT_PROVEN_UNREADABLE;
                if let Ok(b) = file {
                    let (keeper, matches) = decisions.entry(b.content.id).or_insert_with(|| {
                        let mut keeper: Option<&PathBuf> = None;
                        let mut matches = 0;
                        for (a_path, a, copies) in keepers.values() {
                            if crate::hashing::store::contents_same_picture(&a.content, &b.content)
                            {
                                matches += *copies;
                                if keeper.is_none_or(|old| *a_path < old) {
                                    keeper = Some(*a_path);
                                }
                            }
                        }
                        (keeper, matches)
                    });
                    if let Some(a) = keeper {
                        confirmed.push(DupPair {
                            a: (*a).clone(),
                            b: path.clone(),
                        });
                        kept += *matches;
                        covered += g.a.len() - *matches;
                        continue;
                    }
                    if all_readable {
                        reason = if complete && has_media(b) {
                            CONTENT_DIFFERS
                        } else {
                            NOT_PROVEN_MEDIA
                        };
                    }
                }
                removed.push(RemovedPair {
                    a: g.a[0].clone(),
                    b: path.clone(),
                    reason: reason.to_string(),
                });
            }
        }
        remaining = &remaining[count..];
    }
    confirmed.sort_by(|x, y| x.b.cmp(&y.b));
    let confirmed_b = confirmed.iter().map(|pair| pair.b.clone()).collect();
    DeepScanOutcome {
        checked,
        kept,
        covered,
        confirmed_b,
        confirmed,
        removed,
    }
}

/// Pull (year, month, day) out of any creation-date rendering.
fn ymd_from_string(s: &str) -> Option<(u32, u32, u32)> {
    let groups: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter(|g| !g.is_empty())
        .filter_map(|g| g.parse().ok())
        .collect();
    if groups.len() >= 3 {
        Some((groups[0], groups[1], groups[2]))
    } else {
        None
    }
}

#[derive(Debug)]
pub struct VerifyMismatch {
    pub path: PathBuf,
    /// The file's EXIF capture date (the truth).
    pub exif_date: String,
    /// The date the folder layout implies (where it currently sits).
    pub folder_date: String,
    /// Absolute difference in days between the two dates.
    pub days_off: i64,
}

/// Status of one file in the verification pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyStatus {
    Ok,
    Mismatch,
    OutsideStructure,
    Undated,
}

impl VerifyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            VerifyStatus::Ok => "ok",
            VerifyStatus::Mismatch => "mismatch",
            VerifyStatus::OutsideStructure => "outside",
            VerifyStatus::Undated => "undated",
        }
    }
}

/// Every verified file, with its dates and classification.
#[derive(Debug)]
pub struct VerifiedFile {
    pub path: PathBuf,
    /// EXIF capture date, when known.
    pub exif_date: Option<String>,
    /// Folder-implied date, when the folder encodes one.
    pub folder_date: Option<String>,
    pub status: VerifyStatus,
    /// For mismatches: |exif - folder| in days.
    pub days_off: Option<i64>,
}

#[derive(Debug)]
pub struct VerifyOutcome {
    /// All supported media files found in the tree.
    pub total: usize,
    /// EXIF date agrees with the folder date.
    pub ok: usize,
    /// EXIF date disagrees with the folder date (wrong folder).
    pub mismatches: Vec<VerifyMismatch>,
    /// Has an EXIF date, but the folder does not encode one to verify against.
    pub outside_structure: usize,
    /// No EXIF date and no folder date.
    pub undated: usize,
    /// Every file with its classification, in folder order.
    pub files: Vec<VerifiedFile>,
}

/// Verify that every file in the destination tree sits in the folder its EXIF
/// capture date implies. Catches files moved by stale/wrong dates.
pub fn verify_tree_dates(
    root: &Path,
    hashing: &HashService,
    progress: Progress,
) -> Result<VerifyOutcome, Box<dyn std::error::Error>> {
    use crate::exif::{folder_date_of, FolderDate};

    hashing.use_share_results(root);
    let files = hashing.scan_files(root)?;
    let total = files.len();

    // Dates come from one pass over the tree: stored dates, else in-process
    // readers per file (each time-limited), a single batched exiftool
    // subprocess for the undatable remainder, then folder proxies.
    let dates = hashing.creation_dates(&files, progress);
    type Ymd = (u32, u32, u32);
    let classifications: Vec<(Option<Ymd>, Option<FolderDate>)> = files
        .iter()
        .zip(dates)
        .map(|(path, date)| (ymd_from_string(&date.to_string()), folder_date_of(path)))
        .collect();

    let mut outcome = VerifyOutcome {
        total,
        ok: 0,
        mismatches: Vec::new(),
        outside_structure: 0,
        undated: 0,
        files: Vec::with_capacity(files.len()),
    };

    let as_date = |(y, m, d): (u32, u32, u32)| chrono::NaiveDate::from_ymd_opt(y as i32, m, d);
    let days_between = |a: (u32, u32, u32), b: (u32, u32, u32)| -> i64 {
        match (as_date(a), as_date(b)) {
            (Some(da), Some(db)) => da.signed_duration_since(db).num_days().abs(),
            _ => 0,
        }
    };

    for (path, (exif_ymd, folder)) in files.iter().zip(classifications) {
        let (status, days_off) = match (exif_ymd, folder) {
            (Some(e), Some(f)) => {
                // A month-only folder (`2013-07`, `July 2013`) matches any day
                // of that month; distances are measured from its first day.
                let same = (e.0, e.1) == (f.year, f.month) && f.day.is_none_or(|d| d == e.2);
                if same {
                    outcome.ok += 1;
                    (VerifyStatus::Ok, Some(0))
                } else {
                    let folder_ymd = (f.year, f.month, f.day.unwrap_or(1));
                    outcome.mismatches.push(VerifyMismatch {
                        path: path.clone(),
                        exif_date: format!("{:04}-{:02}-{:02}", e.0, e.1, e.2),
                        folder_date: f.render(),
                        days_off: days_between(e, folder_ymd),
                    });
                    (VerifyStatus::Mismatch, Some(days_between(e, folder_ymd)))
                }
            }
            (Some(_), None) => {
                outcome.outside_structure += 1;
                (VerifyStatus::OutsideStructure, None)
            }
            (None, _) => {
                outcome.undated += 1;
                (VerifyStatus::Undated, None)
            }
        };

        outcome.files.push(VerifiedFile {
            path: path.clone(),
            exif_date: exif_ymd.map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}")),
            folder_date: folder.map(|f| f.render()),
            status,
            days_off,
        });
    }

    outcome.mismatches.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(outcome)
}
