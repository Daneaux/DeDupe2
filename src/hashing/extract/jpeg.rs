//! JPEG, byte-identical to the old `image_reader::jpg::strip_metadata`:
//! SOI, then every byte before the first SOS except APP1 segments (Exif,
//! XMP — and so the Exif thumbnail), then everything from the SOS segment
//! to the end of the file. A stand-alone EOI ends the stream early.
//!
//! Only segment headers (4 bytes) are read; stray bytes between segments
//! are scanned in blocks.

use std::io::{Read, Seek};

use super::source::{Fail, Parse, Src};
use super::stream::{Extents, Stream};

const SCAN_BLOCK: usize = 4096;

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let len = src.len();
    if len < 2 || src.head()[..2] != [0xFF, 0xD8] {
        return Err(Fail::Bad);
    }
    let mut x = Extents::default();
    x.push(0, 2)?;
    let mut i = 2u64;
    let mut block = Vec::new();
    while i < len {
        let n = (len - i).min(SCAN_BLOCK as u64) as usize;
        block.resize(n, 0);
        src.read_at(i, &mut block[..n.min(4)])?;
        if block[0] != 0xFF {
            // A run of stray bytes: kept as they are.
            src.read_at(i, &mut block)?;
            let run = block.iter().position(|&b| b == 0xFF).unwrap_or(n);
            x.push(i, run as u64)?;
            i += run as u64;
            continue;
        }
        if i + 1 >= len {
            break;
        }
        let marker = block[1];
        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) || marker == 0xD9 {
            x.push(i, 2)?;
            if marker == 0xD9 {
                break;
            }
            i += 2;
            continue;
        }
        if i + 4 > len {
            break;
        }
        let seg = u64::from(u16::from_be_bytes([block[2], block[3]]));
        if seg < 2 || i + 2 + seg > len {
            return Err(Fail::Bad);
        }
        if marker != 0xE1 {
            x.push(i, 2 + seg)?;
        }
        if marker == 0xDA {
            x.push(i + 2 + seg, len - (i + 2 + seg))?;
            break;
        }
        i += 2 + seg;
    }
    Ok(x.stream())
}
