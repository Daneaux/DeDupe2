//! Reading file content into digests: the bounded shallow stage and the
//! single-pass full stage.
//!
//! SKELETON (WP1 phase 1): types and signatures are final; bodies marked
//! `todo!()` are implemented by the extraction work package.

use std::io::{self, Read, Seek};
use std::path::Path;

use super::digest::Digest;

/// Bytes of image data the shallow digest covers.
pub const SHALLOW_PREFIX: usize = 64 * 1024;

/// Result of the shallow stage. Only nominates candidates: equal shallow
/// records mean "possibly identical", different ones mean "definitely not".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShallowRecord {
    /// `decoded`: 64-bit hash of the first [`SHALLOW_PREFIX`] bytes of the
    /// file's image-data stream (metadata excluded). Not decoded: of the
    /// first [`SHALLOW_PREFIX`] raw bytes of the file.
    pub hash: u64,
    /// Whether the format was recognized and its image data located.
    pub decoded: bool,
}

/// Result of the full stage: every byte read exactly once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FullRecord {
    pub size: u64,
    /// BLAKE3 of the whole file.
    pub bytes: Digest,
    /// Legacy-compatible 64-bit seahash of the whole file.
    pub bytes_sea: u64,
    /// BLAKE3 of the whole image-data stream (metadata excluded), when the
    /// format was recognized. Two files with equal `image_data` hold the same
    /// picture, even if their metadata differs.
    pub image_data: Option<Digest>,
    /// Legacy-compatible 64-bit seahash of the image-data stream.
    pub image_sea: Option<u64>,
    /// The shallow record, computed in the same pass. Always equal to what
    /// [`shallow`] returns for the same file.
    pub shallow: ShallowRecord,
}

/// The shallow stage: reads only what it must (headers, then the first
/// [`SHALLOW_PREFIX`] bytes of image data; for unrecognized files the first
/// [`SHALLOW_PREFIX`] raw bytes). Errors only when the file can't be read.
pub fn shallow(path: &Path) -> io::Result<ShallowRecord> {
    let _ = path;
    todo!("extraction WP")
}

/// The full stage: one pass over the file computes the whole-file digest,
/// the image-data digest and the shallow record.
pub fn full(path: &Path) -> io::Result<FullRecord> {
    let _ = path;
    todo!("extraction WP")
}

/// [`shallow`] over any reader; `name` (the file name) only guides format
/// detection by extension. Used by tests to count bytes read.
pub fn shallow_from<R: Read + Seek>(reader: R, name: &Path) -> io::Result<ShallowRecord> {
    let _ = (reader, name);
    todo!("extraction WP")
}

/// [`full`] over any reader.
pub fn full_from<R: Read + Seek>(reader: R, name: &Path) -> io::Result<FullRecord> {
    let _ = (reader, name);
    todo!("extraction WP")
}
