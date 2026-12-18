use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use dedupe2::{
    hashing::{
        identity::{Identity, VolumeId},
        store::Store,
        HashService,
    },
    web::{app_with_state, AppState},
};
use http_body_util::BodyExt;
use std::{fs, sync::Arc};
use tower::ServiceExt;

async fn post(app: &axum::Router, uri: &str, body: String) -> (StatusCode, String) {
    let res = app
        .clone()
        .oneshot(
            Request::post(uri)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        res.status(),
        String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap(),
    )
}

#[tokio::test]
async fn refresh_and_clear_are_scoped_to_one_signature() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("Library");
    let b = temp.path().join("Travel");
    fs::create_dir_all(a.join(".dedupe2")).unwrap();
    fs::create_dir_all(&b).unwrap();
    fs::write(a.join("A.JPG"), b"one").unwrap();
    fs::write(a.join(".dedupe2/ignored.JPG"), b"ignored").unwrap();
    fs::write(a.join("other.txt"), b"ignored").unwrap();
    fs::write(b.join("B.jpg"), b"one").unwrap();
    let id = VolumeId::new("vol:a");
    let other = VolumeId::new("vol:b");
    let mut identity = Identity::with_root(&a, id.clone()).unwrap();
    identity.bind_root(&b, other.clone()).unwrap();
    let db = temp.path().join("cache.sqlite");
    let hashing = Arc::new(HashService::with_identity(
        Store::open(&db).unwrap(),
        identity,
    ));
    let state = AppState {
        hashing: hashing.clone(),
        ..AppState::in_memory()
    };
    let app = app_with_state(state);
    hashing.full(&b.join("B.jpg")).unwrap();
    let store = hashing.store();
    let scan = |mode: &str, root: &std::path::Path| {
        format!("signature=vol:a&mode={mode}&folder={}", root.display())
    };
    let url = "/volumes/refresh";
    assert!(post(&app, url, scan("deep", &b)).await.1.contains("error"));
    assert!(post(&app, url, scan("shallow", &a))
        .await
        .1
        .contains("\"scanned\":1"));
    let summary = store.volume_summaries().unwrap();
    assert_eq!(summary[&id].shallow, 1);
    assert_eq!(summary[&id].deep, 0);
    assert_eq!(summary[&id].types["jpg"], 1);
    assert!(post(&app, url, scan("deep", &a))
        .await
        .1
        .contains("\"scanned\":1"));
    let summary = store.volume_summaries().unwrap();
    assert_eq!(summary[&id].deep, 1);
    assert_eq!(summary[&id].cached, 1);
    assert!(summary[&id].seen.is_some());
    // Even a same-size edit with the original timestamp must invalidate
    // the previous deep digest when a shallow refresh detects a change.
    let file = a.join("A.JPG");
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, b"two").unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert!(post(&app, url, scan("shallow", &a))
        .await
        .1
        .contains("\"scanned\":1"));
    assert_eq!(store.volume_summaries().unwrap()[&id].deep, 0);
    fs::write(&file, b"one").unwrap();
    assert!(post(&app, url, scan("deep", &a))
        .await
        .1
        .contains("\"scanned\":1"));
    let page = app
        .clone()
        .oneshot(Request::get("/volumes").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = String::from_utf8(
        page.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("Library") && html.contains("vol:a") && html.contains("Travel"),
        "{html}"
    );
    assert_eq!(
        post(
            &app,
            "/volumes/clear",
            "signature=vol:a&confirm=false".into()
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post(
            &app,
            "/volumes/clear",
            "signature=vol:a&confirm=true".into()
        )
        .await,
        (StatusCode::OK, "1".into())
    );
    let summary = Store::open(&db).unwrap().volume_summaries().unwrap();
    assert_eq!(summary[&id].known, 1);
    assert_eq!(summary[&id].cached, 0);
    assert_eq!(summary[&other].deep, 1);
    assert!(hashing.full(&b.join("B.jpg")).unwrap().reused);
    assert_eq!(fs::read(a.join("A.JPG")).unwrap(), b"one");
    fs::remove_file(a.join("A.JPG")).unwrap();
    assert!(post(&app, url, scan("shallow", &a))
        .await
        .1
        .contains("\"missing\":1"));
    assert_eq!(store.volume_summaries().unwrap()[&id].known, 0);
}

#[test]
fn archive_round_trip_restores_database_without_switching_paths() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("active.sqlite");
    let store = Store::open(&path).unwrap();
    store.set_meta("example", "first").unwrap();
    let snapshot = store.archive(&temp.path().join("archives")).unwrap();
    store.set_meta("example", "later").unwrap();
    assert!(store.restore_archive(&path).is_err());
    let bad = temp.path().join("bad.sqlite");
    fs::write(&bad, b"invalid").unwrap();
    assert!(store.restore_archive(&bad).is_err());
    assert_eq!(store.meta("example").unwrap().unwrap(), "later");
    let recovery = store.restore_archive(&snapshot).unwrap();
    assert_eq!(store.meta("example").unwrap().unwrap(), "first");
    assert_eq!(
        Store::open(&recovery)
            .unwrap()
            .meta("example")
            .unwrap()
            .unwrap(),
        "later"
    );
    store.set_meta("example", "post restore").unwrap();
    assert_eq!(
        Store::open(&snapshot)
            .unwrap()
            .meta("example")
            .unwrap()
            .unwrap(),
        "first"
    );
    drop(store);
    assert_eq!(
        Store::open(&path)
            .unwrap()
            .meta("example")
            .unwrap()
            .unwrap(),
        "post restore"
    );
}

#[tokio::test]
async fn web_backup_restores_cache_and_journal_and_leaves_media_alone() {
    use dedupe2::hashing::moves::MoveOp;
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("current.sqlite");
    let (state, report) = AppState::open(&db, None, None);
    assert!(report.error.is_none());
    let hashing = state.hashing.clone();
    let src = temp.path().join("in.jpg");
    let dst = temp.path().join("out.jpg");
    fs::write(&src, b"example").unwrap();
    let record = hashing.full(&src).unwrap();
    hashing
        .move_file(&src, &dst, MoveOp::Transfer, None, "test", None)
        .unwrap();
    let app = app_with_state(state);
    let folder = temp.path().join("archives");
    let (status, data) = post(
        &app,
        "/volumes/backup",
        format!("folder={}", folder.display()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let archive: std::path::PathBuf = serde_json::from_str(&data).unwrap();
    assert!(archive.starts_with(&folder));
    assert_eq!(hashing.store().counts().unwrap().events, 1);
    hashing.store().clear().unwrap();
    let restore = |confirm| format!("path={}&confirm={confirm}", archive.display());
    assert_eq!(
        post(&app, "/volumes/restore", restore(false)).await.0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(hashing.store().counts().unwrap().events, 0);
    let (status, data) = post(&app, "/volumes/restore", restore(true)).await;
    assert_eq!(status, StatusCode::OK, "{data}");
    let safety: std::path::PathBuf = serde_json::from_str(&data).unwrap();
    assert_eq!(Store::open(&safety).unwrap().counts().unwrap().events, 0);
    assert_eq!(
        hashing.store().events_for(record.location).unwrap().len(),
        1
    );
    assert!(hashing.full(&dst).unwrap().reused);
    assert_eq!(fs::read(dst).unwrap(), b"example");
    assert!(!src.exists());
    let page = app
        .oneshot(Request::get("/volumes").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = String::from_utf8(
        page.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains(db.canonicalize().unwrap().to_str().unwrap()));
    assert!(html.contains("<code>current.sqlite</code> (shared)"));
}

#[test]
fn refuses_nas_and_pending_snapshots() {
    use dedupe2::hashing::store::{MoveIntent, MoveOp, META_SHARE_ID};
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open_in_memory().unwrap();
    let other = Store::open_in_memory().unwrap();
    other.set_meta(META_SHARE_ID, "share:sample").unwrap();
    let nas = other.archive(temp.path()).unwrap();
    assert!(store.restore_archive(&nas).is_err());
    let hash = HashService::new(store);
    let path = temp.path().join("source.jpg");
    fs::write(&path, b"test").unwrap();
    let (_, row) = hash.observe(&path).unwrap();
    hash.store()
        .begin_move(&MoveIntent {
            run: None,
            op: MoveOp::Transfer,
            location: row.id,
            from: row.file,
            to: hash
                .identity()
                .name(&temp.path().join("target.jpg"))
                .unwrap(),
            keeper: None,
            reason: "test".into(),
        })
        .unwrap();
    assert!(hash.store().archive(temp.path()).is_err());
    let snapshot = temp.path().join("unfinished.sqlite");
    hash.store().backup_to(&snapshot).unwrap();
    assert!(Store::open_in_memory()
        .unwrap()
        .restore_archive(&snapshot)
        .is_err());
}

#[test]
fn version_two_retains_offline_history_without_inventing_sightings() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("v2.sqlite");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE locations(volume TEXT, rel_path TEXT, state TEXT, shallow_hash INTEGER, content_id INTEGER, date_known INTEGER, decoded TEXT, unreadable TEXT);
            CREATE TABLE roots(volume TEXT);
            CREATE TABLE events(from_volume TEXT, to_volume TEXT, at INTEGER);
            CREATE TABLE share_imports(volume TEXT,at INTEGER);
            INSERT INTO locations VALUES ('vol:old','photos/a.png','present',100,NULL,0,NULL,NULL);
            INSERT INTO events VALUES ('vol:history','vol:target',123456789);
            PRAGMA user_version=2;").unwrap();
    }
    let inventory = Store::open(&path).unwrap().volume_summaries().unwrap();
    assert_eq!(inventory[&VolumeId::new("vol:old")].seen, None);
    assert_eq!(inventory[&VolumeId::new("vol:old")].cached, 1);
    assert_eq!(
        inventory[&VolumeId::new("vol:history")].seen,
        Some(123456789)
    );
    assert_eq!(
        inventory[&VolumeId::new("vol:target")].seen,
        Some(123456789)
    );
}

#[tokio::test]
async fn refresh_reconciles_only_selected_folders_and_respects_package_filters() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let a = root.join("A");
    let b = root.join("B");
    fs::create_dir(&b).unwrap();
    let id = VolumeId::new("vol:scan");
    let hashing = Arc::new(HashService::with_identity(
        Store::open_in_memory().unwrap(),
        Identity::with_root(root, id.clone()).unwrap(),
    ));
    let app = app_with_state(AppState {
        hashing: hashing.clone(),
        ..AppState::in_memory()
    });
    for package in [
        "Old.photolibrary",
        "Vacation.PHOTOSLIBRARY",
        "iPhoto Library",
        "Editor.ApP",
    ] {
        let dir = a.join(package).join("Contents");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("icon.jpg"), b"icon").unwrap();
    }
    for item in [
        "A/deleted.jpg",
        "A/Editor.ApP/old.jpg",
        "outside.jpg",
        "A/keep.jpg",
    ] {
        let path = root.join(item);
        fs::write(&path, b"image").unwrap();
        hashing.full(&path).unwrap();
        if !item.ends_with("keep.jpg") {
            fs::remove_file(path).unwrap();
        }
    }
    let args = format!(
        "a={}&b={}&ignore_apps=true&ignore_libraries=true",
        a.display(),
        b.display()
    );
    let db = hashing.store();
    let (_, result) = post(&app, "/compare/run", args.clone()).await;
    assert!(result.contains("event: done"), "{result}");
    assert_eq!(db.coverage(&id, "").unwrap().files, 4);
    let (_, result) = post(&app, "/compare/run", format!("{args}&refresh=true")).await;
    assert!(result.contains("event: done"), "{result}");
    assert_eq!(db.coverage(&id, "").unwrap().files, 3);
    assert_eq!(db.volume_summaries().unwrap()[&id].known, 3);
    assert!(hashing.full(&a.join("keep.jpg")).unwrap().reused);
    fs::write(a.join("new.jpg"), b"other").unwrap();
    let args = format!("signature=vol:scan&folder={}&mode=refresh", a.display());
    let (_, result) = post(&app, "/volumes/refresh", format!("{args}&ignore_apps=true")).await;
    assert!(result.contains("\"scanned\":5"), "{result}");
    assert_eq!(db.coverage(&id, "A").unwrap().files, 6);
    let (_, result) = post(
        &app,
        "/volumes/refresh",
        format!("{args}&ignore_libraries=true"),
    )
    .await;
    assert!(
        result.contains("\"scanned\":3") && result.contains("\"missing\":1"),
        "{result}"
    );
    assert_eq!(db.coverage(&id, "A").unwrap().files, 6);
}

#[tokio::test]
async fn backup_preview_and_removal_respect_ignored_bundles() {
    let temp = tempfile::tempdir().unwrap();
    let a = temp.path().join("authority");
    let b = temp.path().join("source");
    let folder = b.join("mixed");
    fs::create_dir(&a).unwrap();
    fs::create_dir_all(b.join(".Spotlight-V100")).unwrap();
    fs::write(b.join(".Spotlight-V100/index.jpg"), b"test").unwrap();
    fs::create_dir_all(folder.join("Tool.app")).unwrap();
    fs::create_dir_all(folder.join("Old.photolibrary")).unwrap();
    for name in [
        "Tool.app/icon.jpg",
        "Old.photolibrary/image.jpg",
        "ordinary.jpg",
    ] {
        fs::write(folder.join(name), b"test").unwrap();
    }
    let app = app_with_state(AppState::in_memory());
    let args = format!(
        "authority={}&sources={}&ignore_apps=true&ignore_libraries=true",
        a.display(),
        b.display()
    );
    let (_, body) = post(&app, "/backups/preview", args.clone()).await;
    let plan: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(plan["entries"].as_array().unwrap().len(), 1);
    assert!(body.contains("ordinary.jpg"));
    let token = plan["token"].as_str().unwrap();
    let (status, message) = post(
        &app,
        "/backups/folder/review",
        format!(
            "{args}&token={token}&layout=%7B%7D&folder={}",
            folder.canonicalize().unwrap().display()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(message.contains("ignored"), "{message}");
    let (status, body) = post(&app, "/backups/run", format!("{args}&token={token}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(a.join("mixed/ordinary.jpg").is_file());
    assert!(folder.join("Tool.app/icon.jpg").is_file());
    assert!(folder.join("Old.photolibrary/image.jpg").is_file());
}

#[tokio::test]
async fn quick_refresh_after_bulk_deletions() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let id = VolumeId::new("vol:bulk");
    let hashing = Arc::new(HashService::with_identity(
        Store::open_in_memory().unwrap(),
        Identity::with_root(root, id.clone()).unwrap(),
    ));
    let app = app_with_state(AppState {
        hashing: hashing.clone(),
        ..AppState::in_memory()
    });
    let keep = root.join("keep.jpg");
    fs::write(&keep, b"photo").unwrap();
    let cached = hashing.full(&keep).unwrap();
    let mut file = cached.located.file;
    for i in 0..3000 {
        file.rel_path = format!("old-{i}.jpg");
        hashing
            .store()
            .observe(&file, &cached.located.stat)
            .unwrap();
    }
    let args = format!("signature=vol:bulk&mode=refresh&folder={}", root.display());
    let (_, result) = post(&app, "/volumes/refresh", args.clone()).await;
    let records: Vec<serde_json::Value> = result
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let progress: Vec<_> = records.iter().filter(|e| e["total"] == 3001).collect();
    assert!(progress
        .windows(2)
        .all(|w| w[0]["done"].as_u64() <= w[1]["done"].as_u64()));
    let verifying = progress
        .iter()
        .find(|e| e["phase"] == "Verifying missing files")
        .unwrap();
    assert_eq!(verifying["done"], 1);
    assert_eq!(verifying["checked"], 1);
    assert_eq!(progress.last().unwrap()["done"], 3001);
    assert!(result.contains("\"missing\":3000"), "{result}");
    assert!(result.contains("\"reused\":1"), "{result}");
    assert_eq!(hashing.store().coverage(&id, "").unwrap().files, 1);
    assert!(hashing.full(&keep).unwrap().reused);
    let (_, result) = post(&app, "/volumes/refresh", args).await;
    assert!(result.contains("\"missing\":0"), "{result}");
}

#[tokio::test]
async fn migrated_iphoto_entries_stay_cached_but_out_of_rescans() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let library = root.join("iPhoto Library.MigratedPhotoLibrary/Masters");
    fs::create_dir_all(&library).unwrap();
    let old = library.join("old.jpg");
    fs::write(&old, b"previously cached").unwrap();
    let id = VolumeId::new("vol:migrated");
    let hashing = Arc::new(HashService::with_identity(
        Store::open_in_memory().unwrap(),
        Identity::with_root(root, id.clone()).unwrap(),
    ));
    let app = app_with_state(AppState {
        hashing: hashing.clone(),
        ..AppState::in_memory()
    });
    let args = format!("signature=vol:migrated&folder={}", root.display());
    let (_, first) = post(&app, "/volumes/refresh", format!("{args}&mode=refresh")).await;
    assert!(first.contains("\"scanned\":1"), "{first}");
    fs::remove_file(old).unwrap();
    fs::write(library.join("new.jpg"), b"new").unwrap();
    fs::write(root.join("regular.jpg"), b"normal").unwrap();
    for mode in ["refresh", "shallow", "deep"] {
        let (_, body) = post(
            &app,
            "/volumes/refresh",
            format!("{args}&mode={mode}&ignore_libraries=true"),
        )
        .await;
        assert!(
            body.contains("\"scanned\":1")
                && body.contains("\"excluded_paths\":1")
                && body.contains("\"missing\":0"),
            "{body}"
        );
        assert!(!body.contains("MigratedPhotoLibrary"), "{body}");
        assert_eq!(hashing.store().coverage(&id, "").unwrap().files, 2);
    }
    // Compare Folders uses a separate scan path and sends results over SSE.
    let empty = tempfile::tempdir().unwrap();
    let (status, comparison) = post(
        &app,
        "/compare/run",
        format!(
            "a={}&b={}&refresh=true&ignore_libraries=true",
            empty.path().display(),
            root.display()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        comparison.contains("event: done") && comparison.contains("regular.jpg"),
        "{comparison}"
    );
    assert!(!comparison.contains("MigratedPhotoLibrary"), "{comparison}");
    assert_eq!(hashing.store().coverage(&id, "").unwrap().files, 2);
    let (_, last) = post(&app, "/volumes/refresh", format!("{args}&mode=refresh")).await;
    assert!(
        last.contains("\"scanned\":2") && last.contains("\"missing\":1"),
        "{last}"
    );
}

#[tokio::test]
async fn failure_report_inspects_and_retries_only_failed_paths_in_scope() {
    use dedupe2::hashing::ShallowRecord;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let id = VolumeId::new("vol:test");
    let hashing = Arc::new(HashService::with_identity(
        Store::open_in_memory().unwrap(),
        Identity::with_root(&root, id).unwrap(),
    ));
    let state = AppState {
        hashing: hashing.clone(),
        ..AppState::in_memory()
    };
    let app = app_with_state(state);
    let dir = root.join("shots");
    fs::create_dir_all(dir.join("skip.app")).unwrap();
    let jpeg = fs::read("tests/TestImages/jpg-exif-mod/image1.JPG").unwrap();
    let file = dir.join("prefixed.JPG");
    fs::write(&file, [b"Service Unavailable".as_slice(), &jpeg].concat()).unwrap();
    let (_, old) = hashing.observe(&file).unwrap();
    hashing
        .store()
        .set_shallow(
            old.id,
            &ShallowRecord {
                hash: 123,
                decoded: false,
            },
        )
        .unwrap();
    let good = dir.join("original.jpg");
    fs::write(&good, jpeg).unwrap();
    let original = hashing.full(&good).unwrap();
    let empty = dir.join("empty.png");
    let outside = root.join("outside.png");
    let ignored = dir.join("skip.app/ignored.png");
    for path in [&empty, &outside, &ignored] {
        fs::write(path, []).unwrap();
        hashing.shallow(path).unwrap();
    }
    let missing = dir.join("missing.gif");
    fs::write(&missing, b"x").unwrap();
    let gone = hashing.shallow(&missing).unwrap();
    hashing.store().mark_gone(gone.location).unwrap();
    let unknown = dir.join("not-scanned.jpg");
    fs::write(&unknown, []).unwrap();
    hashing.observe(&unknown).unwrap();
    let mov = dir.join("reference.mov");
    let mut data = 36u32.to_be_bytes().to_vec();
    data.extend(b"moov");
    data.extend(28u32.to_be_bytes());
    data.extend(b"dref");
    data.extend([0; 12]);
    data.extend(b"alis");
    data.extend([0; 4]);
    fs::write(&mov, data).unwrap();
    hashing.full(&mov).unwrap();
    let html = app
        .clone()
        .oneshot(Request::get("/volumes").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = String::from_utf8(
        html.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(
        html.contains("Decode failures and read errors (5)"),
        "{html}"
    );
    assert!(html.contains("png (3)") && html.contains("prefixed.JPG"));
    assert!(!html.contains("missing.gif") && !html.contains("not-scanned.jpg"));
    let (status, details) = post(
        &app,
        "/volumes/diagnose",
        "signature=vol:test&extension=mov".into(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(details.contains("external alias"), "{details}");
    let (status, body) = post(
        &app,
        "/volumes/refresh",
        format!(
            "signature=vol:test&folder={}&mode=retry&ignore_apps=on",
            dir.display()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("\"scanned\":3")
            && body.contains("\"recovered\":1")
            && body.contains("\"failed\":2"),
        "{body}"
    );
    assert!(hashing.shallow(&file).unwrap().reused);
    let recovered = hashing.full(&file).unwrap();
    assert!(original.content.image_data.is_some());
    assert_eq!(recovered.content.image_data, original.content.image_data);
    assert_ne!(recovered.content.bytes, original.content.bytes);
    assert!(dedupe2::image_reader::thumbnail_jpeg(&file).is_some());
    assert!(hashing.full(&good).unwrap().reused);
}
