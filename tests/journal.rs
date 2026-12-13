//! The hashing service's journal end to end: every move is an event, purges
//! need a stored proof, purgatory files are deleted only with a checked
//! keeper, interrupted moves are settled at startup, and the old scan cache
//! is imported once.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use dedupe2::hashing::moves::{MoveError, MoveOp};
use dedupe2::hashing::store::{
    EventKind, EventRow, EventStatus, LocationRow, LocationState, MoveIntent,
};
use dedupe2::hashing::HashService;
use dedupe2::web::{app_with_state, AppState};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn sample(rel: &str) -> Vec<u8> {
    std::fs::read(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/TestImages")
            .join(rel),
    )
    .unwrap()
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// A copy of `bytes` whose first 64 KB of image data is unchanged but whose
/// tail differs: the shallow hash collides, the content does not.
fn lookalike(bytes: &[u8]) -> Vec<u8> {
    let mut out = bytes.to_vec();
    let mut at = out.len() - 200;
    while out[at] == 0xFF || out[at - 1] == 0xFF || out[at] == 0xFE {
        at -= 1;
    }
    out[at] ^= 0x01;
    out
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn post(state: &AppState, uri: &str, body: String) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap();
    let res = app_with_state(state.clone()).oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// The live row of the file at `path` (it must exist).
fn row(hashing: &HashService, path: &Path) -> LocationRow {
    hashing.observe(path).unwrap().1
}

fn events(hashing: &HashService, location: i64) -> Vec<EventRow> {
    hashing.store().events_for(location).unwrap()
}

#[cfg(unix)]
fn inode(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().ino()
}

// ---- purge through the web endpoint ------------------------------------

/// `a/photo.jpg` (the keeper), `b/2020/copy.jpg` (a byte copy) and
/// `b/2020/lookalike.jpg`, deep-scanned through the web app.
struct Library {
    _dir: tempfile::TempDir,
    state: AppState,
    b: PathBuf,
    purgatory: PathBuf,
    keeper: PathBuf,
    copy: PathBuf,
    fake: PathBuf,
}

impl Library {
    async fn deep_scanned() -> Library {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        let img = sample("jpg-exif-mod/image1.JPG");
        let keeper = a.join("photo.jpg");
        let copy = b.join("2020/copy.jpg");
        let fake = b.join("2020/lookalike.jpg");
        write(&keeper, &img);
        write(&copy, &img);
        write(&fake, &lookalike(&img));
        let state = AppState::default();
        let lib = Library {
            purgatory: dir.path().join("purgatory"),
            _dir: dir,
            state,
            b,
            keeper,
            copy,
            fake,
        };
        let pairs = lib.pairs(&[&lib.copy, &lib.fake]);
        let body = format!(
            "pairs={}&originals=&destination={}&b={}",
            enc(&pairs),
            enc(&a.display().to_string()),
            enc(&lib.b.display().to_string())
        );
        let (_, html) = post(&lib.state, "/compare/deep", body).await;
        assert!(html.contains("1 confirmed duplicates"), "{html}");
        lib
    }

    /// `keeper<TAB>duplicate` lines for the purge form.
    fn pairs(&self, duplicates: &[&Path]) -> String {
        duplicates
            .iter()
            .map(|d| format!("{}\t{}", self.keeper.display(), d.display()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    async fn purge(&self, duplicates: &[&Path]) -> String {
        let body = format!(
            "pairs={}&b_root={}&purgatory={}",
            enc(&self.pairs(duplicates)),
            enc(&self.b.display().to_string()),
            enc(&self.purgatory.display().to_string())
        );
        let (status, html) = post(&self.state, "/compare/purgatory-duplicates", body).await;
        assert_eq!(status, StatusCode::OK);
        html
    }

    fn hashing(&self) -> &HashService {
        &self.state.hashing
    }
}

#[tokio::test]
async fn a_web_purge_journals_a_done_purge_naming_the_keeper() {
    let lib = Library::deep_scanned().await;
    let keeper_before = row(lib.hashing(), &lib.keeper);
    let copy_before = row(lib.hashing(), &lib.copy);
    #[cfg(unix)]
    let copy_inode = inode(&lib.copy);

    let html = lib.purge(&[&lib.copy]).await;
    assert!(html.contains("Moved to Purgatory"), "{html}");

    let landed = lib.purgatory.join("2020/copy.jpg");
    assert!(!lib.copy.exists());
    assert_eq!(
        std::fs::read(&landed).unwrap(),
        std::fs::read(&lib.keeper).unwrap()
    );
    #[cfg(unix)]
    assert_eq!(inode(&landed), copy_inode, "same volume: a rename, no copy");

    // One done purge event for the duplicate, naming the keeper.
    let history = events(lib.hashing(), copy_before.id);
    assert_eq!(history.len(), 1, "{history:?}");
    let event = &history[0];
    assert_eq!(event.kind, EventKind::Move(MoveOp::Purge));
    assert_eq!(event.status, EventStatus::Done);
    assert_eq!(event.keeper, Some(keeper_before.id));
    assert!(event.run.is_some());

    // The duplicate's row moved with it and is in purgatory; the keeper is
    // untouched.
    let moved = lib
        .hashing()
        .store()
        .location_by_id(copy_before.id)
        .unwrap()
        .unwrap();
    assert_eq!(moved.state, LocationState::Purgatory);
    assert_eq!(moved.keeper, Some(keeper_before.id));
    assert_eq!(moved.content, copy_before.content);
    assert_eq!(
        lib.hashing().identity().resolve(&moved.file).unwrap(),
        landed.canonicalize().unwrap()
    );
    let keeper_after = lib
        .hashing()
        .store()
        .location_by_id(keeper_before.id)
        .unwrap()
        .unwrap();
    assert_eq!(keeper_after.file, keeper_before.file);
    assert_eq!(keeper_after.state, LocationState::Present);
    assert!(lib.hashing().unchanged_on_disk(&keeper_after));
}

#[tokio::test]
async fn a_purge_is_refused_for_a_lookalike() {
    let lib = Library::deep_scanned().await;
    let html = lib.purge(&[&lib.fake]).await;
    assert!(html.contains("not identical"), "{html}");
    assert!(lib.fake.exists());
    assert!(!lib.purgatory.exists());
    let fake = row(lib.hashing(), &lib.fake);
    assert_eq!(fake.state, LocationState::Present);
    assert!(
        events(lib.hashing(), fake.id).is_empty(),
        "refused before the journal"
    );
}

#[tokio::test]
async fn a_purge_is_refused_when_the_keeper_changed_after_the_proof() {
    let lib = Library::deep_scanned().await;
    // Same bytes, new mtime: the stored proof no longer describes the file.
    let img = std::fs::read(&lib.keeper).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&lib.keeper, &img).unwrap();

    let html = lib.purge(&[&lib.copy]).await;
    assert!(html.contains("changed on disk"), "{html}");
    assert!(lib.copy.exists(), "the duplicate stays");
    assert!(!lib.purgatory.exists());
}

#[tokio::test]
async fn a_purge_is_refused_when_the_duplicate_changed_after_the_proof() {
    let lib = Library::deep_scanned().await;
    let img = std::fs::read(&lib.copy).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&lib.copy, &img).unwrap();

    let html = lib.purge(&[&lib.copy]).await;
    assert!(html.contains("changed on disk"), "{html}");
    assert!(lib.copy.exists());
}

#[tokio::test]
async fn a_purge_is_refused_when_the_keeper_is_gone() {
    let lib = Library::deep_scanned().await;
    std::fs::remove_file(&lib.keeper).unwrap();

    let html = lib.purge(&[&lib.copy]).await;
    assert!(html.contains("keeper is gone"), "{html}");
    assert!(lib.copy.exists(), "the only remaining copy is never purged");
}

#[tokio::test]
async fn a_purge_without_a_deep_scan_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let img = sample("jpg-exif-mod/image1.JPG");
    let (keeper, copy) = (dir.path().join("a/k.jpg"), dir.path().join("b/c.jpg"));
    write(&keeper, &img);
    write(&copy, &img);
    let state = AppState::default();
    let body = format!(
        "pairs={}&b_root={}&purgatory={}",
        enc(&format!("{}\t{}", keeper.display(), copy.display())),
        enc(&dir.path().join("b").display().to_string()),
        enc(&dir.path().join("p").display().to_string())
    );
    let (_, html) = post(&state, "/compare/purgatory-duplicates", body).await;
    assert!(html.contains("not proven"), "{html}");
    assert!(copy.exists());
}

// ---- other moves are journaled -----------------------------------------

#[tokio::test]
async fn similar_candidates_go_to_purgatory_as_transfers() {
    let dir = tempfile::tempdir().unwrap();
    let b = dir.path().join("b");
    let small = b.join("2020/small.jpg");
    write(&small, &sample("jpg-exif-mod/image1.JPG"));
    let state = AppState::default();
    let before = row(&state.hashing, &small);

    let body = format!(
        "files={}&b_root={}&purgatory={}",
        enc(&small.display().to_string()),
        enc(&b.display().to_string()),
        enc(&dir.path().join("purgatory").display().to_string())
    );
    let (_, html) = post(&state, "/compare/purgatory", body).await;
    assert!(html.contains("Moved to Purgatory"), "{html}");

    let history = events(&state.hashing, before.id);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind, EventKind::Move(MoveOp::Transfer));
    assert_eq!(history[0].status, EventStatus::Done);
    assert_eq!(history[0].reason, "similar candidate (not identical)");
    assert_eq!(history[0].keeper, None);
    let moved = state
        .hashing
        .store()
        .location_by_id(before.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        moved.state,
        LocationState::Present,
        "not a proven duplicate: never in the purgatory state"
    );
}

#[tokio::test]
async fn rehome_and_table_transfers_journal_events_and_keep_location_ids() {
    let dir = tempfile::tempdir().unwrap();
    let lib = dir.path().join("library");
    let misfiled = lib.join("2010/05-30/wrong.jpg");
    write(&misfiled, &sample("jpg-exif-mod/image1.JPG"));
    let state = AppState::default();
    let id = row(&state.hashing, &misfiled).id;

    // Re-home it to its EXIF date (2022-08-17).
    let body = format!(
        "root={}&format={}&mismatches={}",
        enc(&lib.display().to_string()),
        enc("YYYY/MM-DD"),
        enc(&format!("{}\t2022-08-17", misfiled.display()))
    );
    let (status, html) = post(&state, "/verify/rehome", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let rehomed = lib.join("2022/08-17/wrong.jpg");
    assert!(rehomed.exists(), "{html}");
    assert_eq!(
        row(&state.hashing, &rehomed).id,
        id,
        "same location, new path"
    );

    // Then move it with a table transfer, and copy it back.
    let export = dir.path().join("export");
    let body = format!(
        "files={}&destination={}&op=move",
        enc(&rehomed.display().to_string()),
        enc(&export.display().to_string())
    );
    post(&state, "/compare/transfer", body).await;
    let exported = export.join("wrong.jpg");
    assert_eq!(row(&state.hashing, &exported).id, id);
    let body = format!(
        "files={}&destination={}&op=copy",
        enc(&exported.display().to_string()),
        enc(&lib.display().to_string())
    );
    post(&state, "/compare/transfer", body).await;
    let copy = row(&state.hashing, &lib.join("wrong.jpg"));
    assert_ne!(copy.id, id, "a copy is a new location");
    assert_eq!(row(&state.hashing, &exported).id, id, "the source stays");

    let kinds: Vec<(EventKind, EventStatus)> = events(&state.hashing, id)
        .iter()
        .map(|e| (e.kind, e.status))
        .collect();
    assert_eq!(
        kinds,
        vec![
            (EventKind::Move(MoveOp::Rehome), EventStatus::Done),
            (EventKind::Move(MoveOp::Transfer), EventStatus::Done),
            (EventKind::Move(MoveOp::Copy), EventStatus::Done),
        ]
    );
}

#[tokio::test]
async fn organize_journals_its_moves() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("src/photo.jpg");
    write(&source, &sample("jpg-exif-mod/image1.JPG"));
    let dest = dir.path().join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let state = AppState::default();
    let id = row(&state.hashing, &source).id;

    let body = format!(
        "files={}&destination={}&format={}&op=move",
        enc(&source.display().to_string()),
        enc(&dest.display().to_string()),
        enc("YYYY/MM-DD")
    );
    let (status, html) = post(&state, "/organize/run", body).await;
    assert_eq!(status, StatusCode::OK, "{html}");
    let landed = dest.join("2022/08-17/photo.jpg");
    assert!(landed.exists(), "{html}");
    assert_eq!(row(&state.hashing, &landed).id, id);
    let history = events(&state.hashing, id);
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind, EventKind::Move(MoveOp::Transfer));
    assert_eq!(history[0].status, EventStatus::Done);
}

#[test]
fn a_keeper_survives_its_own_later_move() {
    // Purge a duplicate, then organize the keeper elsewhere: the purgatory
    // row still points at the keeper's (unchanged) location id.
    let dir = tempfile::tempdir().unwrap();
    let img = sample("jpg-exif-mod/image1.JPG");
    let (keeper, dup) = (dir.path().join("lib/k.jpg"), dir.path().join("in/d.jpg"));
    write(&keeper, &img);
    write(&dup, &img);
    let hashing = HashService::in_memory().unwrap();
    hashing.full(&keeper).unwrap();
    hashing.full(&dup).unwrap();
    let keeper_id = row(&hashing, &keeper).id;
    let parked = dir.path().join("purgatory/d.jpg");
    let dup_id = hashing
        .move_file(&dup, &parked, MoveOp::Purge, Some(&keeper), "test", None)
        .unwrap()
        .location;

    let moved_keeper = dir.path().join("lib/2022/k.jpg");
    hashing
        .move_file(&keeper, &moved_keeper, MoveOp::Transfer, None, "test", None)
        .unwrap();

    let parked_row = hashing.store().location_by_id(dup_id).unwrap().unwrap();
    assert_eq!(parked_row.keeper, Some(keeper_id));
    assert_eq!(row(&hashing, &moved_keeper).id, keeper_id);
    // And it can still be deleted safely: the keeper moved, but by rename.
    let deleted = hashing.delete_from_purgatory(dup_id).unwrap();
    assert!(deleted.ends_with("purgatory/d.jpg"), "{deleted:?}");
    assert!(!parked.exists());
    assert!(moved_keeper.exists());
}

// ---- safe delete from purgatory -----------------------------------------

/// A keeper and a duplicate purged into purgatory, proven by the service.
struct Purged {
    _dir: tempfile::TempDir,
    hashing: HashService,
    keeper: PathBuf,
    parked: PathBuf,
    id: i64,
}

fn purged() -> Purged {
    let dir = tempfile::tempdir().unwrap();
    let img = sample("jpg-exif-mod/image1.JPG");
    let keeper = dir.path().join("lib/keeper.jpg");
    let dup = dir.path().join("in/dup.jpg");
    write(&keeper, &img);
    write(&dup, &img);
    let hashing = HashService::in_memory().unwrap();
    hashing.full(&keeper).unwrap();
    hashing.full(&dup).unwrap();
    let parked = dir.path().join("purgatory/dup.jpg");
    let id = hashing
        .move_file(&dup, &parked, MoveOp::Purge, Some(&keeper), "test", None)
        .unwrap()
        .location;
    Purged {
        _dir: dir,
        hashing,
        keeper,
        parked,
        id,
    }
}

fn refusal(result: Result<PathBuf, MoveError>) -> String {
    match result {
        Err(MoveError::Refused(why)) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_proven_purgatory_file_is_deleted_and_journaled() {
    let p = purged();
    let deleted = p.hashing.delete_from_purgatory(p.id).unwrap();
    assert!(deleted.ends_with("purgatory/dup.jpg"), "{deleted:?}");
    assert!(!p.parked.exists());
    assert!(p.keeper.exists());
    let row = p.hashing.store().location_by_id(p.id).unwrap().unwrap();
    assert_eq!(row.state, LocationState::Deleted);
    let last = events(&p.hashing, p.id).pop().unwrap();
    assert_eq!(
        (last.kind, last.status),
        (EventKind::Delete, EventStatus::Done)
    );
}

#[test]
fn delete_is_refused_when_the_keeper_changed() {
    let p = purged();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&p.keeper, b"rewritten").unwrap();
    let why = refusal(p.hashing.delete_from_purgatory(p.id));
    assert!(why.contains("keeper"), "{why}");
    assert!(p.parked.exists());
}

#[test]
fn delete_is_refused_when_the_keeper_is_gone() {
    let p = purged();
    std::fs::remove_file(&p.keeper).unwrap();
    let why = refusal(p.hashing.delete_from_purgatory(p.id));
    assert!(why.contains("keeper"), "{why}");
    assert!(p.parked.exists());
}

#[test]
fn delete_is_refused_for_a_file_not_in_purgatory() {
    let p = purged();
    let keeper_id = row(&p.hashing, &p.keeper).id;
    let why = refusal(p.hashing.delete_from_purgatory(keeper_id));
    assert!(why.contains("not in purgatory"), "{why}");
    assert!(p.keeper.exists());
}

#[test]
fn delete_never_removes_the_last_copy() {
    let p = purged();
    // The database learns the keeper is gone (a later scan): the
    // purgatory file is now the last copy of its picture.
    let keeper_id = row(&p.hashing, &p.keeper).id;
    p.hashing.store().mark_gone(keeper_id).unwrap();
    let why = refusal(p.hashing.delete_from_purgatory(p.id));
    assert!(why.contains("last present copy"), "{why}");
    assert!(p.parked.exists());
}

#[test]
fn delete_is_refused_when_the_purgatory_file_changed() {
    let p = purged();
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(&p.parked, b"edited in purgatory").unwrap();
    let why = refusal(p.hashing.delete_from_purgatory(p.id));
    assert!(why.contains("changed on disk"), "{why}");
    assert!(p.parked.exists());
}

// ---- startup reconciliation ----------------------------------------------

/// A file and a pending (journaled, never completed) move of it to `dst`.
struct Interrupted {
    _dir: tempfile::TempDir,
    hashing: HashService,
    src: PathBuf,
    dst: PathBuf,
    event: i64,
    location: i64,
}

fn interrupted(op: MoveOp) -> Interrupted {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in/photo.jpg");
    let dst = dir.path().join("out/photo.jpg");
    write(&src, &sample("jpg-exif-mod/image1.JPG"));
    std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
    let hashing = HashService::in_memory().unwrap();
    let full = hashing.full(&src).unwrap();
    let event = hashing
        .store()
        .begin_move(&MoveIntent {
            run: None,
            op,
            location: full.location,
            from: full.located.file.clone(),
            to: hashing.identity().name(&dst).unwrap(),
            keeper: None,
            reason: "test".into(),
        })
        .unwrap();
    Interrupted {
        _dir: dir,
        hashing,
        src,
        dst,
        event,
        location: full.location,
    }
}

impl Interrupted {
    fn status(&self) -> EventStatus {
        events(&self.hashing, self.location)
            .into_iter()
            .find(|e| e.id == self.event)
            .unwrap()
            .status
    }
}

#[test]
fn an_interrupted_rename_that_landed_is_completed() {
    let t = interrupted(MoveOp::Transfer);
    std::fs::rename(&t.src, &t.dst).unwrap();

    let report = t.hashing.reconcile_pending().unwrap();
    assert_eq!(report.completed, vec![t.event]);
    assert_eq!(t.status(), EventStatus::Done);
    assert_eq!(row(&t.hashing, &t.dst).id, t.location);
}

#[test]
fn an_interrupted_rename_that_never_happened_is_failed() {
    let t = interrupted(MoveOp::Transfer);
    let report = t.hashing.reconcile_pending().unwrap();
    assert_eq!(report.failed, vec![t.event]);
    assert_eq!(t.status(), EventStatus::Failed);
    assert!(t.src.exists());
    assert_eq!(row(&t.hashing, &t.src).id, t.location);
}

#[test]
fn an_interrupted_cross_volume_copy_that_finished_removes_the_source() {
    // The copy was written and verified, then the run died before the
    // source was removed.
    let t = interrupted(MoveOp::Transfer);
    std::fs::copy(&t.src, &t.dst).unwrap();

    let report = t.hashing.reconcile_pending().unwrap();
    assert_eq!(report.completed, vec![t.event]);
    assert!(!t.src.exists());
    assert!(t.dst.exists());
    assert_eq!(row(&t.hashing, &t.dst).id, t.location);
}

#[test]
fn an_interrupted_cross_volume_copy_that_was_partial_is_rolled_back() {
    let t = interrupted(MoveOp::Transfer);
    let bytes = std::fs::read(&t.src).unwrap();
    std::fs::write(&t.dst, &bytes[..bytes.len() / 2]).unwrap();

    let report = t.hashing.reconcile_pending().unwrap();
    assert_eq!(report.failed, vec![t.event]);
    assert!(t.src.exists(), "the source is never touched");
    assert!(!t.dst.exists(), "the partial copy is removed");
    assert_eq!(t.status(), EventStatus::Failed);
}

#[test]
fn both_files_present_and_different_are_both_kept() {
    let t = interrupted(MoveOp::Transfer);
    std::fs::write(&t.dst, b"someone else's file").unwrap();

    let report = t.hashing.reconcile_pending().unwrap();
    assert_eq!(report.unresolved.len(), 1, "{report:?}");
    assert_eq!(report.unresolved[0].0, t.event);
    assert!(t.src.exists());
    assert_eq!(std::fs::read(&t.dst).unwrap(), b"someone else's file");
    assert_eq!(t.status(), EventStatus::Pending, "left for the user");
}

#[test]
fn an_interrupted_copy_never_removes_its_source() {
    let t = interrupted(MoveOp::Copy);
    std::fs::copy(&t.src, &t.dst).unwrap();

    let report = t.hashing.reconcile_pending().unwrap();
    assert_eq!(report.completed, vec![t.event]);
    assert!(t.src.exists(), "a copy keeps its source");
    assert!(t.dst.exists());
    assert_eq!(row(&t.hashing, &t.src).id, t.location);
    assert_ne!(row(&t.hashing, &t.dst).id, t.location);
}

#[test]
fn an_interrupted_delete_is_settled_from_the_disk() {
    let p = purged();
    let event = p.hashing.store().begin_delete(p.id, "test").unwrap();
    std::fs::remove_file(&p.parked).unwrap();

    let report = p.hashing.reconcile_pending().unwrap();
    assert_eq!(report.completed, vec![event]);
    let row = p.hashing.store().location_by_id(p.id).unwrap().unwrap();
    assert_eq!(row.state, LocationState::Deleted);
}

// ---- startup -------------------------------------------------------------

#[test]
fn startup_imports_the_old_snapshot_once_and_settles_pending_moves() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("cache/hashes.sqlite");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-cache-v6.bin");
    let snapshot = dir.path().join("cache/scan-cache.bin");
    std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    std::fs::copy(&fixture, &snapshot).unwrap();

    let (state, report) = AppState::open(&db, Some(&snapshot), None);
    assert!(report.error.is_none(), "{report:?}");
    let legacy = report.legacy.unwrap();
    assert_eq!(legacy.stats.imported, 3, "{legacy:?}");
    assert_eq!(legacy.imported_keys.len(), 1);
    assert_eq!(state.cache_path(), Some(db.clone()));
    assert_eq!(state.hashing.store().counts().unwrap().locations, 3);

    // Leave a move pending, as a crash would.
    let src = dir.path().join("photo.jpg");
    write(&src, &sample("jpg-exif-mod/image1.JPG"));
    let (located, location) = state.hashing.observe(&src).unwrap();
    let dst = dir.path().join("moved.jpg");
    state
        .hashing
        .store()
        .begin_move(&MoveIntent {
            run: None,
            op: MoveOp::Transfer,
            location: location.id,
            from: located.file,
            to: state.hashing.identity().name(&dst).unwrap(),
            keeper: None,
            reason: "test".into(),
        })
        .unwrap();
    std::fs::rename(&src, &dst).unwrap();
    drop(state);

    // Second start: nothing imported again, the move is completed.
    let (state, report) = AppState::open(&db, Some(&snapshot), None);
    let legacy = report.legacy.unwrap();
    assert_eq!(legacy.stats.imported, 0);
    assert_eq!(legacy.already_done, 1);
    assert_eq!(report.reconciled.unwrap().completed.len(), 1);
    assert_eq!(state.hashing.observe(&dst).unwrap().1.id, location.id);
    assert_eq!(
        std::fs::read(&snapshot).unwrap(),
        std::fs::read(&fixture).unwrap(),
        "the old snapshot is never modified"
    );
}

#[test]
fn a_settings_path_naming_the_old_snapshot_gets_a_database_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("my-cache.bin");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-cache-v6.bin"),
        &old,
    )
    .unwrap();

    let (state, report) = AppState::open(&old, None, None);
    assert!(report.error.is_none(), "{report:?}");
    assert_eq!(report.legacy.unwrap().stats.imported, 3);
    assert_eq!(state.cache_path(), Some(dir.path().join("hashes.sqlite")));
    assert!(old.exists());
}

#[test]
fn an_unopenable_database_is_left_alone_and_the_app_runs_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hashes.sqlite");
    // A SQLite header followed by garbage.
    let mut junk = b"SQLite format 3\0".to_vec();
    junk.extend(std::iter::repeat_n(0xAB, 4096));
    std::fs::write(&db, &junk).unwrap();

    let (state, report) = AppState::open(&db, None, None);
    assert!(report.error.is_some());
    assert_eq!(state.cache_path(), None);
    assert_eq!(std::fs::read(&db).unwrap(), junk, "never overwritten");
    // Still works.
    let photo = dir.path().join("p.jpg");
    write(&photo, &sample("jpg-exif-mod/image1.JPG"));
    assert!(state.hashing.shallow(&photo).is_ok());
}
