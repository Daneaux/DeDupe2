#[cfg(test)]
mod bytes;
mod heic;
#[cfg(test)]
mod isobmff;
mod jpg;
pub(crate) use jpg::{is_wrapped_jpeg, wrapped_jpeg_start};
mod movie;
mod phash;
pub(crate) mod photoshop;
mod png;
mod raster;
mod raw;
mod thumb;
mod types;

use std::path::{Path, PathBuf};

use walkdir::WalkDir;

pub use phash::{
    distance, distance_of, gradient_hash_of, lossy_kind, mean_chroma, phash, phash_of, Phash,
    DHASH_SIMILAR_MAX_DISTANCE, SIMILAR_MAX_DISTANCE,
};
pub use thumb::thumbnail_jpeg;
#[cfg(test)]
pub(crate) use types::ReadLimit;
pub use types::{ImageData, ImageReaderError, PixelData};

/// The old image-data extraction and hash functions. Production code
/// identifies files only through [`crate::hashing`]; these stay compiled
/// for tests, where they are the oracle the hashing extractors must match.
#[cfg(test)]
pub(crate) mod oracle;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileType {
    Photoshop,
    Jpg,
    Heic,
    Movie,
    Raw,
    Png,
    Raster,
}

pub fn read_image(path: &Path) -> Result<ImageData, ImageReaderError> {
    contain_decoder_panics(|| read_image_inner(path))
}

/// Decoders are third-party code and can panic on malformed files (rawler in
/// particular). A panic must never escape as an unreadable file: catch it and
/// report a normal decode error so scans keep going.
fn contain_decoder_panics<T>(
    decode: impl FnOnce() -> Result<T, ImageReaderError>,
) -> Result<T, ImageReaderError> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(decode)) {
        Ok(result) => result,
        Err(_) => Err(ImageReaderError::new(
            "decoder panicked on a malformed file",
        )),
    }
}

fn read_image_inner(path: &Path) -> Result<ImageData, ImageReaderError> {
    let primary = detect_file_type(path);
    let primary_kind = primary.as_ref().ok().copied();
    let first = match primary {
        Ok(kind) => dispatch_read_image(path, kind),
        Err(e) => Err(e),
    };
    match first {
        Ok(data) => Ok(data),
        Err(first_err) => match rescue_kind(path, primary_kind) {
            Some(kind) => dispatch_read_image(path, kind).map_err(|_| first_err),
            None => Err(first_err),
        },
    }
}

fn dispatch_read_image(path: &Path, kind: FileType) -> Result<ImageData, ImageReaderError> {
    match kind {
        FileType::Photoshop => photoshop::decode(path),
        FileType::Jpg => jpg::decode(path),
        FileType::Png => png::decode(path),
        FileType::Raster => raster::decode(path),
        FileType::Heic => heic::decode(path),
        FileType::Movie => movie::decode(path),
        FileType::Raw => raw::decode(path),
    }
}

/// The extension's decoder failed — the file may be mislabeled (a PNG named
/// .JPG, a JPEG named .MOV, an M2TS named .MOV ...). Sniff the content and
/// only when it disagrees with the extension try the matching decoder.
fn rescue_kind(path: &Path, primary: Option<FileType>) -> Option<FileType> {
    let sniffed = sniff_file_type(path)?;
    if primary == Some(sniffed) {
        None
    } else {
        Some(sniffed)
    }
}

/// Content-based type detection from the file's first bytes, used only when
/// the extension-driven decoder has already failed.
fn sniff_file_type(path: &Path) -> Option<FileType> {
    use std::io::Read;

    let mut head = [0u8; 32];
    let mut f = std::fs::File::open(path).ok()?;
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(read) => n += read,
            Err(_) => return None,
        }
    }
    let head = &head[..n];

    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 {
        return Some(FileType::Jpg);
    }
    if head.len() >= 8 && head[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(FileType::Png);
    }
    if movie::looks_like_riff_avi(head) {
        return Some(FileType::Movie);
    }
    if movie::looks_like_transport_stream(head) {
        return Some(FileType::Movie);
    }
    // ISO base media boxes: 4-byte size, then a known box type.
    if head.len() >= 8 {
        let box_type = &head[4..8];
        if matches!(
            box_type,
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"styp" | b"moof"
        ) {
            let brand = head.get(8..12);
            let heic_brand = brand
                .map(|b| {
                    matches!(
                        b,
                        b"heic"
                            | b"heix"
                            | b"hevc"
                            | b"hevx"
                            | b"mif1"
                            | b"msf1"
                            | b"avif"
                            | b"avis"
                    )
                })
                .unwrap_or(false);
            return Some(if heic_brand {
                FileType::Heic
            } else {
                FileType::Movie
            });
        }
    }
    if head.len() >= 4 && (&head[..2] == b"II" || &head[..2] == b"MM") && head[2..4] == [0x2A, 0x00]
    {
        return Some(FileType::Raw);
    }
    None
}

fn detect_file_type(path: &Path) -> Result<FileType, ImageReaderError> {
    match extension_of(path) {
        Some(ext) => match ext.as_str() {
            "heic" | "heif" | "avif" => Ok(FileType::Heic),
            e if VIDEO_EXTENSIONS.contains(&e) => Ok(FileType::Movie),
            e if RAW_EXTENSIONS.contains(&e) => Ok(FileType::Raw),
            "psd" | "psb" => Ok(FileType::Photoshop),
            "png" => Ok(FileType::Png),
            "jpg" | "jpeg" => Ok(FileType::Jpg),
            e if IMAGE_EXTENSIONS.contains(&e) => Ok(FileType::Raster),
            _ => Err(ImageReaderError::new(format!(
                "unsupported file type: .{ext}"
            ))),
        },
        None => Err(ImageReaderError::new("file has no extension")),
    }
}

/// Folders no media walk enters (matched case-insensitively by name,
/// anywhere below the walked root):
/// - `@eaDir`: Synology's thumbnails and index data, which would otherwise
///   look like thousands of extra photos;
/// - `#recycle` and `#snapshot`: Synology's recycle bin and snapshots;
/// - `.dedupe2`: DeDupe2's own share folder (marker and hash database);
/// - macOS Spotlight indexes and Trash folders.
pub const SKIPPED_DIRS: &[&str] = &[
    "@eaDir",
    "#recycle",
    "#snapshot",
    ".dedupe2",
    ".Spotlight-V100",
    ".Trashes",
    ".Trash",
];

pub(crate) fn skipped_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| SKIPPED_DIRS.iter().any(|s| s.eq_ignore_ascii_case(name)))
}

/// Whether a walk should skip this entry and everything below it: a folder
/// named in [`SKIPPED_DIRS`]. The walked root itself is never skipped.
pub fn is_skipped_dir(entry: &walkdir::DirEntry) -> bool {
    entry.depth() > 0 && entry.file_type().is_dir() && skipped_name(entry.file_name())
}

/// Per-scan choices. Never store these globally: scans can run concurrently.
#[derive(Clone, Copy, Default, Debug, serde::Deserialize)]
pub(crate) struct ScanOptions {
    #[serde(default, deserialize_with = "scan_flag")]
    pub refresh: bool,
    #[serde(default, deserialize_with = "scan_flag")]
    pub ignore_libraries: bool,
    #[serde(default, deserialize_with = "scan_flag")]
    pub ignore_apps: bool,
}

// Flattened URL-encoded forms supply strings for checkbox values.
fn scan_flag<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    match <String as serde::Deserialize>::deserialize(d)?.as_str() {
        "true" | "on" => Ok(true),
        "false" => Ok(false),
        _ => Err(serde::de::Error::custom("Invalid scan option")),
    }
}

impl ScanOptions {
    pub fn excludes_dir(self, dir: &Path) -> bool {
        let Some(name) = dir.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        let ext = dir.extension().and_then(|e| e.to_str()).unwrap_or("");
        (self.ignore_apps && ext.eq_ignore_ascii_case("app"))
            || (self.ignore_libraries
                && (ext.eq_ignore_ascii_case("photoslibrary")
                    || ext.eq_ignore_ascii_case("photolibrary")
                    || ext.eq_ignore_ascii_case("iphotolibrary")
                    || ext.eq_ignore_ascii_case("migratedphotolibrary")
                    || name.eq_ignore_ascii_case("iPhoto Library")))
    }

    pub fn excludes_tree(self, path: &Path) -> bool {
        (self.ignore_apps || self.ignore_libraries)
            && path.ancestors().any(|p| self.excludes_dir(p))
    }
}

/// Recursively list every supported image/video file under `dir`, sorted.
/// The single definition of "what counts as media" for scans and transfers.
/// Folders in [`SKIPPED_DIRS`] are not entered.
pub fn collect_image_files(dir: &Path) -> Result<Vec<PathBuf>, ImageReaderError> {
    collect_filtered(dir, ScanOptions::default())
}

pub(crate) fn collect_filtered(
    dir: &Path,
    options: ScanOptions,
) -> Result<Vec<PathBuf>, ImageReaderError> {
    let mut out = Vec::new();
    if options.excludes_tree(dir) {
        return Ok(out);
    }
    for entry in WalkDir::new(dir).into_iter().filter_entry(|e| {
        !is_skipped_dir(e) && !(e.file_type().is_dir() && options.excludes_dir(e.path()))
    }) {
        // A tree can change while a long scan runs (a folder renamed or a
        // file deleted mid-walk). Skipping the unreadable entry keeps the
        // rest of the scan useful instead of aborting after minutes of work;
        // genuinely bad roots are rejected up front by the handlers.
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                tracing::debug!("skipping unreadable path during scan: {e}");
                continue;
            }
        };
        if entry.file_type().is_file() && is_supported_image(entry.path()) {
            out.push(entry.into_path());
        }
    }
    out.sort();
    Ok(out)
}

/// Whether a path names a video (has a video extension).
pub fn is_video(path: &Path) -> bool {
    matches!(
        extension_of(path).as_deref(),
        Some(e) if VIDEO_EXTENSIONS.contains(&e)
    )
}

/// Whether a path has a supported image extension (jpeg/heic/raw/etc.), and so
/// should be considered during duplicate scanning and merging.
pub fn is_supported_image(path: &Path) -> bool {
    match extension_of(path) {
        Some(ext) => {
            matches!(ext.as_str(), "psd" | "psb" | "heic")
                || ext == "heif"
                || RAW_EXTENSIONS.contains(&ext.as_str())
                || IMAGE_EXTENSIONS.contains(&ext.as_str())
                || VIDEO_EXTENSIONS.contains(&ext.as_str())
        }
        None => false,
    }
}

fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
}

const RAW_EXTENSIONS: &[&str] = &[
    "cr2", "cr3", "crw", "nef", "nrw", "arw", "srf", "sr2", "rw2", "orf", "pef", "raf", "dng",
    "srw", "x3f", "iiq", "erf", "3fr", "kdc", "dcr", "dcs", "mef", "mos", "mrw", "raw", "rwl",
    "fff", "bay", "ari", "tif", "tiff",
];

const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "ico", "pnm", "pbm", "pgm", "ppm", "pam", "qoi",
    "avif", "hdr", "exr", "ff",
];

const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "mts", "m2ts", "avi"];
