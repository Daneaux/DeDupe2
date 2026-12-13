//! TIFF-based raws (CR2, NEF, ARW, DNG, ORF, RW2, PEF, plain TIFF …),
//! byte-identical to the old `image_reader::raw::tiff::raw_data`: of all
//! IFDs (the IFD chain and their sub-IFDs), the largest candidate wins —
//! an IFD's strips (concatenated in strip order), its tiles (in tile
//! order), or Panasonic raw data (from `PanaOffsets` to the end of the
//! file). Ties keep the first candidate.
//!
//! The IFD structure is parsed by the same rawler reader as before, fed
//! through positioned reads instead of a whole-file buffer; the strip and
//! tile data itself is never read here.

use std::io::{Read, Seek};

use rawler::bits::Endian;
use rawler::formats::tiff::reader::TiffReader;
use rawler::formats::tiff::{Entry, GenericTiffReader, Value, IFD};
use rawler::tags::TiffCommonTag;

use super::source::{Fail, Parse, Src, SrcReader, SKIP_LARGE};
use super::stream::{Extents, Stream};

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let tiff = {
        let mut reader = SrcReader::new(src);
        let parsed = GenericTiffReader::new(&mut reader, 0, 0, None, &[]);
        if let Some(e) = reader.err.take() {
            return Err(Fail::Io(e));
        }
        parsed.map_err(|_| Fail::Bad)?
    };

    let mut ifds: Vec<&IFD> = Vec::new();
    for ifd in tiff.chains() {
        collect(ifd, &mut ifds);
    }

    let mut best: Option<Extents> = None;
    for ifd in ifds {
        if ifd.has_entry(TiffCommonTag::StripOffsets) {
            if let Some(x) = strips(src, ifd)? {
                track(&mut best, x);
            }
        }
        if ifd.has_entry(TiffCommonTag::TileOffsets) {
            if let Some(x) = tiles(src, ifd)? {
                track(&mut best, x);
            }
        }
        if ifd.has_entry(TiffCommonTag::PanaOffsets) {
            if let Some(x) = panasonic(src, ifd)? {
                track(&mut best, x);
            }
        }
    }
    best.map(Extents::stream).ok_or(Fail::Bad)
}

/// Pre-order: the IFD, then its sub-IFDs (by tag, for a stable order —
/// the old code iterated a `HashMap`, which only matters for ties).
fn collect<'a>(ifd: &'a IFD, out: &mut Vec<&'a IFD>) {
    out.push(ifd);
    let mut tags: Vec<&u16> = ifd.sub_ifds().keys().collect();
    tags.sort();
    for tag in tags {
        for s in &ifd.sub_ifds()[tag] {
            collect(s, out);
        }
    }
}

fn track(best: &mut Option<Extents>, x: Extents) {
    if best.as_ref().is_none_or(|b| x.total() > b.total()) {
        *best = Some(x);
    }
}

/// A `Long` tag's values. Arrays large enough that [`SrcReader`] skipped
/// them are read from the file here.
fn longs<R: Read + Seek>(
    src: &mut Src<R>,
    ifd: &IFD,
    tag: TiffCommonTag,
) -> Parse<Option<Vec<u32>>> {
    match ifd.get_entry(tag) {
        Some(Entry {
            value: Value::Long(v),
            embedded,
            ..
        }) => {
            let bytes = v.len() as u64 * 4;
            if bytes < SKIP_LARGE {
                return Ok(Some(v.clone()));
            }
            let at = u64::from(ifd.base) + u64::from(embedded.ok_or(Fail::Bad)?);
            let raw = src.vec_at(at, bytes, bytes)?;
            let little = ifd.endian == Endian::Little;
            Ok(Some(
                raw.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&b| {
                        if little {
                            u32::from_le_bytes(b)
                        } else {
                            u32::from_be_bytes(b)
                        }
                    })
                    .collect(),
            ))
        }
        _ => Ok(None),
    }
}

/// rawler's `IFD::strip_data`: `Ok(None)` where it returned an error;
/// [`Fail::Bad`] where it panicked (no strips; u32 overflow).
fn strips<R: Read + Seek>(src: &mut Src<R>, ifd: &IFD) -> Parse<Option<Extents>> {
    let len = src.len();
    let (Some(offsets), Some(sizes)) = (
        longs(src, ifd, TiffCommonTag::StripOffsets)?,
        longs(src, ifd, TiffCommonTag::StripByteCounts)?,
    ) else {
        return Ok(None);
    };
    if offsets.len() != sizes.len() {
        return Ok(None);
    }
    let first = *offsets.first().ok_or(Fail::Bad)?;
    // The contiguity fold ran in u32 and overflowed only while contiguous.
    let mut contiguous = true;
    let mut end = first;
    for (&o, &s) in offsets.iter().zip(&sizes) {
        if contiguous && end == o {
            end = end.checked_add(s).ok_or(Fail::Bad)?;
        } else {
            contiguous = false;
        }
    }
    let mut x = Extents::default();
    for (&o, &s) in offsets.iter().zip(&sizes) {
        let off = u64::from(ifd.base.checked_add(o).ok_or(Fail::Bad)?);
        if off + u64::from(s) > len {
            return Ok(None);
        }
        x.push(off, u64::from(s))?;
    }
    Ok(Some(x))
}

/// rawler's `IFD::tile_data` (no base applied, pairs zipped).
fn tiles<R: Read + Seek>(src: &mut Src<R>, ifd: &IFD) -> Parse<Option<Extents>> {
    let len = src.len();
    let (Some(offsets), Some(sizes)) = (
        longs(src, ifd, TiffCommonTag::TileOffsets)?,
        longs(src, ifd, TiffCommonTag::TileByteCounts)?,
    ) else {
        return Ok(None);
    };
    let mut x = Extents::default();
    for (&o, &s) in offsets.iter().zip(&sizes) {
        if u64::from(o) + u64::from(s) > len {
            return Ok(None);
        }
        x.push(u64::from(o), u64::from(s))?;
    }
    Ok(Some(x))
}

fn panasonic<R: Read + Seek>(src: &mut Src<R>, ifd: &IFD) -> Parse<Option<Extents>> {
    let len = src.len();
    let Some(entry) = ifd.get_entry(TiffCommonTag::PanaOffsets) else {
        return Ok(None);
    };
    let offset = match &entry.value {
        Value::Long(v) if v.len() as u64 * 4 >= SKIP_LARGE => {
            let real = longs(src, ifd, TiffCommonTag::PanaOffsets)?;
            u64::from(real.and_then(|v| v.first().copied()).unwrap_or(0))
        }
        // Any other value large enough to have been skipped: absurd.
        v if v.count() as u64 >= SKIP_LARGE / 8 => return Err(Fail::Bad),
        v => v.force_usize(0) as u64,
    };
    if offset > len {
        return Ok(None);
    }
    let mut x = Extents::default();
    x.push(offset, len - offset)?;
    Ok(Some(x))
}
