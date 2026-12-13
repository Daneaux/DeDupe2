//! Canon CRW (CIFF), byte-identical to the old
//! `image_reader::raw::crw::raw_data`: from `540 + width * height / 4`
//! (width and height from the `SensorInfo` record) through the first
//! `FF D9` after it, or to the end of the file.
//!
//! The CIFF heap tree is walked as rawler's `CiffIFD` did — same lookup
//! order, same failure rules (an entry with an unknown data location
//! rejects its heap; data out of bounds rejected the whole file by
//! panicking) — but only directories and the `SensorInfo` value are read.

use std::io::{Read, Seek};

use super::source::{Fail, Parse, Src, View};
use super::stream::{Source, Stream};

const SENSOR_INFO: u16 = 0x1031;
/// Entries visited across all heaps (a hostile file could otherwise nest
/// heaps that list each other).
const MAX_ENTRIES: usize = 1 << 20;

/// A parsed heap: its own entries (tag → (type, size, data offset)), later
/// duplicates winning, then its sub-heaps in order.
struct Heap {
    entries: Vec<(u16, u16, usize, usize)>,
    subs: Vec<Heap>,
}

enum HeapErr {
    /// rawler returned an error: the parent keeps the entry instead.
    Soft,
    /// rawler panicked (or the old code would have).
    Hard,
}

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    let len = src.len();
    let mut v = View::new(src, 0, 0, 0)?;
    let result = locate(&mut v);
    let start = match result {
        Ok(start) => v.finish(start)?,
        Err(()) => {
            v.finish::<()>(None)?;
            return Err(Fail::Bad);
        }
    };
    if start > len {
        return Err(Fail::Bad);
    }
    Ok(Stream::new(Source::UntilEoi { start, len }))
}

/// `Ok(Some(offset))`, `Ok(None)` (no SensorInfo: the old `?` returned
/// `None`), or `Err` for a rejected file.
fn locate<R: Read + Seek>(v: &mut View<R>) -> Result<Option<u64>, ()> {
    let len = v.file_len();
    let start = v.le_u32(2).ok_or(())? as usize;
    let mut budget = MAX_ENTRIES;
    let root = match heap(v, start, len, 1, &mut budget) {
        Ok(h) => h,
        Err(_) => return Err(()),
    };
    let Some((typ, size, data)) = find(&root, SENSOR_INFO) else {
        return Ok(None);
    };
    let width = get_u32(v, typ, size, data, 1)? as u64;
    let height = get_u32(v, typ, size, data, 2)? as u64;
    let offset = width.checked_mul(height).map(|wh| 540 + wh / 4).ok_or(())?;
    Ok(Some(offset))
}

fn heap<R: Read + Seek>(
    v: &mut View<R>,
    start: usize,
    end: usize,
    depth: u32,
    budget: &mut usize,
) -> Result<Heap, HeapErr> {
    let at = end.checked_sub(4).ok_or(HeapErr::Hard)?;
    let valuedata = v.le_u32(at).ok_or(HeapErr::Hard)? as usize;
    let dir = start.checked_add(valuedata).ok_or(HeapErr::Hard)?;
    let count = v.le_u16(dir).ok_or(HeapErr::Hard)? as usize;
    if count > *budget {
        return Err(HeapErr::Hard);
    }
    *budget -= count;
    // Entries are parsed in order; reading one past the end of the file
    // panicked, but only once the loop got there.
    let first = dir + 2;
    let avail = count.min(v.file_len().saturating_sub(first) / 10);
    let table = v.bulk(first, avail * 10, avail * 10).ok_or(HeapErr::Hard)?;
    let mut h = Heap {
        entries: Vec::new(),
        subs: Vec::new(),
    };
    for i in 0..count {
        let Some(e) = table.get(i * 10..i * 10 + 10) else {
            return Err(HeapErr::Hard);
        };
        let p = u16::from_le_bytes([e[0], e[1]]);
        let tag = p & 0x3fff;
        let typ = p & 0x3800;
        let (size, data) = match p & 0xc000 {
            0x0000 => {
                let size = u32::from_le_bytes([e[2], e[3], e[4], e[5]]) as usize;
                let off = u32::from_le_bytes([e[6], e[7], e[8], e[9]]) as usize;
                (size, off.checked_add(start).ok_or(HeapErr::Hard)?)
            }
            // Value stored in the entry itself (entry offset + 2).
            0x4000 => (8, first + i * 10 + 2),
            _ => return Err(HeapErr::Soft),
        };
        // rawler copied every entry's data: out of bounds panicked.
        let data_end = data.checked_add(size).ok_or(HeapErr::Hard)?;
        if data_end > v.file_len() {
            return Err(HeapErr::Hard);
        }
        if typ == 0x2800 || typ == 0x3000 {
            if depth < 10 {
                match heap(v, data, data_end, depth + 1, budget) {
                    Ok(sub) => h.subs.push(sub),
                    Err(HeapErr::Soft) => insert(&mut h, (tag, typ, size, data)),
                    Err(HeapErr::Hard) => return Err(HeapErr::Hard),
                }
            }
        } else {
            insert(&mut h, (tag, typ, size, data));
        }
    }
    Ok(h)
}

fn insert(h: &mut Heap, e: (u16, u16, usize, usize)) {
    match h.entries.iter_mut().find(|x| x.0 == e.0) {
        Some(slot) => *slot = e,
        None => h.entries.push(e),
    }
}

fn find(h: &Heap, tag: u16) -> Option<(u16, usize, usize)> {
    if let Some(e) = h.entries.iter().find(|e| e.0 == tag) {
        return Some((e.1, e.2, e.3));
    }
    h.subs.iter().find_map(|s| find(s, tag))
}

/// rawler's `CiffEntry::get_u32` on the entry's data.
fn get_u32<R: Read + Seek>(
    v: &mut View<R>,
    typ: u16,
    size: usize,
    data: usize,
    idx: usize,
) -> Result<u32, ()> {
    let (width, at) = match typ {
        0x0000 | 0x8000 => (1, idx),
        0x1000 => (2, idx * 2),
        0x1800 | 0x2000 | 0x2800 | 0x3000 => (4, idx * 4),
        _ => return Err(()),
    };
    if at + width > size {
        return Err(());
    }
    match width {
        1 => v.u8(data + at).map(u32::from),
        2 => v.le_u16(data + at).map(u32::from),
        _ => v.le_u32(data + at),
    }
    .ok_or(())
}
