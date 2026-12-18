//! Deciding which files are duplicates *before* anything is purged.
//!
//! The shallow hash (first 64 KB of encoded image data) only nominates
//! candidates. A group is formed only from files the hashing service proves
//! to hold the same picture from their full results; files that cannot be
//! read are never grouped with anything.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use rayon::prelude::*;

use super::naming::name_len;
use super::Progress;
use crate::hashing::service::Full;
use crate::hashing::ShallowRecord;
use crate::hashing::{HashService, Proof};

/// Partition `paths` (by index) into groups of files with identical content.
/// Every file appears in exactly one group; singletons are unique files.
/// Within a group the keeper comes first (see [`keeper_rank`]); groups are
/// ordered by their keeper's path.
pub(super) fn confirmed_groups(
    paths: &[PathBuf],
    hashing: &HashService,
    progress: Progress,
) -> Vec<Vec<usize>> {
    let keys: Vec<Option<ShallowRecord>> = hashing
        .shallow_batch(paths, progress)
        .into_iter()
        .map(|shallow| shallow.ok().map(|s| s.record))
        .collect();

    // Only files sharing a shallow bucket need their full results.
    let mut bucket_sizes: HashMap<ShallowRecord, usize> = HashMap::new();
    for key in keys.iter().flatten() {
        *bucket_sizes.entry(*key).or_default() += 1;
    }
    let contested: Vec<usize> = (0..paths.len())
        .filter(|&i| keys[i].is_some_and(|k| bucket_sizes[&k] > 1))
        .collect();
    let contested_paths: Vec<PathBuf> = contested.iter().map(|&i| paths[i].clone()).collect();
    let fulls: HashMap<usize, Full> = contested
        .iter()
        .zip(hashing.full_batch(&contested_paths, progress))
        .filter_map(|(&i, full)| full.ok().map(|full| (i, full)))
        .collect();
    let same = |a: usize, b: usize| match (fulls.get(&a), fulls.get(&b)) {
        (Some(x), Some(y)) => matches!(hashing.prove(x, y), Ok(Proof::Same)),
        _ => false,
    };

    let mut groups = group_by_content(paths, &keys, &same, progress);

    // One date pass (one exiftool run) for every file that competes to be
    // a keeper.
    let competing: Vec<usize> = groups
        .iter()
        .filter(|g| g.len() > 1)
        .flatten()
        .copied()
        .collect();
    let competing_paths: Vec<PathBuf> = competing.iter().map(|&i| paths[i].clone()).collect();
    let dated: HashSet<usize> = competing
        .iter()
        .zip(hashing.capture_dates(&competing_paths, &|_, _| {}))
        .filter(|(_, date)| matches!(date, Ok(Some(_))))
        .map(|(&i, _)| i)
        .collect();
    for group in groups.iter_mut().filter(|g| g.len() > 1) {
        group.sort_by_cached_key(|&i| keeper_rank(&paths[i], dated.contains(&i)));
    }
    groups.sort_by(|a, b| paths[a[0]].cmp(&paths[b[0]]));
    groups
}

/// Sort key for choosing which of several identical-content copies to keep
/// (smallest first). Copies can differ only in metadata, so prefer the one
/// that carries the most: an embedded capture date first (as stored by the
/// hashing service), then the larger file (identical image data plus more
/// bytes means more metadata), then the shorter name, then the path for
/// determinism.
fn keeper_rank(path: &Path, dated: bool) -> (bool, Reverse<u64>, usize, PathBuf) {
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    (!dated, Reverse(size), name_len(path), path.to_path_buf())
}

/// [`confirmed_groups`] with the shallow keys (`None`: unreadable) and the
/// content test (by index) given.
fn group_by_content(
    paths: &[PathBuf],
    keys: &[Option<ShallowRecord>],
    same: &(dyn Fn(usize, usize) -> bool + Sync),
    progress: Progress,
) -> Vec<Vec<usize>> {
    // Decoded and fallback (raw-bytes) hashes live in different spaces
    // (the record's `decoded` flag is part of the key), and unreadable
    // files are never grouped.
    let mut buckets: HashMap<ShallowRecord, Vec<usize>> = HashMap::new();
    let mut singles: Vec<Vec<usize>> = Vec::new();
    for (i, key) in keys.iter().enumerate() {
        match key {
            Some(key) => buckets.entry(*key).or_default().push(i),
            None => singles.push(vec![i]),
        }
    }

    let keeper_order = |&a: &usize, &b: &usize| {
        name_len(&paths[a])
            .cmp(&name_len(&paths[b]))
            .then_with(|| paths[a].cmp(&paths[b]))
    };
    let buckets: Vec<Vec<usize>> = buckets
        .into_values()
        .map(|mut bucket| {
            bucket.sort_by(keeper_order);
            bucket
        })
        .collect();

    let total: usize = buckets.iter().map(|b| b.len().saturating_sub(1)).sum();
    let done = AtomicUsize::new(0);

    let mut groups: Vec<Vec<usize>> = buckets
        .into_par_iter()
        .flat_map_iter(|bucket| {
            if bucket.len() == 1 {
                return vec![bucket];
            }
            let mut clusters: Vec<Vec<usize>> = Vec::new();
            for (n, i) in bucket.into_iter().enumerate() {
                match clusters.iter_mut().find(|c| same(c[0], i)) {
                    Some(cluster) => cluster.push(i),
                    None => clusters.push(vec![i]),
                }
                if n > 0 {
                    progress(done.fetch_add(1, Ordering::SeqCst) + 1, total);
                }
            }
            clusters
        })
        .collect();
    groups.extend(singles);

    groups.sort_by(|a, b| paths[a[0]].cmp(&paths[b[0]]));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exif::embedded_capture_date;
    use crate::filemover::test_support::{fixture, lookalike};

    fn groups_of(paths: &[PathBuf]) -> Vec<Vec<usize>> {
        confirmed_groups(paths, &HashService::in_memory().unwrap(), &no_progress)
    }

    fn key(hash: u64, decoded: bool) -> Option<ShallowRecord> {
        Some(ShallowRecord { hash, decoded })
    }

    fn no_progress(_: usize, _: usize) {}

    #[test]
    fn legacy_full_hash_does_not_split_identical_avi_copies() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<_> = (0..10)
            .map(|i| dir.path().join(format!("{i}.AVI")))
            .collect();
        for path in &paths {
            std::fs::write(path, b"RIFF\x14\0\0\0AVI LIST\x08\0\0\0movidata").unwrap();
        }
        let hashing = HashService::in_memory().unwrap();
        let old = hashing.identity().locate(&paths[0]).unwrap();
        let current = hashing.full(&paths[1]).unwrap();
        let record = hashing.shallow(&paths[1]).unwrap().record;
        assert!(record.decoded);
        hashing
            .store()
            .import_legacy([crate::hashing::store::LegacyEntry {
                file: old.file,
                stat: old.stat,
                shallow: Some(record),
                bytes_sea: Some(current.content.bytes_sea ^ 1),
                image_sea: Some(current.content.image_sea.unwrap() ^ 1),
                capture_date: Some(None),
                decoded: None,
            }])
            .unwrap();

        assert!(hashing.shallow(&paths[0]).unwrap().reused);
        let groups = confirmed_groups(&paths, &hashing, &no_progress);
        assert_eq!(sorted(groups), vec![(0..10).collect::<Vec<_>>()]);
        let upgraded = hashing.full(&paths[0]).unwrap();
        assert!(upgraded.reused);
        assert_eq!(upgraded.content, current.content);
    }

    fn sorted(mut groups: Vec<Vec<usize>>) -> Vec<Vec<usize>> {
        for g in &mut groups {
            g.sort();
        }
        groups.sort();
        groups
    }

    /// `src` with its EXIF (APP1) segment removed: identical image data, no
    /// embedded date, fewer bytes.
    fn strip_exif(src: &Path, dst: &Path) {
        let bytes = std::fs::read(src).unwrap();
        let at = bytes
            .windows(2)
            .position(|w| w == [0xFF, 0xE1])
            .expect("fixture has an APP1 segment");
        let len = u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]) as usize;
        let mut out = bytes[..at].to_vec();
        out.extend_from_slice(&bytes[at + 2 + len..]);
        std::fs::write(dst, out).unwrap();
    }

    #[test]
    fn the_copy_with_its_capture_date_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let dated = dir.path().join("IMG_0001 original with exif.jpg");
        let stripped = dir.path().join("a.jpg");
        std::fs::copy(fixture("jpg-exif-mod/image1.JPG"), &dated).unwrap();
        strip_exif(&dated, &stripped);
        assert!(embedded_capture_date(&stripped).is_none(), "precondition");

        let paths = vec![stripped, dated];
        let groups = groups_of(&paths);

        assert_eq!(
            groups,
            vec![vec![1, 0]],
            "dated copy kept despite the longer name"
        );
    }

    #[test]
    fn among_dated_copies_the_bigger_one_is_kept() {
        // Same image data and date; the bigger file carries more metadata.
        let paths = vec![
            fixture("HEIC-exif-mod/heic1.HEIC"),
            fixture("HEIC-exif-mod/heic1-copy.heic"),
        ];
        assert_eq!(
            groups_of(&paths),
            vec![vec![1, 0]],
            "1489600 bytes beats 1489060"
        );
    }

    #[test]
    fn shallow_collisions_without_matching_content_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("a.jpg");
        let copy = dir.path().join("b.jpg");
        let lookalike_path = dir.path().join("c.jpg");
        std::fs::copy(fixture("jpg-exif-mod/image1.JPG"), &original).unwrap();
        std::fs::copy(&original, &copy).unwrap();
        lookalike(&original, &lookalike_path);

        let paths = vec![original, copy, lookalike_path];
        let hashing = HashService::in_memory().unwrap();
        let hashes: Vec<ShallowRecord> = paths
            .iter()
            .map(|p| hashing.shallow(p).unwrap().record)
            .collect();
        assert!(hashes.iter().all(|h| h.decoded));
        assert!(
            hashes.iter().all(|h| h.hash == hashes[0].hash),
            "precondition: the three files share a shallow hash"
        );

        let groups = groups_of(&paths);
        assert_eq!(sorted(groups), vec![vec![0, 1], vec![2]]);
    }

    #[test]
    fn metadata_only_differences_still_group() {
        // Same image data, different EXIF: a true duplicate for this app.
        let paths = vec![
            fixture("jpg-exif-mod/image1.JPG"),
            fixture("jpg-exif-mod/image1-exif.JPG"),
        ];
        assert_eq!(groups_of(&paths).len(), 1);
    }

    #[test]
    fn unreadable_files_are_never_grouped() {
        // Neither can be read: no shallow key, never compared.
        let dir = tempfile::tempdir().unwrap();
        let paths = vec![dir.path().join("gone1.jpg"), dir.path().join("gone2.jpg")];
        let groups = group_by_content(&paths, &[None, None], &|_, _| true, &no_progress);
        assert_eq!(sorted(groups), vec![vec![0], vec![1]]);
        assert_eq!(sorted(groups_of(&paths)), vec![vec![0], vec![1]]);
    }

    #[test]
    fn byte_identical_undecodable_files_still_group() {
        let dir = tempfile::tempdir().unwrap();
        let paths = vec![dir.path().join("x.jpg"), dir.path().join("y.jpg")];
        for p in &paths {
            std::fs::write(p, b"not really a jpeg").unwrap();
        }
        let hashing = HashService::in_memory().unwrap();
        assert!(paths
            .iter()
            .all(|p| !hashing.shallow(p).unwrap().record.decoded));

        assert_eq!(groups_of(&paths), vec![vec![0, 1]]);
    }

    #[test]
    fn decoded_and_fallback_hashes_never_meet() {
        let paths = vec![PathBuf::from("/d.jpg"), PathBuf::from("/f.jpg")];
        let hashes = [key(7, true), key(7, false)];
        let groups = group_by_content(&paths, &hashes, &|_, _| true, &no_progress);
        assert_eq!(groups.len(), 2, "never even compared");
    }

    #[test]
    fn a_bucket_splits_into_content_clusters_with_the_keeper_first() {
        // One shallow bucket holding two distinct images, two copies each.
        let paths: Vec<PathBuf> = ["/x/long_a.jpg", "/x/a.jpg", "/x/bb.jpg", "/x/b.jpg"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let hashes = vec![key(1, true); 4];
        let image = |i: usize| paths[i].to_string_lossy().contains('a');
        let same = |a: usize, b: usize| image(a) == image(b);

        let groups = group_by_content(&paths, &hashes, &same, &no_progress);
        assert_eq!(groups, vec![vec![1, 0], vec![3, 2]], "shortest name keeps");
    }
}
