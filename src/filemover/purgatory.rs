use std::path::{Path, PathBuf};

use super::journal::{Journal, Placed};
use super::naming::NameRegistry;
use super::outcome::BatchOutcome;
use super::safe_fs::prune_empty_children;
use super::Progress;
use crate::hashing::moves::{MoveError, MoveOp};
use crate::hashing::HashService;

/// Why Similar-tab candidates go to purgatory: they look like another copy
/// but are NOT proven identical, so they move as plain transfers (the user
/// decided), never as purged duplicates.
pub const SIMILAR_CANDIDATE: &str = "similar candidate (not identical)";

/// Move the given Similar-tab candidates out of a tree into a side
/// "purgatory" tree, keeping each file's path relative to `source_root`
/// under `purgatory_root`. Each move is journaled as a transfer with reason
/// [`SIMILAR_CANDIDATE`]: these files are not proven duplicates, and the
/// database never treats them as such. Collisions auto-rename, never
/// overwrite; failures leave the source in place. Afterwards every
/// directory under `source_root` that became empty is removed —
/// `source_root` itself is always kept.
///
/// To purge files *because they are duplicates*, use
/// [`purge_proven_duplicates`], which requires each one's proof.
pub fn move_to_purgatory(
    files: &[PathBuf],
    source_root: &Path,
    purgatory_root: &Path,
    hashing: &HashService,
    progress: Progress,
) -> BatchOutcome {
    let journal = Journal::new(hashing, "similar-to-purgatory");
    let mut outcome = BatchOutcome::planned(files.len());
    let mut names = NameRegistry::new();

    for (i, path) in files.iter().enumerate() {
        progress(i + 1, files.len());
        let result = move_one(
            &journal,
            path,
            source_root,
            purgatory_root,
            &mut names,
            MoveOp::Transfer,
            None,
        );
        record(&mut outcome, path, result);
    }

    prune_empty_children(source_root);
    outcome
}

/// Purge proven duplicates: each `(keeper, duplicate)` pair is moved only
/// if the database holds both files' full results, they prove the same
/// picture, both files still have the stored size and mtime, the keeper
/// still exists, and the two are not one file on disk (see
/// [`HashService::move_file`]). No file content is read: the proof is the
/// deep scan's. Anything else — a keeper that was moved earlier in the
/// batch, a file that changed since the scan, a file never fully read — is
/// left in place and reported. Moves are journaled as purges with their
/// keeper, and behave like [`move_to_purgatory`] otherwise.
pub fn purge_proven_duplicates(
    pairs: &[(PathBuf, PathBuf)],
    source_root: &Path,
    purgatory_root: &Path,
    hashing: &HashService,
    progress: Progress,
) -> BatchOutcome {
    let journal = Journal::new(hashing, "purge");
    let mut outcome = BatchOutcome::planned(pairs.len());
    let mut names = NameRegistry::new();

    for (i, (keeper, duplicate)) in pairs.iter().enumerate() {
        progress(i + 1, pairs.len());
        let result = move_one(
            &journal,
            duplicate,
            source_root,
            purgatory_root,
            &mut names,
            MoveOp::Purge,
            Some(keeper),
        );
        record(&mut outcome, duplicate, result);
    }

    prune_empty_children(source_root);
    outcome
}

fn record(outcome: &mut BatchOutcome, path: &Path, result: Result<Placed, (PathBuf, MoveError)>) {
    match result {
        Ok(placed) => outcome.placed(&placed),
        Err((_, MoveError::Refused(why))) => outcome.fail(path, format!("kept in place: {why}")),
        Err((at, error)) => outcome.fail(&at, error.to_string()),
    }
}

fn move_one(
    journal: &Journal,
    path: &Path,
    source_root: &Path,
    purgatory_root: &Path,
    names: &mut NameRegistry,
    op: MoveOp,
    keeper: Option<&Path>,
) -> Result<Placed, (PathBuf, MoveError)> {
    let refuse = |why: &str| Err((path.to_path_buf(), MoveError::Refused(why.to_string())));
    let Ok(rel) = path.strip_prefix(source_root) else {
        return refuse("file is not inside the candidate tree");
    };
    let Some(dir) = purgatory_root.join(rel).parent().map(Path::to_path_buf) else {
        return refuse("target has no parent directory");
    };
    let reason = match keeper {
        Some(keeper) => format!("proven duplicate of {}", keeper.display()),
        None => SIMILAR_CANDIDATE.to_string(),
    };
    journal
        .place_into(path, &dir, names, op, keeper, &reason)
        .map_err(|failed| (failed.path, failed.error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filemover::test_support::{fixture, lookalike};

    fn no_progress(_: usize, _: usize) {}

    /// `root/a/keeper.jpg` (the A copy) and `root/b/...` (the candidate tree).
    struct Trees {
        _dir: tempfile::TempDir,
        keeper: PathBuf,
        b: PathBuf,
        purgatory: PathBuf,
        hashing: HashService,
    }

    fn trees() -> Trees {
        let dir = tempfile::tempdir().unwrap();
        let keeper = dir.path().join("a/keeper.jpg");
        std::fs::create_dir_all(keeper.parent().unwrap()).unwrap();
        std::fs::copy(fixture("jpg-exif-mod/image1.JPG"), &keeper).unwrap();
        let b = dir.path().join("b");
        std::fs::create_dir_all(b.join("2020")).unwrap();
        Trees {
            hashing: HashService::in_memory().unwrap(),
            purgatory: dir.path().join("purgatory"),
            keeper,
            b,
            _dir: dir,
        }
    }

    /// Purge after a deep scan proved (or failed to prove) each pair.
    fn purge(t: &Trees, pairs: &[(PathBuf, PathBuf)]) -> BatchOutcome {
        for (keeper, duplicate) in pairs {
            let _ = t.hashing.full(keeper);
            let _ = t.hashing.full(duplicate);
        }
        purge_proven_duplicates(pairs, &t.b, &t.purgatory, &t.hashing, &no_progress)
    }

    #[test]
    fn a_proven_copy_is_moved() {
        let t = trees();
        let dup = t.b.join("2020/copy.jpg");
        std::fs::copy(&t.keeper, &dup).unwrap();

        let out = purge(&t, &[(t.keeper.clone(), dup.clone())]);

        assert_eq!(out.moved, 1, "{:?}", out.failures);
        assert!(!dup.exists());
        assert!(t.purgatory.join("2020/copy.jpg").exists());
        assert!(t.keeper.exists());
    }

    #[test]
    fn a_metadata_only_variant_is_moved() {
        let t = trees();
        let dup = t.b.join("2020/exif.jpg");
        std::fs::copy(fixture("jpg-exif-mod/image1-exif.JPG"), &dup).unwrap();

        let out = purge(&t, &[(t.keeper.clone(), dup.clone())]);
        assert_eq!(out.moved, 1, "{:?}", out.failures);
    }

    #[test]
    fn a_shallow_lookalike_stays_in_place() {
        let t = trees();
        let dup = t.b.join("2020/lookalike.jpg");
        lookalike(&t.keeper, &dup);

        let out = purge(&t, &[(t.keeper.clone(), dup.clone())]);

        assert_eq!(out.moved, 0);
        assert!(dup.exists());
        assert!(!t.purgatory.exists());
        assert!(
            out.failures[0]
                .1
                .starts_with("kept in place: not identical"),
            "{:?}",
            out.failures
        );
    }

    #[test]
    fn an_unreadable_file_stays_in_place() {
        let t = trees();
        let dup = t.b.join("2020/broken.jpg");
        std::fs::write(&dup, b"not an image").unwrap();

        let out = purge(&t, &[(t.keeper.clone(), dup.clone())]);

        assert_eq!(out.moved, 0);
        assert!(dup.exists());
    }

    #[test]
    fn a_missing_keeper_protects_the_duplicate() {
        let t = trees();
        let dup = t.b.join("2020/copy.jpg");
        std::fs::copy(&t.keeper, &dup).unwrap();
        std::fs::remove_file(&t.keeper).unwrap();

        let out = purge(&t, &[(t.keeper.clone(), dup.clone())]);

        assert_eq!(out.moved, 0);
        assert!(dup.exists(), "the only remaining copy is never purged");
        assert!(
            out.failures[0].1.contains("keeper is gone"),
            "{:?}",
            out.failures
        );
    }

    #[test]
    fn a_file_is_never_purged_as_a_duplicate_of_itself() {
        let t = trees();
        let only = t.b.join("2020/only.jpg");
        std::fs::copy(&t.keeper, &only).unwrap();

        let out = purge(&t, &[(only.clone(), only.clone())]);
        assert_eq!(out.moved, 0);
        assert!(only.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_hard_link_to_the_keeper_is_not_a_duplicate() {
        let t = trees();
        let link = t.b.join("2020/link.jpg");
        std::fs::hard_link(&t.keeper, &link).unwrap();

        let out = purge(&t, &[(t.keeper.clone(), link.clone())]);

        assert_eq!(out.moved, 0);
        assert!(link.exists());
        assert!(
            out.failures[0].1.contains("same file on disk"),
            "{:?}",
            out.failures
        );
    }

    #[test]
    fn a_chain_never_purges_the_last_copy() {
        // Two identical files, each named as the other's duplicate: once the
        // first is purged its partner's keeper is gone, so the partner stays.
        let t = trees();
        let y = t.b.join("2020/y.jpg");
        let z = t.b.join("2020/z.jpg");
        std::fs::copy(&t.keeper, &y).unwrap();
        std::fs::copy(&t.keeper, &z).unwrap();

        let out = purge(&t, &[(y.clone(), z.clone()), (z.clone(), y.clone())]);

        assert_eq!(out.moved, 1, "{:?}", out.failures);
        assert!(
            y.exists() ^ z.exists(),
            "exactly one copy remains in the tree"
        );
    }
}
