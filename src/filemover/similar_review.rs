//! Build the same ordered list for review and confirmation. Clients can only
//! select indices in a stored scan, never submit source paths or destinations.
use super::{
    journal::Journal,
    naming::{file_name, NameRegistry},
};
use crate::hashing::{identity::FileStat, moves::MoveOp, HashService};
use crate::scanner::similar::ExactDuplicate;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

pub(crate) struct Pair {
    pub a: PathBuf,
    pub b: PathBuf,
    pub sizes: (u64, u64),
    pub upgrade: Option<(u64, u64)>,
}
pub(crate) struct Scan {
    pub home: PathBuf,
    pub source: Option<PathBuf>,
    pub exact: Vec<ExactDuplicate>,
    pub pairs: Vec<Pair>,
}

#[derive(Serialize)]
pub(crate) struct Step {
    from: PathBuf,
    to: PathBuf,
    home: bool,
    keeper: Option<PathBuf>,
}

#[derive(Serialize)]
pub(crate) struct Plan {
    pub moves: Vec<Step>,
    pub token: String,
    pub shared: usize,
    #[serde(skip)]
    stamps: BTreeMap<PathBuf, FileStat>,
}

fn stamp(hashing: &HashService, path: &Path) -> Result<FileStat, String> {
    let loc = hashing
        .identity()
        .locate(path)
        .map_err(|e| format!("{} — {e}", path.display()))?;
    let cached = hashing
        .store()
        .location(&loc.file)
        .map_err(|e| e.to_string())?;
    if loc.path != path || cached.map(|l| l.stat) != Some(loc.stat) {
        return Err(format!(
            "File changed or missing from cache. Scan again — {}",
            path.display()
        ));
    }
    Ok(loc.stat)
}

// Check every existing directory on the destination path, including
// dangling symlinks that canonicalizing the deepest existing parent misses.
fn check_dir(dir: &Path) -> Result<(), String> {
    for p in dir.ancestors() {
        match p.symlink_metadata() {
            Ok(m) if m.is_dir() => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => {
                return Err(format!(
                    "Choose a writable folder without redirected subfolders — {}",
                    p.display()
                ))
            }
        }
    }
    Ok(())
}

impl Scan {
    pub fn plan(
        &self,
        hashing: &HashService,
        purg: &Path,
        exact: &[usize],
        similar: &[usize],
    ) -> Result<Plan, String> {
        let mut names = NameRegistry::new();
        let mut moves = Vec::new();
        let mut stamps = BTreeMap::new();
        let source = self.source.as_ref().unwrap_or(&self.home);
        let mut check = |p: &Path, root: &Path, size: Option<u64>| -> Result<(), String> {
            if !p.starts_with(root) || p.to_str().is_none() {
                return Err(format!("Invalid file path — {}", p.display()));
            }
            if !stamps.contains_key(p) {
                let stat = stamp(hashing, p)?;
                if size.is_some_and(|s| s != stat.size) {
                    return Err(format!("Size changed. Scan again — {}", p.display()));
                }
                stamps.insert(p.to_owned(), stat);
            }
            Ok(())
        };
        let mut add =
            |from: &Path, home_dir: Option<&Path>, keeper: Option<&Path>| -> Result<(), String> {
                let dir = if let Some(dir) = home_dir {
                    dir.to_owned()
                } else {
                    let (side, root) = if from.starts_with(&self.home) {
                        ("A", &self.home)
                    } else {
                        ("B", source)
                    };
                    purg.join(side)
                        .join(from.strip_prefix(root).map_err(|e| e.to_string())?)
                        .parent()
                        .unwrap()
                        .to_owned()
                };
                check_dir(&dir)?;
                let to = dir.join(names.claim(&dir, &file_name(from)));
                moves.push(Step {
                    from: from.to_owned(),
                    to,
                    home: home_dir.is_some(),
                    keeper: keeper.map(Path::to_owned),
                });
                Ok(())
            };
        // Exact proof depends on the current keeper. Process it before any
        // visual upgrades that could move that file.
        for i in exact.iter().copied().collect::<BTreeSet<_>>() {
            let d = self.exact.get(i).ok_or("Unknown exact match")?;
            check(&d.keeper, &self.home, None)?;
            check(&d.path, source, None)?;
            add(&d.path, None, Some(&d.keeper))?;
        }
        let mut groups: BTreeMap<&Path, Vec<&Pair>> = BTreeMap::new();
        for i in similar.iter().copied().collect::<BTreeSet<_>>() {
            let pair = self.pairs.get(i).ok_or("Unknown visual match")?;
            check(&pair.a, &self.home, Some(pair.sizes.0))?;
            check(&pair.b, source, Some(pair.sizes.1))?;
            groups.entry(&pair.a).or_default().push(pair);
        }
        let mut shared = 0;
        for (a, rows) in groups {
            if rows.len() > 1 {
                shared += 1;
            }
            let winner = rows
                .iter()
                .filter(|p| p.upgrade.is_some())
                .max_by_key(|p| p.upgrade)
                .map(|p| &p.b);
            if let Some(b) = winner {
                // Land the new version first. Never vacate the home folder
                // if the incoming file can't be moved.
                add(b, Some(a.parent().unwrap()), None)?;
                add(a, None, None)?;
            }
            for p in rows {
                if Some(&p.b) != winner {
                    add(&p.b, None, None)?;
                }
            }
        }
        if moves.is_empty() {
            return Err("Select at least one pair.".into());
        }
        let mut hash = blake3::Hasher::new();
        hash.update(&serde_json::to_vec(&moves).map_err(|e| e.to_string())?);
        for (path, stat) in &stamps {
            hash.update(format!("{path:?}{stat:?}").as_bytes());
        }
        Ok(Plan {
            moves,
            stamps,
            shared,
            token: hash.finalize().to_string(),
        })
    }
}

impl Plan {
    pub fn apply(
        &self,
        hashing: &HashService,
        mut progress: impl FnMut(usize),
    ) -> Result<(), String> {
        let journal = Journal::new(hashing, "similar-review");
        for (i, step) in self.moves.iter().enumerate() {
            check_dir(step.to.parent().unwrap())?;
            if stamp(hashing, &step.from)? != self.stamps[&step.from] {
                return Err(format!("File changed — {}", step.from.display()));
            }
            let op = if step.keeper.is_some() {
                MoveOp::Purge
            } else {
                MoveOp::Transfer
            };
            journal
                .place(
                    &step.from,
                    &step.to,
                    op,
                    step.keeper.as_deref(),
                    "Reviewed Similar selection",
                )
                .map_err(|e| e.to_string())?;
            progress(i + 1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn interrupted_upgrade_keeps_both_files_and_stops_before_next_pair() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let source = root.join("source");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&source).unwrap();
        let hashing = HashService::in_memory().unwrap();
        let mut scan = Scan {
            home: home.clone(),
            source: Some(source.clone()),
            pairs: vec![],
            exact: vec![],
        };
        for name in ["first.jpg", "second.jpg"] {
            let a = home.join(name);
            let b = source.join(name);
            fs::write(&a, b"old").unwrap();
            fs::write(&b, b"larger").unwrap();
            hashing.observe(&a).unwrap();
            hashing.observe(&b).unwrap();
            scan.pairs.push(Pair {
                a,
                b,
                sizes: (3, 6),
                upgrade: Some((6, 100)),
            });
        }
        let purg = root.join("purg");
        let plan = scan.plan(&hashing, &purg, &[], &[0, 1]).unwrap();
        let mut count = 0;
        let result = plan.apply(&hashing, |n| {
            count = n;
            // A file now blocks creation of the reviewed purgatory folder.
            fs::write(&purg, b"blocker").unwrap();
        });
        assert!(result.is_err());
        assert_eq!(count, 1);
        assert_eq!(fs::read(home.join("first.jpg")).unwrap(), b"old");
        assert_eq!(fs::read(home.join("first (1).jpg")).unwrap(), b"larger");
        assert_eq!(fs::read(source.join("second.jpg")).unwrap(), b"larger");
        assert_eq!(fs::read(purg).unwrap(), b"blocker");
    }
}
