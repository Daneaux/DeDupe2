//! Tests for the public identity API and the volume-id decisions.

use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const NFC_NAME: &str = "Caf\u{e9}.jpg";
const NFD_NAME: &str = "Cafe\u{301}.jpg";

fn canon(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap()
}

fn write(p: &Path, bytes: &[u8]) {
    fs::write(p, bytes).unwrap();
}

/// An `Identity` whose probe returns `id` and counts its calls.
fn counting(id: &'static str) -> (Identity, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let identity = Identity::with_probe(move |_| {
        c.fetch_add(1, Ordering::SeqCst);
        VolumeId::new(id)
    });
    (identity, calls)
}

fn diskutil_works() -> bool {
    cfg!(target_os = "macos")
        && std::process::Command::new("diskutil")
            .args(["info", "/"])
            .output()
            .is_ok_and(|o| o.status.success())
}

fn info(mount: &Path, fstype: &str, source: &str) -> FsInfo {
    FsInfo {
        mount_point: mount.to_path_buf(),
        fstype: fstype.into(),
        source: source.into(),
        fs_root: "/".into(),
        boot: false,
    }
}

// ---- normalize_rel_path -------------------------------------------------

#[test]
fn normalize_plain_paths() {
    let n = |s: &str| normalize_rel_path(Path::new(s));
    assert_eq!(n("").as_deref(), Some(""));
    assert_eq!(n("a").as_deref(), Some("a"));
    assert_eq!(n("a/b/c.jpg").as_deref(), Some("a/b/c.jpg"));
    assert_eq!(n("a/b/").as_deref(), Some("a/b"));
    assert_eq!(n("a//b").as_deref(), Some("a/b"));
    assert_eq!(n(".hidden/...x/..y").as_deref(), Some(".hidden/...x/..y"));
    assert_eq!(
        n("with space/back\\slash").as_deref(),
        Some("with space/back\\slash")
    );
    assert_eq!(
        n("2024/@eaDir/#recycle").as_deref(),
        Some("2024/@eaDir/#recycle")
    );
}

#[test]
fn normalize_rejects_dots_and_roots() {
    for bad in [
        ".", "..", "./a", "a/.", "a/./b", "../a", "a/..", "a/../b", "/", "/a", "/a/b",
    ] {
        assert_eq!(normalize_rel_path(Path::new(bad)), None, "{bad:?}");
    }
}

#[test]
fn normalize_nfd_and_nfc_agree() {
    let nfc = normalize_rel_path(Path::new(&format!("Trips/{NFC_NAME}"))).unwrap();
    let nfd = normalize_rel_path(Path::new(&format!("Trips/{NFD_NAME}"))).unwrap();
    assert_ne!(NFC_NAME, NFD_NAME);
    assert_eq!(nfc, nfd);
    assert_eq!(nfc, format!("Trips/{NFC_NAME}"));
    // Hangul and other decomposable scripts too.
    assert_eq!(
        normalize_rel_path(Path::new("\u{1100}\u{1161}")).as_deref(),
        Some("\u{ac00}")
    );
}

#[cfg(unix)]
#[test]
fn normalize_rejects_non_utf8() {
    use std::os::unix::ffi::OsStrExt;
    let p = Path::new(std::ffi::OsStr::from_bytes(b"a/\xff.jpg"));
    assert_eq!(normalize_rel_path(p), None);
}

// ---- volume id forms (old-cache compatibility) ---------------------------

#[test]
fn local_key_strings_match_old_cache() {
    let uuid = "614DE387-3067-4935-8BE1-AEA17A1564BD";
    assert_eq!(
        vol_key(uuid).as_str(),
        "vol:614DE387-3067-4935-8BE1-AEA17A1564BD"
    );
    assert_eq!(
        mount_key(Path::new("/Volumes/My Disk")).as_str(),
        "mount:/Volumes/My Disk"
    );
    assert_eq!(mount_key(Path::new("/")).as_str(), "mount:/");
    // Same expression as the old cache's `volume_key_from`.
    let old = |m: &Path| format!("mount:{}", m.display());
    for m in [
        "/",
        "/Volumes/X",
        "/Volumes/Caf\u{e9} Photos",
        "/Volumes/Cafe\u{301}",
    ] {
        assert_eq!(mount_key(Path::new(m)).as_str(), old(Path::new(m)));
    }
}

#[test]
fn local_key_boot_rule_matches_old_cache() {
    // Boot: the Data-volume UUID wins and the mount's own is not asked.
    let k = local_volume_key(
        Some("DATA".into()),
        || panic!("must be lazy"),
        Path::new("/"),
    );
    assert_eq!(k.as_str(), "vol:DATA");
    // Not boot (or no Data UUID): the mount's own UUID.
    let k = local_volume_key(None, || Some("SELF".into()), Path::new("/Volumes/Ext"));
    assert_eq!(k.as_str(), "vol:SELF");
    // Neither: the mount point.
    let k = local_volume_key(None, || None, Path::new("/Volumes/Ext"));
    assert_eq!(k.as_str(), "mount:/Volumes/Ext");
}

#[test]
fn volume_id_local_uses_uuid_then_mount_and_ignores_marker() {
    let dir = tempfile::tempdir().unwrap();
    create_share_marker(dir.path()).unwrap();
    let i = info(dir.path(), "apfs", "/dev/disk9s1");
    assert_eq!(
        volume_id_from(&i, false, || Some("ABC".into())).as_str(),
        "vol:ABC"
    );
    assert_eq!(
        volume_id_from(&i, false, || None).as_str(),
        format!("mount:{}", dir.path().display())
    );
}

#[test]
fn volume_id_network_share_with_marker() {
    let dir = tempfile::tempdir().unwrap();
    let id = create_share_marker(dir.path()).unwrap();
    let i = info(
        dir.path(),
        "smbfs",
        "//user@NAS._smb._tcp.local/Photo%20Library",
    );
    let got = volume_id_from(&i, true, || panic!("no diskutil for shares"));
    assert_eq!(got, id);
    assert!(got.as_str().starts_with("share:"));
    assert!(marker::parse_uuid(&got.as_str()["share:".len()..]).is_some());
}

#[test]
fn volume_id_network_share_without_marker() {
    let dir = tempfile::tempdir().unwrap();
    let i = info(
        dir.path(),
        "smbfs",
        "//user@NAS._smb._tcp.local/Photo%20Library",
    );
    let want = "smb://nas._smb._tcp.local/Photo Library";
    assert_eq!(volume_id_from(&i, true, || None).as_str(), want);
    // A garbage marker is ignored (never trusted), the URL is used.
    fs::create_dir(dir.path().join(MARKER_DIR)).unwrap();
    write(&marker::marker_path(dir.path()), b"not a uuid");
    assert_eq!(volume_id_from(&i, true, || None).as_str(), want);
    // Unparseable source: mount point.
    let bad = info(dir.path(), "smbfs", "???");
    assert_eq!(
        volume_id_from(&bad, true, || None).as_str(),
        format!("mount:{}", dir.path().display())
    );
}

#[test]
fn remounted_share_resolves_under_new_name() {
    let root = tempfile::tempdir().unwrap();
    let old = root.path().join("photos");
    let new = root.path().join("photos-1");
    fs::create_dir_all(new.join("2024")).unwrap();
    write(&new.join("2024/a.jpg"), b"x");
    let source = "//guest:@NAS/photos";
    let old_id = volume_id_from(&info(&old, "smbfs", source), true, || None);
    let new_info = info(&new, "smbfs", source);
    let new_id = volume_id_from(&new_info, true, || None);
    assert_eq!(old_id, new_id);
    let mount = Arc::new(Mount::new(0, String::new(), new_info, new_id));
    let file = FileRef {
        volume: old_id,
        rel_path: "2024/a.jpg".into(),
    };
    assert_eq!(pick([mount.clone()], &file), Some(new.join("2024/a.jpg")));
    let other = FileRef {
        volume: VolumeId::new("smb://nas/other"),
        ..file
    };
    assert_eq!(pick([mount], &other), None);
}

#[test]
fn bind_mount_prefix_maps_both_ways() {
    let dir = tempfile::tempdir().unwrap();
    let mp = canon(dir.path());
    let mut i = info(&mp, "ext4", "/dev/sda1");
    i.fs_root = "/photo".into();
    let m = Mount::new(0, String::new(), i.clone(), VolumeId::new("vol:U"));
    assert_eq!(m.rel_of(&mp.join("a/b.jpg"), 0).unwrap(), "photo/a/b.jpg");
    assert_eq!(m.rel_of(&mp, 0).unwrap(), "photo");
    assert_eq!(m.path_for("photo/a/b.jpg"), Some(mp.join("a/b.jpg")));
    assert_eq!(m.path_for("photo"), Some(mp.clone()));
    assert_eq!(m.path_for("photos/x"), None);
    assert_eq!(m.path_for("other/x"), None);
    // Not a `vol:` id: no prefix.
    let m = Mount::new(0, String::new(), i, VolumeId::new("mount:/x"));
    assert_eq!(m.rel_of(&mp.join("a"), 0).unwrap(), "a");
}

// ---- locate ----------------------------------------------------------------

#[test]
fn locate_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.jpg");
    write(&path, b"hello");
    let id = Identity::new();
    let a = id.locate(&path).unwrap();
    assert_eq!(a.path, canon(&path));
    assert_eq!(a.stat.size, 5);
    assert!(a.stat.mtime_ns.is_some());
    assert!(a.file.rel_path.ends_with("/a.jpg"), "{}", a.file.rel_path);
    assert_eq!(
        normalize_rel_path(Path::new(&a.file.rel_path)).as_deref(),
        Some(a.file.rel_path.as_str())
    );
    let v = a.file.volume.as_str();
    assert!(v.starts_with("vol:") || v.starts_with("mount:"), "{v}");
    if diskutil_works() {
        assert!(v.len() > "vol:".len() && v.starts_with("vol:"), "{v}");
    }
    // Stable across calls and across Identity values.
    assert_eq!(id.locate(&path).unwrap(), a);
    assert_eq!(Identity::new().locate(&path).unwrap().file, a.file);
}

#[cfg(target_os = "macos")] // the old cache rule (Linux uses mountinfo)
#[test]
fn locate_rel_path_is_components_below_walk_up_mount() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.jpg");
    write(&path, b"x");
    let located = Identity::new().locate(&path).unwrap();
    let mount = sys::mount_point_of(&located.path, located.stat.dev);
    let old_rel: Vec<String> = located
        .path
        .strip_prefix(&mount)
        .unwrap()
        .components()
        .map(|c| c.as_os_str().to_str().unwrap().nfc().collect())
        .collect();
    assert_eq!(located.file.rel_path, old_rel.join("/"));
}

#[cfg(target_os = "macos")]
#[test]
fn macos_boot_volume_matches_old_key() {
    let id = Identity::new();
    let root = id.locate(Path::new("/")).unwrap();
    let home = id.locate(&std::env::temp_dir()).unwrap();
    // `/` and firmlinked Data paths share one boot key.
    assert_eq!(root.file.volume, home.file.volume);
    if diskutil_works() {
        let data = sys::local_volume_uuid(&FsInfo {
            boot: true,
            ..info(Path::new("/"), "apfs", "")
        })
        .unwrap();
        assert_eq!(root.file.volume, vol_key(&data));
    }
}

#[test]
fn locate_any_spelling_gives_same_ref() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let path = dir.path().join("sub/f.png");
    write(&path, b"x");
    let id = Identity::new();
    let want = id.locate(&path).unwrap();
    let dotted = dir.path().join("sub/./../sub/f.png");
    assert_eq!(id.locate(&dotted).unwrap(), want);
    #[cfg(unix)]
    {
        let link = dir.path().join("link.png");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(id.locate(&link).unwrap(), want);
    }
}

#[test]
fn locate_missing_is_not_found() {
    let dir = tempfile::tempdir().unwrap();
    let err = Identity::new()
        .locate(&dir.path().join("nope"))
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(Identity::new().locate(Path::new("")).is_err());
}

#[test]
fn locate_directory_and_volume_root() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::new();
    let d = id.locate(dir.path()).unwrap();
    assert!(!d.file.rel_path.is_empty());
    let root = id.locate(Path::new("/")).unwrap();
    assert_eq!(root.file.rel_path, "");
    assert_eq!(id.resolve(&root.file), Some(PathBuf::from("/")));
}

#[test]
fn locate_nfd_name_stores_nfc() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(NFD_NAME);
    write(&path, b"x");
    let id = Identity::new();
    let located = id.locate(&path).unwrap();
    assert!(located.file.rel_path.ends_with(&format!("/{NFC_NAME}")));
    assert!(!located.file.rel_path.contains(NFD_NAME));
    assert_eq!(id.name(&dir.path().join(NFC_NAME)).unwrap(), located.file);
    let back = id.resolve(&located.file).unwrap();
    assert!(back.exists(), "{back:?}");
}

// ---- name ------------------------------------------------------------------

#[test]
fn name_of_missing_path_matches_later_locate() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::new();
    let target = dir.path().join("new/deeper/file.heic");
    let named = id.name(&target).unwrap();
    let parent = id.locate(dir.path()).unwrap();
    assert_eq!(named.volume, parent.file.volume);
    assert_eq!(
        named.rel_path,
        format!("{}/new/deeper/file.heic", parent.file.rel_path)
    );
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    write(&target, b"x");
    assert_eq!(id.locate(&target).unwrap().file, named);
    assert_eq!(id.name(&target).unwrap(), named);
}

#[test]
fn name_normalizes_missing_tail() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::new();
    let a = id.name(&dir.path().join(NFD_NAME)).unwrap();
    let b = id.name(&dir.path().join(NFC_NAME)).unwrap();
    assert_eq!(a, b);
}

#[test]
fn name_rejects_dots_in_missing_tail() {
    let dir = tempfile::tempdir().unwrap();
    let id = Identity::new();
    let err = id.name(&dir.path().join("missing/../x")).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    // `..` inside the existing part is resolved by canonicalization.
    fs::create_dir(dir.path().join("real")).unwrap();
    let ok = id.name(&dir.path().join("real/../y")).unwrap();
    assert_eq!(ok, id.name(&dir.path().join("y")).unwrap());
}

#[test]
fn name_relative_path_uses_cwd() {
    let id = Identity::new();
    let cwd = std::env::current_dir().unwrap();
    let rel = Path::new("no-such-file-dedupe2-identity-test");
    assert_eq!(id.name(rel).unwrap(), id.name(&cwd.join(rel)).unwrap());
}

// ---- resolve -----------------------------------------------------------------

#[test]
fn resolve_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("Trips")).unwrap();
    let path = dir.path().join("Trips/b.jpg");
    write(&path, b"x");
    let located = Identity::new().locate(&path).unwrap();
    // A fresh Identity must find the volume by enumerating mounts.
    assert_eq!(Identity::new().resolve(&located.file), Some(canon(&path)));
    let id = Identity::new();
    let again = id.locate(&path).unwrap();
    assert_eq!(id.resolve(&again.file), Some(canon(&path)));
    // A not-yet-existing name resolves to where it would be.
    let named = id.name(&dir.path().join("Trips/new.jpg")).unwrap();
    assert_eq!(
        id.resolve(&named),
        Some(canon(dir.path()).join("Trips/new.jpg"))
    );
}

#[test]
fn resolve_unknown_volume_or_bad_path_is_none() {
    let id = Identity::new();
    let dir = tempfile::tempdir().unwrap();
    let located = id.locate(dir.path()).unwrap();
    let unknown = FileRef {
        volume: VolumeId::new("vol:00000000-0000-0000-0000-000000000000"),
        rel_path: "x".into(),
    };
    assert_eq!(id.resolve(&unknown), None);
    for bad in [
        "../etc/passwd",
        "/etc/passwd",
        "a/./b",
        "a/../b",
        "a/",
        "a//b",
        NFD_NAME,
    ] {
        let f = FileRef {
            volume: located.file.volume.clone(),
            rel_path: bad.into(),
        };
        assert_eq!(id.resolve(&f), None, "{bad:?}");
    }
}

#[test]
fn find_on_disk_matches_other_normalization() {
    let dir = tempfile::tempdir().unwrap();
    let base = canon(dir.path());
    fs::create_dir(base.join(NFD_NAME)).unwrap();
    write(&base.join(NFD_NAME).join("x"), b"x");
    let got = find_on_disk(&base, &format!("{NFC_NAME}/x"));
    assert!(got.exists(), "{got:?}");
    // Missing tails are appended as given.
    assert_eq!(find_on_disk(&base, "no/such"), base.join("no/such"));
    assert_eq!(find_on_disk(&base, ""), base);
}

// ---- memoization and threads ---------------------------------------------------

#[test]
fn probe_runs_once_per_device() {
    let dir = tempfile::tempdir().unwrap();
    for n in ["a", "b", "c"] {
        write(&dir.path().join(n), b"x");
    }
    let (id, calls) = counting("vol:FAKE");
    for n in ["a", "b", "c"] {
        let l = id.locate(&dir.path().join(n)).unwrap();
        assert_eq!(l.file.volume.as_str(), "vol:FAKE");
    }
    id.name(&dir.path().join("d")).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // Resolving a known volume uses the memo.
    let f = id.locate(&dir.path().join("a")).unwrap();
    assert_eq!(id.resolve(&f.file), Some(canon(&dir.path().join("a"))));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    // A fresh Identity probes again.
    let (id2, calls2) = counting("vol:FAKE");
    id2.locate(&dir.path().join("a")).unwrap();
    assert_eq!(calls2.load(Ordering::SeqCst), 1);
}

#[test]
fn identity_is_send_sync_and_parallel_safe() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Identity>();
    let dir = tempfile::tempdir().unwrap();
    let paths: Vec<PathBuf> = (0..16)
        .map(|i| {
            let p = dir.path().join(format!("f{i}"));
            write(&p, b"x");
            p
        })
        .collect();
    let (id, calls) = counting("share:11111111-1111-4111-8111-111111111111");
    let id = Arc::new(id);
    let handles: Vec<_> = paths
        .iter()
        .cloned()
        .map(|p| {
            let id = id.clone();
            std::thread::spawn(move || id.locate(&p).unwrap())
        })
        .collect();
    for (h, p) in handles.into_iter().zip(&paths) {
        let l = h.join().unwrap();
        assert_eq!(l.path, canon(p));
        assert_eq!(id.resolve(&l.file), Some(canon(p)));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

// ---- share marker ----------------------------------------------------------------

#[test]
fn share_marker_create_read_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_share_marker(dir.path()).unwrap(), None);
    let id = create_share_marker(dir.path()).unwrap();
    let uuid = id.as_str().strip_prefix("share:").unwrap();
    assert_eq!(marker::parse_uuid(uuid).as_deref(), Some(uuid));
    assert_eq!(&uuid[14..15], "4");
    let text = fs::read_to_string(marker::marker_path(dir.path())).unwrap();
    assert_eq!(text, format!("{uuid}\n"));
    assert_eq!(create_share_marker(dir.path()).unwrap(), id);
    assert_eq!(read_share_marker(dir.path()).unwrap(), Some(id.clone()));
    // No temp files left behind.
    let names: Vec<_> = fs::read_dir(dir.path().join(MARKER_DIR))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, vec![std::ffi::OsString::from(VOLUME_ID_FILE)]);
    // Another share gets another id.
    let other = tempfile::tempdir().unwrap();
    assert_ne!(create_share_marker(other.path()).unwrap(), id);
}

#[test]
fn share_marker_accepts_foreign_formatting() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(MARKER_DIR)).unwrap();
    write(
        &marker::marker_path(dir.path()),
        b"  123E4567-E89B-42D3-A456-426614174000\r\n",
    );
    let want = VolumeId::new("share:123e4567-e89b-42d3-a456-426614174000");
    assert_eq!(read_share_marker(dir.path()).unwrap(), Some(want.clone()));
    assert_eq!(create_share_marker(dir.path()).unwrap(), want);
}

#[test]
fn share_marker_refuses_garbage() {
    let long = [b'a'; 5000];
    for garbage in [&b"hello"[..], b"", b"\xff\xfe", &long[..]] {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(MARKER_DIR)).unwrap();
        let path = marker::marker_path(dir.path());
        write(&path, garbage);
        let err = read_share_marker(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = create_share_marker(dir.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&path).unwrap(), garbage, "never overwritten");
    }
}

#[test]
fn share_marker_odd_roots() {
    let dir = tempfile::tempdir().unwrap();
    // Missing root.
    assert!(create_share_marker(&dir.path().join("missing")).is_err());
    assert!(!dir.path().join("missing").exists());
    // Root is a file.
    let file = dir.path().join("file");
    write(&file, b"x");
    assert!(create_share_marker(&file).is_err());
    // `.dedupe2` is a file.
    let root = dir.path().join("root");
    fs::create_dir(&root).unwrap();
    write(&root.join(MARKER_DIR), b"x");
    assert!(create_share_marker(&root).is_err());
    assert!(read_share_marker(&root).is_err());
    // `volume-id` is a directory.
    let root2 = dir.path().join("root2");
    fs::create_dir_all(marker::marker_path(&root2)).unwrap();
    assert!(read_share_marker(&root2).is_err());
    assert!(create_share_marker(&root2).is_err());
    assert!(marker::marker_path(&root2).is_dir());
}

#[test]
fn share_marker_concurrent_creators_agree() {
    let dir = tempfile::tempdir().unwrap();
    let root = Arc::new(dir.path().to_path_buf());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let root = root.clone();
            std::thread::spawn(move || create_share_marker(&root).unwrap())
        })
        .collect();
    let ids: Vec<VolumeId> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
    assert_eq!(read_share_marker(&root).unwrap(), Some(ids[0].clone()));
}

// ---- share-rooted identity (with_root) -------------------------------------

/// The same tree at `root`: `2020/a.jpg`, an NFD-named file and a nested
/// folder.
fn share_tree(root: &Path) {
    fs::create_dir_all(root.join("2020/Trip")).unwrap();
    write(&root.join("2020/a.jpg"), b"a");
    write(&root.join("2020").join(NFD_NAME), b"cafe");
    write(&root.join("2020/Trip/b.jpg"), b"b");
}

#[test]
fn share_rooted_identity_names_alike_from_two_mount_points() {
    let dir = tempfile::tempdir().unwrap();
    // "/volume1/photos" on the NAS and "/Volumes/photos" on the Mac: two
    // copies of one tree, plus a symlinked spelling of the first.
    let nas = dir.path().join("volume1/photos");
    let mac = dir.path().join("Volumes/photos");
    share_tree(&nas);
    share_tree(&mac);
    let link = dir.path().join("photos-link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&nas, &link).unwrap();
    #[cfg(not(unix))]
    share_tree(&link);
    let share = create_share_marker(&nas).unwrap();

    let on_nas = Identity::with_root(&nas, share.clone()).unwrap();
    let on_mac = Identity::with_root(&mac, share.clone()).unwrap();
    let via_link = Identity::with_root(&link, share.clone()).unwrap();
    for rel in ["2020/a.jpg", "2020/Trip/b.jpg"] {
        let a = on_nas.locate(&nas.join(rel)).unwrap().file;
        let b = on_mac.locate(&mac.join(rel)).unwrap().file;
        let c = via_link.locate(&link.join(rel)).unwrap().file;
        assert_eq!(a.volume, share);
        assert_eq!(a.rel_path, rel);
        assert_eq!(a, b);
        assert_eq!(a, c);
        // Through the symlink on the NAS side too.
        assert_eq!(on_nas.locate(&link.join(rel)).unwrap().file, a);
    }
    // NFD on disk is stored as NFC, on both sides.
    let nfd_nas = on_nas.locate(&nas.join("2020").join(NFD_NAME)).unwrap();
    let nfd_mac = on_mac.locate(&mac.join("2020").join(NFD_NAME)).unwrap();
    assert_eq!(nfd_nas.file.rel_path, format!("2020/{NFC_NAME}"));
    assert_eq!(nfd_nas.file, nfd_mac.file);
    // The root itself is the volume root.
    assert_eq!(on_nas.locate(&nas).unwrap().file.rel_path, "");

    // Each side resolves a shared name to its own copy (the NFD entry is
    // found; APFS may also accept the NFC spelling directly).
    let resolved = on_mac.resolve(&nfd_nas.file).unwrap();
    assert!(resolved.starts_with(canon(&mac)));
    assert_eq!(fs::read(&resolved).unwrap(), b"cafe");
    assert_eq!(
        on_nas.resolve(&on_mac.locate(&mac.join("2020/a.jpg")).unwrap().file),
        Some(canon(&nas.join("2020/a.jpg")))
    );
    // Names of missing files agree with a later locate.
    let named = on_mac.name(&mac.join("2021/new.jpg")).unwrap();
    assert_eq!(named.volume, share);
    assert_eq!(named.rel_path, "2021/new.jpg");
    // The volume root is the bound folder.
    assert_eq!(
        on_mac.volume_root(&mac.join("2020/a.jpg")).unwrap(),
        Some((share.clone(), canon(&mac)))
    );
}

#[test]
fn share_rooted_identity_leaves_other_paths_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("share");
    share_tree(&root);
    let outside = dir.path().join("outside.jpg");
    write(&outside, b"o");
    // A sibling whose name extends the root's is not under it.
    let sibling = dir.path().join("share2");
    fs::create_dir(&sibling).unwrap();
    write(&sibling.join("s.jpg"), b"s");
    let share = VolumeId::new("share:123e4567-e89b-42d3-a456-426614174000");
    let bound = Identity::with_root(&root, share.clone()).unwrap();
    let plain = Identity::new();
    for p in [&outside, &sibling.join("s.jpg")] {
        let got = bound.locate(p).unwrap().file;
        assert_ne!(got.volume, share);
        assert_eq!(got, plain.locate(p).unwrap().file);
        assert_eq!(bound.name(p).unwrap(), plain.name(p).unwrap());
    }
    // Errors: a missing root, a file as root.
    assert!(Identity::with_root(&dir.path().join("missing"), share.clone()).is_err());
    assert!(Identity::with_root(&outside, share).is_err());
}

#[test]
fn nested_bound_roots_deepest_wins() {
    let dir = tempfile::tempdir().unwrap();
    share_tree(dir.path());
    let outer = VolumeId::new("share:00000000-0000-4000-8000-000000000001");
    let inner = VolumeId::new("share:00000000-0000-4000-8000-000000000002");
    let mut id = Identity::with_root(dir.path(), outer.clone()).unwrap();
    id.bind_root(&dir.path().join("2020/Trip"), inner.clone())
        .unwrap();
    let b = id.locate(&dir.path().join("2020/Trip/b.jpg")).unwrap().file;
    assert_eq!((b.volume, b.rel_path.as_str()), (inner, "b.jpg"));
    let a = id.locate(&dir.path().join("2020/a.jpg")).unwrap().file;
    assert_eq!((a.volume, a.rel_path.as_str()), (outer, "2020/a.jpg"));
}

#[test]
fn smb_mount_with_marker_is_share_rooted_at_the_mount_point() {
    // What the Mac sees for `/Volumes/photos` over SMB: the probe reads the
    // marker at the mount point, and relative paths start there.
    let dir = tempfile::tempdir().unwrap();
    let mp = canon(dir.path());
    share_tree(&mp);
    let share = create_share_marker(&mp).unwrap();
    let i = info(&mp, "smbfs", "//user@nas.local/photos");
    let volume = volume_id_from(&i, true, || panic!("no diskutil for shares"));
    assert_eq!(volume, share);
    let m = Mount::new(0, String::new(), i, volume);
    assert_eq!(m.prefix, "", "share ids never carry a bind-mount prefix");
    assert_eq!(m.rel_of(&mp.join("2020/a.jpg"), 0).unwrap(), "2020/a.jpg");
    assert_eq!(m.path_for("2020/a.jpg"), Some(mp.join("2020/a.jpg")));

    // The same through a whole Identity whose probe fakes the share: the
    // volume root is the mount point the probe saw.
    let probed = Identity::with_probe(move |_| share.clone());
    let (id, root) = probed.volume_root(&mp.join("2020/a.jpg")).unwrap().unwrap();
    assert!(id.as_str().starts_with("share:"));
    let rel = probed.locate(&mp.join("2020/a.jpg")).unwrap().file.rel_path;
    assert_eq!(root.join(&rel), mp.join("2020/a.jpg"));
}
