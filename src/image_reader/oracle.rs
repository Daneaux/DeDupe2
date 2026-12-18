//! The old image-data extraction and hash functions (test-only): the
//! oracle for `crate::hashing::extract`, which must reproduce every value.

use std::path::Path;

use super::types::{ImageReaderError, ReadLimit};
use super::{contain_decoder_panics, detect_file_type, rescue_kind, FileType};
use super::{heic, jpg, movie, png, raster, raw};

/// Hash the whole file by streaming it into the hasher in fixed-size chunks.
/// Identical to `seahash::hash(&fs::read(path)?)`, but never buffers the file
/// in memory (matters for multi-GB scans during deep compare/re-home).
pub fn hash_all_bytes(path: &Path) -> Result<u64, ImageReaderError> {
    use std::hash::Hasher;
    use std::io::Read;

    let file = std::fs::File::open(path).map_err(|e| ImageReaderError::new(e.to_string()))?;
    let mut hasher = seahash::SeaHasher::new();
    let mut reader = std::io::BufReader::new(file);
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| ImageReaderError::new(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.write(&buf[..n]);
    }
    Ok(hasher.finish())
}

pub fn hash_image_data(path: &Path, limit: ReadLimit) -> Result<u64, ImageReaderError> {
    let data = read_image_data(path, limit)?;
    Ok(seahash::hash(&data))
}

/// Hash the first `n` bytes of a file's encoded image data, falling back to the
/// whole-file hash when the file isn't a recognized image. Decoders may panic
/// on malformed files, so the decode is unwound per file and treated like any
/// other decode failure.
pub fn hash_image_data_n(path: &Path, n: usize) -> u64 {
    hash_image_data_status(path, n).0
}

/// Full encoded-image-data hash for deep scans: complete scan data for stills
/// (metadata-stripped per format), the full raw decode, and the whole uncapped
/// `mdat` payload for movies — streamed, never buffered whole.
pub fn hash_image_data_all(path: &Path) -> Result<u64, ImageReaderError> {
    match detect_file_type(path)? {
        FileType::Movie => movie::hash_mdat(path),
        _ => hash_image_data(path, ReadLimit::All),
    }
}

/// Hash plus whether the decoder actually produced the hash (`true`), or the
/// value came from the raw-bytes fallback because the file could not be
/// decoded (`false` — e.g. malformed or decoder panicked).
pub fn hash_image_data_status(path: &Path, n: usize) -> (u64, bool) {
    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        hash_image_data(path, ReadLimit::First(n))
    }));
    match decoded {
        Ok(Ok(hash)) => (hash, true),
        _ => (hash_all_bytes(path).unwrap_or(0), false),
    }
}

pub(crate) fn read_image_data(path: &Path, limit: ReadLimit) -> Result<Vec<u8>, ImageReaderError> {
    contain_decoder_panics(|| read_image_data_inner(path, limit))
}

fn read_image_data_inner(path: &Path, limit: ReadLimit) -> Result<Vec<u8>, ImageReaderError> {
    let primary = detect_file_type(path);
    let primary_kind = primary.as_ref().ok().copied();
    let first = match primary {
        Ok(kind) => dispatch_image_data(path, kind, limit),
        Err(e) => Err(e),
    };
    match first {
        Ok(data) => Ok(data),
        Err(first_err) => match rescue_kind(path, primary_kind) {
            Some(kind) => dispatch_image_data(path, kind, limit).map_err(|_| first_err),
            None => Err(first_err),
        },
    }
}

fn dispatch_image_data(
    path: &Path,
    kind: FileType,
    limit: ReadLimit,
) -> Result<Vec<u8>, ImageReaderError> {
    match kind {
        FileType::Photoshop => Err(ImageReaderError::new("No legacy Photoshop reader")),
        FileType::Jpg => jpg::image_data(path, limit),
        FileType::Png => png::image_data(path, limit),
        FileType::Raster => raster::image_data(path, limit),
        FileType::Heic => heic::image_data(path, limit),
        FileType::Movie => movie::image_data(path, limit),
        FileType::Raw => raw::image_data(path, limit),
    }
}
