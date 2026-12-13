//! Camera raws, byte-identical to the old `image_reader::raw::image_data`.
//! The sub-format is detected from content, as before:
//!
//! - Fuji RAF: the CFA block named by the header (offset at byte 100,
//!   length at 104, clipped to the file).
//! - Canon CRW: see [`super::crw`].
//! - Canon CR3: see [`super::cr3`].
//! - TIFF-based (CR2, NEF, ARW, DNG, ORF, RW2, PEF, TIFF …): see
//!   [`super::tiff`].

use std::io::{Read, Seek};

use super::source::{Fail, Parse, Src};
use super::stream::{Extents, Stream};
use super::{cr3, crw, tiff};

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let head = src.head();
    if head.len() >= 16 && &head[0..16] == b"FUJIFILMCCD-RAW " {
        return raf(src);
    }
    if head.len() >= 14 && &head[0..2] == b"II" && &head[6..14] == b"HEAPCCDR" {
        return crw::stream(src);
    }
    if head.len() >= 8 && &head[4..8] == b"ftyp" {
        return cr3::stream(src);
    }
    if is_tiff(head) {
        return tiff::stream(src);
    }
    Err(Fail::Bad)
}

fn is_tiff(data: &[u8]) -> bool {
    if data.len() < 4 {
        return false;
    }
    let magic = match &data[0..2] {
        b"II" => u16::from_le_bytes([data[2], data[3]]),
        b"MM" => u16::from_be_bytes([data[2], data[3]]),
        _ => return false,
    };
    matches!(magic, 42 | 85 | 21330 | 20306)
}

fn raf<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let len = src.len();
    if len < 108 {
        return Err(Fail::Bad);
    }
    let offset = u64::from(src.be_u32(100)?);
    let length = u64::from(src.be_u32(104)?);
    let end = if offset + length <= len {
        offset + length
    } else {
        len
    };
    if offset > end {
        return Err(Fail::Bad);
    }
    let mut x = Extents::default();
    x.push(offset, end - offset)?;
    Ok(x.stream())
}
