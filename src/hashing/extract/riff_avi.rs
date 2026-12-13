//! AVI, byte-identical to the old `movie::walk_riff_movi`: the payload of
//! every top-level `LIST movi` chunk after the 12-byte RIFF header, in file
//! order. Chunks are little-endian, word-aligned; only chunk headers and
//! `LIST` subtypes are read.

use std::io::{Read, Seek};

use super::source::{Fail, Parse, Src};
use super::stream::{Extents, Stream};

pub(super) fn looks_like_avi(head: &[u8]) -> bool {
    head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI "
}

/// With a `cap`, walking stops once `cap` payload bytes are found (later
/// chunks are not validated, as before).
pub(super) fn movi<R: Read + Seek>(src: &mut Src<R>, cap: Option<u64>) -> Parse<Stream> {
    let len = src.len();
    if len < 12 || !looks_like_avi(src.head()) {
        return Err(Fail::Bad);
    }
    let mut x = Extents::default();
    let mut pos = 12u64;
    while pos + 8 <= len {
        let hdr = src.array::<8>(pos)?;
        let size = u64::from(u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]));
        let data_start = pos + 8;
        let data_end = data_start + size;
        if data_end > len {
            return Err(Fail::Bad);
        }
        if &hdr[..4] == b"LIST" && size >= 4 && &src.array::<4>(data_start)? == b"movi" {
            x.push(data_start + 4, size - 4)?;
            if cap.is_some_and(|c| x.total() >= c) {
                break;
            }
        }
        pos = data_end + (size & 1);
    }
    if x.total() == 0 {
        return Err(Fail::Bad);
    }
    Ok(x.stream())
}
