//! Canon CR3 (ISO boxes), byte-identical to the old
//! `image_reader::raw::cr3::raw_data`: the largest single sample of any
//! track (the raw CRX image), located through
//! `moov/trak/mdia/minf/stbl` (`stsz`, `stsc`, `stco`/`co64`).
//!
//! A port of the old parser over a [`View`] whose window is the `moov`
//! box, so the same bounds rules apply; the sample data itself is not read.

use std::io::{Read, Seek};

use super::source::{Parse, Src, View};
use super::stream::{Extents, Stream};

/// Largest `moov` box loaded up front.
const MAX_MOOV: u64 = 16 << 20;
/// Most sample-table entries honoured (the old code would try to allocate
/// for any count).
const MAX_ENTRIES: usize = 1 << 22;

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let mut probe = View::new(src, 0, 0, 0)?;
    let end = probe.file_len();
    let moov = find_child(&mut probe, 0, end, b"moov");
    let (moov_start, moov_size) = probe.finish(moov)?;
    let mut v = View::new(src, moov_start as u64, moov_size as u64, MAX_MOOV)?;
    let best = raw_data(&mut v, moov_start, moov_size);
    let (offset, size) = v.finish(best)?;
    let mut x = Extents::default();
    x.push(offset as u64, size as u64)?;
    Ok(x.stream())
}

/// `(offset, size)` of the largest sample. Any track's best sample lying
/// outside the file rejects the file (the old `data.get(..)?`).
fn raw_data<R: Read + Seek>(
    v: &mut View<R>,
    moov_start: usize,
    moov_size: usize,
) -> Option<(usize, usize)> {
    let moov_end = v.add(moov_start, moov_size)?;
    let mut best: Option<(usize, usize)> = None;
    let mut pos = moov_start + 8;
    while v.add(pos, 8)? <= moov_end {
        let (size, typ) = read_box_header(v, pos)?;
        if &typ == b"trak" {
            let trak_end = v.add(pos, size)?;
            if let Some((offset, len)) = largest_sample(v, pos, trak_end) {
                let end = v.add(offset, len)?;
                if end > v.file_len() {
                    return None;
                }
                if best.is_none_or(|(_, bl)| len > bl) {
                    best = Some((offset, len));
                }
            }
        }
        pos = v.add(pos, size)?;
    }
    best
}

fn read_box_header<R: Read + Seek>(v: &mut View<R>, pos: usize) -> Option<(usize, [u8; 4])> {
    let size = v.u32(pos)? as usize;
    let typ = v.get::<4>(pos + 4)?;
    let (hdr, size) = match size {
        0 => return None,
        1 => (16, v.u64(pos + 8)? as usize),
        _ => (8, size),
    };
    if size < hdr {
        return None;
    }
    Some((size, typ))
}

fn find_child<R: Read + Seek>(
    v: &mut View<R>,
    start: usize,
    end: usize,
    want: &[u8; 4],
) -> Option<(usize, usize)> {
    let mut pos = start;
    while v.add(pos, 8)? <= end {
        let (size, typ) = read_box_header(v, pos)?;
        if &typ == want {
            return Some((pos, size));
        }
        pos = v.add(pos, size)?;
    }
    None
}

/// `count` big-endian integers of `width` bytes at `at`, dropping those
/// past the end of the file (the old `filter_map`).
fn table<R: Read + Seek>(
    v: &mut View<R>,
    at: usize,
    count: usize,
    width: usize,
) -> Option<Vec<u64>> {
    let avail = count.min(v.file_len().saturating_sub(at) / width);
    if avail > MAX_ENTRIES {
        return v.poison();
    }
    let bytes = v.bulk(at, avail * width, MAX_ENTRIES * 8)?;
    Some(
        bytes
            .chunks_exact(width)
            .map(|c| c.iter().fold(0u64, |a, &b| (a << 8) | u64::from(b)))
            .collect(),
    )
}

fn largest_sample<R: Read + Seek>(
    v: &mut View<R>,
    trak_start: usize,
    trak_end: usize,
) -> Option<(usize, usize)> {
    let (mdia_start, mdia_size) = find_child(v, trak_start + 8, trak_end, b"mdia")?;
    let mdia_end = v.add(mdia_start, mdia_size)?;
    let (minf_start, minf_size) = find_child(v, mdia_start + 8, mdia_end, b"minf")?;
    let minf_end = v.add(minf_start, minf_size)?;
    let (stbl_start, stbl_size) = find_child(v, minf_start + 8, minf_end, b"stbl")?;
    let stbl_end = v.add(stbl_start, stbl_size)?;

    let mut sample_sizes: Vec<u64> = Vec::new();
    let mut chunk_offsets: Vec<u64> = Vec::new();
    let mut stsc: Vec<(u64, u64)> = Vec::new();

    let mut pos = stbl_start + 8;
    while v.add(pos, 8)? <= stbl_end {
        let (size, typ) = read_box_header(v, pos)?;
        match &typ {
            b"stsz" => {
                let default = u64::from(v.u32(pos + 12)?);
                let count = v.u32(pos + 16)? as usize;
                if default != 0 {
                    if count > MAX_ENTRIES {
                        return v.poison();
                    }
                    sample_sizes = vec![default; count];
                } else {
                    sample_sizes = table(v, pos + 20, count, 4)?;
                }
            }
            b"stco" => {
                let count = v.u32(pos + 12)? as usize;
                chunk_offsets = table(v, pos + 16, count, 4)?;
            }
            b"co64" => {
                let count = v.u32(pos + 12)? as usize;
                chunk_offsets = table(v, pos + 16, count, 8)?;
            }
            b"stsc" => {
                let count = v.u32(pos + 12)? as usize;
                // Entry i needs its first two fields readable.
                let at = pos + 16;
                let len = v.file_len();
                let avail = if at + 8 > len {
                    0
                } else {
                    count.min((len - at - 8) / 12 + 1)
                };
                if avail > MAX_ENTRIES {
                    return v.poison();
                }
                let n = if avail == 0 { 0 } else { (avail - 1) * 12 + 8 };
                let bytes = v.bulk(at, n, MAX_ENTRIES * 12)?;
                stsc = (0..avail)
                    .map(|i| {
                        let b = &bytes[i * 12..i * 12 + 8];
                        (
                            u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]])),
                            u64::from(u32::from_be_bytes([b[4], b[5], b[6], b[7]])),
                        )
                    })
                    .collect();
            }
            _ => {}
        }
        pos = v.add(pos, size)?;
    }

    if sample_sizes.is_empty() {
        return None;
    }

    let mut sample_to_chunk: Vec<usize> = Vec::with_capacity(sample_sizes.len());
    if !stsc.is_empty() {
        let total_chunks = chunk_offsets.len().max(1);
        let mut samples_per_chunk = vec![0u64; total_chunks];
        for (i, &(first_chunk, spc)) in stsc.iter().enumerate() {
            let next_first = stsc
                .get(i + 1)
                .map(|(nf, _)| *nf)
                .unwrap_or(total_chunks as u64 + 1);
            // `first_chunk - 1` underflowed (a debug panic) for 0.
            if first_chunk == 0 || next_first == 0 {
                return v.poison();
            }
            let start = first_chunk as usize - 1;
            let end = (next_first as usize - 1).min(total_chunks);
            if let Some(slots) = samples_per_chunk.get_mut(start..end) {
                slots.fill(spc);
            }
        }

        let mut acc = 0u64;
        for (chunk, &spc) in samples_per_chunk.iter().enumerate() {
            let room = (sample_sizes.len() as u64).saturating_sub(acc);
            for _ in 0..spc.min(room) {
                sample_to_chunk.push(chunk);
            }
            acc += spc;
        }
    }

    let mut best: Option<(u64, usize)> = None; // (size, offset)
    let mut chunk_running = 0u64;
    let mut cur_chunk = usize::MAX;
    for (sample, &sz) in sample_sizes.iter().enumerate() {
        let chunk = sample_to_chunk.get(sample).copied().unwrap_or(0);
        if chunk != cur_chunk {
            cur_chunk = chunk;
            chunk_running = 0;
        }
        let base = *chunk_offsets.get(chunk)?;
        let Some(offset) = base.checked_add(chunk_running) else {
            return v.poison();
        };
        chunk_running += sz;
        if best.is_none_or(|(bs, _)| sz > bs) {
            best = Some((sz, offset as usize));
        }
    }
    best.map(|(size, offset)| (offset, size as usize))
}
