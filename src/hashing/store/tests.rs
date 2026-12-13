use std::sync::Arc;

use super::*;

const VOL: &str = "vol:test";

fn vol() -> VolumeId {
    VolumeId::new(VOL)
}

fn fref(path: &str) -> FileRef {
    FileRef {
        volume: vol(),
        rel_path: path.to_owned(),
    }
}

fn stat(size: u64, mtime: i64) -> FileStat {
    FileStat {
        size,
        mtime_ns: Some(mtime),
        file_id: Some(u64::MAX - 7), // exercises the u64 <-> i64 round trip
        dev: u64::MAX - 1,
    }
}

/// A stand-in 64-bit (legacy seahash) value for `seed`, always above
/// `i64::MAX` to exercise the lossless u64 <-> i64 storage.
fn h64(seed: &[u8]) -> u64 {
    let d = Digest::of(seed);
    u64::from_le_bytes(d.0[..8].try_into().unwrap()) | (1 << 63)
}

fn shallow(seed: &[u8]) -> ShallowRecord {
    ShallowRecord {
        hash: h64(&[seed, b"-head"].concat()),
        decoded: true,
    }
}

fn full(bytes: &[u8]) -> FullRecord {
    let pixels = [bytes, b"-pixels"].concat();
    FullRecord {
        size: bytes.len() as u64,
        bytes: Digest::of(bytes),
        bytes_sea: h64(bytes),
        image_data: Some(Digest::of(&pixels)),
        image_sea: Some(h64(&pixels)),
        shallow: shallow(bytes),
    }
}

fn decoded(hash: u64) -> DecodedRecord {
    DecodedRecord {
        phash: Phash {
            hash,
            width: 4032,
            height: 3024,
        },
        chroma: Some(17),
        dhash: Some(0x8000_0000_0000_0001),
    }
}

fn legacy(path: &str, bytes: &[u8]) -> LegacyEntry {
    let rec = full(bytes);
    LegacyEntry {
        file: fref(path),
        stat: stat(bytes.len() as u64, 100),
        shallow: Some(rec.shallow),
        bytes_sea: Some(rec.bytes_sea),
        image_sea: rec.image_sea,
        capture_date: Some(Some("2018:05:06 07:08:09".into())),
        decoded: Some(decoded(u64::MAX - 3)),
    }
}

fn store() -> Store {
    Store::open_in_memory().unwrap()
}

fn refused_msg<T: std::fmt::Debug>(r: Result<T>) -> String {
    match r {
        Err(StoreError::Refused(why)) => why,
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// An observed, fully hashed location holding `bytes`.
fn hashed(s: &Store, path: &str, bytes: &[u8]) -> LocationRow {
    let loc = s
        .observe(&fref(path), &stat(bytes.len() as u64, 100))
        .unwrap();
    s.set_full(loc.id, &full(bytes)).unwrap();
    s.location_by_id(loc.id).unwrap().unwrap()
}

fn intent(op: MoveOp, loc: &LocationRow, to: &str, keeper: Option<LocationId>) -> MoveIntent {
    MoveIntent {
        run: Some("run-1".into()),
        op,
        location: loc.id,
        from: loc.file.clone(),
        to: fref(to),
        keeper,
        reason: format!("{op:?} for test"),
    }
}

/// A keeper and a purgatory duplicate of it; returns (keeper, dup) ids.
fn purged_pair(s: &Store) -> (LocationId, LocationId) {
    let keeper = hashed(s, "lib/a.jpg", b"same");
    let dup = hashed(s, "in/a.jpg", b"same");
    let ev = s
        .begin_move(&intent(
            MoveOp::Purge,
            &dup,
            "purgatory/a.jpg",
            Some(keeper.id),
        ))
        .unwrap();
    s.complete_move(ev, &stat(4, 100)).unwrap();
    (keeper.id, dup.id)
}

fn delete_refusal(s: &Store, id: LocationId) -> String {
    match s.delete_check(id).unwrap() {
        DeleteCheck::Refused(why) => why,
        DeleteCheck::Allowed { .. } => panic!("expected refusal"),
    }
}

// ---- open / schema ---------------------------------------------------------

#[test]
fn file_database_persists_across_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    let (loc_id, content_id) = {
        let s = Store::open(&path).unwrap();
        let loc = hashed(&s, "a/b.jpg", b"bytes");
        s.set_root(&fref("a"), RootRole::Authority).unwrap();
        (loc.id, loc.content.unwrap())
    };
    let s = Store::open(&path).unwrap();
    let loc = s.location(&fref("a/b.jpg")).unwrap().unwrap();
    assert_eq!(loc.id, loc_id);
    assert_eq!(loc.content, Some(content_id));
    assert_eq!(
        s.content(content_id).unwrap().unwrap().bytes,
        Some(Digest::of(b"bytes"))
    );
    assert_eq!(s.roots().unwrap(), vec![(fref("a"), RootRole::Authority)]);

    let conn = s.lock();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, schema::VERSION);
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let fk: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
        .unwrap();
    assert_eq!(fk, 1);
}

#[test]
fn newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("store.sqlite");
    drop(Store::open(&path).unwrap());
    {
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "user_version", schema::VERSION + 1)
            .unwrap();
    }
    assert!(refused_msg(Store::open(&path).map(|_| ())).contains("newer"));
}

#[test]
fn store_is_send_and_sync_and_works_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Store>();

    let s = Arc::new(store());
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let s = Arc::clone(&s);
            std::thread::spawn(move || {
                for i in 0..25 {
                    let bytes = format!("t{t}-{i}");
                    let loc = s
                        .observe(&fref(&format!("t{t}/f{i}")), &stat(1, 1))
                        .unwrap();
                    s.set_full(loc.id, &full(bytes.as_bytes())).unwrap();
                    // A shared content from every thread.
                    let shared = s
                        .observe(&fref(&format!("t{t}/shared{i}")), &stat(1, 1))
                        .unwrap();
                    s.set_full(shared.id, &full(b"shared")).unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let cov = s.coverage(&vol(), "").unwrap();
    assert_eq!(cov.files, 400);
    assert_eq!(cov.full, 400);
    let shared = s.location(&fref("t0/shared0")).unwrap().unwrap();
    let holders = s
        .locations_of(shared.content.unwrap(), &[LocationState::Present])
        .unwrap();
    assert_eq!(holders.len(), 200);
}

// ---- observe -----------------------------------------------------------------

#[test]
fn observe_inserts_then_updates_in_place() {
    let s = store();
    let a = s.observe(&fref("x/a.jpg"), &stat(10, 1)).unwrap();
    assert_eq!(a.file, fref("x/a.jpg"));
    assert_eq!(a.stat, stat(10, 1));
    assert_eq!(a.state, LocationState::Present);
    assert_eq!(
        (
            a.shallow,
            &a.unreadable,
            &a.capture_date,
            a.content,
            a.keeper
        ),
        (None, &None, &None, None, None)
    );
    assert_eq!(s.location(&fref("x/a.jpg")).unwrap(), Some(a.clone()));
    assert_eq!(s.location_by_id(a.id).unwrap(), Some(a.clone()));

    let mut new_stat = stat(10, 1);
    new_stat.file_id = Some(42);
    new_stat.dev = 3;
    let again = s.observe(&fref("x/a.jpg"), &new_stat).unwrap();
    assert_eq!(again.id, a.id);
    assert_eq!(again.stat, new_stat);

    assert!(s.location(&fref("x/missing")).unwrap().is_none());
    assert!(s.location_by_id(9999).unwrap().is_none());
    let b = s.observe(&fref("x/b.jpg"), &stat(10, 1)).unwrap();
    assert_ne!(a.id, b.id);
}

#[test]
fn observe_unchanged_keeps_derived_data() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"data");
    s.set_capture_date(loc.id, Some("2020-01-01")).unwrap();
    s.set_unreadable(loc.id, "flaky").unwrap();
    let mut same_stamp = stat(4, 100);
    same_stamp.file_id = Some(1); // file id changes don't invalidate
    let after = s.observe(&fref("a.jpg"), &same_stamp).unwrap();
    assert_eq!(after.shallow, Some(shallow(b"data")));
    assert_eq!(after.content, loc.content);
    assert_eq!(after.capture_date, Some(Some("2020-01-01".into())));
    assert_eq!(after.unreadable.as_deref(), Some("flaky"));
}

#[test]
fn observe_changed_stamp_clears_derived_data() {
    for changed in [stat(5, 100), stat(4, 101)] {
        let s = store();
        let loc = hashed(&s, "a.jpg", b"data");
        s.set_capture_date(loc.id, None).unwrap();
        s.set_unreadable(loc.id, "flaky").unwrap();
        s.set_decoded(loc.id, &decoded(9)).unwrap();
        let after = s.observe(&fref("a.jpg"), &changed).unwrap();
        assert_eq!(after.id, loc.id);
        assert_eq!(after.stat, changed);
        assert_eq!(after.shallow, None);
        assert_eq!(after.unreadable, None);
        assert_eq!(after.capture_date, None);
        assert_eq!(after.decoded, None);
        assert_eq!(after.content, None);
        // The content row itself is untouched.
        assert!(s.content(loc.content.unwrap()).unwrap().is_some());
    }
    // A missing mtime counts as a different stamp too.
    let s = store();
    let loc = hashed(&s, "a.jpg", b"data");
    let mut no_mtime = stat(4, 100);
    no_mtime.mtime_ns = None;
    assert_eq!(s.observe(&loc.file, &no_mtime).unwrap().content, None);
}

#[test]
fn gone_becomes_present_and_purgatory_keeps_state() {
    let s = store();
    let loc = s.observe(&fref("a.jpg"), &stat(1, 1)).unwrap();
    s.mark_gone(loc.id).unwrap();
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().state,
        LocationState::Gone
    );
    // Gone rows are still live: found by path.
    assert!(s.location(&fref("a.jpg")).unwrap().is_some());
    let back = s.observe(&fref("a.jpg"), &stat(1, 1)).unwrap();
    assert_eq!((back.id, back.state), (loc.id, LocationState::Present));

    let (keeper, dup) = purged_pair(&s);
    let row = s.observe(&fref("purgatory/a.jpg"), &stat(4, 100)).unwrap();
    assert_eq!(row.id, dup);
    assert_eq!(row.state, LocationState::Purgatory);
    assert_eq!(row.keeper, Some(keeper));
}

#[test]
fn mark_gone_errors() {
    let s = store();
    assert!(matches!(s.mark_gone(77), Err(StoreError::NotFound(_))));
    let (_, dup) = purged_pair(&s);
    let ev = s.begin_delete(dup, "dup").unwrap();
    s.complete_delete(ev).unwrap();
    assert!(refused_msg(s.mark_gone(dup)).contains("deleted"));
}

// ---- derived data ------------------------------------------------------------

#[test]
fn shallow_and_unreadable_round_trip() {
    let s = store();
    let loc = s.observe(&fref("a.raw"), &stat(1, 1)).unwrap();
    s.set_unreadable(loc.id, "permission denied").unwrap();
    let row = s.location_by_id(loc.id).unwrap().unwrap();
    assert_eq!(row.unreadable.as_deref(), Some("permission denied"));

    let rec = ShallowRecord {
        hash: u64::MAX,
        decoded: false,
    };
    s.set_shallow(loc.id, &rec).unwrap();
    let row = s.location_by_id(loc.id).unwrap().unwrap();
    assert_eq!(row.shallow, Some(rec));
    assert_eq!(row.unreadable, None, "a successful read clears unreadable");

    assert!(matches!(
        s.set_shallow(99, &rec),
        Err(StoreError::NotFound(_))
    ));
    assert!(matches!(
        s.set_unreadable(99, "x"),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn full_round_trip_and_content_sharing() {
    let s = store();
    let a = s.observe(&fref("a.jpg"), &stat(4, 1)).unwrap();
    let b = s.observe(&fref("b.jpg"), &stat(4, 2)).unwrap();
    let c = s.observe(&fref("c.jpg"), &stat(4, 3)).unwrap();
    s.set_unreadable(a.id, "earlier failure").unwrap();
    let rec = full(b"same");
    let ca = s.set_full(a.id, &rec).unwrap();
    let cb = s.set_full(b.id, &rec).unwrap();
    let cc = s.set_full(c.id, &full(b"other")).unwrap();
    assert_eq!(ca, cb);
    assert_ne!(ca, cc);

    let content = s.content(ca).unwrap().unwrap();
    assert_eq!(content.id, ca);
    assert_eq!(content.size, 4);
    assert_eq!(content.bytes, Some(rec.bytes));
    assert_eq!(content.bytes_sea, rec.bytes_sea);
    assert!(content.bytes_sea > i64::MAX as u64);
    assert_eq!(content.image_data, rec.image_data);
    assert_eq!(content.image_sea, rec.image_sea);

    let row = s.location_by_id(a.id).unwrap().unwrap();
    assert_eq!(row.content, Some(ca));
    assert_eq!(row.shallow, Some(rec.shallow));
    assert_eq!(row.unreadable, None);

    let holders: Vec<_> = s
        .locations_of(ca, &[LocationState::Present])
        .unwrap()
        .iter()
        .map(|l| l.id)
        .collect();
    assert_eq!(holders, vec![a.id, b.id]);
    assert!(s.content(12345).unwrap().is_none());
    assert!(matches!(s.set_full(99, &rec), Err(StoreError::NotFound(_))));

    // Content without image data.
    let d = s.observe(&fref("d.txt"), &stat(3, 1)).unwrap();
    let mut plain = full(b"txt");
    plain.image_data = None;
    plain.image_sea = None;
    let cd = s.set_full(d.id, &plain).unwrap();
    let row = s.content(cd).unwrap().unwrap();
    assert_eq!((row.image_data, row.image_sea), (None, None));
}

#[test]
fn set_full_refuses_disagreeing_content() {
    let s = store();
    let a = s.observe(&fref("a.jpg"), &stat(4, 1)).unwrap();
    let b = s.observe(&fref("b.jpg"), &stat(4, 1)).unwrap();
    let rec = full(b"same");
    let id = s.set_full(a.id, &rec).unwrap();

    let mut wrong_size = rec;
    wrong_size.size = 5;
    assert!(refused_msg(s.set_full(b.id, &wrong_size)).contains("inconsistent"));
    let mut wrong_image = rec;
    wrong_image.image_data = Some(Digest::of(b"different pixels"));
    refused_msg(s.set_full(b.id, &wrong_image));
    let mut no_image = rec;
    no_image.image_data = None;
    refused_msg(s.set_full(b.id, &no_image));
    let mut wrong_sea = rec;
    wrong_sea.bytes_sea ^= 1;
    refused_msg(s.set_full(b.id, &wrong_sea));
    let mut wrong_image_sea = rec;
    wrong_image_sea.image_sea = Some(1);
    refused_msg(s.set_full(b.id, &wrong_image_sea));

    // Nothing was overwritten or linked.
    assert_eq!(s.content(id).unwrap().unwrap().size, 4);
    assert_eq!(s.content(id).unwrap().unwrap().image_data, rec.image_data);
    assert_eq!(s.location_by_id(b.id).unwrap().unwrap().content, None);
}

#[test]
fn capture_date_tri_state() {
    let s = store();
    let loc = s.observe(&fref("a.jpg"), &stat(1, 1)).unwrap();
    assert_eq!(loc.capture_date, None);
    s.set_capture_date(loc.id, None).unwrap();
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().capture_date,
        Some(None)
    );
    s.set_capture_date(loc.id, Some("2019:07:04 10:00:00"))
        .unwrap();
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().capture_date,
        Some(Some("2019:07:04 10:00:00".into()))
    );
    s.set_capture_date(loc.id, None).unwrap();
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().capture_date,
        Some(None)
    );
    assert!(matches!(
        s.set_capture_date(99, None),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn decoded_json_round_trip() {
    let s = store();
    let loc = s.observe(&fref("a.jpg"), &stat(1, 1)).unwrap();
    let rec = decoded(u64::MAX);
    s.set_decoded(loc.id, &rec).unwrap();
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().decoded,
        Some(rec)
    );

    let rec2 = DecodedRecord {
        chroma: None,
        dhash: None,
        ..rec
    };
    s.set_decoded(loc.id, &rec2).unwrap();
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().decoded,
        Some(rec2)
    );
    assert!(matches!(
        s.set_decoded(999, &rec),
        Err(StoreError::NotFound(_))
    ));
    // A changed stamp clears it; an unchanged one keeps it.
    s.observe(&fref("a.jpg"), &stat(1, 1)).unwrap();
    assert!(s.location_by_id(loc.id).unwrap().unwrap().decoded.is_some());
    s.observe(&fref("a.jpg"), &stat(1, 2)).unwrap();
    assert_eq!(s.location_by_id(loc.id).unwrap().unwrap().decoded, None);
}

#[test]
fn set_full_fills_blake3_into_legacy_row() {
    let s = store();
    let stats = s.import_legacy([legacy("old/a.jpg", b"pic")]).unwrap();
    assert_eq!(stats.contents_linked, 1);
    let old = s.location(&fref("old/a.jpg")).unwrap().unwrap();
    let cid = old.content.unwrap();
    let before = s.content(cid).unwrap().unwrap();
    assert_eq!(before.bytes, None);
    assert_eq!(before.image_data, None);

    // A full read of another copy finds the legacy row and completes it.
    let new = s.observe(&fref("new/a.jpg"), &stat(3, 5)).unwrap();
    let rec = full(b"pic");
    assert_eq!(s.set_full(new.id, &rec).unwrap(), cid);
    let after = s.content(cid).unwrap().unwrap();
    assert_eq!(after.bytes, Some(rec.bytes));
    assert_eq!(after.image_data, rec.image_data);
    assert_eq!(after.image_sea, rec.image_sea);
    assert_eq!(after.bytes_sea, rec.bytes_sea);
    // Later reads match by BLAKE3.
    let third = s.observe(&fref("third/a.jpg"), &stat(3, 5)).unwrap();
    assert_eq!(s.set_full(third.id, &rec).unwrap(), cid);
    let all = s.locations_of(cid, &[LocationState::Present]).unwrap();
    assert_eq!(all.len(), 3);

    // A legacy row without image_sea gets it filled.
    let mut entry = legacy("old/b.jpg", b"pic2");
    entry.image_sea = None;
    s.import_legacy([entry]).unwrap();
    let b = s.location(&fref("old/b.jpg")).unwrap().unwrap();
    s.set_full(b.id, &full(b"pic2")).unwrap();
    let row = s.content(b.content.unwrap()).unwrap().unwrap();
    assert_eq!(row.image_sea, full(b"pic2").image_sea);
    assert_eq!(row.bytes, Some(Digest::of(b"pic2")));
}

#[test]
fn set_full_never_merges_different_blake3() {
    let s = store();
    let a = s.observe(&fref("a"), &stat(3, 1)).unwrap();
    let b = s.observe(&fref("b"), &stat(3, 1)).unwrap();
    let ra = full(b"aaa");
    // A seahash collision: same size and seahash, different BLAKE3.
    let mut rb = full(b"bbb");
    rb.bytes_sea = ra.bytes_sea;
    rb.image_sea = ra.image_sea;
    let ca = s.set_full(a.id, &ra).unwrap();
    let cb = s.set_full(b.id, &rb).unwrap();
    assert_ne!(ca, cb);
    assert_eq!(s.content(ca).unwrap().unwrap().bytes, Some(ra.bytes));
    assert_eq!(s.content(cb).unwrap().unwrap().bytes, Some(rb.bytes));
    // With two rows sharing the seahash, a legacy entry is ambiguous.
    let mut entry = legacy("old", b"aaa");
    entry.bytes_sea = Some(ra.bytes_sea);
    let stats = s.import_legacy([entry]).unwrap();
    assert_eq!(stats.imported, 0);
    assert_eq!(stats.skipped_existing, 1);
}

#[test]
fn set_full_refuses_legacy_image_sea_conflict() {
    let s = store();
    let mut entry = legacy("old/a.jpg", b"pic");
    entry.image_sea = Some(12345);
    s.import_legacy([entry]).unwrap();
    let old = s.location(&fref("old/a.jpg")).unwrap().unwrap();
    let new = s.observe(&fref("new/a.jpg"), &stat(3, 5)).unwrap();
    let m = refused_msg(s.set_full(new.id, &full(b"pic")));
    assert!(m.contains("image seahash"), "{m}");
    // Nothing changed.
    let row = s.content(old.content.unwrap()).unwrap().unwrap();
    assert_eq!((row.bytes, row.image_sea), (None, Some(12345)));
    assert_eq!(s.location_by_id(new.id).unwrap().unwrap().content, None);
}

#[test]
fn locations_of_filters_by_state() {
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    let content = s.location_by_id(keeper).unwrap().unwrap().content.unwrap();
    let ids = |states: &[LocationState]| -> Vec<LocationId> {
        s.locations_of(content, states)
            .unwrap()
            .iter()
            .map(|l| l.id)
            .collect()
    };
    assert_eq!(ids(&[LocationState::Present]), vec![keeper]);
    assert_eq!(ids(&[LocationState::Purgatory]), vec![dup]);
    assert_eq!(
        ids(&[LocationState::Present, LocationState::Purgatory]),
        vec![keeper, dup]
    );
    assert!(ids(&[]).is_empty());
    assert!(ids(&[LocationState::Gone]).is_empty());
}

// ---- roots -------------------------------------------------------------------

#[test]
fn roots_upsert_by_folder() {
    let s = store();
    assert!(s.roots().unwrap().is_empty());
    s.set_root(&fref("Photos"), RootRole::Authority).unwrap();
    s.set_root(&fref("Incoming"), RootRole::Candidate).unwrap();
    s.set_root(
        &FileRef {
            volume: VolumeId::new("share:x"),
            rel_path: String::new(),
        },
        RootRole::Candidate,
    )
    .unwrap();
    s.set_root(&fref("Incoming"), RootRole::Authority).unwrap();
    assert_eq!(
        s.roots().unwrap(),
        vec![
            (
                FileRef {
                    volume: VolumeId::new("share:x"),
                    rel_path: String::new()
                },
                RootRole::Candidate
            ),
            (fref("Incoming"), RootRole::Authority),
            (fref("Photos"), RootRole::Authority),
        ]
    );
}

// ---- prefix queries ------------------------------------------------------------

/// Names that would trip a naive LIKE or prefix match.
const TRICKY: &[&str] = &[
    "a/b",
    "a/b/c.jpg",
    "a/b/d/e.jpg",
    "a/bc/f.jpg",
    "a/b%/g.jpg",
    "a/b_/h.jpg",
    "a/b-/i.jpg",
    "a/b.jpg",
    "a_b/j.jpg",
    "axb/k.jpg",
    "a%b/l.jpg",
    "z.jpg",
];

fn tricky_store() -> Store {
    let s = store();
    for p in TRICKY {
        hashed(&s, p, p.as_bytes());
    }
    // Same paths on another volume never match.
    s.observe(
        &FileRef {
            volume: VolumeId::new("vol:other"),
            rel_path: "a/b/c.jpg".into(),
        },
        &stat(1, 1),
    )
    .unwrap();
    s
}

fn under(s: &Store, prefix: &str) -> Vec<String> {
    s.locations_under(&vol(), prefix)
        .unwrap()
        .into_iter()
        .map(|l| l.file.rel_path)
        .collect()
}

#[test]
fn locations_under_treats_prefix_as_folder() {
    let s = tricky_store();
    assert_eq!(under(&s, "a/b"), vec!["a/b", "a/b/c.jpg", "a/b/d/e.jpg"]);
    assert_eq!(under(&s, "a/b/"), vec!["a/b", "a/b/c.jpg", "a/b/d/e.jpg"]);
    assert_eq!(under(&s, "a/b%"), vec!["a/b%/g.jpg"]);
    assert_eq!(under(&s, "a/b_"), vec!["a/b_/h.jpg"]);
    assert_eq!(under(&s, "a_b"), vec!["a_b/j.jpg"]);
    assert_eq!(under(&s, "a%b"), vec!["a%b/l.jpg"]);
    assert_eq!(under(&s, "a/b/c.jpg"), vec!["a/b/c.jpg"]);
    assert!(under(&s, "a/b/c").is_empty());
    assert!(under(&s, "nothing").is_empty());
    assert_eq!(under(&s, "").len(), TRICKY.len());
    assert_eq!(under(&s, "a").len(), 8);
    assert_eq!(
        s.locations_under(&VolumeId::new("vol:other"), "")
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn coverage_counts_under_folder() {
    let s = tricky_store();
    let c = s.coverage(&vol(), "a/b").unwrap();
    assert_eq!(
        c,
        Coverage {
            files: 3,
            shallow: 3,
            full: 3,
            dated: 0,
            decoded: 0
        }
    );
    let loc = s.location(&fref("a/b/c.jpg")).unwrap().unwrap();
    s.set_capture_date(loc.id, None).unwrap();
    let other = s.location(&fref("a/b/d/e.jpg")).unwrap().unwrap();
    s.set_capture_date(other.id, Some("2001-01-01")).unwrap();
    s.set_decoded(loc.id, &decoded(1)).unwrap();
    // Observed only: counted as a file and nothing else.
    s.observe(&fref("a/b/new.jpg"), &stat(1, 1)).unwrap();
    assert_eq!(
        s.coverage(&vol(), "a/b").unwrap(),
        Coverage {
            files: 4,
            shallow: 3,
            full: 3,
            dated: 2,
            decoded: 1
        }
    );
    assert_eq!(s.coverage(&vol(), "a/b%").unwrap().files, 1);
    assert_eq!(s.coverage(&vol(), "a/b_").unwrap().files, 1);
    assert_eq!(s.coverage(&vol(), "").unwrap().files, TRICKY.len() + 1);
    assert_eq!(s.coverage(&vol(), "q").unwrap(), Coverage::default());
}

#[test]
fn coverage_excludes_deleted_locations() {
    let s = store();
    let (_, dup) = purged_pair(&s);
    assert_eq!(s.coverage(&vol(), "").unwrap().files, 2);
    let ev = s.begin_delete(dup, "dup").unwrap();
    s.complete_delete(ev).unwrap();
    assert_eq!(s.coverage(&vol(), "").unwrap().files, 1);
    assert_eq!(under(&s, ""), vec!["lib/a.jpg"]);
}

#[test]
fn invalidate_under_clears_only_that_folder() {
    let s = tricky_store();
    let loc = s.location(&fref("a/b/c.jpg")).unwrap().unwrap();
    s.set_capture_date(loc.id, Some("2000")).unwrap();
    assert_eq!(s.invalidate_under(&vol(), "a/b").unwrap(), 3);
    let row = s.location_by_id(loc.id).unwrap().unwrap();
    assert_eq!(
        (row.shallow, row.content, row.capture_date, row.unreadable),
        (None, None, None, None)
    );
    // Content rows survive; neighbours keep their results.
    assert!(s.content(loc.content.unwrap()).unwrap().is_some());
    for p in ["a/bc/f.jpg", "a/b%/g.jpg", "a/b_/h.jpg", "a/b.jpg"] {
        assert!(
            s.location(&fref(p)).unwrap().unwrap().content.is_some(),
            "{p}"
        );
    }
    // Nothing left to clear there.
    assert_eq!(s.invalidate_under(&vol(), "a/b").unwrap(), 0);
    assert_eq!(s.invalidate_under(&vol(), "a/b%").unwrap(), 1);
    assert_eq!(s.invalidate_under(&vol(), "a/b_").unwrap(), 1);
    // Unreadable-only rows count as cleared.
    let u = s.observe(&fref("u/x"), &stat(1, 1)).unwrap();
    s.set_unreadable(u.id, "eio").unwrap();
    assert_eq!(s.invalidate_under(&vol(), "u").unwrap(), 1);
    assert_eq!(s.location_by_id(u.id).unwrap().unwrap().unreadable, None);
    // The rest of the volume.
    assert_eq!(s.invalidate_under(&vol(), "").unwrap(), TRICKY.len() - 5);
    assert_eq!(s.coverage(&vol(), "").unwrap().full, 0);
    // The other volume is untouched (it only had a stat).
    assert_eq!(
        s.coverage(&VolumeId::new("vol:other"), "").unwrap().files,
        1
    );
}

// ---- begin_move refusals ----------------------------------------------------------

#[test]
fn begin_move_refuses_wrong_from() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"x");
    let mut i = intent(MoveOp::Transfer, &loc, "lib/a.jpg", None);
    i.from = fref("elsewhere.jpg");
    assert!(refused_msg(s.begin_move(&i)).contains("not at"));
    i.from = FileRef {
        volume: VolumeId::new("vol:other"),
        rel_path: "a.jpg".into(),
    };
    refused_msg(s.begin_move(&i));
    assert!(s.pending_events().unwrap().is_empty());
}

#[test]
fn begin_move_refuses_unknown_or_deleted_location() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"x");
    let mut i = intent(MoveOp::Transfer, &loc, "b.jpg", None);
    i.location = 999;
    assert!(matches!(s.begin_move(&i), Err(StoreError::NotFound(_))));

    let (_, dup) = purged_pair(&s);
    let ev = s.begin_delete(dup, "dup").unwrap();
    s.complete_delete(ev).unwrap();
    let dup_row = s.location_by_id(dup).unwrap().unwrap();
    let i = intent(MoveOp::Restore, &dup_row, "in/a.jpg", None);
    assert!(refused_msg(s.begin_move(&i)).contains("deleted"));
}

#[test]
fn begin_move_refuses_move_onto_itself() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"x");
    for op in [MoveOp::Transfer, MoveOp::Copy] {
        let i = intent(op, &loc, "a.jpg", None);
        assert!(refused_msg(s.begin_move(&i)).contains("onto itself"));
    }
}

#[test]
fn begin_move_refuses_purge_without_valid_keeper() {
    let s = store();
    let dup = hashed(&s, "in/dup.jpg", b"same");
    let to = "purgatory/dup.jpg";

    // No keeper.
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, None)));
    assert!(m.contains("without a keeper"), "{m}");
    // Itself.
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(dup.id))));
    assert!(m.contains("its own keeper"), "{m}");
    // Nonexistent.
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(999))));
    assert!(m.contains("does not exist"), "{m}");
    // Keeper not present (gone).
    let gone = hashed(&s, "lib/gone.jpg", b"same");
    s.mark_gone(gone.id).unwrap();
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(gone.id))));
    assert!(m.contains("not present"), "{m}");
    // Keeper in purgatory.
    let (_, in_purgatory) = purged_pair(&s);
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(in_purgatory))));
    assert!(m.contains("not present"), "{m}");
    // Keeper with different content.
    let other = hashed(&s, "lib/other.jpg", b"different");
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(other.id))));
    assert!(m.contains("not proven duplicates"), "{m}");
    // Keeper without content.
    let unhashed = s.observe(&fref("lib/unhashed.jpg"), &stat(4, 1)).unwrap();
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(unhashed.id))));
    assert!(m.contains("keeper") && m.contains("no full digest"), "{m}");
    // Location without content.
    let keeper = hashed(&s, "lib/a.jpg", b"same");
    let plain = s.observe(&fref("in/plain.jpg"), &stat(4, 1)).unwrap();
    let m = refused_msg(s.begin_move(&intent(MoveOp::Purge, &plain, to, Some(keeper.id))));
    assert!(m.contains("no full digest"), "{m}");

    assert!(s.pending_events().unwrap().is_empty());
    // And the valid one goes through.
    s.begin_move(&intent(MoveOp::Purge, &dup, to, Some(keeper.id)))
        .unwrap();
}

#[test]
fn begin_move_refuses_occupied_destination() {
    let s = store();
    let a = hashed(&s, "a.jpg", b"a");
    hashed(&s, "b.jpg", b"b");
    for op in [MoveOp::Transfer, MoveOp::Rehome, MoveOp::Copy] {
        let m = refused_msg(s.begin_move(&intent(op, &a, "b.jpg", None)));
        assert!(m.contains("already held"), "{m}");
    }
    // A gone location still holds its path.
    let g = s.observe(&fref("g.jpg"), &stat(1, 1)).unwrap();
    s.mark_gone(g.id).unwrap();
    refused_msg(s.begin_move(&intent(MoveOp::Transfer, &a, "g.jpg", None)));
}

#[test]
fn begin_move_refuses_wrong_state_and_pending_conflicts() {
    let s = store();
    let a = hashed(&s, "a.jpg", b"a");
    // Restore of a present file.
    let m = refused_msg(s.begin_move(&intent(MoveOp::Restore, &a, "r.jpg", None)));
    assert!(m.contains("not in purgatory"), "{m}");
    // Moving a gone file.
    let g = hashed(&s, "g.jpg", b"g");
    s.mark_gone(g.id).unwrap();
    let g = s.location_by_id(g.id).unwrap().unwrap();
    let m = refused_msg(s.begin_move(&intent(MoveOp::Transfer, &g, "g2.jpg", None)));
    assert!(m.contains("not present"), "{m}");
    // Transfer/Purge of a purgatory file.
    let (keeper, dup) = purged_pair(&s);
    let dup = s.location_by_id(dup).unwrap().unwrap();
    refused_msg(s.begin_move(&intent(MoveOp::Transfer, &dup, "t.jpg", None)));
    refused_msg(s.begin_move(&intent(MoveOp::Purge, &dup, "t.jpg", Some(keeper))));

    // A second move while one is pending.
    s.begin_move(&intent(MoveOp::Transfer, &a, "lib/x.jpg", None))
        .unwrap();
    let m = refused_msg(s.begin_move(&intent(MoveOp::Rehome, &a, "lib/y.jpg", None)));
    assert!(m.contains("unfinished"), "{m}");
    // Another file to the same pending destination.
    let b = hashed(&s, "b.jpg", b"b");
    let m = refused_msg(s.begin_move(&intent(MoveOp::Transfer, &b, "lib/x.jpg", None)));
    assert!(m.contains("destination of unfinished event"), "{m}");
}

// ---- complete_move --------------------------------------------------------------

#[test]
fn complete_purge_sets_purgatory_and_keeper() {
    let s = store();
    let keeper = hashed(&s, "lib/a.jpg", b"same");
    let dup = hashed(&s, "in/a.jpg", b"same");
    s.set_capture_date(dup.id, Some("2010")).unwrap();
    let ev = s
        .begin_move(&intent(
            MoveOp::Purge,
            &dup,
            "purgatory/a.jpg",
            Some(keeper.id),
        ))
        .unwrap();
    let pending = s.pending_events().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].status, EventStatus::Pending);
    // Not moved yet.
    assert_eq!(s.location(&fref("in/a.jpg")).unwrap().unwrap().id, dup.id);

    let new_stat = stat(4, 200);
    let at = s.complete_move(ev, &new_stat).unwrap();
    assert_eq!(at, dup.id);
    let row = s.location_by_id(dup.id).unwrap().unwrap();
    assert_eq!(row.file, fref("purgatory/a.jpg"));
    assert_eq!(row.stat, new_stat);
    assert_eq!(row.state, LocationState::Purgatory);
    assert_eq!(row.keeper, Some(keeper.id));
    assert_eq!(row.content, dup.content);
    assert_eq!(row.shallow, dup.shallow);
    assert_eq!(row.capture_date, Some(Some("2010".into())));
    assert!(s.location(&fref("in/a.jpg")).unwrap().is_none());
    assert!(s.pending_events().unwrap().is_empty());
}

#[test]
fn complete_transfer_and_rehome_move_the_row() {
    for op in [MoveOp::Transfer, MoveOp::Rehome] {
        let s = store();
        let loc = hashed(&s, "in/a.jpg", b"orig");
        s.set_capture_date(loc.id, None).unwrap();
        let ev = s
            .begin_move(&intent(op, &loc, "lib/2020/a.jpg", None))
            .unwrap();
        let other_vol = FileStat {
            dev: 9,
            ..stat(4, 100)
        };
        assert_eq!(s.complete_move(ev, &other_vol).unwrap(), loc.id);
        let row = s.location(&fref("lib/2020/a.jpg")).unwrap().unwrap();
        assert_eq!(row.id, loc.id);
        assert_eq!(row.state, LocationState::Present);
        assert_eq!(row.keeper, None);
        assert_eq!(row.stat, other_vol);
        assert_eq!(row.content, loc.content);
        assert_eq!(row.capture_date, Some(None));
        assert!(s.location(&fref("in/a.jpg")).unwrap().is_none());
        // The old path is free for a new file.
        let fresh = s.observe(&fref("in/a.jpg"), &stat(1, 1)).unwrap();
        assert_ne!(fresh.id, loc.id);
    }
}

#[test]
fn complete_move_across_volumes() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"x");
    let mut i = intent(MoveOp::Transfer, &loc, "lib/a.jpg", None);
    i.to.volume = VolumeId::new("share:nas");
    let ev = s.begin_move(&i).unwrap();
    s.complete_move(ev, &stat(1, 100)).unwrap();
    assert_eq!(s.location_by_id(loc.id).unwrap().unwrap().file, i.to);
    assert_eq!(s.events_for(loc.id).unwrap()[0].to, Some(i.to.clone()));
}

#[test]
fn complete_restore_clears_keeper() {
    let s = store();
    let (_, dup) = purged_pair(&s);
    let row = s.location_by_id(dup).unwrap().unwrap();
    let ev = s
        .begin_move(&intent(MoveOp::Restore, &row, "in/a.jpg", None))
        .unwrap();
    assert_eq!(s.complete_move(ev, &stat(4, 100)).unwrap(), dup);
    let row = s.location_by_id(dup).unwrap().unwrap();
    assert_eq!(row.state, LocationState::Present);
    assert_eq!(row.keeper, None);
    assert_eq!(row.file, fref("in/a.jpg"));
}

#[test]
fn complete_copy_adds_location_and_keeps_source() {
    let s = store();
    let src = hashed(&s, "in/a.jpg", b"orig");
    s.set_capture_date(src.id, Some("1999")).unwrap();
    s.set_decoded(src.id, &decoded(5)).unwrap();
    let src = s.location_by_id(src.id).unwrap().unwrap();
    let ev = s
        .begin_move(&intent(MoveOp::Copy, &src, "lib/a.jpg", None))
        .unwrap();
    let new_stat = FileStat {
        dev: 5,
        file_id: Some(77),
        ..stat(4, 300)
    };
    let copy = s.complete_move(ev, &new_stat).unwrap();
    assert_ne!(copy, src.id);
    assert_eq!(s.location_by_id(src.id).unwrap().unwrap(), src);
    let row = s.location_by_id(copy).unwrap().unwrap();
    assert_eq!(row.file, fref("lib/a.jpg"));
    assert_eq!(row.stat, new_stat);
    assert_eq!(row.state, LocationState::Present);
    assert_eq!(row.content, src.content);
    assert_eq!(row.shallow, src.shallow);
    assert_eq!(row.capture_date, Some(Some("1999".into())));
    assert_eq!(row.decoded, Some(decoded(5)));
    assert_eq!((row.keeper, &row.unreadable), (None, &None));
    assert_eq!(
        s.locations_of(src.content.unwrap(), &[LocationState::Present])
            .unwrap()
            .len(),
        2
    );
    // The event stays with the source.
    let events = s.events_for(src.id).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, EventKind::Move(MoveOp::Copy));
    assert!(s.events_for(copy).unwrap().is_empty());
}

#[test]
fn complete_move_refusals() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"x");
    let ev = s
        .begin_move(&intent(MoveOp::Transfer, &loc, "b.jpg", None))
        .unwrap();
    s.complete_move(ev, &stat(1, 100)).unwrap();
    let m = refused_msg(s.complete_move(ev, &stat(1, 100)));
    assert!(m.contains("already Done"), "{m}");
    assert!(matches!(
        s.complete_move(999, &stat(1, 1)),
        Err(StoreError::NotFound(_))
    ));

    // Failed events can't complete.
    let loc = s.location_by_id(loc.id).unwrap().unwrap();
    let ev = s
        .begin_move(&intent(MoveOp::Transfer, &loc, "c.jpg", None))
        .unwrap();
    s.fail_event(ev, "disk full").unwrap();
    assert!(refused_msg(s.complete_move(ev, &stat(1, 1))).contains("Failed"));

    // The destination was observed by a scan in between.
    let ev = s
        .begin_move(&intent(MoveOp::Transfer, &loc, "d.jpg", None))
        .unwrap();
    s.observe(&fref("d.jpg"), &stat(1, 1)).unwrap();
    assert!(refused_msg(s.complete_move(ev, &stat(1, 1))).contains("taken"));
    s.fail_event(ev, "conflict").unwrap();

    // A delete event isn't a move.
    let (_, dup) = purged_pair(&s);
    let del = s.begin_delete(dup, "dup").unwrap();
    assert!(refused_msg(s.complete_move(del, &stat(1, 1))).contains("delete"));
}

#[test]
fn fail_event_records_error_once() {
    let s = store();
    let loc = hashed(&s, "a.jpg", b"x");
    let ev = s
        .begin_move(&intent(MoveOp::Transfer, &loc, "b.jpg", None))
        .unwrap();
    s.fail_event(ev, "EXDEV").unwrap();
    let e = &s.events_for(loc.id).unwrap()[0];
    assert_eq!(e.status, EventStatus::Failed);
    assert_eq!(e.error.as_deref(), Some("EXDEV"));
    assert!(s.pending_events().unwrap().is_empty());
    // The location didn't move and can be moved again.
    assert_eq!(
        s.location_by_id(loc.id).unwrap().unwrap().file,
        fref("a.jpg")
    );
    refused_msg(s.fail_event(ev, "again"));
    assert!(matches!(
        s.fail_event(999, "x"),
        Err(StoreError::NotFound(_))
    ));
    let ev2 = s
        .begin_move(&intent(MoveOp::Transfer, &loc, "b.jpg", None))
        .unwrap();
    s.complete_move(ev2, &stat(1, 1)).unwrap();
    refused_msg(s.fail_event(ev2, "too late"));
}

#[test]
fn pending_events_oldest_first() {
    let s = store();
    let a = hashed(&s, "a.jpg", b"a");
    let b = hashed(&s, "b.jpg", b"b");
    let c = hashed(&s, "c.jpg", b"c");
    let ea = s
        .begin_move(&intent(MoveOp::Transfer, &a, "x/a.jpg", None))
        .unwrap();
    let eb = s
        .begin_move(&intent(MoveOp::Copy, &b, "x/b.jpg", None))
        .unwrap();
    let ec = s
        .begin_move(&intent(MoveOp::Rehome, &c, "x/c.jpg", None))
        .unwrap();
    s.complete_move(eb, &stat(1, 1)).unwrap();
    let pending = s.pending_events().unwrap();
    assert_eq!(
        pending.iter().map(|e| e.id).collect::<Vec<_>>(),
        vec![ea, ec]
    );
    let e = &pending[0];
    assert_eq!(e.kind, EventKind::Move(MoveOp::Transfer));
    assert_eq!(e.run.as_deref(), Some("run-1"));
    assert_eq!(e.location, a.id);
    assert_eq!(e.content, a.content);
    assert_eq!(e.from, fref("a.jpg"));
    assert_eq!(e.to, Some(fref("x/a.jpg")));
    assert_eq!(e.reason, "Transfer for test");
    assert_eq!(e.error, None);
    let now = now_secs();
    assert!((now - 60..=now).contains(&e.at), "seconds since epoch");
}

#[test]
fn history_follows_location_across_moves() {
    let s = store();
    let keeper = hashed(&s, "lib/k.jpg", b"same");
    let loc = hashed(&s, "in/a.jpg", b"same");
    let id = loc.id;
    let step = |op: MoveOp, to: &str, keeper: Option<LocationId>| {
        let row = s.location_by_id(id).unwrap().unwrap();
        let ev = s.begin_move(&intent(op, &row, to, keeper)).unwrap();
        assert_eq!(s.complete_move(ev, &stat(4, 100)).unwrap(), id);
    };
    step(MoveOp::Rehome, "in/2020/a.jpg", None);
    step(MoveOp::Purge, "purgatory/a.jpg", Some(keeper.id));
    step(MoveOp::Restore, "in/2020/a.jpg", None);
    step(MoveOp::Transfer, "lib/2020/a.jpg", None);
    // The keeper moves too; purgatory references survive by id.
    let k = s.location_by_id(keeper.id).unwrap().unwrap();
    let ev = s
        .begin_move(&intent(MoveOp::Rehome, &k, "lib/2019/k.jpg", None))
        .unwrap();
    s.complete_move(ev, &stat(4, 100)).unwrap();

    let history = s.events_for(id).unwrap();
    let summary: Vec<_> = history
        .iter()
        .map(|e| {
            (
                e.kind,
                e.status,
                e.from.rel_path.as_str(),
                e.to.as_ref().unwrap().rel_path.as_str(),
                e.keeper,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                EventKind::Move(MoveOp::Rehome),
                EventStatus::Done,
                "in/a.jpg",
                "in/2020/a.jpg",
                None
            ),
            (
                EventKind::Move(MoveOp::Purge),
                EventStatus::Done,
                "in/2020/a.jpg",
                "purgatory/a.jpg",
                Some(keeper.id)
            ),
            (
                EventKind::Move(MoveOp::Restore),
                EventStatus::Done,
                "purgatory/a.jpg",
                "in/2020/a.jpg",
                None
            ),
            (
                EventKind::Move(MoveOp::Transfer),
                EventStatus::Done,
                "in/2020/a.jpg",
                "lib/2020/a.jpg",
                None
            ),
        ]
    );
    assert!(history.windows(2).all(|w| w[0].id < w[1].id));
    assert!(history
        .iter()
        .all(|e| e.location == id && e.content == loc.content));
    assert_eq!(s.events_for(keeper.id).unwrap().len(), 1);
    assert!(s.events_for(999).unwrap().is_empty());
}

// ---- safe delete ----------------------------------------------------------------

#[test]
fn delete_check_allows_proven_duplicate() {
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    match s.delete_check(dup).unwrap() {
        DeleteCheck::Allowed { keeper: k } => {
            assert_eq!(k.id, keeper);
            assert_eq!(k.stat, stat(4, 100));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn delete_check_refuses_non_purgatory() {
    let s = store();
    let (keeper, _) = purged_pair(&s);
    assert!(delete_refusal(&s, keeper).contains("not in purgatory"));
    let g = s.observe(&fref("g"), &stat(1, 1)).unwrap();
    s.mark_gone(g.id).unwrap();
    assert!(delete_refusal(&s, g.id).contains("not in purgatory"));
    assert!(matches!(s.delete_check(999), Err(StoreError::NotFound(_))));
}

#[test]
fn delete_check_refuses_without_content() {
    let s = store();
    let (_, dup) = purged_pair(&s);
    // The purgatory file changed on disk: its content link is cleared.
    s.observe(&fref("purgatory/a.jpg"), &stat(5, 999)).unwrap();
    assert!(delete_refusal(&s, dup).contains("no full digest"));
}

#[test]
fn delete_check_refuses_keeper_gone_or_purged() {
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    // Another present copy exists, so the refusal is about the keeper.
    hashed(&s, "elsewhere/a.jpg", b"same");
    s.mark_gone(keeper).unwrap();
    assert!(delete_refusal(&s, dup).contains("not present"));

    // Keeper itself in purgatory (with a third copy as its keeper).
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    let third = hashed(&s, "third/a.jpg", b"same");
    let k = s.location_by_id(keeper).unwrap().unwrap();
    let ev = s
        .begin_move(&intent(
            MoveOp::Purge,
            &k,
            "purgatory/k.jpg",
            Some(third.id),
        ))
        .unwrap();
    s.complete_move(ev, &stat(4, 100)).unwrap();
    assert!(delete_refusal(&s, dup).contains("not present"));
}

#[test]
fn delete_check_refuses_keeper_with_changed_content() {
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    hashed(&s, "elsewhere/a.jpg", b"same");
    // The keeper was edited: stat change, then rehashed to new content.
    s.observe(&fref("lib/a.jpg"), &stat(7, 500)).unwrap();
    assert!(delete_refusal(&s, dup).contains("same picture"));
    s.set_full(keeper, &full(b"changed")).unwrap();
    assert!(delete_refusal(&s, dup).contains("same picture"));
}

#[test]
fn delete_check_refuses_keeper_deleted() {
    let s = store();
    // The keeper itself goes to purgatory (kept by a third copy) and is
    // deleted from there.
    let (keeper, dup) = purged_pair(&s);
    let third = hashed(&s, "third/a.jpg", b"same");
    let k = s.location_by_id(keeper).unwrap().unwrap();
    let ev = s
        .begin_move(&intent(
            MoveOp::Purge,
            &k,
            "purgatory/k.jpg",
            Some(third.id),
        ))
        .unwrap();
    s.complete_move(ev, &stat(4, 100)).unwrap();
    let del = s.begin_delete(keeper, "dup of third").unwrap();
    s.complete_delete(del).unwrap();
    let m = delete_refusal(&s, dup);
    assert!(m.contains("not present") && m.contains("Deleted"), "{m}");
}

#[test]
fn delete_check_refuses_missing_keeper() {
    let s = store();
    let (_, dup) = purged_pair(&s);
    hashed(&s, "elsewhere/a.jpg", b"same");
    // Simulate a dangling keeper reference (only reachable via corruption).
    {
        let conn = s.lock();
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        conn.execute("UPDATE locations SET keeper_id = 4242 WHERE id = ?1", [dup])
            .unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    }
    assert!(delete_refusal(&s, dup).contains("missing"));
    {
        let conn = s.lock();
        conn.execute("UPDATE locations SET keeper_id = NULL WHERE id = ?1", [dup])
            .unwrap();
    }
    assert!(delete_refusal(&s, dup).contains("no keeper"));
}

#[test]
fn delete_check_never_deletes_last_copy() {
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    s.mark_gone(keeper).unwrap();
    assert!(delete_refusal(&s, dup).contains("last present copy"));
    assert!(refused_msg(s.begin_delete(dup, "dup")).contains("last present copy"));
    // The keeper comes back: allowed again.
    s.observe(&fref("lib/a.jpg"), &stat(4, 100)).unwrap();
    assert!(matches!(
        s.delete_check(dup).unwrap(),
        DeleteCheck::Allowed { .. }
    ));
}

#[test]
fn delete_flow_marks_deleted_and_frees_the_path() {
    let s = store();
    let (keeper, dup) = purged_pair(&s);
    let ev = s.begin_delete(dup, "proven duplicate").unwrap();
    // While pending, nothing else may start on it.
    assert!(refused_msg(s.begin_delete(dup, "again")).contains("unfinished"));
    let row = s.location_by_id(dup).unwrap().unwrap();
    refused_msg(s.begin_move(&intent(MoveOp::Restore, &row, "in/a.jpg", None)));
    let pending = s.pending_events().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].kind, EventKind::Delete);
    assert_eq!(pending[0].to, None);
    assert_eq!(pending[0].keeper, Some(keeper));
    assert_eq!(pending[0].from, fref("purgatory/a.jpg"));

    s.complete_delete(ev).unwrap();
    let row = s.location_by_id(dup).unwrap().unwrap();
    assert_eq!(row.state, LocationState::Deleted);
    assert!(s.location(&fref("purgatory/a.jpg")).unwrap().is_none());
    assert!(refused_msg(s.complete_delete(ev)).contains("already Done"));
    assert!(delete_refusal(&s, dup).contains("not in purgatory"));

    // A new file may take the path; the deleted row stays for history.
    let fresh = s.observe(&fref("purgatory/a.jpg"), &stat(4, 100)).unwrap();
    assert_ne!(fresh.id, dup);
    assert_eq!(fresh.state, LocationState::Present);
    let kinds: Vec<_> = s.events_for(dup).unwrap().iter().map(|e| e.kind).collect();
    assert_eq!(
        kinds,
        vec![EventKind::Move(MoveOp::Purge), EventKind::Delete]
    );
    // The keeper is untouched.
    assert_eq!(
        s.location_by_id(keeper).unwrap().unwrap().state,
        LocationState::Present
    );
}

#[test]
fn delete_event_errors() {
    let s = store();
    assert!(matches!(s.complete_delete(5), Err(StoreError::NotFound(_))));
    let a = hashed(&s, "a.jpg", b"a");
    let mv = s
        .begin_move(&intent(MoveOp::Transfer, &a, "b.jpg", None))
        .unwrap();
    assert!(refused_msg(s.complete_delete(mv)).contains("not a delete"));
    let (_, dup) = purged_pair(&s);
    let ev = s.begin_delete(dup, "dup").unwrap();
    s.fail_event(ev, "EACCES").unwrap();
    refused_msg(s.complete_delete(ev));
    assert_eq!(
        s.location_by_id(dup).unwrap().unwrap().state,
        LocationState::Purgatory
    );
    // After a failure a new attempt may start.
    s.begin_delete(dup, "retry").unwrap();
}

// ---- clear ------------------------------------------------------------------------

#[test]
fn clear_drops_everything_and_stays_usable() {
    let s = store();
    let (_, dup) = purged_pair(&s);
    s.set_root(&fref("lib"), RootRole::Authority).unwrap();
    s.begin_delete(dup, "dup").unwrap();
    s.clear().unwrap();
    assert!(s.locations_under(&vol(), "").unwrap().is_empty());
    assert!(s.roots().unwrap().is_empty());
    assert!(s.pending_events().unwrap().is_empty());
    assert!(s.location_by_id(dup).unwrap().is_none());
    assert_eq!(s.coverage(&vol(), "").unwrap(), Coverage::default());
    let conn = s.lock();
    let contents: i64 = conn
        .query_row("SELECT count(*) FROM contents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(contents, 0);
    drop(conn);
    // Still usable.
    let (keeper, dup) = purged_pair(&s);
    assert!(matches!(
        s.delete_check(dup).unwrap(),
        DeleteCheck::Allowed { keeper: k } if k.id == keeper
    ));
}

// ---- legacy import ------------------------------------------------------------------

#[test]
fn import_inserts_locations_with_all_layers() {
    let s = store();
    let mut no_hash = legacy("old/nohash.jpg", b"n");
    no_hash.bytes_sea = None;
    no_hash.shallow = None;
    no_hash.capture_date = Some(None);
    no_hash.decoded = None;
    let mut undated = legacy("old/undated.jpg", b"u");
    undated.capture_date = None;
    let stats = s
        .import_legacy([
            legacy("old/a.jpg", b"same"),
            legacy("old/copy of a.jpg", b"same"),
            no_hash,
            undated,
        ])
        .unwrap();
    assert_eq!(
        stats,
        ImportStats {
            imported: 4,
            skipped_existing: 0,
            contents_linked: 3
        }
    );
    let a = s.location(&fref("old/a.jpg")).unwrap().unwrap();
    let entry = legacy("old/a.jpg", b"same");
    assert_eq!(a.state, LocationState::Present);
    assert_eq!(a.stat, entry.stat);
    assert_eq!(a.shallow, entry.shallow);
    assert!(a.shallow.unwrap().hash > i64::MAX as u64);
    assert_eq!(a.capture_date, entry.capture_date);
    assert_eq!(a.decoded, entry.decoded);
    assert_eq!((a.unreadable, a.keeper), (None, None));
    let copy = s.location(&fref("old/copy of a.jpg")).unwrap().unwrap();
    assert_eq!(copy.content, a.content, "same (size, seahash) shares a row");
    let content = s.content(a.content.unwrap()).unwrap().unwrap();
    assert_eq!(content.size, 4);
    assert_eq!(content.bytes, None);
    assert_eq!(content.image_data, None);
    assert_eq!(Some(content.bytes_sea), entry.bytes_sea);
    assert_eq!(content.image_sea, entry.image_sea);

    let n = s.location(&fref("old/nohash.jpg")).unwrap().unwrap();
    assert_eq!((n.content, n.shallow, n.decoded), (None, None, None));
    assert_eq!(n.capture_date, Some(None));
    let u = s.location(&fref("old/undated.jpg")).unwrap().unwrap();
    assert_eq!(u.capture_date, None);

    let cov = s.coverage(&vol(), "old").unwrap();
    assert_eq!(
        cov,
        Coverage {
            files: 4,
            shallow: 3,
            full: 3,
            dated: 3,
            decoded: 3
        }
    );
    // Imported legacy duplicates are purgeable like any shared content.
    let ev = s
        .begin_move(&intent(MoveOp::Purge, &copy, "purgatory/a.jpg", Some(a.id)))
        .unwrap();
    s.complete_move(ev, &copy.stat).unwrap();
}

#[test]
fn import_is_idempotent() {
    let s = store();
    let entries =
        || (0..50).map(|i| legacy(&format!("old/{i}.jpg"), format!("{}", i % 10).as_bytes()));
    let first = s.import_legacy(entries()).unwrap();
    assert_eq!(first.imported, 50);
    assert_eq!(first.contents_linked, 50);
    let contents: i64 = s
        .lock()
        .query_row("SELECT count(*) FROM contents", [], |r| r.get(0))
        .unwrap();
    assert_eq!(contents, 10);
    let snapshot = s.locations_under(&vol(), "").unwrap();
    let second = s.import_legacy(entries()).unwrap();
    assert_eq!(
        second,
        ImportStats {
            imported: 0,
            skipped_existing: 50,
            contents_linked: 0
        }
    );
    assert_eq!(s.locations_under(&vol(), "").unwrap(), snapshot);
    assert_eq!(s.import_legacy(Vec::new()).unwrap(), ImportStats::default());
}

#[test]
fn import_never_overwrites_fresher_rows() {
    let s = store();
    // A fresh observation with different data.
    let fresh = hashed(&s, "a.jpg", b"fresh!");
    // A row we moved away: its old path must not be resurrected.
    let moved = hashed(&s, "moved.jpg", b"moved");
    let ev = s
        .begin_move(&intent(MoveOp::Transfer, &moved, "lib/moved.jpg", None))
        .unwrap();
    s.complete_move(ev, &stat(5, 100)).unwrap();
    // A row we deleted: its path must not be resurrected either.
    let (_, dup) = purged_pair(&s);
    let del = s.begin_delete(dup, "dup").unwrap();
    s.complete_delete(del).unwrap();
    // A gone row is still known.
    let gone = s.observe(&fref("gone.jpg"), &stat(1, 1)).unwrap();
    s.mark_gone(gone.id).unwrap();

    let stats = s
        .import_legacy([
            legacy("a.jpg", b"stale"),
            legacy("moved.jpg", b"moved"),
            legacy("purgatory/a.jpg", b"same"),
            legacy("in/a.jpg", b"same"),
            legacy("gone.jpg", b"g"),
            legacy("new.jpg", b"new"),
        ])
        .unwrap();
    assert_eq!(
        stats,
        ImportStats {
            imported: 1,
            skipped_existing: 5,
            contents_linked: 1
        }
    );
    assert_eq!(s.location(&fref("a.jpg")).unwrap().unwrap(), fresh);
    assert!(s.location(&fref("moved.jpg")).unwrap().is_none());
    assert!(s.location(&fref("purgatory/a.jpg")).unwrap().is_none());
    assert_eq!(
        s.location(&fref("gone.jpg")).unwrap().unwrap().state,
        LocationState::Gone
    );
    assert!(s.location(&fref("new.jpg")).unwrap().is_some());
}

#[test]
fn import_links_to_blake3_rows_and_skips_conflicts() {
    let s = store();
    // A content row created by a full read.
    let a = hashed(&s, "new/a.jpg", b"pic");
    let rec = full(b"pic");
    let mut entries = vec![legacy("old/a.jpg", b"pic")];
    // Same (size, seahash) but a different image seahash: a conflict.
    let mut bad = legacy("old/bad.jpg", b"pic");
    bad.image_sea = Some(7);
    entries.push(bad);
    // No image seahash at all: fine.
    let mut no_image = legacy("old/noimg.jpg", b"pic");
    no_image.image_sea = None;
    entries.push(no_image);
    let stats = s.import_legacy(entries).unwrap();
    assert_eq!(
        stats,
        ImportStats {
            imported: 2,
            skipped_existing: 1,
            contents_linked: 2
        }
    );
    let old = s.location(&fref("old/a.jpg")).unwrap().unwrap();
    assert_eq!(old.content, a.content);
    assert!(s.location(&fref("old/bad.jpg")).unwrap().is_none());
    let row = s.content(a.content.unwrap()).unwrap().unwrap();
    assert_eq!(row.bytes, Some(rec.bytes));
    assert_eq!(row.image_sea, rec.image_sea);

    // A legacy row without image_sea gets it from a later entry; a
    // conflicting later entry is skipped.
    let mut first = legacy("x/1.jpg", b"other");
    first.image_sea = None;
    let second = legacy("x/2.jpg", b"other");
    let mut third = legacy("x/3.jpg", b"other");
    third.image_sea = Some(1);
    let stats = s.import_legacy([first, second, third]).unwrap();
    assert_eq!((stats.imported, stats.skipped_existing), (2, 1));
    let c = s
        .location(&fref("x/1.jpg"))
        .unwrap()
        .unwrap()
        .content
        .unwrap();
    assert_eq!(
        s.content(c).unwrap().unwrap().image_sea,
        full(b"other").image_sea
    );
}

#[test]
fn legacy_done_markers() {
    let s = store();
    assert!(!s.legacy_done("vol:abc").unwrap());
    s.mark_legacy_done("vol:abc").unwrap();
    s.mark_legacy_done("vol:abc").unwrap();
    assert!(s.legacy_done("vol:abc").unwrap());
    assert!(!s.legacy_done("vol:other").unwrap());
    s.clear().unwrap();
    assert!(!s.legacy_done("vol:abc").unwrap());
}

#[test]
fn import_is_fast_for_large_caches() {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::open(&dir.path().join("big.sqlite")).unwrap();
    let n = 50_000;
    let start = std::time::Instant::now();
    let entries = (0..n).map(|i| {
        let bytes = format!("file {}", i % 40_000);
        legacy(&format!("photos/{}/{i}.jpg", i % 100), bytes.as_bytes())
    });
    let stats = s.import_legacy(entries).unwrap();
    let took = start.elapsed();
    assert_eq!(stats.imported, n);
    assert_eq!(stats.contents_linked, n);
    // Loose bound (a debug build); release imports 430k entries in seconds.
    assert!(took.as_secs() < 30, "import of {n} took {took:?}");
    assert_eq!(s.coverage(&vol(), "photos/7").unwrap().files, n / 100);
}

// ---- same picture --------------------------------------------------------------------

/// A full record whose bytes differ (`tag`) but whose image data is that of
/// `picture`: a metadata-only variant.
fn variant(picture: &[u8], tag: &[u8]) -> FullRecord {
    let bytes = [picture, b"+meta:", tag].concat();
    let mut rec = full(&bytes);
    let base = full(picture);
    rec.image_data = base.image_data;
    rec.image_sea = base.image_sea;
    rec.size = bytes.len() as u64;
    rec
}

fn located(s: &Store, path: &str, rec: &FullRecord) -> LocationRow {
    let loc = s.observe(&fref(path), &stat(rec.size, 100)).unwrap();
    s.set_full(loc.id, rec).unwrap();
    s.location_by_id(loc.id).unwrap().unwrap()
}

/// Insert a raw content row (for digest combinations the readers can't
/// produce through `set_full`).
fn raw_content(
    s: &Store,
    bytes: Option<&[u8]>,
    sea: u64,
    image: Option<&[u8]>,
    image_sea: Option<u64>,
) -> ContentId {
    let conn = s.lock();
    conn.execute(
        "INSERT INTO contents (size, bytes_blake3, bytes_sea, image_blake3, image_sea) \
         VALUES (1, ?1, ?2, ?3, ?4)",
        params![
            bytes.map(|b| Digest::of(b).0.to_vec()),
            sea as i64,
            image.map(|b| Digest::of(b).0.to_vec()),
            image_sea.map(|v| v as i64)
        ],
    )
    .unwrap();
    conn.last_insert_rowid()
}

#[test]
fn same_picture_rules() {
    let s = store();
    let a = raw_content(&s, Some(b"a"), 1, Some(b"pic"), Some(10));
    let a_meta = raw_content(&s, Some(b"a2"), 2, Some(b"pic"), Some(10));
    let other = raw_content(&s, Some(b"b"), 3, Some(b"pic2"), Some(11));
    // image BLAKE3 differs, seahash collides: BLAKE3 decides.
    let collide = raw_content(&s, Some(b"c"), 4, Some(b"pic3"), Some(10));
    let legacy_a = raw_content(&s, None, 5, None, Some(10));
    let legacy_b = raw_content(&s, None, 6, None, Some(12));
    let no_image = raw_content(&s, Some(b"d"), 7, None, None);
    let legacy_no_image = raw_content(&s, None, 8, None, None);

    assert!(s.same_picture(a, a).unwrap());
    assert!(s.same_picture(a, a_meta).unwrap());
    assert!(s.same_picture(a_meta, a).unwrap());
    assert!(!s.same_picture(a, other).unwrap());
    assert!(!s.same_picture(a, collide).unwrap());
    // One side has only the seahash: the seahash decides.
    assert!(s.same_picture(a, legacy_a).unwrap());
    assert!(s.same_picture(collide, legacy_a).unwrap());
    assert!(!s.same_picture(a, legacy_b).unwrap());
    // No image digest on one side and different bytes: not proven.
    assert!(!s.same_picture(a, no_image).unwrap());
    assert!(!s.same_picture(no_image, legacy_no_image).unwrap());
    assert!(s.same_picture(no_image, no_image).unwrap());
    assert!(matches!(
        s.same_picture(a, 999),
        Err(StoreError::NotFound(_))
    ));
}

#[test]
fn metadata_variant_can_be_purged_and_deleted() {
    let s = store();
    let keeper = located(&s, "lib/a.jpg", &full(b"pic"));
    let dup = located(&s, "in/a.jpg", &variant(b"pic", b"edited tags"));
    assert_ne!(keeper.content, dup.content);
    let ev = s
        .begin_move(&intent(
            MoveOp::Purge,
            &dup,
            "purgatory/a.jpg",
            Some(keeper.id),
        ))
        .unwrap();
    s.complete_move(ev, &dup.stat).unwrap();
    match s.delete_check(dup.id).unwrap() {
        DeleteCheck::Allowed { keeper: k } => assert_eq!(k.id, keeper.id),
        other => panic!("{other:?}"),
    }
    let del = s.begin_delete(dup.id, "metadata variant").unwrap();
    s.complete_delete(del).unwrap();
}

#[test]
fn image_blake3_mismatch_refuses_purge_despite_equal_seahash() {
    let s = store();
    let keeper = located(&s, "lib/a.jpg", &full(b"pic"));
    let mut rec = variant(b"pic", b"x");
    rec.image_data = Some(Digest::of(b"other pixels"));
    let dup = located(&s, "in/a.jpg", &rec);
    let m = refused_msg(s.begin_move(&intent(
        MoveOp::Purge,
        &dup,
        "purgatory/a.jpg",
        Some(keeper.id),
    )));
    assert!(m.contains("not proven duplicates"), "{m}");
}

#[test]
fn legacy_seahash_only_rows_can_be_purged() {
    let s = store();
    // Two legacy files with different bytes but the same image seahash.
    let mut a = legacy("old/a.jpg", b"pic");
    a.bytes_sea = Some(111);
    let mut b = legacy("old/b.jpg", b"pic");
    b.bytes_sea = Some(222);
    s.import_legacy([a, b]).unwrap();
    let a = s.location(&fref("old/a.jpg")).unwrap().unwrap();
    let b = s.location(&fref("old/b.jpg")).unwrap().unwrap();
    assert_ne!(a.content, b.content);
    let ev = s
        .begin_move(&intent(MoveOp::Purge, &b, "purgatory/b.jpg", Some(a.id)))
        .unwrap();
    s.complete_move(ev, &b.stat).unwrap();
    assert!(matches!(
        s.delete_check(b.id).unwrap(),
        DeleteCheck::Allowed { .. }
    ));
    // Different image seahash: refused.
    let mut c = legacy("old/c.jpg", b"other");
    c.bytes_sea = Some(333);
    s.import_legacy([c]).unwrap();
    let c = s.location(&fref("old/c.jpg")).unwrap().unwrap();
    refused_msg(s.begin_move(&intent(MoveOp::Purge, &c, "purgatory/c.jpg", Some(a.id))));
}

#[test]
fn no_image_digest_and_different_bytes_is_refused() {
    let s = store();
    let keeper = located(&s, "lib/a.jpg", &full(b"pic"));
    let mut rec = variant(b"pic", b"x");
    rec.image_data = None;
    rec.image_sea = None;
    let dup = located(&s, "in/a.jpg", &rec);
    refused_msg(s.begin_move(&intent(
        MoveOp::Purge,
        &dup,
        "purgatory/a.jpg",
        Some(keeper.id),
    )));
    // And the other way round.
    let mut k2 = full(b"plain");
    k2.image_data = None;
    k2.image_sea = None;
    let keeper2 = located(&s, "lib/plain", &k2);
    let dup2 = located(&s, "in/plain", &variant(b"plain", b"y"));
    refused_msg(s.begin_move(&intent(
        MoveOp::Purge,
        &dup2,
        "purgatory/plain",
        Some(keeper2.id),
    )));
}

#[test]
fn last_copy_rule_counts_same_picture_copies() {
    let s = store();
    let keeper = located(&s, "lib/a.jpg", &full(b"pic"));
    let dup = located(&s, "in/a.jpg", &full(b"pic"));
    let ev = s
        .begin_move(&intent(
            MoveOp::Purge,
            &dup,
            "purgatory/a.jpg",
            Some(keeper.id),
        ))
        .unwrap();
    s.complete_move(ev, &dup.stat).unwrap();
    // The keeper disappears; the only other copy is a metadata variant.
    s.mark_gone(keeper.id).unwrap();
    let meta = located(&s, "elsewhere/a.jpg", &variant(b"pic", b"tags"));
    let m = delete_refusal(&s, dup.id);
    assert!(
        m.contains("not present"),
        "the keeper rule still applies: {m}"
    );
    // With a present keeper that is itself only a metadata variant, the
    // copy rule is satisfied by the variant.
    let s2 = store();
    let k = located(&s2, "lib/a.jpg", &variant(b"pic", b"k"));
    let d = located(&s2, "in/a.jpg", &full(b"pic"));
    let ev = s2
        .begin_move(&intent(MoveOp::Purge, &d, "purgatory/a.jpg", Some(k.id)))
        .unwrap();
    s2.complete_move(ev, &d.stat).unwrap();
    assert!(matches!(
        s2.delete_check(d.id).unwrap(),
        DeleteCheck::Allowed { .. }
    ));
    // No present copy of the picture at all: refused as the last copy.
    s.mark_gone(meta.id).unwrap();
    assert!(delete_refusal(&s, dup.id).contains("last present copy"));
    // A different picture doesn't count.
    located(&s, "unrelated.jpg", &full(b"different"));
    assert!(delete_refusal(&s, dup.id).contains("last present copy"));
}

// ---- share databases (WP2) -------------------------------------------------

#[test]
fn version_1_databases_migrate_to_2_keeping_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(schema::V1).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO locations (volume, rel_path, size, mtime_ns, dev, state) \
             VALUES ('vol:test', 'a.jpg', 1, 2, 3, 'present')",
            [],
        )
        .unwrap();
    }
    let s = Store::open(&path).unwrap();
    assert!(s.location(&fref("a.jpg")).unwrap().is_some());
    assert_eq!(s.meta("k").unwrap(), None);
    s.set_meta("k", "v1").unwrap();
    s.set_meta("k", "v2").unwrap();
    assert_eq!(s.meta("k").unwrap().as_deref(), Some("v2"));
}

#[test]
fn finish_as_single_file_removes_wal_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hashes.sqlite");
    let s = Store::open(&path).unwrap();
    hashed(&s, "a.jpg", b"a");
    let wal = dir.path().join("hashes.sqlite-wal");
    assert!(wal.exists(), "WAL mode while working");
    s.finish_as_single_file().unwrap();
    assert!(!wal.exists());
    assert!(!dir.path().join("hashes.sqlite-shm").exists());
    // Still usable, and readable on its own after closing.
    hashed(&s, "b.jpg", b"b");
    drop(s);
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, vec!["hashes.sqlite"]);
    assert_eq!(Store::open(&path).unwrap().counts().unwrap().locations, 2);
}

fn share_vol() -> VolumeId {
    VolumeId::new("share:123e4567-e89b-42d3-a456-426614174000")
}

fn sref(path: &str) -> FileRef {
    FileRef {
        volume: share_vol(),
        rel_path: path.to_owned(),
    }
}

fn entry(path: &str, bytes: &[u8]) -> ShareEntry {
    let rec = full(bytes);
    ShareEntry {
        file: sref(path),
        stat: stat(rec.size, 100),
        shallow: Some(rec.shallow),
        unreadable: None,
        capture_date: Some(Some("2020:01:02 03:04:05".into())),
        full: Some(rec),
    }
}

#[test]
fn share_import_inserts_new_files_with_everything() {
    let s = store();
    let stats = s
        .import_share(vec![entry("2020/a.jpg", b"a"), entry("2020/b.jpg", b"b")])
        .unwrap();
    assert_eq!(stats.imported, 2);
    let row = s.location(&sref("2020/a.jpg")).unwrap().unwrap();
    assert_eq!(row.stat, stat(1, 100), "the Mac's stat is stored");
    assert_eq!(row.state, LocationState::Present);
    assert_eq!(row.shallow, Some(full(b"a").shallow));
    assert_eq!(row.capture_date, Some(Some("2020:01:02 03:04:05".into())));
    let content = s.content(row.content.unwrap()).unwrap().unwrap();
    assert_eq!(content.bytes, Some(Digest::of(b"a")));
    assert_eq!(content.bytes_sea, h64(b"a"));
    // Importing again changes nothing.
    let again = s.import_share(vec![entry("2020/a.jpg", b"a")]).unwrap();
    assert_eq!(
        again,
        ShareImportStats {
            kept: 1,
            ..Default::default()
        }
    );
    // A copy elsewhere shares the content row.
    s.import_share(vec![entry("copy/a.jpg", b"a")]).unwrap();
    assert_eq!(
        s.location(&sref("copy/a.jpg")).unwrap().unwrap().content,
        row.content
    );
}

#[test]
fn share_import_fills_gaps_but_never_overwrites_mac_results() {
    let s = store();
    // The Mac has only the shallow record and no date.
    let mine = s.observe(&sref("a.jpg"), &stat(1, 100)).unwrap();
    s.set_shallow(mine.id, &full(b"a").shallow).unwrap();
    let stats = s.import_share(vec![entry("a.jpg", b"a")]).unwrap();
    assert_eq!(stats.filled, 1);
    let row = s.location_by_id(mine.id).unwrap().unwrap();
    assert!(row.content.is_some());
    assert!(row.capture_date.is_some());

    // The Mac's own date ("no date" counts) is kept.
    let dated = s.observe(&sref("d.jpg"), &stat(1, 100)).unwrap();
    s.set_capture_date(dated.id, None).unwrap();
    s.import_share(vec![entry("d.jpg", b"d")]).unwrap();
    let row = s.location_by_id(dated.id).unwrap().unwrap();
    assert_eq!(row.capture_date, Some(None));
    assert!(row.content.is_some(), "but the missing content is filled");

    // A shallow hash that disagrees: the whole entry is refused.
    let other = s.observe(&sref("x.jpg"), &stat(1, 100)).unwrap();
    s.set_shallow(other.id, &shallow(b"something else"))
        .unwrap();
    let stats = s.import_share(vec![entry("x.jpg", b"x")]).unwrap();
    assert_eq!(stats.conflicts, 1);
    let row = s.location_by_id(other.id).unwrap().unwrap();
    assert_eq!(row.shallow, Some(shallow(b"something else")));
    assert_eq!(row.content, None);

    // A row the Mac found unreadable is left alone.
    let locked = s.observe(&sref("l.jpg"), &stat(1, 100)).unwrap();
    s.set_unreadable(locked.id, "permission denied").unwrap();
    let stats = s.import_share(vec![entry("l.jpg", b"l")]).unwrap();
    assert_eq!(stats.kept, 1);
    assert_eq!(s.location_by_id(locked.id).unwrap().unwrap().content, None);
}

#[test]
fn share_import_replaces_outdated_mac_rows() {
    let s = store();
    let old = s.observe(&sref("a.jpg"), &stat(9, 50)).unwrap();
    s.set_full(old.id, &full(b"old bytes")).unwrap();
    let stats = s.import_share(vec![entry("a.jpg", b"a")]).unwrap();
    assert_eq!(stats.replaced, 1);
    let row = s.location_by_id(old.id).unwrap().unwrap();
    assert_eq!(row.id, old.id, "same location row");
    assert_eq!(row.stat, stat(1, 100));
    let content = s.content(row.content.unwrap()).unwrap().unwrap();
    assert_eq!(content.bytes, Some(Digest::of(b"a")));
}

#[test]
fn share_import_never_touches_purgatory_or_contradicting_contents() {
    let s = store();
    let (_, dup) = purged_pair(&s);
    let dup = s.location_by_id(dup).unwrap().unwrap();
    let mut e = entry("x", b"zz");
    e.file = dup.file.clone();
    e.stat = dup.stat;
    let stats = s.import_share(vec![e]).unwrap();
    assert_eq!(stats.kept, 1);
    assert_eq!(s.location_by_id(dup.id).unwrap().unwrap(), dup);

    // Same BLAKE3, different seahash: contradicts the stored content row.
    hashed(&s, "known.jpg", b"k");
    let mut bad = entry("new.jpg", b"k");
    bad.full.as_mut().unwrap().bytes_sea ^= 1;
    let stats = s.import_share(vec![bad]).unwrap();
    assert_eq!(stats.conflicts, 1);
    assert!(s.location(&sref("new.jpg")).unwrap().is_none());
}

#[test]
fn share_import_without_full_or_with_unreadable() {
    let s = store();
    let mut shallow_only = entry("s.jpg", b"s");
    shallow_only.full = None;
    shallow_only.capture_date = None;
    let mut unreadable = entry("u.jpg", b"u");
    unreadable.full = None;
    unreadable.shallow = None;
    unreadable.unreadable = Some("I/O error".into());
    s.import_share(vec![shallow_only, unreadable]).unwrap();
    let row = s.location(&sref("s.jpg")).unwrap().unwrap();
    assert!(row.shallow.is_some() && row.content.is_none());
    assert_eq!(row.capture_date, None, "not extracted yet");
    let row = s.location(&sref("u.jpg")).unwrap().unwrap();
    assert_eq!(row.unreadable.as_deref(), Some("I/O error"));
}

#[test]
fn share_import_stamps_cover_subfolders_and_reset_on_change() {
    let s = store();
    let v = share_vol();
    let stamp = ShareStamp {
        size: 4096,
        mtime_ns: Some(7),
    };
    assert!(!s.share_import_done(&v, "", stamp).unwrap());
    s.mark_share_imported(&v, "2020", stamp).unwrap();
    assert!(s.share_import_done(&v, "2020", stamp).unwrap());
    assert!(s.share_import_done(&v, "2020/Trip", stamp).unwrap());
    assert!(!s.share_import_done(&v, "20201", stamp).unwrap());
    assert!(!s.share_import_done(&v, "", stamp).unwrap());
    assert!(!s
        .share_import_done(&VolumeId::new("share:other"), "2020", stamp)
        .unwrap());
    s.mark_share_imported(&v, "", stamp).unwrap();
    assert!(s.share_import_done(&v, "2021", stamp).unwrap());
    // A changed database is imported again, everywhere.
    let newer = ShareStamp {
        size: 4096,
        mtime_ns: Some(8),
    };
    assert!(!s.share_import_done(&v, "2020", newer).unwrap());
    s.mark_share_imported(&v, "2021", newer).unwrap();
    assert!(
        !s.share_import_done(&v, "2020", stamp).unwrap(),
        "old stamps dropped"
    );
    assert!(s.share_import_done(&v, "2021", newer).unwrap());
    // Unknown mtimes compare equal to unknown.
    let unknown = ShareStamp {
        size: 1,
        mtime_ns: None,
    };
    s.mark_share_imported(&v, "", unknown).unwrap();
    assert!(s.share_import_done(&v, "x", unknown).unwrap());
}

#[test]
fn read_share_db_reads_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hashes.sqlite");
    {
        let s = Store::open(&path).unwrap();
        s.set_meta(META_SHARE_ID, share_vol().as_str()).unwrap();
        s.import_share(vec![entry("2020/a.jpg", b"a"), entry("2021/b.jpg", b"b")])
            .unwrap();
        // Only present rows are offered.
        let gone = s.observe(&sref("2020/g.jpg"), &stat(1, 1)).unwrap();
        s.mark_gone(gone.id).unwrap();
        s.finish_as_single_file().unwrap();
    }
    let before = std::fs::read(&path).unwrap();
    let db = read_share_db(&path, "").unwrap();
    assert_eq!(db.share_id, share_vol());
    let paths: Vec<_> = db.rows.iter().map(|r| r.rel_path.as_str()).collect();
    assert_eq!(paths, vec!["2020/a.jpg", "2021/b.jpg"]);
    assert_eq!(db.rows[0].full, Some(full(b"a")));
    assert_eq!(db.rows[0].mtime_ns, Some(100));
    let only = read_share_db(&path, "2021").unwrap();
    assert_eq!(only.rows.len(), 1);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "byte-for-byte unchanged"
    );
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(names.len(), 1, "no -wal, -shm or -journal created");

    // Odd characters in the path survive the URI encoding.
    let odd = dir.path().join("a b%c#d?e");
    std::fs::create_dir(&odd).unwrap();
    std::fs::copy(&path, odd.join("hashes.sqlite")).unwrap();
    assert_eq!(
        read_share_db(&odd.join("hashes.sqlite"), "")
            .unwrap()
            .rows
            .len(),
        2
    );
}

#[test]
fn read_share_db_refuses_non_share_databases() {
    let dir = tempfile::tempdir().unwrap();
    // No share id recorded (a Mac database).
    let mac = dir.path().join("mac.sqlite");
    drop(Store::open(&mac).unwrap());
    assert!(refused_msg(read_share_db(&mac, "")).contains("no share id"));
    // Garbage, empty and missing files.
    let junk = dir.path().join("junk.sqlite");
    std::fs::write(
        &junk,
        b"this is not a database at all, not even close......",
    )
    .unwrap();
    assert!(read_share_db(&junk, "").is_err());
    let empty = dir.path().join("empty.sqlite");
    std::fs::write(&empty, b"").unwrap();
    assert!(read_share_db(&empty, "").is_err());
    assert!(read_share_db(&dir.path().join("missing.sqlite"), "").is_err());
    assert!(!dir.path().join("missing.sqlite").exists(), "never created");
    // A newer schema.
    let newer = dir.path().join("newer.sqlite");
    {
        let s = Store::open(&newer).unwrap();
        s.set_meta(META_SHARE_ID, share_vol().as_str()).unwrap();
        s.finish_as_single_file().unwrap();
        s.lock()
            .pragma_update(None, "user_version", schema::VERSION + 1)
            .unwrap();
    }
    assert!(refused_msg(read_share_db(&newer, "")).contains("schema version"));
}
