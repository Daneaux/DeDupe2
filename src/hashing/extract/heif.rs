//! HEIF/HEIC/AVIF, byte-identical to the old
//! `image_reader::isobmff::extract_primary_image_data`: the extents of the
//! items the primary item derives from (`dimg` references — the grid
//! tiles), or of the primary item itself when it derives from nothing, in
//! reference order, as `iloc` lists them. Exif/XMP items and thumbnails are
//! excluded.
//!
//! The `meta` box is loaded (capped); the parser is a port of the old one
//! over a [`View`], so every bounds rule (and every quirk) is unchanged.

use std::collections::HashMap;
use std::io::{Read, Seek};

use super::source::{Parse, Src, View};
use super::stream::{Extents, Stream, MAX_EXTENTS};

/// Largest `meta` box loaded up front.
const MAX_META: u64 = 8 << 20;

struct ItemExtent {
    method: u8,
    offset: u64,
    length: u64,
}

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>) -> Parse<Stream> {
    // Locate `meta` with positioned reads, then load it as the window.
    let mut probe = View::new(src, 0, 0, 0)?;
    let end = probe.file_len();
    let meta = find_box(&mut probe, 0, end, b"meta");
    let meta = probe.finish(meta)?;
    let mut v = View::new(src, meta.0 as u64, meta.1 as u64, MAX_META)?;
    let result = extents(&mut v, meta);
    let x = v.finish(result)?;
    Ok(x.stream())
}

fn extents<R: Read + Seek>(v: &mut View<R>, meta: (usize, usize)) -> Option<Extents> {
    let (meta_start, meta_size) = meta;
    let children_start = v.add(meta_start, 12)?;
    let children_end = v.add(meta_start, meta_size)?;

    let idat_offset = find_box(v, children_start, children_end, b"idat").map(|(s, _)| s + 8);
    let (pitm_start, _) = find_box(v, children_start, children_end, b"pitm")?;
    let primary = parse_pitm(v, pitm_start)?;
    let (iloc_start, _) = find_box(v, children_start, children_end, b"iloc")?;
    let locations = parse_iloc(v, iloc_start)?;
    let image_ids = match find_box(v, children_start, children_end, b"iref") {
        Some((iref_start, _)) => {
            let refs = parse_dimg_refs(v, iref_start, primary)?;
            if refs.is_empty() {
                vec![primary]
            } else {
                refs
            }
        }
        None => vec![primary],
    };

    let len = v.file_len() as u64;
    let mut x = Extents::default();
    for id in &image_ids {
        for ext in locations.get(id)? {
            let base = match ext.method {
                0 => 0,
                1 => idat_offset? as u64,
                _ => return None,
            };
            let Some(start) = base.checked_add(ext.offset) else {
                return v.poison();
            };
            let Some(end) = start.checked_add(ext.length) else {
                return v.poison();
            };
            if end > len {
                return None;
            }
            x.push(start, ext.length).ok()?;
        }
    }
    Some(x)
}

fn find_box<R: Read + Seek>(
    v: &mut View<R>,
    start: usize,
    end: usize,
    box_type: &[u8; 4],
) -> Option<(usize, usize)> {
    let mut pos = start;
    while v.add(pos, 8)? <= end {
        let size = v.u32(pos)? as usize;
        let typ = v.get::<4>(pos + 4)?;
        let (hdr, box_size) = match size {
            0 => (8, end - pos),
            1 => (16, v.u64(pos + 8)? as usize),
            n => (8, n),
        };
        if &typ == box_type {
            return Some((pos, box_size));
        }
        if box_size < hdr {
            return None;
        }
        pos = v.add(pos, box_size)?;
    }
    None
}

fn parse_pitm<R: Read + Seek>(v: &mut View<R>, box_start: usize) -> Option<u32> {
    let version = v.u8(box_start + 8)?;
    let content = box_start + 12;
    match version {
        0 => v.u16(content).map(u32::from),
        _ => v.u32(content),
    }
}

fn parse_iloc<R: Read + Seek>(
    v: &mut View<R>,
    box_start: usize,
) -> Option<HashMap<u32, Vec<ItemExtent>>> {
    let version = v.u8(box_start + 8)?;
    let sizes = v.u8(box_start + 12)?;
    let offset_size = (sizes >> 4) & 0x0F;
    let length_size = sizes & 0x0F;
    let base_index = v.u8(box_start + 13)?;
    let base_offset_size = (base_index >> 4) & 0x0F;
    let index_size = base_index & 0x0F;

    let mut pos = box_start + 14;
    let item_count = if version < 2 {
        v.u16(pos)? as u32
    } else {
        v.u32(pos)?
    };
    pos += if version < 2 { 2 } else { 4 };

    let mut total = 0usize;
    let mut map = HashMap::new();
    for _ in 0..item_count {
        let item_id = if version < 2 {
            v.u16(pos)? as u32
        } else {
            v.u32(pos)?
        };
        pos += if version < 2 { 2 } else { 4 };

        let mut construction_method = 0u8;
        if version == 1 || version == 2 {
            construction_method = (v.u16(pos)? & 0x0F) as u8;
            pos += 2;
        }
        pos += 2;
        let base_offset = v.uint(pos, base_offset_size)?;
        pos += base_offset_size as usize;

        let extent_count = v.u16(pos)? as usize;
        pos += 2;

        total += extent_count;
        if total > MAX_EXTENTS {
            return v.poison();
        }
        let mut exts = Vec::with_capacity(extent_count);
        for _ in 0..extent_count {
            if (version == 1 || version == 2) && index_size > 0 {
                pos += index_size as usize;
            }
            let extent_offset = v.uint(pos, offset_size)?;
            pos += offset_size as usize;
            let extent_length = v.uint(pos, length_size)?;
            pos += length_size as usize;
            let Some(offset) = base_offset.checked_add(extent_offset) else {
                return v.poison();
            };
            exts.push(ItemExtent {
                method: construction_method,
                offset,
                length: extent_length,
            });
        }
        map.insert(item_id, exts);
    }
    Some(map)
}

/// The old `parse_dimg_refs` (which never failed: unreadable fields read
/// as 0). A zero-sized child, on which the old loop spun forever, ends the
/// search.
fn parse_dimg_refs<R: Read + Seek>(
    v: &mut View<R>,
    box_start: usize,
    primary_id: u32,
) -> Option<Vec<u32>> {
    let version = v.u8(box_start + 8).unwrap_or(0);
    let id_size = if version == 0 { 2usize } else { 4usize };
    let box_end = box_start + v.u32(box_start).unwrap_or(0) as usize;
    let read_id = |v: &mut View<R>, at: usize| {
        if id_size == 2 {
            v.u16(at).unwrap_or(0) as u32
        } else {
            v.u32(at).unwrap_or(0)
        }
    };

    let mut pos = box_start + 12;
    while pos + 8 <= box_end {
        let Some(size) = v.u32(pos) else { break };
        let Some(typ) = v.get::<4>(pos + 4) else {
            break;
        };
        let from_id = read_id(v, pos + 8);
        let count = v.u16(pos + 8 + id_size).unwrap_or(0) as usize;

        if &typ == b"dimg" && from_id == primary_id {
            let refs_start = pos + 10 + id_size;
            let mut refs = Vec::with_capacity(count);
            for i in 0..count {
                refs.push(read_id(v, refs_start + i * id_size));
            }
            return Some(refs);
        }
        if size == 0 {
            break;
        }
        pos += size as usize;
    }
    Some(Vec::new())
}
