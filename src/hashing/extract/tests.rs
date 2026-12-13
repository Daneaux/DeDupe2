//! Tests for the extractors. The old `image_reader` hash functions are the
//! oracle: every value here must equal what they computed, so the existing
//! cache stays valid.

use std::cell::Cell;
use std::fs;
use std::hash::Hasher;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::*;
use crate::hashing::digest::file_digest;
use crate::image_reader::oracle as old;

const K64: u64 = SHALLOW_PREFIX as u64;
/// Per-format header budget: bytes the shallow stage may read beyond the
/// 64 KiB of image data (headers, IFDs, `meta`/`moov`, the sniffing head),
/// and the full stage beyond one read of the file. Measured worst case is
/// well under this (see `reading_budgets_hold_for_every_fixture`).
const HEADER_BUDGET: u64 = 256 * 1024;

// ------------------------------------------------------------ helpers

/// Counts the bytes delivered by `read`.
struct CountingReader<R> {
    inner: R,
    count: Rc<Cell<u64>>,
}

impl<R> CountingReader<R> {
    fn new(inner: R) -> (Self, Rc<Cell<u64>>) {
        let count = Rc::new(Cell::new(0));
        (
            Self {
                inner,
                count: count.clone(),
            },
            count,
        )
    }
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.set(self.count.get() + n as u64);
        Ok(n)
    }
}

impl<R: Seek> Seek for CountingReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// A reader that fails on every read.
struct FailingReader;

impl Read for FailingReader {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other("disk on fire"))
    }
}

impl Seek for FailingReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        Ok(match pos {
            SeekFrom::Start(p) => p,
            _ => 1_000_000,
        })
    }
}

fn measure_shallow(path: &Path) -> (ShallowRecord, u64) {
    let (r, count) = CountingReader::new(fs::File::open(path).unwrap());
    let rec = shallow_from(r, path).unwrap();
    (rec, count.get())
}

fn measure_full(path: &Path) -> (FullRecord, u64) {
    let (r, count) = CountingReader::new(fs::File::open(path).unwrap());
    let rec = full_from(r, path).unwrap();
    (rec, count.get())
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/TestImages")
}

fn fixture(rel: &str) -> PathBuf {
    fixture_dir().join(rel)
}

/// Every file under tests/TestImages.
fn all_fixtures() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = walkdir::WalkDir::new(fixture_dir())
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_file())
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.into_path())
        .collect();
    out.sort();
    out
}

/// Pairs that differ only in metadata.
const METADATA_PAIRS: &[(&str, &str)] = &[
    ("jpg-exif-mod/image1.JPG", "jpg-exif-mod/image1-exif.JPG"),
    ("HEIC-exif-mod/heic1.HEIC", "HEIC-exif-mod/heic1-copy.heic"),
    ("mov/test.MOV", "mov/test_exif.MOV"),
    ("raw-exif-mod/raw_cr2.CR2", "raw-exif-mod/raw_cr2-exif.CR2"),
    ("raw-exif-mod/raw_cr3.CR3", "raw-exif-mod/raw_cr3-exif.CR3"),
    ("raw-exif-mod/raw_crw.CRW", "raw-exif-mod/raw_crw-exif.CRW"),
    ("raw-exif-mod/raw_orf.ORF", "raw-exif-mod/raw_orf-exif.ORF"),
    ("raw-exif-mod/raw_raf.RAF", "raw-exif-mod/raw_raf-exif.RAF"),
    ("raw-exif-mod/raw_rw2.RW2", "raw-exif-mod/raw_rw2-exif.rw2"),
    (
        "raw-exif-mod/raw_tiff.tif",
        "raw-exif-mod/raw_tiff-exif.tif",
    ),
];

fn sea(bytes: &[u8]) -> u64 {
    seahash::hash(bytes)
}

/// The image-data stream of `path` for `stage`.
fn stream_of(path: &Path, stage: Stage) -> Option<Stream> {
    let mut f = fs::File::open(path).unwrap();
    let len = f.metadata().unwrap().len();
    let mut src = Src::new(&mut f, len).unwrap();
    locate(&mut src, path, stage).unwrap()
}

/// The new records for `path` must equal the old functions' values.
fn assert_matches_oracle(path: &Path) {
    let what = path.display();
    let shallow_rec = shallow(path).unwrap();
    let full_rec = full(path).unwrap();
    let (old_hash, old_decoded) = old::hash_image_data_status(path, SHALLOW_PREFIX);

    assert_eq!(shallow_rec.decoded, old_decoded, "decoded flag: {what}");
    if old_decoded {
        assert_eq!(shallow_rec.hash, old_hash, "shallow hash: {what}");
    } else {
        let bytes = fs::read(path).unwrap();
        let head = &bytes[..bytes.len().min(SHALLOW_PREFIX)];
        assert_eq!(shallow_rec.hash, sea(head), "raw shallow hash: {what}");
    }
    assert_eq!(
        full_rec.shallow, shallow_rec,
        "full.shallow == shallow: {what}"
    );
    assert_eq!(
        full_rec.bytes_sea,
        old::hash_all_bytes(path).unwrap(),
        "bytes_sea: {what}"
    );
    assert_eq!(
        full_rec.image_sea,
        old::hash_image_data_all(path).ok(),
        "image_sea: {what}"
    );
    assert_eq!(full_rec.image_data.is_some(), full_rec.image_sea.is_some());
    assert_eq!(full_rec.bytes, file_digest(path).unwrap(), "bytes: {what}");
    assert_eq!(
        full_rec.size,
        fs::metadata(path).unwrap().len(),
        "size: {what}"
    );
}

fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, bytes).unwrap();
    p
}

/// A copy of `path` named `name` with byte `at` xor-ed with `mask`.
fn flipped(dir: &Path, path: &Path, name: &str, at: u64, mask: u8) -> PathBuf {
    let mut bytes = fs::read(path).unwrap();
    bytes[at as usize] ^= mask;
    write(dir, name, &bytes)
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

/// Deterministic pseudo-random bytes.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

// ------------------------------------------------------------ fixtures

#[test]
fn fixtures_are_present() {
    let all = all_fixtures();
    assert!(all.len() >= 22, "{all:?}");
}

#[test]
fn every_fixture_matches_the_old_hashes() {
    for path in all_fixtures() {
        assert_matches_oracle(&path);
    }
}

#[test]
fn every_fixture_is_recognized() {
    for path in all_fixtures() {
        let full_rec = full(&path).unwrap();
        assert!(full_rec.shallow.decoded, "{}", path.display());
        assert!(full_rec.image_sea.is_some(), "{}", path.display());
    }
}

#[test]
fn metadata_only_pairs_have_equal_image_data_and_different_bytes() {
    for (a, b) in METADATA_PAIRS {
        let (a, b) = (fixture(a), fixture(b));
        let (fa, fb) = (full(&a).unwrap(), full(&b).unwrap());
        assert_eq!(fa.image_data, fb.image_data, "{}", a.display());
        assert_eq!(fa.image_sea, fb.image_sea, "{}", a.display());
        assert!(fa.image_data.is_some());
        assert_eq!(fa.shallow, fb.shallow, "{}", a.display());
        assert_eq!(shallow(&a).unwrap(), shallow(&b).unwrap());
        assert_ne!(fa.bytes, fb.bytes, "{}", a.display());
        assert_ne!(fa.bytes_sea, fb.bytes_sea, "{}", a.display());
    }
}

#[test]
fn reencoded_jpeg_pair_is_not_a_duplicate() {
    // Same scene, re-encoded: the scan data differs, as the old hashes said.
    let a = full(&fixture("jpg-dupe-diff-size/IMG_2571.jpg")).unwrap();
    let b = full(&fixture("jpg-dupe-diff-size/IMG_2571-2.jpg")).unwrap();
    assert!(a.shallow.decoded && b.shallow.decoded);
    assert_ne!(a.image_data, b.image_data);
    assert_ne!(a.image_sea, b.image_sea);
    assert_ne!(a.shallow, b.shallow);
}

#[test]
fn reading_budgets_hold_for_every_fixture() {
    for path in all_fixtures() {
        let size = fs::metadata(&path).unwrap().len();
        let (s, s_read) = measure_shallow(&path);
        let (f, f_read) = measure_full(&path);
        eprintln!(
            "{:<40} size {:>9}  shallow read {:>7}  full read {:>9} (+{})",
            file_name(&path),
            size,
            s_read,
            f_read,
            f_read - size
        );
        assert_eq!(f.shallow, s);
        assert!(
            s_read <= size.min(K64 + HEADER_BUDGET),
            "shallow read {s_read} of {}",
            path.display()
        );
        assert!(
            f_read <= size + HEADER_BUDGET,
            "full read {f_read} of {}",
            path.display()
        );
    }
}

#[test]
fn image_data_lookalikes_share_the_shallow_record_only() {
    let dir = tempfile::tempdir().unwrap();
    for path in all_fixtures() {
        let Some(stream) = stream_of(&path, Stage::Full) else {
            panic!("{} not recognized", path.display());
        };
        // A byte well past the first 64 KiB of the stream.
        let at = match &stream.source {
            Source::Extents(list) => {
                let (off, len) = *list.last().unwrap();
                off + len - 1 - len.min(100) / 2
            }
            Source::UntilEoi { start, len } => {
                let bytes = fs::read(&path).unwrap();
                let mut at = start + 1_000_000;
                while !(bytes[at as usize - 1] != 0xFF
                    && !matches!(bytes[at as usize], 0xFE | 0xFF | 0xD8 | 0xD9)
                    && bytes[at as usize + 1] != 0xD9)
                {
                    at += 1;
                }
                assert!(at < *len);
                at
            }
            other => panic!("unexpected source {other:?}"),
        };
        let name = format!("lookalike-{}", file_name(&path));
        let twin = flipped(dir.path(), &path, &name, at, 0x01);

        let (orig, copy) = (full(&path).unwrap(), full(&twin).unwrap());
        assert_eq!(orig.shallow, copy.shallow, "{}", path.display());
        assert_eq!(shallow(&twin).unwrap(), orig.shallow);
        assert_ne!(orig.image_data, copy.image_data, "{}", path.display());
        assert_ne!(orig.image_sea, copy.image_sea, "{}", path.display());
        assert_ne!(orig.bytes, copy.bytes);
        assert_matches_oracle(&twin);
    }
}

/// Offsets outside every image-data extent, middle of each gap first.
fn gap_offsets(path: &Path, stream: &Stream, len: u64) -> Vec<u64> {
    let list = match &stream.source {
        Source::Extents(list) => list.clone(),
        Source::UntilEoi { start, len } => {
            let bytes = fs::read(path).unwrap();
            let s = *start as usize;
            let end = bytes[s..]
                .windows(2)
                .position(|w| w == [0xFF, 0xD9])
                .map_or(*len, |p| (s + p + 2) as u64);
            vec![(*start, end - start)]
        }
        _ => return Vec::new(),
    };
    let mut sorted = list.clone();
    sorted.sort();
    let mut gaps = Vec::new();
    let mut prev = 0;
    for &(o, l) in &sorted {
        if o > prev {
            gaps.push((prev, o));
        }
        prev = prev.max(o + l);
    }
    if prev < len {
        gaps.push((prev, len));
    }
    gaps.sort_by_key(|(s, e)| std::cmp::Reverse(e - s));
    let mut out = Vec::new();
    for (s, e) in gaps {
        for k in [2, 3, 5, 7] {
            out.push(s + (e - s) / k);
        }
        // Near the edges (Exif IFDs and resolution values sit there).
        for d in [30, 60, 100, 180] {
            if e - s > d {
                out.push(e - d);
                out.push(s + d);
            }
        }
    }
    out
}

#[test]
fn metadata_flips_keep_the_image_data() {
    let dir = tempfile::tempdir().unwrap();
    for path in all_fixtures() {
        if file_name(&path).ends_with(".PNG") {
            continue; // no metadata chunks: covered by png_metadata_chunks_are_ignored
        }
        let len = fs::metadata(&path).unwrap().len();
        let stream = stream_of(&path, Stage::Full).unwrap();
        let orig = full(&path).unwrap();
        let old_full = old::hash_image_data_all(&path).ok();
        let mut found = false;
        for (i, at) in gap_offsets(&path, &stream, len)
            .into_iter()
            .take(32)
            .enumerate()
        {
            let name = format!("meta{i}-{}", file_name(&path));
            let twin = flipped(dir.path(), &path, &name, at, 0x20);
            // Only bytes the old extractor also ignored count as metadata.
            if old::hash_image_data_all(&twin).ok() != old_full {
                continue;
            }
            let copy = full(&twin).unwrap();
            assert_eq!(copy.image_data, orig.image_data, "{} @{at}", path.display());
            assert_eq!(copy.image_sea, orig.image_sea);
            assert_ne!(copy.bytes, orig.bytes);
            assert_matches_oracle(&twin);
            found = true;
            break;
        }
        assert!(found, "no metadata byte found in {}", path.display());
    }
}

#[test]
fn truncated_fixtures_never_panic_and_match_the_old_hashes() {
    let dir = tempfile::tempdir().unwrap();
    for path in all_fixtures() {
        let bytes = fs::read(&path).unwrap();
        let n = bytes.len();
        for cut in [0, 1, 7, 100, 1000, 20_000, 70_000, n / 3, n - 1] {
            let name = format!("cut{cut}-{}", file_name(&path));
            let p = write(dir.path(), &name, &bytes[..cut.min(n)]);
            assert_matches_oracle(&p);
        }
    }
}

// ------------------------------------------------------------ hashing

#[test]
fn streaming_seahash_equals_one_shot_for_any_chunking() {
    let data = noise(300_001, 7);
    for len in [0, 1, 7, 8, 31, 32, 33, 1000, 65_536, 300_001] {
        let bytes = &data[..len];
        for chunk in [1, 3, 8, 32, 1000, 65_536] {
            let mut h = seahash::SeaHasher::new();
            for c in bytes.chunks(chunk) {
                h.write(c);
            }
            assert_eq!(h.finish(), sea(bytes), "len {len} chunk {chunk}");
        }
    }
}

#[test]
fn full_digests_equal_whole_file_digests() {
    let dir = tempfile::tempdir().unwrap();
    // Larger than one pass chunk, not a multiple of it.
    let bytes = noise(PASS_CHUNK * 2 + 12_345, 3);
    let p = write(dir.path(), "noise.jpg", &bytes);
    let f = full(&p).unwrap();
    assert_eq!(f.size, bytes.len() as u64);
    assert_eq!(f.bytes, Digest::of(&bytes));
    assert_eq!(f.bytes, file_digest(&p).unwrap());
    assert_eq!(f.bytes_sea, sea(&bytes));
}

// ------------------------------------------------------------ unrecognized

#[test]
fn unrecognized_content_hashes_the_first_64_kib() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = noise(200_000, 11);
    for name in ["x.jpg", "x.heic", "x.mov", "x.cr2", "x.png", "x.txt", "x"] {
        let p = write(dir.path(), name, &bytes);
        let s = shallow(&p).unwrap();
        assert!(!s.decoded, "{name}");
        assert_eq!(s.hash, sea(&bytes[..SHALLOW_PREFIX]), "{name}");
        let f = full(&p).unwrap();
        assert_eq!(f.shallow, s);
        assert_eq!(f.image_data, None);
        assert_eq!(f.image_sea, None);
        assert_matches_oracle(&p);

        let (r, count) = CountingReader::new(fs::File::open(&p).unwrap());
        shallow_from(r, &p).unwrap();
        assert!(count.get() <= K64 + source::HEAD_LEN as u64, "{name}");
    }
}

#[test]
fn tiny_and_empty_files_work() {
    let dir = tempfile::tempdir().unwrap();
    for (name, bytes) in [
        ("empty.jpg", &b""[..]),
        ("one.jpg", &b"\xFF"[..]),
        ("soi.jpg", &b"\xFF\xD8"[..]),
        ("soi-eoi.jpg", &b"\xFF\xD8\xFF\xD9"[..]),
        ("short.png", &png::SIGNATURE[..]),
        ("short.mov", &b"\0\0\0\x08mdat"[..]),
        ("short.cr2", &b"II*\0"[..]),
        ("text.heic", &b"hello"[..]),
    ] {
        let p = write(dir.path(), name, bytes);
        let s = shallow(&p).unwrap();
        let f = full(&p).unwrap();
        assert_eq!(f.shallow, s, "{name}");
        assert_eq!(f.size, bytes.len() as u64);
        if !s.decoded {
            assert_eq!(s.hash, sea(bytes), "{name}");
        }
        assert_matches_oracle(&p);
    }
    // A bare SOI/EOI is a (degenerate) JPEG to the old extractor too.
    assert!(shallow(&dir.path().join("soi-eoi.jpg")).unwrap().decoded);
    assert!(!shallow(&dir.path().join("empty.jpg")).unwrap().decoded);
}

#[test]
fn missing_files_directories_and_failing_readers_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.jpg");
    assert!(shallow(&missing).is_err());
    assert!(full(&missing).is_err());
    assert!(shallow(dir.path()).is_err());
    assert!(full(dir.path()).is_err());
    assert!(shallow_from(FailingReader, Path::new("x.jpg")).is_err());
    assert!(full_from(FailingReader, Path::new("x.jpg")).is_err());
}

// ------------------------------------------------------------ JPEG / PNG

fn jpeg_with_exif(exif: &[u8], scan: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8];
    v.extend_from_slice(&[0xFF, 0xE0, 0, 16]);
    v.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
    v.extend_from_slice(&[0xFF, 0xE1]);
    v.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
    v.extend_from_slice(exif);
    v.extend_from_slice(&[0xFF, 0xDB, 0, 5, 1, 2, 3]);
    v.extend_from_slice(&[0xFF, 0xDA, 0, 4, 9, 9]);
    v.extend_from_slice(scan);
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

#[test]
fn jpeg_exif_is_excluded_and_scan_data_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let scan = noise(150_000, 5);
    let a = write(dir.path(), "a.jpg", &jpeg_with_exif(b"Exif\0\0one", &scan));
    let b = write(
        dir.path(),
        "b.jpg",
        &jpeg_with_exif(b"Exif\0\0a longer two", &scan),
    );
    let mut other = scan.clone();
    other[140_000] ^= 1;
    let c = write(dir.path(), "c.jpg", &jpeg_with_exif(b"Exif\0\0one", &other));
    let (fa, fb, fc) = (full(&a).unwrap(), full(&b).unwrap(), full(&c).unwrap());
    assert_eq!(fa.image_data, fb.image_data);
    assert_eq!(fa.shallow, fb.shallow);
    assert_ne!(fa.bytes, fb.bytes);
    assert_ne!(fa.image_data, fc.image_data);
    assert_eq!(fa.shallow, fc.shallow);
    for p in [&a, &b, &c] {
        assert_matches_oracle(p);
    }
}

#[test]
fn jpeg_quirks_match_the_old_parser() {
    let dir = tempfile::tempdir().unwrap();
    let scan = noise(5_000, 9);
    let base = jpeg_with_exif(b"Exif\0\0x", &scan);
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    // Stray bytes and restart markers before SOS.
    let mut stray = base[..2].to_vec();
    stray.extend_from_slice(&noise(9_000, 1).iter().map(|b| b & 0x7F).collect::<Vec<_>>());
    stray.extend_from_slice(&[0xFF, 0xD0, 0xFF, 0x01]);
    stray.extend_from_slice(&base[2..]);
    cases.push(("stray.jpg", stray));
    // Segment length running past the end.
    let mut bad = base[..2].to_vec();
    bad.extend_from_slice(&[0xFF, 0xE0, 0xFF, 0xFF, 1, 2]);
    cases.push(("overlong.jpg", bad));
    // Segment length < 2.
    cases.push(("short-seg.jpg", vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 1, 0, 0]));
    // EOI before any scan, fill bytes, trailing marker.
    cases.push(("eoi-first.jpg", vec![0xFF, 0xD8, 0xFF, 0xD9, 1, 2, 3]));
    cases.push(("fill.jpg", vec![0xFF, 0xD8, 0xFF, 0xFF, 0, 4, 1, 2, 3]));
    cases.push(("trailing-ff.jpg", vec![0xFF, 0xD8, 1, 2, 0xFF]));
    cases.push(("no-sos.jpg", vec![0xFF, 0xD8, 0xFF, 0xDB, 0, 3, 7]));
    for (name, bytes) in cases {
        let p = write(dir.path(), name, &bytes);
        assert_matches_oracle(&p);
    }
}

fn png_chunk(typ: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut v = (data.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(data);
    v.extend_from_slice(&[0, 0, 0, 0]);
    v
}

#[test]
fn png_metadata_chunks_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let original = fs::read(fixture("png/IMG_5526.PNG")).unwrap();
    // Insert a tEXt chunk right after IHDR (8 + 25 bytes).
    let mut with_text = original[..33].to_vec();
    with_text.extend(png_chunk(b"tEXt", b"Comment\0edited"));
    with_text.extend_from_slice(&original[33..]);
    let a = write(dir.path(), "a.png", &original);
    let b = write(dir.path(), "b.png", &with_text);
    let (fa, fb) = (full(&a).unwrap(), full(&b).unwrap());
    assert_eq!(fa.image_data, fb.image_data);
    assert_eq!(fa.shallow, fb.shallow);
    assert_ne!(fa.bytes, fb.bytes);
    assert_matches_oracle(&b);

    // Absurd chunk length: rejected, no allocation, no panic.
    let mut absurd = png::SIGNATURE.to_vec();
    absurd.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]);
    absurd.extend_from_slice(b"IDAT");
    absurd.extend_from_slice(&[0; 20]);
    let p = write(dir.path(), "absurd.png", &absurd);
    assert!(!shallow(&p).unwrap().decoded);
    assert_matches_oracle(&p);
}

#[test]
fn mislabeled_files_are_rescued_like_before() {
    let dir = tempfile::tempdir().unwrap();
    let jpeg = fs::read(fixture("jpg-exif-mod/image1.JPG")).unwrap();
    let png = fs::read(fixture("png/IMG_5526.PNG")).unwrap();
    let cases = [
        write(dir.path(), "photo.mov", &jpeg),
        write(dir.path(), "photo", &jpeg),
        write(dir.path(), "photo.txt", &jpeg),
        write(dir.path(), "image.jpg", &png),
        write(dir.path(), "image.cr2", &png),
        write(
            dir.path(),
            "clip.mov",
            &synthesize_m2ts(&noise(100_000, 3), 0),
        ),
        write(
            dir.path(),
            "clip.jpg",
            &synthesize_m2ts(&noise(100_000, 3), 0),
        ),
    ];
    for p in &cases {
        assert_matches_oracle(p);
    }
    let as_jpg = shallow(&fixture("jpg-exif-mod/image1.JPG")).unwrap();
    assert_eq!(shallow(&cases[0]).unwrap(), as_jpg);
    assert_eq!(shallow(&cases[1]).unwrap(), as_jpg);
}

// ------------------------------------------------------------ movies

fn bmff_box(typ: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(typ);
    v.extend_from_slice(body);
    v
}

fn synthesize_movie(payload: &[u8], meta: &[u8], moov_first: bool) -> Vec<u8> {
    let mut file = bmff_box(b"ftyp", b"isom");
    let moov = bmff_box(b"moov", &bmff_box(b"udta", meta));
    let mdat = bmff_box(b"mdat", payload);
    if moov_first {
        file.extend(moov);
        file.extend(mdat);
    } else {
        file.extend(mdat);
        file.extend(moov);
    }
    file
}

fn synthesize_m2ts(content: &[u8], timestamp_base: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut ts = timestamp_base;
    for (i, chunk) in content.chunks(187).enumerate() {
        out.extend_from_slice(&ts.to_be_bytes());
        out.push(0x47);
        out.extend_from_slice(chunk);
        out.resize(out.len() + 187 - chunk.len(), 0);
        ts += 1000 + i as u32;
    }
    out
}

fn riff_chunk(id: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = id.to_vec();
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    if payload.len() % 2 == 1 {
        v.push(0);
    }
    v
}

fn synthesize_avi(movi: &[u8], idit: &[u8]) -> Vec<u8> {
    let hdrl = riff_chunk(
        b"LIST",
        &[b"hdrl".as_slice(), &riff_chunk(b"IDIT", idit)].concat(),
    );
    let movi_list = riff_chunk(b"LIST", &[b"movi".as_slice(), movi].concat());
    let idx1 = riff_chunk(b"idx1", &[0u8; 16]);
    let body = [hdrl, movi_list, idx1].concat();
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(b"AVI ");
    v.extend_from_slice(&body);
    v
}

#[test]
fn movies_hash_payload_not_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let payload = noise(3_000_000, 21);
    let mut changed = payload.clone();
    changed[2_500_000] ^= 1;
    type Make = Box<dyn Fn(&[u8], &[u8]) -> Vec<u8>>;
    let sets: Vec<(&str, Make)> = vec![
        ("mp4", Box::new(|p, m| synthesize_movie(p, m, true))),
        ("mov", Box::new(|p, m| synthesize_movie(p, m, false))),
        ("avi", Box::new(synthesize_avi)),
        ("mts", Box::new(|p, m| synthesize_m2ts(p, m.len() as u32))),
    ];
    for (ext, make) in sets {
        let a = write(
            dir.path(),
            &format!("a.{ext}"),
            &make(&payload, b"meta one"),
        );
        let b = write(
            dir.path(),
            &format!("b.{ext}"),
            &make(&payload, b"other meta 2"),
        );
        let c = write(
            dir.path(),
            &format!("c.{ext}"),
            &make(&changed, b"meta one"),
        );
        let (fa, fb, fc) = (full(&a).unwrap(), full(&b).unwrap(), full(&c).unwrap());
        assert!(fa.image_data.is_some(), "{ext}");
        assert_eq!(fa.image_data, fb.image_data, "{ext}");
        assert_eq!(fa.shallow, fb.shallow, "{ext}");
        assert_ne!(fa.bytes, fb.bytes, "{ext}");
        assert_ne!(fa.image_data, fc.image_data, "{ext}");
        assert_eq!(fa.shallow, fc.shallow, "{ext}");
        for p in [&a, &b, &c] {
            assert_matches_oracle(p);
            let (_, read) = measure_shallow(p);
            assert!(read <= K64 + HEADER_BUDGET, "{ext}: {read}");
            let (_, read) = measure_full(p);
            assert!(read <= fs::metadata(p).unwrap().len() + HEADER_BUDGET);
        }
        // Not a video extension: the old code capped the payload at 1 MB.
        let d = write(dir.path(), &format!("d-{ext}.jpg"), &make(&payload, b"x"));
        assert_matches_oracle(&d);
    }
}

#[test]
fn movie_container_quirks_match_the_old_parser() {
    let dir = tempfile::tempdir().unwrap();
    let payload = noise(200_000, 4);
    let good = synthesize_movie(&payload, b"m", true);
    let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
    // Truncated mdat: the capped reader may still accept it, the strict
    // one must not.
    cases.push(("trunc.mov".into(), good[..good.len() - 1000].to_vec()));
    // Absurd 64-bit box size.
    let mut huge = bmff_box(b"ftyp", b"isom");
    huge.extend_from_slice(&1u32.to_be_bytes());
    huge.extend_from_slice(b"mdat");
    huge.extend_from_slice(&u64::MAX.to_be_bytes());
    huge.extend_from_slice(&payload);
    // (The old `hash_mdat` panicked on this one: compare the shallow side.)
    let p = write(dir.path(), "huge.mov", &huge);
    assert_eq!(
        shallow(&p).unwrap().decoded,
        old::hash_image_data_status(&p, SHALLOW_PREFIX).1
    );
    assert_eq!(full(&p).unwrap().image_sea, None);
    // Size 0: to the end of the file.
    let mut to_eof = bmff_box(b"ftyp", b"isom");
    to_eof.extend_from_slice(&0u32.to_be_bytes());
    to_eof.extend_from_slice(b"mdat");
    to_eof.extend_from_slice(&payload);
    cases.push(("eof.mp4".into(), to_eof));
    // Two mdats; an empty one.
    let mut two = bmff_box(b"ftyp", b"isom");
    two.extend(bmff_box(b"mdat", &payload[..70_000]));
    two.extend(bmff_box(b"free", b"xx"));
    two.extend(bmff_box(b"mdat", &payload[70_000..]));
    cases.push(("two.mov".into(), two));
    cases.push(("empty.mov".into(), synthesize_movie(b"", b"m", true)));
    // Box smaller than its header.
    let mut tiny = bmff_box(b"ftyp", b"isom");
    tiny.extend_from_slice(&[0, 0, 0, 4]);
    tiny.extend_from_slice(b"mdat");
    cases.push(("tiny.mov".into(), tiny));
    // AVI: oversize chunk after the payload, odd sizes, AVI under .mov.
    let mut avi = synthesize_avi(&payload, b"odd");
    avi.extend_from_slice(b"JUNK\xFF\xFF\xFF\x7F");
    cases.push(("bad-tail.avi".into(), avi.clone()));
    cases.push(("avi.mov".into(), avi));
    cases.push(("short.avi".into(), b"RIFF\0\0\0\0AVI ".to_vec()));
    // M2TS with a partial trailing packet, raw 188-byte TS.
    let mut m2ts = synthesize_m2ts(&payload, 5);
    m2ts.extend_from_slice(&[1, 2, 3, 4, 0x47, 9, 9]);
    cases.push(("tail.m2ts".into(), m2ts));
    let mut ts = Vec::new();
    for chunk in payload.chunks(187).take(500) {
        ts.push(0x47);
        ts.extend_from_slice(chunk);
        ts.resize(ts.len().div_ceil(188) * 188, 0);
    }
    cases.push(("raw.mts".into(), ts));
    cases.push(("short.mts".into(), vec![0x47; 150]));
    for (name, bytes) in cases {
        let p = write(dir.path(), &name, &bytes);
        assert_matches_oracle(&p);
    }
}

// ------------------------------------------------------------ HEIF

/// A minimal HEIF: a grid primary item (id 1) deriving from tiles listed
/// in `tile_order`, each tile `i` stored at `tiles[i]` in mdat order.
fn synthesize_heif(tiles: &[Vec<u8>], tile_order: &[u16], exif: &[u8]) -> Vec<u8> {
    let ftyp = bmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");
    let full_box = |typ: &[u8; 4], version: u8, body: &[u8]| {
        let mut b = vec![version, 0, 0, 0];
        b.extend_from_slice(body);
        bmff_box(typ, &b)
    };
    let pitm = full_box(b"pitm", 0, &1u16.to_be_bytes());
    let mut dimg = 1u16.to_be_bytes().to_vec();
    dimg.extend_from_slice(&(tile_order.len() as u16).to_be_bytes());
    for &t in tile_order {
        dimg.extend_from_slice(&(t + 2).to_be_bytes());
    }
    let iref = full_box(b"iref", 0, &bmff_box(b"dimg", &dimg));

    // Items: 1 = grid (8 bytes in mdat), 2.. = tiles, last = Exif.
    let grid = [0u8, 0, 1, 1, 0, 64, 0, 64];
    let mut payloads: Vec<&[u8]> = vec![&grid];
    payloads.extend(tiles.iter().map(Vec::as_slice));
    payloads.push(exif);
    let iloc_len = 4 + 2 + 2 + payloads.len() * (2 + 2 + 2 + 8);
    let meta_len = 8 + 4 + pitm.len() + iref.len() + 8 + iloc_len;
    let mdat_start = ftyp.len() + meta_len + 8;

    let mut iloc = vec![0x44, 0x00];
    iloc.extend_from_slice(&(payloads.len() as u16).to_be_bytes());
    let mut at = mdat_start;
    for (i, p) in payloads.iter().enumerate() {
        iloc.extend_from_slice(&(i as u16 + 1).to_be_bytes());
        iloc.extend_from_slice(&0u16.to_be_bytes());
        iloc.extend_from_slice(&1u16.to_be_bytes());
        iloc.extend_from_slice(&(at as u32).to_be_bytes());
        iloc.extend_from_slice(&(p.len() as u32).to_be_bytes());
        at += p.len();
    }
    let iloc = full_box(b"iloc", 0, &iloc);
    let meta = full_box(b"meta", 0, &[pitm, iref, iloc].concat());
    assert_eq!(meta.len(), meta_len);
    let mut file = ftyp;
    file.extend(meta);
    file.extend(bmff_box(b"mdat", &payloads.concat()));
    file
}

#[test]
fn heif_tiles_in_reference_order_even_when_stored_out_of_order() {
    let dir = tempfile::tempdir().unwrap();
    let tiles: Vec<Vec<u8>> = (0..4).map(|i| noise(40_000, 100 + i)).collect();
    let in_order = write(
        dir.path(),
        "a.heic",
        &synthesize_heif(&tiles, &[0, 1, 2, 3], b"Exif1"),
    );
    let exif = write(
        dir.path(),
        "b.heic",
        &synthesize_heif(&tiles, &[0, 1, 2, 3], b"Exif22"),
    );
    let shuffled = write(
        dir.path(),
        "c.heic",
        &synthesize_heif(&tiles, &[2, 0, 3, 1], b"Exif1"),
    );
    let repeated = write(
        dir.path(),
        "d.heic",
        &synthesize_heif(&tiles, &[1, 1, 0, 0], b"Exif1"),
    );
    let (a, b, c, d) = (
        full(&in_order).unwrap(),
        full(&exif).unwrap(),
        full(&shuffled).unwrap(),
        full(&repeated).unwrap(),
    );
    assert!(a.image_data.is_some());
    assert_eq!(a.image_data, b.image_data);
    assert_ne!(a.bytes, b.bytes);
    assert_ne!(
        a.image_data, c.image_data,
        "tile order is part of the picture"
    );
    assert_ne!(a.shallow, c.shallow);
    assert_ne!(a.image_data, d.image_data);
    assert!(!stream_of(&shuffled, Stage::Full).unwrap().is_sequential());
    for p in [&in_order, &exif, &shuffled, &repeated] {
        assert_matches_oracle(p);
        let (_, read) = measure_full(p);
        // Out-of-order tiles are re-read after the pass.
        let size = fs::metadata(p).unwrap().len();
        assert!(read <= 2 * size + K64 + HEADER_BUDGET, "{read} of {size}");
    }
}

#[test]
fn heif_absurd_headers_are_rejected_without_panicking() {
    let dir = tempfile::tempdir().unwrap();
    let tiles: Vec<Vec<u8>> = (0..2).map(|i| noise(1_000, i)).collect();
    let good = synthesize_heif(&tiles, &[0, 1], b"Exif");
    let iloc = good.windows(4).position(|w| w == b"iloc").unwrap();
    let mut cases = Vec::new();
    // Huge item count, huge extent count, huge extent offset/length.
    for (at, value) in [
        (iloc + 8, vec![0xFF, 0xFF]),
        (iloc + 8 + 2 + 2 + 2 + 2, vec![0xFF, 0xFF]),
        (iloc + 8 + 2 + 2 + 2 + 2 + 2, vec![0xFF; 4]),
        (iloc + 8 + 2 + 2 + 2 + 2 + 2 + 4, vec![0xFF; 4]),
        (iloc + 4, vec![1, 0, 0, 0]),
        (iloc + 5, vec![0x88]),
    ] {
        let mut bytes = good.clone();
        bytes[at..at + value.len()].copy_from_slice(&value);
        cases.push(bytes);
    }
    // meta claiming to be enormous.
    let mut bytes = good.clone();
    let meta = good.windows(4).position(|w| w == b"meta").unwrap() - 4;
    bytes[meta..meta + 4].copy_from_slice(&[0x7F, 0xFF, 0xFF, 0xFF]);
    cases.push(bytes);
    for (i, bytes) in cases.iter().enumerate() {
        let p = write(dir.path(), &format!("absurd{i}.heic"), bytes);
        assert_matches_oracle(&p);
    }
}

// ------------------------------------------------------------ raws

#[test]
fn raw_absurd_headers_never_panic() {
    let dir = tempfile::tempdir().unwrap();
    let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
    // TIFF: IFD offset past the end; IFD claiming 65535 entries; strips
    // with absurd counts.
    cases.push(("ifd.cr2", b"II*\0\xFF\xFF\xFF\x7F".to_vec()));
    let mut many = b"II*\0\x08\0\0\0\xFF\xFF".to_vec();
    many.extend_from_slice(&noise(5_000, 8));
    cases.push(("many.tif", many));
    let mut strips = b"II*\0\x08\0\0\0\x02\0".to_vec();
    strips.extend_from_slice(&[0x11, 0x01, 4, 0, 0xFF, 0xFF, 0xFF, 0x0F, 0, 0, 0, 0]);
    strips.extend_from_slice(&[0x17, 0x01, 4, 0, 0xFF, 0xFF, 0xFF, 0x0F, 0, 0, 0, 0]);
    strips.extend_from_slice(&[0, 0, 0, 0]);
    cases.push(("strips.tif", strips));
    // RAF with offsets past the end.
    let mut raf = b"FUJIFILMCCD-RAW ".to_vec();
    raf.resize(100, 0);
    raf.extend_from_slice(&[0xFF; 8]);
    raf.extend_from_slice(&noise(1_000, 2));
    cases.push(("far.raf", raf.clone()));
    raf[100..104].copy_from_slice(&200u32.to_be_bytes());
    cases.push(("clipped.raf", raf));
    // CRW with a directory past the end, CR3 without moov.
    let mut crw = b"II\x1a\0\0\0HEAPCCDR".to_vec();
    crw.extend_from_slice(&noise(2_000, 3));
    let n = crw.len();
    crw[n - 4..].copy_from_slice(&[0xFF; 4]);
    cases.push(("dir.crw", crw));
    let mut cr3 = bmff_box(b"ftyp", b"crx \0\0\0\0");
    cr3.extend(bmff_box(b"mdat", &noise(5_000, 4)));
    cases.push(("nomoov.cr3", cr3));
    for (name, bytes) in cases {
        let p = write(dir.path(), name, &bytes);
        assert_matches_oracle(&p);
    }
}

#[test]
fn fuzzed_headers_match_the_old_parsers() {
    // Random byte corruptions in the header region of each fixture family
    // whose old parser is safe to run on garbage (the old HEIF and CR3
    // code can hang or exhaust memory on some corruptions).
    let dir = tempfile::tempdir().unwrap();
    let sources = [
        "jpg-exif-mod/image1.JPG",
        "jpg-dupe-diff-size/IMG_2571.jpg",
        "png/IMG_5526.PNG",
        "mov/test.MOV",
        "raw-exif-mod/raw_raf.RAF",
        "raw-exif-mod/raw_crw.CRW",
        "canon-raw/CRW_6542.CRW",
    ];
    for (k, rel) in sources.iter().enumerate() {
        let original = fs::read(fixture(rel)).unwrap();
        // Keep the files small: the head plus a bit of payload.
        let keep = original.len().min(400_000);
        let ext = Path::new(rel).extension().unwrap().to_string_lossy();
        for round in 0..12u64 {
            let mut bytes = original[..keep].to_vec();
            let r = noise(64, (k as u64) << 8 | round);
            // Mostly the first 64 KiB; for CRW the directory at the end.
            for j in 0..4 {
                let span = if rel.contains("CRW") {
                    keep
                } else {
                    65_536.min(keep)
                };
                let at =
                    (u32::from_le_bytes([r[j * 4], r[j * 4 + 1], r[j * 4 + 2], 0]) as usize) % span;
                let at = if rel.contains("CRW") && j % 2 == 0 {
                    keep - 1 - at % 64
                } else {
                    at
                };
                bytes[at] ^= r[32 + j] | 1;
            }
            let p = write(dir.path(), &format!("fuzz{k}-{round}.{ext}"), &bytes);
            assert_matches_oracle(&p);
        }
    }
}

// ------------------------------------------------------------ rasters

#[test]
fn rasters_hash_decoded_pixels_like_before() {
    use image::{ImageBuffer, Rgb};
    let dir = tempfile::tempdir().unwrap();
    let img: ImageBuffer<Rgb<u8>, Vec<u8>> = ImageBuffer::from_fn(200, 150, |x, y| {
        Rgb([(x as u8).wrapping_mul(7), (y as u8).wrapping_mul(11), 42])
    });
    for ext in ["bmp", "gif", "qoi", "tga"] {
        let p = dir.path().join(format!("img.{ext}"));
        if img.save(&p).is_err() {
            continue;
        }
        assert_matches_oracle(&p);
        let s = shallow(&p).unwrap();
        if ext != "tga" {
            assert!(s.decoded, "{ext}");
        }
        if ext != "tga" {
            let (_, read) = measure_full(&p);
            assert_eq!(read, fs::metadata(&p).unwrap().len(), "{ext} read once");
        }
    }
    // Corrupt raster: not decoded, no panic.
    let p = write(dir.path(), "bad.gif", b"GIF89a\x01\x00\x01\x00garbage");
    assert_matches_oracle(&p);
    assert!(!shallow(&p).unwrap().decoded);
}

/// Corrupt and truncated containers: the extractors return (a record or an
/// error) and never panic.
#[test]
fn corrupt_containers_never_panic() {
    let dir = tempfile::tempdir().unwrap();
    let mut riff = b"RIFF".to_vec();
    riff.extend_from_slice(&u32::MAX.to_le_bytes());
    riff.extend_from_slice(b"AVI LIST");
    riff.extend_from_slice(&[0u8; 8]);
    let mut mts = Vec::new();
    for _ in 0..3 {
        mts.push(0x47);
        mts.extend(std::iter::repeat_n(0xAB, 187));
    }
    let mut png_no_idat = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    png_no_idat.extend_from_slice(&13u32.to_be_bytes());
    png_no_idat.extend_from_slice(b"IHDR");
    png_no_idat.extend_from_slice(&[0; 8]);
    png_no_idat.extend_from_slice(&[8, 2, 0, 0, 0]);
    png_no_idat.extend_from_slice(&0u32.to_be_bytes());

    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty.jpg", Vec::new()),
        ("truncated.jpg", vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]),
        ("zero-dims.png", png_no_idat),
        (
            "truncated.png",
            vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0],
        ),
        ("truncated.heic", b"\0\0\0\x18ftypheic\0\0\0\0heic".to_vec()),
        ("truncated.mov", b"\0\0\0\x08ftyp".to_vec()),
        ("garbage.crw", b"II\x1A\0\0\0HEAPCCDR".to_vec()),
        ("corrupt.avi", riff),
        ("corrupt.mts", mts),
        ("garbage.jpg", vec![0x13, 0x37, 0x00, 0xFF, 0x7F, 0x42]),
    ];
    for (name, bytes) in cases {
        let path = dir.path().join(name);
        fs::write(&path, &bytes).unwrap();
        let result = std::panic::catch_unwind(|| {
            let _ = shallow(&path);
            let _ = full(&path);
        });
        assert!(result.is_ok(), "{name} panicked");
    }
}
