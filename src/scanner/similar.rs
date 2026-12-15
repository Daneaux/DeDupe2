//! Near-duplicate finder: same picture, different pixels — scaled-down or
//! recompressed copies of lossy images (jpg with jpg, heic with heic).
//!
//! Files are perceptual-hashed (through the hashing service, so the decode
//! is only done once per unchanged file) and grouped by Hamming distance, with one extra gate: pHash
//! works on luminance structure, so a black-and-white copy hashes identically
//! to its color original. A mean-chroma comparison keeps achromatic and
//! chromatic versions of a picture apart. Each group is then reduced to a
//! keeper — the biggest file on disk — plus the smaller copies as removal
//! candidates.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use super::compare::{deep_scan_groups, DuplicateGroup};
use crate::hashing::service::Full;
use crate::hashing::ShallowRecord;
use crate::hashing::{HashService, Proof};
use crate::image_reader::{
    distance, lossy_kind, Phash, DHASH_SIMILAR_MAX_DISTANCE, SIMILAR_MAX_DISTANCE,
};
use crate::Progress;

/// A missing total means that directory discovery is still in progress.
pub(crate) type StageProgress<'a> =
    &'a (dyn Fn(&'static str, usize, Option<usize>) + Send + Sync + 'a);

/// One other copy of the same picture, with the evidence for its verdict.
#[derive(Debug, Clone)]
pub struct SimilarCandidate {
    pub path: PathBuf,
    /// Hamming distance between the candidate and its keeper.
    pub distance: u32,
    pub pixels: u64,
    pub bytes: u64,
    /// Eligible for the purgatory move (everything that is not the keeper).
    pub removable: bool,
}

/// A group of near-duplicates: one keeper (the best copy) and everything
/// that looks like the same picture at lower resolution/quality.
#[derive(Debug, Clone)]
pub struct SimilarGroup {
    pub keeper: PathBuf,
    pub keeper_pixels: u64,
    pub keeper_bytes: u64,
    pub candidates: Vec<SimilarCandidate>,
}

/// An exact duplicate found before the similarity pass: the same picture
/// (shallow 64kb hash equal, proven by the hashing service from both files'
/// full results). `keeper` is the copy to keep, `path` the extra copy.
#[derive(Debug, Clone)]
pub struct ExactDuplicate {
    pub keeper: PathBuf,
    pub path: PathBuf,
}

#[derive(Debug, Default)]
pub struct SimilarOutcome {
    /// Supported media files found in the tree.
    pub scanned: usize,
    /// Files of a lossy kind that could be perceptual-hashed.
    pub lossy: usize,
    /// Exact duplicates, eliminated before similarity analysis.
    pub exact_duplicates: Vec<ExactDuplicate>,
    pub groups: Vec<SimilarGroup>,
    /// Total members across all groups (keepers + candidates).
    pub candidates: usize,
    /// Candidates eligible for the purgatory move (deduplicated, sorted).
    pub removable: Vec<PathBuf>,
}

/// Find near-duplicate groups under `root`; perceptual data and exact
/// proofs come from the hashing service.
pub fn find_similar(
    root: &Path,
    hashing: &HashService,
    progress: Progress,
) -> Result<SimilarOutcome, Box<dyn std::error::Error>> {
    find_similar_staged(root, hashing, &|_, done, total| {
        if let Some(total) = total {
            progress(done, total);
        }
    })
}

pub(crate) fn find_similar_staged(
    root: &Path,
    hashing: &HashService,
    progress: StageProgress,
) -> Result<SimilarOutcome, Box<dyn std::error::Error>> {
    let (scanned, entries) = collect_lossy(root, hashing, false, progress)?;
    let lossy_hashed = entries.len();

    // Exact duplicates first (shallow 64kb hash, proven from the full
    // results): they are not "similar", they are the same picture. The
    // extra copies are excluded from similarity analysis.
    let mut exact_duplicates: Vec<ExactDuplicate> = Vec::new();
    let mut excluded: HashSet<usize> = HashSet::new();
    {
        let mut buckets: HashMap<ShallowRecord, Vec<usize>> = HashMap::new();
        for (i, entry) in entries.iter().enumerate() {
            if let Some(record) = entry.shallow {
                buckets.entry(record).or_default().push(i);
            }
        }
        let total = buckets.values().filter(|v| v.len() > 1).map(Vec::len).sum();
        let mut done = 0;
        progress("Verify exact duplicates", 0, Some(total));
        for members in buckets.into_values() {
            if members.len() < 2 {
                continue;
            }
            let mut clusters: Vec<(Full, Vec<usize>)> = Vec::new();
            for &i in &members {
                let full = hashing.full(&entries[i].path);
                done += 1;
                progress("Verify exact duplicates", done, Some(total));
                let Ok(full) = full else {
                    continue; // can't be proven: stays in the similarity pass
                };
                match clusters
                    .iter_mut()
                    .find(|(first, _)| matches!(hashing.prove(first, &full), Ok(Proof::Same)))
                {
                    Some((_, ids)) => ids.push(i),
                    None => clusters.push((full, vec![i])),
                }
            }
            for (_, mut ids) in clusters {
                if ids.len() < 2 {
                    continue;
                }
                ids.sort_by_key(|&i| {
                    (
                        std::cmp::Reverse(entries[i].bytes),
                        std::cmp::Reverse(entries[i].phash.pixels()),
                        entries[i].path.clone(),
                    )
                });
                let keeper = entries[ids[0]].path.clone();
                for &extra in &ids[1..] {
                    excluded.insert(extra);
                    exact_duplicates.push(ExactDuplicate {
                        keeper: keeper.clone(),
                        path: entries[extra].path.clone(),
                    });
                }
            }
        }
    }

    // Union-find over the remaining visual matches.
    let n = entries.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let mut index = VisualIndex::new(n);
    let total = n - excluded.len();
    let mut done = 0;
    progress("Compare visual fingerprints", 0, Some(total));
    for (i, entry) in entries.iter().enumerate() {
        if excluded.contains(&i) {
            continue;
        }
        // Only earlier files are indexed. Each pair is considered at most once.
        index.visit(entry, |j| {
            if chroma_compatible(entry.chroma, entries[j].chroma)
                && hashes_similar(entry, &entries[j])
            {
                let (ri, rj) = (find(&mut parent, i), find(&mut parent, j));
                if ri != rj {
                    parent[ri] = rj;
                }
            }
        });
        index.add(i, entry);
        done += 1;
        progress("Compare visual fingerprints", done, Some(total));
    }

    let mut members: std::collections::HashMap<usize, Vec<usize>> =
        std::collections::HashMap::new();
    for i in 0..n {
        let root = find(&mut parent, i);
        members.entry(root).or_default().push(i);
    }

    let mut groups = Vec::new();
    let mut candidates_total = 0usize;
    let mut removable_total: Vec<PathBuf> = Vec::new();
    for mut ids in members.into_values() {
        if ids.len() < 2 {
            continue;
        }
        ids.sort();
        // Keeper: the biggest file on disk (ties: most pixels, then path).
        let keeper_idx = ids
            .iter()
            .copied()
            .max_by_key(|&i| {
                (
                    entries[i].bytes,
                    entries[i].phash.pixels(),
                    std::cmp::Reverse(entries[i].path.clone()),
                )
            })
            .expect("non-empty group");

        let keeper = &entries[keeper_idx];
        let mut candidates: Vec<SimilarCandidate> = ids
            .iter()
            .filter(|&&i| i != keeper_idx)
            .map(|&i| SimilarCandidate {
                path: entries[i].path.clone(),
                distance: distance(keeper.phash.hash, entries[i].phash.hash),
                pixels: entries[i].phash.pixels(),
                bytes: entries[i].bytes,
                removable: true,
            })
            .collect();
        candidates.sort_by(|a, b| a.path.cmp(&b.path));
        candidates_total += candidates.len();
        for candidate in &candidates {
            if candidate.removable {
                removable_total.push(candidate.path.clone());
            }
        }
        groups.push(SimilarGroup {
            keeper: keeper.path.clone(),
            keeper_pixels: keeper.phash.pixels(),
            keeper_bytes: keeper.bytes,
            candidates,
        });
    }
    groups.sort_by(|a, b| a.keeper.cmp(&b.keeper));

    removable_total.sort();
    removable_total.dedup();

    exact_duplicates.sort_by(|a, b| a.path.cmp(&b.path));

    Ok(SimilarOutcome {
        scanned,
        lossy: lossy_hashed,
        exact_duplicates,
        groups,
        candidates: candidates_total,
        removable: removable_total,
    })
}

/// One cross-tree near-duplicate: a B file that looks like an A file, with
/// the evidence deciding which side is the better copy to keep.
#[derive(Debug, Clone)]
pub struct SimilarMatch {
    pub a: PathBuf,
    pub b: PathBuf,
    pub distance: u32,
    pub a_pixels: u64,
    pub b_pixels: u64,
    pub a_bytes: u64,
    pub b_bytes: u64,
    /// True when the A copy is the better one (B may be removable).
    pub a_is_better: bool,
    /// True when B is the better copy (never offered for removal).
    pub b_is_better: bool,
    /// B eligible for the purgatory move: A is the bigger file.
    pub removable: bool,
}

#[derive(Debug, Default)]
pub struct SimilarCompareOutcome {
    pub scanned_a: usize,
    pub scanned_b: usize,
    pub lossy_a: usize,
    pub lossy_b: usize,
    /// Exact duplicates between the trees, eliminated before similarity.
    pub exact_duplicates: Vec<ExactDuplicate>,
    pub matches: Vec<SimilarMatch>,
    /// B-side files eligible for the purgatory move (deduplicated, sorted).
    pub removable_b: Vec<PathBuf>,
}

/// Which side is the better copy: the bigger file on disk wins. Ties fall
/// back to more pixels, then to A (the library of record).
fn pick_better(a_pixels: u64, a_bytes: u64, b_pixels: u64, b_bytes: u64) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    match a_bytes.cmp(&b_bytes) {
        Ordering::Equal => match a_pixels.cmp(&b_pixels) {
            Ordering::Equal => Ordering::Greater,
            other => other,
        },
        other => other,
    }
}

struct LossyEntry {
    shallow: Option<ShallowRecord>,
    path: PathBuf,
    kind: u8,
    phash: Phash,
    /// Mean chroma (colorfulness), when measurable.
    chroma: Option<u8>,
    /// Gradient hash: the second signature a similar pair must agree on.
    dhash: Option<u64>,
    bytes: u64,
}

/// A pair is only "similar" when BOTH independent structure hashes agree —
/// a lone pHash collision of two different photos must not qualify.
fn hashes_similar(a: &LossyEntry, b: &LossyEntry) -> bool {
    if distance(a.phash.hash, b.phash.hash) > SIMILAR_MAX_DISTANCE {
        return false;
    }
    match (a.dhash, b.dhash) {
        (Some(a_hash), Some(b_hash)) => distance(a_hash, b_hash) <= DHASH_SIMILAR_MAX_DISTANCE,
        // No second signature: refuse rather than risk a false positive.
        _ => false,
    }
}

/// A chroma this low means the picture is effectively black and white.
const ACHROMATIC_MAX: u8 = 6;
/// The other side must be at least this colorful for the pair to count as
/// "color vs black-and-white" rather than two versions of a gray picture.
const CHROMATIC_MIN: u8 = 10;
/// A bigger gap than this (with a big ratio) also counts as different
/// colorfulness, catching heavily desaturated edits.
const CHROMA_MAX_DIFF: i32 = 35;

/// Whether two pictures are color-compatible enough to be the same picture.
fn chroma_compatible(a: Option<u8>, b: Option<u8>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return true; // unknown: fall back to the phash verdict
    };
    let (lo, hi) = (a.min(b), a.max(b));
    if lo <= ACHROMATIC_MAX && hi >= CHROMATIC_MIN {
        return false; // one side is black and white, the other is not
    }
    if (hi as i32 - lo as i32) >= CHROMA_MAX_DIFF && hi >= lo.saturating_mul(2) {
        return false; // drastically different colorfulness
    }
    true
}

// Two hashes within distance D must share at least one of D+1
// disjoint bit ranges. Probe just those ranges, deduplicating candidates
// before applying the unchanged full hash, gradient and chroma tests.
struct VisualIndex {
    buckets: HashMap<(u8, u32, u64), Vec<usize>>,
    seen: Vec<usize>,
    query: usize,
}

impl VisualIndex {
    fn new(len: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            seen: vec![0; len],
            query: 0,
        }
    }

    fn keys(entry: &LossyEntry) -> impl Iterator<Item = (u8, u32, u64)> {
        let (kind, hash) = (entry.kind, entry.phash.hash);
        let parts = SIMILAR_MAX_DISTANCE + 1;
        (0..parts).map(move |part| {
            let start = part * 64 / parts;
            let width = (part + 1) * 64 / parts - start;
            (kind, part, (hash >> start) & (u64::MAX >> (64 - width)))
        })
    }

    fn add(&mut self, i: usize, entry: &LossyEntry) {
        for key in Self::keys(entry) {
            self.buckets.entry(key).or_default().push(i);
        }
    }

    fn visit(&mut self, entry: &LossyEntry, mut visit: impl FnMut(usize)) {
        self.query += 1;
        for key in Self::keys(entry) {
            if let Some(ids) = self.buckets.get(&key) {
                for &i in ids {
                    if self.seen[i] != self.query {
                        self.seen[i] = self.query;
                        visit(i);
                    }
                }
            }
        }
    }
}

/// Every lossy same-kind file under `root` with its perceptual data (kind
/// kept so jpg never unions with heic); files that can't be decoded are
/// left out. Returns the number of media files scanned too.
fn collect_lossy(
    root: &Path,
    hashing: &HashService,
    second: bool,
    progress: StageProgress,
) -> Result<(usize, Vec<LossyEntry>), Box<dyn std::error::Error>> {
    let listing = if second {
        "B · List media"
    } else {
        "A · List media"
    };
    let features = if second {
        "B · Visual and shallow hashes"
    } else {
        "A · Visual and shallow hashes"
    };
    progress(listing, 0, None);
    hashing.use_share_results(root);
    let files = hashing.scan_files(root)?;
    let scanned = files.len();
    progress(listing, scanned, Some(scanned));
    let lossy: Vec<(PathBuf, u8)> = files
        .into_iter()
        .filter_map(|path| lossy_kind(&path).map(|kind| (path, kind)))
        .collect();
    let total = lossy.len();
    progress(features, 0, Some(total));
    let done = AtomicUsize::new(0);

    let entries: Vec<LossyEntry> = lossy
        .par_iter()
        .filter_map(|(path, kind)| {
            let data = hashing.similar_features(path);
            progress(
                features,
                done.fetch_add(1, Ordering::Relaxed) + 1,
                Some(total),
            );
            data.map(|(d, bytes, shallow)| LossyEntry {
                shallow,
                path: path.clone(),
                kind: *kind,
                phash: d.phash,
                chroma: d.chroma,
                dhash: d.dhash,
                bytes,
            })
        })
        .collect();
    Ok((scanned, entries))
}

/// Compare two trees: every B file that looks like an A file (same lossy
/// kind, phash distance within the threshold) is reported with the verdict
/// of which side is the better copy. `removable_b` holds the B files that
/// are the worse copy and safe to purge.
pub fn find_similar_between(
    a_root: &Path,
    b_root: &Path,
    hashing: &HashService,
    progress: Progress,
) -> Result<SimilarCompareOutcome, Box<dyn std::error::Error>> {
    find_similar_between_staged(a_root, b_root, hashing, &|_, done, total| {
        if let Some(total) = total {
            progress(done, total);
        }
    })
}

pub(crate) fn find_similar_between_staged(
    a_root: &Path,
    b_root: &Path,
    hashing: &HashService,
    progress: StageProgress,
) -> Result<SimilarCompareOutcome, Box<dyn std::error::Error>> {
    let (scanned_a, a_entries) = collect_lossy(a_root, hashing, false, progress)?;
    let (scanned_b, b_entries) = collect_lossy(b_root, hashing, true, progress)?;

    // Exact duplicates first: shallow 64kb hash match between the trees,
    // proven from the full results. Those B files are the same picture as
    // an A copy, not "similar", and skip the similarity analysis entirely.
    let mut buckets = HashMap::<ShallowRecord, DuplicateGroup>::new();
    for a in &a_entries {
        if let Some(hash) = a.shallow {
            buckets
                .entry(hash)
                .or_insert_with(|| DuplicateGroup {
                    a: Vec::new(),
                    b: Vec::new(),
                })
                .a
                .push(a.path.clone());
        }
    }
    for b in &b_entries {
        if let Some(group) = b.shallow.and_then(|hash| buckets.get_mut(&hash)) {
            group.b.push(b.path.clone());
        }
    }
    let groups: Vec<_> = buckets.into_values().filter(|g| !g.b.is_empty()).collect();
    let exact = deep_scan_groups(&groups, hashing, &|done, total| {
        progress("Verify exact duplicates", done, Some(total))
    });
    drop(groups);
    let exact_duplicates: Vec<_> = exact
        .confirmed
        .into_iter()
        .map(|pair| ExactDuplicate {
            keeper: pair.a,
            path: pair.b,
        })
        .collect();
    let duplicate_b: HashSet<_> = exact_duplicates.iter().map(|pair| &pair.path).collect();

    let mut matches = Vec::new();
    let mut removable_b = Vec::new();
    let total = b_entries.len() - duplicate_b.len();
    progress("Compare visual fingerprints", 0, Some(total));
    let mut index = VisualIndex::new(if total > 0 { a_entries.len() } else { 0 });
    if total > 0 {
        for (i, a) in a_entries.iter().enumerate() {
            index.add(i, a);
        }
    }
    for (j, b) in b_entries
        .iter()
        .filter(|b| !duplicate_b.contains(&b.path))
        .enumerate()
    {
        let mut best: Option<(&LossyEntry, u32)> = None;
        index.visit(b, |i| {
            let a = &a_entries[i];
            if !chroma_compatible(a.chroma, b.chroma) || !hashes_similar(a, b) {
                return;
            }
            let d = distance(a.phash.hash, b.phash.hash);
            let rank = |entry: &LossyEntry, d| (d, std::cmp::Reverse(entry.phash.pixels()));
            if best.is_none_or(|(old, old_d)| {
                rank(a, d) < rank(old, old_d)
                    || (rank(a, d) == rank(old, old_d) && a.path < old.path)
            }) {
                best = Some((a, d));
            }
        });
        progress("Compare visual fingerprints", j + 1, Some(total));
        let Some((a, distance)) = best else {
            continue;
        };

        let verdict = pick_better(a.phash.pixels(), a.bytes, b.phash.pixels(), b.bytes);
        let a_is_better = verdict == std::cmp::Ordering::Greater;
        let b_is_better = verdict == std::cmp::Ordering::Less;
        let removable = a_is_better;
        if removable {
            removable_b.push(b.path.clone());
        }
        matches.push(SimilarMatch {
            a: a.path.clone(),
            b: b.path.clone(),
            distance,
            a_pixels: a.phash.pixels(),
            b_pixels: b.phash.pixels(),
            a_bytes: a.bytes,
            b_bytes: b.bytes,
            a_is_better,
            b_is_better,
            removable,
        });
    }
    matches.sort_by(|x, y| x.b.cmp(&y.b));
    removable_b.sort();
    removable_b.dedup();

    Ok(SimilarCompareOutcome {
        scanned_a,
        scanned_b,
        lossy_a: a_entries.len(),
        lossy_b: b_entries.len(),
        exact_duplicates,
        matches,
        removable_b,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_index_matches_exhaustive_search_without_duplicate_visits() {
        // Exercise each possible sole matching range at the distance limit.
        let mut entries = Vec::new();
        for seed in [0, u64::MAX, 0x291a_deed_4339_74c3] {
            for kind in [1, 2] {
                for keep in 0..8 {
                    let mut hash = seed;
                    for part in 0..7 {
                        if part != keep {
                            hash ^= 1 << (part * 64 / 7);
                        }
                    }
                    for hash in [hash, seed] {
                        entries.push(LossyEntry {
                            path: PathBuf::new(),
                            kind,
                            shallow: None,
                            phash: Phash {
                                hash,
                                width: 10,
                                height: 10,
                            },
                            chroma: Some(20),
                            dhash: Some(0),
                            bytes: 1,
                        });
                    }
                }
            }
        }
        let mut index = VisualIndex::new(entries.len());
        for (i, entry) in entries.iter().enumerate() {
            let expected: HashSet<_> = (0..i)
                .filter(|&j| entries[j].kind == entry.kind && hashes_similar(entry, &entries[j]))
                .collect();
            let mut visited = HashSet::new();
            index.visit(entry, |j| {
                assert_eq!(entries[j].kind, entry.kind);
                assert!(visited.insert(j));
            });
            visited.retain(|&j| hashes_similar(entry, &entries[j]));
            assert_eq!(visited, expected);
            index.add(i, entry);
        }
    }
}
