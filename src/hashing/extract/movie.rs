//! Movies, byte-identical to the old `image_reader::movie`:
//!
//! - MP4/MOV (ISO boxes): the payload of every top-level `mdat` box, in
//!   file order. Only top-level box headers are read, so a `moov` at the end
//!   costs 16 bytes, not its size.
//! - AVI (RIFF): the payload of every top-level `LIST movi` (after the
//!   `movi` fourcc), in file order.
//! - MTS/M2TS (192-byte packets): each packet minus its 4-byte arrival
//!   timestamp and sync byte; a trailing partial packet whole. A raw
//!   188-byte transport stream: every byte.
//!
//! Two flavours, as before: [`capped`] (the old `image_data`, which stops
//! validating once it has `cap` bytes and caps `ReadLimit::All` at 1 MB)
//! and [`strict`] (the old full `hash_mdat`, which validates every box and
//! hashes the whole payload).

use std::io::{Read, Seek};

use super::riff_avi;
use super::source::{Fail, Parse, Src};
use super::stream::{Extents, Source, Stream, M2TS_PACKET};

/// The old cap on movie data for `ReadLimit::All`.
pub(super) const MAX_MOVIE_DATA: u64 = 1024 * 1024;

enum Container {
    Iso,
    TransportStream,
    RiffAvi,
}

pub(super) fn looks_like_transport_stream(head: &[u8]) -> bool {
    if head.len() >= M2TS_PACKET as usize && head[4] == 0x47 {
        return true;
    }
    head.len() >= 189 && head[0] == 0x47 && head.get(188) == Some(&0x47)
}

fn container<R: Read + Seek>(src: &Src<R>) -> Container {
    let head = &src.head()[..src.head().len().min(M2TS_PACKET as usize)];
    if riff_avi::looks_like_avi(head) {
        Container::RiffAvi
    } else if looks_like_transport_stream(head) {
        Container::TransportStream
    } else {
        Container::Iso
    }
}

/// The old `movie::image_data` with `cap` bytes.
pub(super) fn capped<R: Read + Seek>(src: &mut Src<R>, cap: u64) -> Parse<Stream> {
    let stream = match container(src) {
        Container::RiffAvi => riff_avi::movi(src, Some(cap))?,
        Container::TransportStream => ts(src)?,
        Container::Iso => iso_mdat(src, Some(cap))?,
    };
    Ok(stream.capped(cap))
}

/// The old `movie::hash_mdat`: every payload byte, every box validated.
pub(super) fn strict<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    match container(src) {
        Container::RiffAvi => riff_avi::movi(src, None),
        Container::TransportStream => ts(src),
        Container::Iso => iso_mdat(src, None),
    }
}

fn ts<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let len = src.len();
    let head = src.head();
    if len < M2TS_PACKET || !looks_like_transport_stream(&head[..M2TS_PACKET as usize]) {
        return Err(Fail::Bad);
    }
    if head[4] == 0x47 {
        Ok(Stream::new(Source::M2ts {
            packets_end: len / M2TS_PACKET * M2TS_PACKET,
            len,
        }))
    } else {
        Ok(Stream::new(Source::Extents(vec![(0, len)])))
    }
}

/// Top-level `mdat` payloads. With a `cap`, walking stops once `cap` bytes
/// are found (the old `extract_mdat`); without, every box must be sound
/// (the old `hash_mdat`).
fn iso_mdat<R: Read + Seek>(src: &mut Src<R>, cap: Option<u64>) -> Parse<Stream> {
    let len = src.len();
    let mut x = Extents::default();
    let mut pos = 0u64;
    while pos + 8 <= len && cap.is_none_or(|c| x.total() < c) {
        let hdr = src.array::<8>(pos)?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let (header, size) = match size32 {
            0 => (8, len - pos),
            1 => (16, u64::from_be_bytes(src.array::<8>(pos + 8)?)),
            n => (8, u64::from(n)),
        };
        let end = pos.checked_add(size).ok_or(Fail::Bad)?;
        if size < header || end > len {
            return Err(Fail::Bad);
        }
        if &hdr[4..8] == b"mdat" {
            x.push(pos + header, size - header)?;
        }
        pos = end;
    }
    if x.total() == 0 {
        return Err(Fail::Bad);
    }
    Ok(x.stream())
}
