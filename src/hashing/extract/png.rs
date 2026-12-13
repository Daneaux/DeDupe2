//! PNG, byte-identical to the old `image_reader::png::extract_idat`: the
//! data of every `IDAT` chunk, concatenated in file order, up to `IEND`.
//! Text/Exif/time and every other chunk is excluded. A chunk whose data
//! runs past the end of the file rejects the whole file, as before.
//!
//! Only the 8-byte header of each chunk is read.

use std::io::{Read, Seek};

use super::source::{Fail, Parse, Src};
use super::stream::{Extents, Stream};

pub(super) const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let len = src.len();
    if src.head().get(..8) != Some(&SIGNATURE[..]) {
        return Err(Fail::Bad);
    }
    let mut x = Extents::default();
    let mut pos = 8u64;
    while pos + 12 <= len {
        let hdr = src.array::<8>(pos)?;
        let chunk = u64::from(u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]));
        if len - (pos + 8) < chunk {
            return Err(Fail::Bad);
        }
        let typ = &hdr[4..8];
        if typ == b"IDAT" {
            x.push(pos + 8, chunk)?;
        }
        if typ == b"IEND" {
            break;
        }
        pos += 12 + chunk;
    }
    if x.total() == 0 {
        return Err(Fail::Bad);
    }
    Ok(x.stream())
}
