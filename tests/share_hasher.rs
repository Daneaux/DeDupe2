//! WP2: the Synology hasher (`dedupe2::hasher`) and the Mac using its
//! results (`HashService::use_share_results`).
//!
//! The NAS and the Mac are simulated with two folders holding the same
//! tree (the Mac's copy keeps every mtime, as an SMB mount shows them),
//! each named through an `Identity` bound to the share's id.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use dedupe2::hasher::{parse_args, run, HasherError, HasherOptions};
use dedupe2::hashing::identity::{read_share_marker, Identity, VolumeId};
use dedupe2::hashing::share::{share_db_path, ShareImport};
use dedupe2::hashing::store::{read_share_db, Store};
use dedupe2::hashing::HashService;
use dedupe2::scanner::scan::scan_trees;

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/TestImages")
        .join(rel)
}

fn put(root: &Path, rel: &str, fixture_rel: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(fixture(fixture_rel), path).unwrap();
}

/// The photos the hasher must hash.
const PHOTOS: &[(&str, &str)] = &[
    ("2020/a.jpg", "jpg-exif-mod/image1.JPG"),
    ("2020/a-copy.jpg", "jpg-exif-mod/image1.JPG"),
    ("2020/a-exif.jpg", "jpg-exif-mod/image1-exif.JPG"),
    ("2021/Trip/b.png", "png/IMG_5526.PNG"),
    ("2021/Trip/c.CR2", "raw-exif-mod/raw_cr2.CR2"),
    ("2022/clip.MOV", "mov/test.MOV"),
    ("2022/h.heic", "HEIC-exif-mod/heic1.HEIC"),
];

/// A "share" with photos, Synology system folders that must be skipped,
/// and a non-media file.
fn make_share(root: &Path) {
    for (rel, fx) in PHOTOS {
        put(root, rel, fx);
    }
    put(
        root,
        "2020/@eaDir/a.jpg/SYNOPHOTO_THUMB_XL.jpg",
        "jpg-exif-mod/image1.JPG",
    );
    put(root, "#recycle/old.jpg", "png/IMG_5526.PNG");
    put(root, "#snapshot/x/2020/a.jpg", "jpg-exif-mod/image1.JPG");
    put(root, ".dedupe2/stray.jpg", "jpg-exif-mod/image1.JPG");
    fs::write(root.join("2020/notes.txt"), b"not a photo").unwrap();
}

/// Every file and folder outside `.dedupe2`, with size, mtime and content.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (bool, u64, SystemTime, Vec<u8>)> {
    let mut out = BTreeMap::new();
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        let rel = entry.path().strip_prefix(root).unwrap().to_path_buf();
        if rel.starts_with(".dedupe2") {
            continue;
        }
        let meta = entry.metadata().unwrap();
        let bytes = if meta.is_file() {
            fs::read(entry.path()).unwrap()
        } else {
            Vec::new()
        };
        out.insert(
            rel,
            (meta.is_dir(), meta.len(), meta.modified().unwrap(), bytes),
        );
    }
    out
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn quiet(_: &str) {}

fn init(root: &Path) -> HasherOptions {
    HasherOptions {
        init: true,
        ..HasherOptions::new(root)
    }
}

/// Copy `from` to `to`, keeping every file's mtime (what an SMB mount of
/// the same share shows the Mac).
fn mirror(from: &Path, to: &Path) {
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry.unwrap();
        let target = to.join(entry.path().strip_prefix(from).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).unwrap();
        } else {
            fs::copy(entry.path(), &target).unwrap();
            set_mtime(&target, entry.metadata().unwrap().modified().unwrap());
        }
    }
}

fn set_mtime(path: &Path, t: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn share_id(root: &Path) -> VolumeId {
    read_share_marker(root).unwrap().unwrap()
}

/// The Mac: its own database, the share "mounted" at `mount`.
fn mac(mount: &Path, share: VolumeId) -> HashService {
    HashService::with_identity(
        Store::open_in_memory().unwrap(),
        Identity::with_root(mount, share).unwrap(),
    )
}

fn imported(outcome: ShareImport) -> dedupe2::hashing::share::ShareImportReport {
    match outcome {
        ShareImport::Imported(report) => report,
        other => panic!("expected an import, got {other:?}"),
    }
}

/// A NAS share hashed by the hasher, and the Mac's mirror of it.
struct Setup {
    _dir: tempfile::TempDir,
    nas: PathBuf,
    mac: PathBuf,
    share: VolumeId,
}

fn hashed_share() -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let nas = dir.path().join("volume1/photos");
    make_share(&nas);
    run(&init(&nas), &quiet).unwrap();
    let mac = dir.path().join("Volumes/photos");
    mirror(&nas, &mac);
    let share = share_id(&nas);
    Setup {
        _dir: dir,
        nas,
        mac,
        share,
    }
}

// ---- the hasher ---------------------------------------------------------------

#[test]
fn hasher_refuses_a_share_without_an_id_unless_init() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    for (rel, fx) in PHOTOS {
        put(&root, rel, fx);
    }
    let before = snapshot(&root);
    let err = run(&HasherOptions::new(&root), &quiet).unwrap_err();
    assert!(matches!(err, HasherError::NoMarker(_)), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("--init"), "{message}");
    assert!(message.contains("volume-id"), "{message}");
    assert!(!root.join(".dedupe2").exists(), "nothing written");
    assert_eq!(snapshot(&root), before);

    // A marker that isn't ours is never overwritten, even with --init.
    fs::create_dir(root.join(".dedupe2")).unwrap();
    fs::write(root.join(".dedupe2/volume-id"), b"garbage").unwrap();
    let err = run(&init(&root), &quiet).unwrap_err();
    assert!(matches!(err, HasherError::Marker(_)), "{err:?}");
    assert_eq!(
        fs::read(root.join(".dedupe2/volume-id")).unwrap(),
        b"garbage"
    );
    assert_eq!(names_in(&root.join(".dedupe2")), vec!["volume-id"]);

    // Not a folder.
    let file = root.join("2020/a.jpg");
    assert!(matches!(
        run(&init(&file), &quiet).unwrap_err(),
        HasherError::BadRoot(..)
    ));
}

#[test]
fn hasher_hashes_the_share_and_only_writes_inside_dedupe2() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    make_share(&root);
    let before = snapshot(&root);

    let lines = Mutex::new(Vec::new());
    let log = |line: &str| lines.lock().unwrap().push(line.to_string());
    let summary = run(&init(&root), &log).unwrap();
    assert_eq!(summary.files, PHOTOS.len(), "system folders skipped");
    assert_eq!(summary.computed, PHOTOS.len());
    assert_eq!(summary.reused, 0);
    assert_eq!(summary.unreadable, 0);
    assert!(summary.dated >= 3, "{summary:?}");
    let total: u64 = PHOTOS
        .iter()
        .map(|(rel, _)| fs::metadata(root.join(rel)).unwrap().len())
        .sum();
    assert_eq!(summary.bytes, total);
    let last = lines.lock().unwrap().last().cloned().unwrap();
    assert!(
        last.starts_with("done: 7 files, 0 reused, 7 computed, 0 unreadable"),
        "{last}"
    );

    // Photos untouched; .dedupe2 holds the marker, the stray file and ONE
    // database file (no -wal / -shm).
    assert_eq!(snapshot(&root), before);
    assert_eq!(
        names_in(&root.join(".dedupe2")),
        vec!["hashes.sqlite", "stray.jpg", "volume-id"]
    );

    // The database names files as the Mac will, with full results.
    let db = read_share_db(&share_db_path(&root), "").unwrap();
    assert_eq!(db.share_id, share_id(&root));
    let mut want: Vec<&str> = PHOTOS.iter().map(|(rel, _)| *rel).collect();
    want.sort();
    let got: Vec<&str> = db.rows.iter().map(|r| r.rel_path.as_str()).collect();
    assert_eq!(got, want);
    assert!(db
        .rows
        .iter()
        .all(|r| r.full.is_some() && r.shallow.is_some()));
    let a = db.rows.iter().find(|r| r.rel_path == "2020/a.jpg").unwrap();
    assert!(
        matches!(&a.capture_date, Some(Some(d)) if d.starts_with("2022-08-17")),
        "{:?}",
        a.capture_date
    );
    let copy = db
        .rows
        .iter()
        .find(|r| r.rel_path == "2020/a-copy.jpg")
        .unwrap();
    assert_eq!(a.full.unwrap().bytes, copy.full.unwrap().bytes);
}

#[test]
fn hasher_reruns_only_hash_new_or_changed_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    make_share(&root);
    run(&init(&root), &quiet).unwrap();

    let again = run(&HasherOptions::new(&root), &quiet).unwrap();
    assert_eq!(again.computed, 0, "{again:?}");
    assert_eq!(again.reused, PHOTOS.len());
    assert_eq!(again.bytes, 0);

    put(&root, "2023/new.jpg", "jpg-dupe-diff-size/IMG_2571.jpg");
    fs::copy(fixture("png/IMG_5526.PNG"), root.join("2020/a.jpg")).unwrap();
    let third = run(&HasherOptions::new(&root), &quiet).unwrap();
    assert_eq!(third.computed, 2, "{third:?}");
    assert_eq!(third.reused, PHOTOS.len() - 1);
    assert_eq!(
        names_in(&root.join(".dedupe2")),
        vec!["hashes.sqlite", "stray.jpg", "volume-id"]
    );
}

#[test]
fn hasher_shallow_only_and_threads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    make_share(&root);
    let opts = HasherOptions {
        shallow_only: true,
        threads: Some(1),
        ..init(&root)
    };
    let summary = run(&opts, &quiet).unwrap();
    assert_eq!(summary.computed, PHOTOS.len());
    let db = read_share_db(&share_db_path(&root), "").unwrap();
    assert!(db
        .rows
        .iter()
        .all(|r| r.shallow.is_some() && r.full.is_none()));
    // A later full run reads every file once.
    let full = run(&HasherOptions::new(&root), &quiet).unwrap();
    assert_eq!(full.computed, PHOTOS.len());
}

#[test]
fn hasher_reports_progress_and_refuses_another_shares_database() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    make_share(&root);
    let lines = Mutex::new(Vec::new());
    let log = |line: &str| lines.lock().unwrap().push(line.to_string());
    let opts = HasherOptions {
        progress_every: Duration::from_millis(1),
        threads: Some(1),
        ..init(&root)
    };
    run(&opts, &log).unwrap();
    let lines = lines.into_inner().unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("/7 files (") && l.contains("MB/s")),
        "{lines:#?}"
    );

    // The marker now names another share: the database isn't ours.
    fs::write(
        root.join(".dedupe2/volume-id"),
        b"00000000-0000-4000-8000-000000000000\n",
    )
    .unwrap();
    let err = run(&HasherOptions::new(&root), &quiet).unwrap_err();
    assert!(matches!(err, HasherError::WrongDatabase { .. }), "{err:?}");
}

#[test]
fn hasher_command_line() {
    let args = |s: &[&str]| parse_args(s.iter().map(|a| a.to_string()));
    let opts = args(&["/volume1/photos"]).unwrap();
    assert_eq!(opts, HasherOptions::new("/volume1/photos"));
    let opts = args(&[
        "--init",
        "/volume1/photos",
        "--shallow-only",
        "--threads",
        "2",
    ])
    .unwrap();
    assert!(opts.init && opts.shallow_only);
    assert_eq!(opts.threads, Some(2));
    assert_eq!(args(&["/x", "--threads=3"]).unwrap().threads, Some(3));
    for bad in [
        &[][..],
        &["--init"],
        &["/x", "/y"],
        &["/x", "--threads"],
        &["/x", "--threads", "0"],
        &["/x", "--threads", "many"],
        &["/x", "--force"],
    ] {
        assert!(args(bad).is_err(), "{bad:?}");
    }
    assert_eq!(args(&["--help"]).unwrap_err(), "", "help is not an error");
}

#[test]
fn hasher_dates_without_exiftool_store_dates_but_not_no_date() {
    // Same outcome whether or not exiftool is installed: the hasher never
    // asks it.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    put(&root, "2020/dated.jpg", "jpg-exif-mod/image1.JPG");
    fs::write(root.join("2020/undated.jpg"), b"no metadata at all").unwrap();
    let first = run(&init(&root), &quiet).unwrap();
    assert_eq!((first.files, first.dated), (2, 1), "{first:?}");

    let db = read_share_db(&share_db_path(&root), "").unwrap();
    let row = |rel: &str| db.rows.iter().find(|r| r.rel_path == rel).unwrap();
    assert!(
        matches!(&row("2020/dated.jpg").capture_date, Some(Some(d)) if d.starts_with("2022-08-17"))
    );
    assert_eq!(
        row("2020/undated.jpg").capture_date,
        None,
        "\"no date\" is left for the Mac (and its exiftool) to decide"
    );

    // A rerun asks the in-process readers again for the undated file only;
    // the stored date is reused and the result is the same.
    let again = run(&HasherOptions::new(&root), &quiet).unwrap();
    assert_eq!((again.computed, again.dated), (0, 1), "{again:?}");
    let db = read_share_db(&share_db_path(&root), "").unwrap();
    let undated = db
        .rows
        .iter()
        .find(|r| r.rel_path == "2020/undated.jpg")
        .unwrap();
    assert_eq!(undated.capture_date, None);
}

#[test]
fn hasher_binary_exit_codes_and_messages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("photos");
    put(&root, "2020/a.jpg", "jpg-exif-mod/image1.JPG");
    let bin = env!("CARGO_BIN_EXE_dedupe2-hasher");
    let run_bin = |args: &[&str]| std::process::Command::new(bin).args(args).output().unwrap();
    let root_arg = root.to_str().unwrap();

    let out = run_bin(&[root_arg]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--init"));

    let out = run_bin(&[]);
    assert_eq!(out.status.code(), Some(2), "usage error");

    let out = run_bin(&[root_arg, "--init"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("done: 1 files, 0 reused, 1 computed"),
        "{stderr}"
    );
    assert!(out.stdout.is_empty(), "everything goes to stderr");
    assert_eq!(
        names_in(&root.join(".dedupe2")),
        vec!["hashes.sqlite", "volume-id"]
    );
}

// ---- the Mac using the share's results -------------------------------------

#[test]
fn share_rooted_names_agree_between_nas_and_mac() {
    let s = hashed_share();
    let on_nas = Identity::with_root(&s.nas, s.share.clone()).unwrap();
    let on_mac = Identity::with_root(&s.mac, s.share.clone()).unwrap();
    for (rel, _) in PHOTOS {
        let a = on_nas.locate(&s.nas.join(rel)).unwrap().file;
        let b = on_mac.locate(&s.mac.join(rel)).unwrap().file;
        assert_eq!(a, b);
        assert_eq!(a.rel_path, *rel);
        assert_eq!(a.volume, s.share);
    }
}

#[test]
fn mac_imports_the_share_results_and_reads_nothing() {
    let s = hashed_share();
    let db = share_db_path(&s.mac);
    let db_before = fs::read(&db).unwrap();
    let service = mac(&s.mac, s.share.clone());

    let report = imported(service.use_share_results(&s.mac));
    assert_eq!(report.rows, PHOTOS.len());
    assert_eq!(report.matched, PHOTOS.len());
    assert_eq!(report.stored.imported, PHOTOS.len());
    assert_eq!((report.changed, report.missing), (0, 0));

    // Every stage is answered from the imported rows.
    for (rel, _) in PHOTOS {
        let path = s.mac.join(rel);
        assert!(service.shallow(&path).unwrap().reused, "{rel}");
        assert!(service.full(&path).unwrap().reused, "{rel}");
    }
    assert_eq!(service.stats().computed, 0);
    // The stored stat is the Mac's own.
    let (located, row) = service.observe(&s.mac.join("2020/a.jpg")).unwrap();
    assert_eq!(row.stat, located.stat);
    // Proofs work from imported digests.
    let a = service.full(&s.mac.join("2020/a.jpg")).unwrap();
    let b = service.full(&s.mac.join("2020/a-copy.jpg")).unwrap();
    let c = service.full(&s.mac.join("2020/a-exif.jpg")).unwrap();
    let d = service.full(&s.mac.join("2021/Trip/b.png")).unwrap();
    use dedupe2::hashing::Proof;
    assert_eq!(service.prove(&a, &b).unwrap(), Proof::Same);
    assert_eq!(service.prove(&a, &c).unwrap(), Proof::Same);
    assert_eq!(service.prove(&a, &d).unwrap(), Proof::Different);

    // The share database was only read.
    assert_eq!(fs::read(&db).unwrap(), db_before);
    assert_eq!(
        names_in(&s.mac.join(".dedupe2")),
        vec!["hashes.sqlite", "stray.jpg", "volume-id"]
    );
    // Asking again: nothing to do.
    assert_eq!(service.use_share_results(&s.mac), ShareImport::Unchanged);
}

#[test]
fn changed_files_are_not_imported_and_are_hashed_by_the_mac() {
    let s = hashed_share();
    // Beyond the tolerance: mtime +5 s; a different size; within: +0.5 s.
    let later = s.mac.join("2020/a.jpg");
    set_mtime(&later, mtime(&later) + Duration::from_secs(5));
    let resized = s.mac.join("2021/Trip/b.png");
    let t = mtime(&resized);
    let mut bytes = fs::read(&resized).unwrap();
    bytes.push(0);
    fs::write(&resized, bytes).unwrap();
    set_mtime(&resized, t);
    let close = s.mac.join("2022/clip.MOV");
    set_mtime(&close, mtime(&close) + Duration::from_millis(500));
    fs::remove_file(s.mac.join("2022/h.heic")).unwrap();

    let service = mac(&s.mac, s.share.clone());
    let report = imported(service.use_share_results(&s.mac));
    assert_eq!(report.changed, 2);
    assert_eq!(report.missing, 1);
    assert_eq!(report.matched, PHOTOS.len() - 3);

    assert!(
        !service.full(&later).unwrap().reused,
        "mtime beyond tolerance"
    );
    assert!(!service.full(&resized).unwrap().reused, "size differs");
    assert!(
        service.full(&close).unwrap().reused,
        "mtime within tolerance"
    );
    // The Mac's own stat was stored for the tolerated file: unchanged now.
    let (located, row) = service.observe(&close).unwrap();
    assert_eq!(row.stat, located.stat);

    // A tighter tolerance refuses the +0.5 s file too.
    let strict = mac(&s.mac, s.share.clone());
    let report = imported(strict.use_share_results_with(&s.mac, Duration::from_millis(100)));
    assert_eq!(report.changed, 3);
}

#[test]
fn another_shares_database_or_a_corrupt_one_is_ignored() {
    let s = hashed_share();
    // The Mac sees a different share id at this mount.
    let other = VolumeId::new("share:00000000-0000-4000-8000-000000000000");
    let service = mac(&s.mac, other);
    assert!(matches!(
        service.use_share_results(&s.mac),
        ShareImport::Ignored(why) if why.contains("belongs to")
    ));
    assert!(!service.full(&s.mac.join("2020/a.jpg")).unwrap().reused);

    // A corrupt database: ignored, the scan still works (by reading).
    fs::write(
        share_db_path(&s.mac),
        b"definitely not sqlite, just some bytes here",
    )
    .unwrap();
    let service = mac(&s.mac, s.share.clone());
    assert!(matches!(
        service.use_share_results(&s.mac),
        ShareImport::Ignored(_)
    ));
    let trees = scan_trees(std::slice::from_ref(&s.mac), &service, &|_, _| {}).unwrap();
    assert_eq!(trees[0].stats.computed, PHOTOS.len());
    assert_eq!(
        fs::read(share_db_path(&s.mac)).unwrap(),
        b"definitely not sqlite, just some bytes here"
    );
}

#[test]
fn not_a_share_no_database_or_busy() {
    let s = hashed_share();
    // An ordinary local folder (no binding): not a share.
    let plain = HashService::in_memory().unwrap();
    assert_eq!(plain.use_share_results(&s.mac), ShareImport::NotAShare);
    // A share without a database.
    let bare = tempfile::tempdir().unwrap();
    let id = dedupe2::hashing::identity::create_share_marker(bare.path()).unwrap();
    assert_eq!(
        mac(bare.path(), id).use_share_results(bare.path()),
        ShareImport::NoDatabase
    );
    // The hasher is running (a -wal file next to the database): wait.
    let wal = s.mac.join(".dedupe2/hashes.sqlite-wal");
    fs::write(&wal, b"").unwrap();
    let service = mac(&s.mac, s.share.clone());
    assert!(matches!(
        service.use_share_results(&s.mac),
        ShareImport::Busy(_)
    ));
    fs::remove_file(&wal).unwrap();
    imported(service.use_share_results(&s.mac));
}

#[test]
fn reimport_only_when_the_share_database_changes() {
    // The Mac looks at the NAS folder itself here, so a new hasher run
    // changes the database the Mac sees.
    let s = hashed_share();
    let service = mac(&s.nas, s.share.clone());
    imported(service.use_share_results(&s.nas));
    assert_eq!(service.use_share_results(&s.nas), ShareImport::Unchanged);

    put(&s.nas, "2023/new.jpg", "jpg-dupe-diff-size/IMG_2571.jpg");
    let rerun = run(&HasherOptions::new(&s.nas), &quiet).unwrap();
    assert_eq!(rerun.computed, 1);
    let report = imported(service.use_share_results(&s.nas));
    assert_eq!(report.stored.imported, 1, "{report:?}");
    assert_eq!(report.stored.kept, PHOTOS.len());
    assert!(service.full(&s.nas.join("2023/new.jpg")).unwrap().reused);
    assert_eq!(service.use_share_results(&s.nas), ShareImport::Unchanged);
}

#[test]
fn subfolder_imports_cover_only_that_folder() {
    let s = hashed_share();
    let service = mac(&s.mac, s.share.clone());
    let report = imported(service.use_share_results(&s.mac.join("2020")));
    assert_eq!(report.rows, 3);
    assert_eq!(
        service.use_share_results(&s.mac.join("2020")),
        ShareImport::Unchanged
    );
    let report = imported(service.use_share_results(&s.mac));
    assert_eq!(report.stored.imported, PHOTOS.len() - 3);
    assert_eq!(
        service.use_share_results(&s.mac.join("2021/Trip")),
        ShareImport::Unchanged
    );
}

#[test]
fn mac_rows_are_never_overwritten() {
    let s = hashed_share();
    let service = mac(&s.mac, s.share.clone());
    // The Mac already read one file fully and another only shallowly.
    let a = s.mac.join("2020/a.jpg");
    let b = s.mac.join("2021/Trip/b.png");
    let mine = service.full(&a).unwrap();
    assert!(!mine.reused);
    assert!(service.capture_date(&a).unwrap().is_some());
    assert!(!service.shallow(&b).unwrap().reused);
    let report = imported(service.use_share_results(&s.mac));
    assert_eq!(report.stored.kept, 1, "{report:?}");
    assert_eq!(report.stored.filled, 1, "{report:?}");
    assert_eq!(report.stored.imported, PHOTOS.len() - 2);
    let after = service.full(&a).unwrap();
    assert!(after.reused);
    assert_eq!(after.location, mine.location);
    assert_eq!(after.content, mine.content);
    assert!(service.full(&b).unwrap().reused, "the gap was filled");
}

#[test]
fn a_scan_of_a_prehashed_share_computes_nothing() {
    let s = hashed_share();
    let service = mac(&s.mac, s.share.clone());
    let trees = scan_trees(std::slice::from_ref(&s.mac), &service, &|_, _| {}).unwrap();
    let stats = trees[0].stats;
    assert_eq!(
        stats.files,
        PHOTOS.len(),
        "system folders skipped on the Mac too"
    );
    assert_eq!(stats.computed, 0, "{stats:?}");
    assert_eq!(stats.reused, PHOTOS.len());
    // The deep stage after it reads nothing either.
    let paths: Vec<PathBuf> = trees[0].files.iter().map(|f| f.path.clone()).collect();
    let before = service.stats();
    assert!(service
        .full_batch(&paths, &|_, _| {})
        .iter()
        .all(|f| f.as_ref().unwrap().reused));
    assert_eq!(service.stats().since(&before).computed, 0);
}
