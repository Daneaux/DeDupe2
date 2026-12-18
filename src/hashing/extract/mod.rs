//! Reading file content into digests: the bounded shallow stage and the
//! single-pass full stage.
//!
//! # The image-data stream
//!
//! A file's picture/movie payload with its metadata excluded, so two files
//! that differ only in metadata (Exif/XMP edits, embedded thumbnails) have
//! equal image-data hashes. It is **byte-identical** to what the old
//! `image_reader` extractors produced, so the seahash values stored for
//! ~430,000 files stay valid:
//!
//! - the shallow hash is the old `hash_image_data_status(path, 64 KiB)`
//!   (when that decoded): seahash of the first 64 KiB of
//!   `read_image_data(path, First(64 KiB))`;
//! - the full `image_sea` is the old `hash_image_data_all(path)`;
//! - `bytes_sea` is the old `hash_all_bytes(path)`.
//!
//! Per format (see each submodule): JPEG minus APP1 ([`jpeg`]); PNG `IDAT`
//! data ([`png`]); HEIF primary item / grid tiles ([`heif`]); movie `mdat`
//! / AVI `movi` / M2TS packet payloads ([`movie`], [`riff_avi`]); raws
//! ([`raw`], [`tiff`], [`cr3`], [`crw`]); other rasters as decoded pixels
//! ([`raster`]). The format is chosen by extension, falling back to a
//! content sniff when the extension's parser fails — as before.
//!
//! # Reading
//!
//! Parsers read only headers, with positioned reads ([`source::Src`]); the
//! stream is then described as file extents ([`stream::Source`]). The
//! shallow stage reads the first 64 KiB of those extents. The full stage
//! reads the file once, front to back, hashing the whole file and — when
//! the stream's extents are in file order, which they are for every real
//! file — the image-data stream in the same pass. Exceptions (documented
//! at each): generic rasters are read whole and decoded even for the
//! shallow stage; out-of-order extents (e.g. HEIF tiles stored out of
//! order) are re-read by position after the pass.

mod cr3;
mod crw;
mod heif;
mod jpeg;
mod movie;
mod png;
mod raster;
mod raw;
mod riff_avi;
mod source;
mod stream;
#[cfg(test)]
mod tests;
mod tiff;

use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use super::digest::Digest;
use source::{Fail, Parse, Src};
use stream::{read_into, Sequential, Sink, Source, Stream};

/// Bytes of image data the shallow digest covers.
pub const SHALLOW_PREFIX: usize = 64 * 1024;

/// Largest generic raster (WebP, GIF, BMP …) buffered whole for decoding;
/// larger ones are treated as not decodable.
const RASTER_MAX: u64 = 512 << 20;

/// Result of the shallow stage. Only nominates candidates: equal shallow
/// records mean "possibly identical", different ones mean "definitely not".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ShallowRecord {
    /// `decoded`: seahash of the first [`SHALLOW_PREFIX`] bytes of the
    /// file's image-data stream (metadata excluded) — the old
    /// `hash_image_data_status` value. Not decoded: seahash of the first
    /// [`SHALLOW_PREFIX`] raw bytes of the file.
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
    /// seahash of the whole file (the old `hash_all_bytes`).
    pub bytes_sea: u64,
    /// BLAKE3 of the whole image-data stream (metadata excluded), when the
    /// format was recognized. Two files with equal `image_data` hold the same
    /// picture, even if their metadata differs.
    pub image_data: Option<Digest>,
    /// seahash of the same stream (the old `hash_image_data_all`).
    pub image_sea: Option<u64>,
    /// The shallow record, computed in the same pass. Always equal to what
    /// [`shallow`] returns for the same file.
    pub shallow: ShallowRecord,
}

/// The shallow stage: reads only what it must (headers, then the first
/// [`SHALLOW_PREFIX`] bytes of image data; for unrecognized files the first
/// [`SHALLOW_PREFIX`] raw bytes). Errors only when the file can't be read.
pub fn shallow(path: &Path) -> io::Result<ShallowRecord> {
    shallow_from(open_file(path)?, path)
}

/// The full stage: one pass over the file computes the whole-file digest,
/// the image-data digest and the shallow record.
pub fn full(path: &Path) -> io::Result<FullRecord> {
    full_from(open_file(path)?, path)
}

/// [`shallow`] over any reader; `name` (the file name) only guides format
/// detection by extension. Used by tests to count bytes read.
pub fn shallow_from<R: Read + Seek>(mut reader: R, name: &Path) -> io::Result<ShallowRecord> {
    let len = reader.seek(SeekFrom::End(0))?;
    if buffers_whole(name, len) {
        let buf = read_whole(&mut reader)?;
        let len = buf.len() as u64;
        return shallow_impl(&mut Cursor::new(buf), len, name);
    }
    shallow_impl(&mut reader, len, name)
}

/// [`full`] over any reader.
pub fn full_from<R: Read + Seek>(mut reader: R, name: &Path) -> io::Result<FullRecord> {
    let len = reader.seek(SeekFrom::End(0))?;
    if buffers_whole(name, len) {
        let buf = read_whole(&mut reader)?;
        let len = buf.len() as u64;
        return full_impl(&mut Cursor::new(buf), len, name);
    }
    full_impl(&mut reader, len, name)
}

fn open_file(path: &Path) -> io::Result<File> {
    let file = File::open(path)?;
    if file.metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is a directory", path.display()),
        ));
    }
    Ok(file)
}

/// Generic rasters are decoded from memory: read them whole, once.
fn buffers_whole(name: &Path, len: u64) -> bool {
    ext_kind(name) == Some(Kind::Raster) && len <= RASTER_MAX
}

fn read_whole(reader: &mut (impl Read + Seek)) -> io::Result<Vec<u8>> {
    reader.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf)?;
    Ok(buf)
}

fn to_io(e: Fail) -> io::Error {
    match e {
        Fail::Io(e) => e,
        Fail::Bad => io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "file changed while it was being read",
        ),
    }
}

fn raw_prefix(len: u64) -> Stream {
    Stream::new(Source::Extents(vec![(0, len.min(SHALLOW_PREFIX as u64))]))
}

fn shallow_impl<R: Read + Seek>(
    reader: &mut R,
    len: u64,
    name: &Path,
) -> io::Result<ShallowRecord> {
    let mut src = Src::new(reader, len)?;
    let found = locate(&mut src, name, Stage::Shallow)?;
    let mut sink = Sink::new(SHALLOW_PREFIX as u64, false);
    let stream = found.clone().unwrap_or_else(|| raw_prefix(len));
    read_into(&mut src, &stream, &mut sink).map_err(to_io)?;
    Ok(ShallowRecord {
        hash: sink.sea(),
        decoded: found.is_some(),
    })
}

const PASS_CHUNK: usize = 1 << 20;

fn full_impl<R: Read + Seek>(reader: &mut R, len: u64, name: &Path) -> io::Result<FullRecord> {
    let (found_shallow, found_full) = {
        let mut src = Src::new(reader, len)?;
        let s = locate(&mut src, name, Stage::Shallow)?;
        let f = locate(&mut src, name, Stage::Full)?;
        (s, f)
    };
    let shallow_stream = found_shallow.clone().unwrap_or_else(|| raw_prefix(len));

    let mut shallow_sink = Sink::new(SHALLOW_PREFIX as u64, false);
    let mut image_sink = Sink::new(u64::MAX, true);
    let mut shallow_seq = shallow_stream
        .is_sequential()
        .then(|| Sequential::new(&shallow_stream));
    let mut image_seq = found_full
        .as_ref()
        .filter(|s| s.is_sequential())
        .map(Sequential::new);

    // The single pass.
    let mut bytes = blake3::Hasher::new();
    let mut bytes_sea = Sink::new(u64::MAX, false);
    let mut buf = vec![0u8; PASS_CHUNK];
    let mut pos = 0u64;
    reader.seek(SeekFrom::Start(0))?;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let chunk = &buf[..n];
        bytes.update(chunk);
        bytes_sea.feed(chunk);
        if let Some(seq) = &mut shallow_seq {
            seq.feed(pos, chunk, &mut shallow_sink);
        }
        if let Some(seq) = &mut image_seq {
            seq.feed(pos, chunk, &mut image_sink);
        }
        pos += n as u64;
    }

    // Streams not in file order: positioned reads.
    let shallow_left = shallow_seq.is_none();
    let image_left = found_full.as_ref().filter(|_| image_seq.is_none());
    if shallow_left || image_left.is_some() {
        let mut src = Src::new(reader, len)?;
        if shallow_left {
            read_into(&mut src, &shallow_stream, &mut shallow_sink).map_err(to_io)?;
        }
        if let Some(stream) = image_left {
            read_into(&mut src, stream, &mut image_sink).map_err(to_io)?;
        }
    }

    Ok(FullRecord {
        size: pos,
        bytes: Digest::from_hasher(&bytes),
        bytes_sea: bytes_sea.sea(),
        image_data: found_full.as_ref().and(image_sink.blake()),
        image_sea: found_full.as_ref().map(|_| image_sink.sea()),
        shallow: ShallowRecord {
            hash: shallow_sink.sea(),
            decoded: found_shallow.is_some(),
        },
    })
}

// ------------------------------------------------------------ detection

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Photoshop,
    Jpg,
    Heic,
    Movie,
    Raw,
    Png,
    Raster,
}

#[derive(Debug, Clone, Copy)]
enum Stage {
    /// The old `read_image_data(path, First(64 KiB))`.
    Shallow,
    /// The old `hash_image_data_all(path)`.
    Full,
}

#[derive(Debug, Clone, Copy)]
enum Limit {
    First(u64),
    All,
}

/// The image-data stream for `stage`; `None` when the file isn't
/// recognized. Parser panics are contained and mean "not recognized".
fn locate<R: Read + Seek>(
    src: &mut Src<R>,
    name: &Path,
    stage: Stage,
) -> io::Result<Option<Stream>> {
    let run = || match stage {
        Stage::Shallow => read_image_data(src, name, Limit::First(SHALLOW_PREFIX as u64)),
        Stage::Full => match ext_kind(name) {
            None => Err(Fail::Bad),
            Some(Kind::Movie) => movie::strict(src),
            Some(_) => read_image_data(src, name, Limit::All),
        },
    };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)) {
        Ok(Ok(stream)) => Ok(Some(stream)),
        Ok(Err(Fail::Io(e))) => Err(e),
        Ok(Err(Fail::Bad)) | Err(_) => Ok(None),
    }
}

/// The old `read_image_data_inner`: the extension's parser, then — if it
/// fails — the content-sniffed one when that differs.
fn read_image_data<R: Read + Seek>(src: &mut Src<R>, name: &Path, limit: Limit) -> Parse<Stream> {
    let primary = ext_kind(name);
    if let Some(kind) = primary {
        match dispatch(src, kind, name, limit) {
            Err(Fail::Bad) => {}
            done => return done,
        }
    }
    match sniff(src.head()) {
        Some(kind) if Some(kind) != primary => dispatch(src, kind, name, limit),
        _ => Err(Fail::Bad),
    }
}

fn dispatch<R: Read + Seek>(
    src: &mut Src<R>,
    kind: Kind,
    name: &Path,
    limit: Limit,
) -> Parse<Stream> {
    let stream = match kind {
        Kind::Photoshop => {
            let len = src.len();
            let mut reader = source::SrcReader::new(src);
            let layout = crate::image_reader::photoshop::layout(&mut reader, len);
            if let Some(e) = reader.err.take() {
                return Err(Fail::Io(e));
            }
            Stream::new(Source::Extents(layout.map_err(|_| Fail::Bad)?.ranges))
        }
        Kind::Jpg => jpeg::stream(src)?,
        Kind::Png => png::stream(src)?,
        Kind::Raster => raster::stream(src, name, RASTER_MAX)?,
        Kind::Heic => heif::stream(src)?,
        Kind::Raw => raw::stream(src)?,
        Kind::Movie => movie::capped(
            src,
            match limit {
                Limit::First(n) => n,
                Limit::All => movie::MAX_MOVIE_DATA,
            },
        )?,
    };
    Ok(match limit {
        Limit::First(n) => stream.capped(n),
        Limit::All => stream,
    })
}

/// The old `sniff_file_type`, over the first 32 bytes.
fn sniff(head: &[u8]) -> Option<Kind> {
    let head = &head[..head.len().min(32)];
    if head.len() >= 3 && head[0] == 0xFF && head[1] == 0xD8 {
        return Some(Kind::Jpg);
    }
    if head.len() >= 8 && head[..8] == png::SIGNATURE {
        return Some(Kind::Png);
    }
    if riff_avi::looks_like_avi(head) || movie::looks_like_transport_stream(head) {
        return Some(Kind::Movie);
    }
    if head.len() >= 8 {
        let box_type = &head[4..8];
        if matches!(
            box_type,
            b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"styp" | b"moof"
        ) {
            let heif = head.get(8..12).is_some_and(|b| {
                matches!(
                    b,
                    b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis"
                )
            });
            return Some(if heif { Kind::Heic } else { Kind::Movie });
        }
    }
    if head.len() >= 4 && (&head[..2] == b"II" || &head[..2] == b"MM") && head[2..4] == [0x2A, 0x00]
    {
        return Some(Kind::Raw);
    }
    None
}

/// The old `detect_file_type`.
fn ext_kind(name: &Path) -> Option<Kind> {
    let ext = name.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "heic" | "heif" | "avif" => Some(Kind::Heic),
        e if VIDEO_EXTENSIONS.contains(&e) => Some(Kind::Movie),
        e if RAW_EXTENSIONS.contains(&e) => Some(Kind::Raw),
        "psd" | "psb" => Some(Kind::Photoshop),
        "png" => Some(Kind::Png),
        "jpg" | "jpeg" => Some(Kind::Jpg),
        e if IMAGE_EXTENSIONS.contains(&e) => Some(Kind::Raster),
        _ => None,
    }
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
