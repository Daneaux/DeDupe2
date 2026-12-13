//! The `.dedupe2/volume-id` share marker and the UUIDs it holds.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{VolumeId, MARKER_DIR, VOLUME_ID_FILE};

/// Larger marker files are not ours.
const MAX_MARKER_LEN: u64 = 1024;

/// `<root>/.dedupe2/volume-id`.
pub(super) fn marker_path(root: &Path) -> PathBuf {
    root.join(MARKER_DIR).join(VOLUME_ID_FILE)
}

/// Canonical (lowercase, hyphenated) form of a UUID string, or `None` if
/// `s` isn't one. Surrounding whitespace is allowed; braces, `urn:` prefixes
/// and un-hyphenated forms are not.
pub(super) fn parse_uuid(s: &str) -> Option<String> {
    let s = s.trim();
    let b = s.as_bytes();
    if b.len() != 36 {
        return None;
    }
    for (i, c) in b.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        };
        if !ok {
            return None;
        }
    }
    Some(s.to_ascii_lowercase())
}

/// The share id in `<root>/.dedupe2/volume-id`: `Ok(None)` when there is no
/// marker, an `InvalidData` error when the file exists but doesn't hold a
/// UUID, other errors when it can't be read.
pub fn read_share_marker(root: &Path) -> io::Result<Option<VolumeId>> {
    let path = marker_path(root);
    let file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(MAX_MARKER_LEN + 1).read_to_end(&mut bytes)?;
    let uuid = std::str::from_utf8(&bytes)
        .ok()
        .filter(|_| bytes.len() as u64 <= MAX_MARKER_LEN)
        .and_then(parse_uuid)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} does not hold a UUID", path.display()),
            )
        })?;
    Ok(Some(VolumeId::new(format!("share:{uuid}"))))
}

/// See [`super::create_share_marker`].
pub(super) fn create_share_marker(root: &Path) -> io::Result<VolumeId> {
    match read_share_marker(root) {
        Ok(Some(id)) => return Ok(id),
        Ok(None) => {}
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("refusing to overwrite share marker: {e}"),
            ))
        }
    }
    if !fs::metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a folder", root.display()),
        ));
    }
    let dir = root.join(MARKER_DIR);
    match fs::create_dir(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => {}
        Err(e) => return Err(e),
    }
    let target = marker_path(root);
    let tmp = dir.join(format!(
        ".{VOLUME_ID_FILE}.{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let written = write_new(&tmp, &format!("{}\n", random_uuid())).and_then(|()| {
        // Prefer a no-replace link, so a concurrent creator's id survives;
        // fall back to rename where the filesystem has no hard links.
        match fs::hard_link(&tmp, &target) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) if !target.exists() => fs::rename(&tmp, &target),
            Err(e) => Err(e),
        }
    });
    let _ = fs::remove_file(&tmp);
    written?;
    read_share_marker(root)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} vanished after writing", target.display()),
        )
    })
}

fn write_new(path: &Path, text: &str) -> io::Result<()> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh random (version 4) UUID, lowercase and hyphenated.
pub(super) fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    let from_os = fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if from_os.is_err() {
        bytes = fallback_random_bytes();
    }
    format_uuid_v4(bytes)
}

/// Unpredictable-enough bytes without an OS random source: BLAKE3 of the
/// time, pid, a counter and a stack address.
pub(super) fn fallback_random_bytes() -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    h.update(&now.to_le_bytes());
    h.update(&std::process::id().to_le_bytes());
    h.update(&COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let local = 0u8;
    h.update(&(std::ptr::addr_of!(local) as usize).to_le_bytes());
    h.update(format!("{:?}", std::thread::current().id()).as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

pub(super) fn format_uuid_v4(mut b: [u8; 16]) -> String {
    b[6] = (b[6] & 0x0f) | 0x40; // version 4
    b[8] = (b[8] & 0x3f) | 0x80; // RFC 4122 variant
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_v4(u: &str) -> bool {
        parse_uuid(u).as_deref() == Some(u)
            && &u[14..15] == "4"
            && matches!(&u[19..20], "8" | "9" | "a" | "b")
    }

    #[test]
    fn parse_uuid_accepts_canonical_forms() {
        let u = "123e4567-e89b-42d3-a456-426614174000";
        assert_eq!(parse_uuid(u).as_deref(), Some(u));
        assert_eq!(parse_uuid(&u.to_uppercase()).as_deref(), Some(u));
        assert_eq!(parse_uuid(&format!("  {u}\n")).as_deref(), Some(u));
        assert_eq!(parse_uuid(&format!("{u}\r\n")).as_deref(), Some(u));
        // Any version is accepted (another tool may write the marker).
        assert!(parse_uuid("614DE387-3067-1935-0BE1-AEA17A1564BD").is_some());
    }

    #[test]
    fn parse_uuid_rejects_garbage() {
        for bad in [
            "",
            "hello",
            "123e4567e89b42d3a456426614174000",
            "{123e4567-e89b-42d3-a456-426614174000}",
            "urn:uuid:123e4567-e89b-42d3-a456-426614174000",
            "123e4567-e89b-42d3-a456-42661417400",
            "123e4567-e89b-42d3-a456-4266141740000",
            "123e4567-e89b-42d3-a456_426614174000",
            "g23e4567-e89b-42d3-a456-426614174000",
            "123e4567-e89b-42d3-a456-426614174000 extra",
            "123e4567-e89b-42d3-a456-42661417400é",
        ] {
            assert_eq!(parse_uuid(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn random_uuids_are_v4_and_distinct() {
        let a = random_uuid();
        let b = random_uuid();
        assert!(is_v4(&a), "{a}");
        assert!(is_v4(&b), "{b}");
        assert_ne!(a, b);
    }

    #[test]
    fn fallback_generator_is_valid_and_distinct() {
        let a = format_uuid_v4(fallback_random_bytes());
        let b = format_uuid_v4(fallback_random_bytes());
        assert!(is_v4(&a), "{a}");
        assert_ne!(a, b);
        assert!(is_v4(&format_uuid_v4([0; 16])));
        assert!(is_v4(&format_uuid_v4([0xff; 16])));
    }
}
