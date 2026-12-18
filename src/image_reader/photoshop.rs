//! Photoshop file formats specification, sections 1–5. The merged preview
//! alone cannot identify a document: two layer stacks can look identical.
//! https://www.adobe.com/devnet-apps/photoshop/fileformatashtml/
use super::{ImageData, ImageReaderError, PixelData};
use std::{
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

pub(crate) struct Layout {
    pub ranges: Vec<(u64, u64)>,
    width: usize,
    height: usize,
    mode: u16,
    depth: u16,
    channels: usize,
    large: bool,
    compression: u16,
    start: u64,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid or incomplete Photoshop document",
    )
}
fn at<const N: usize>(f: &mut (impl Read + Seek), pos: u64) -> io::Result<[u8; N]> {
    f.seek(SeekFrom::Start(pos))?;
    let mut buf = [0; N];
    f.read_exact(&mut buf)?;
    Ok(buf)
}

pub(crate) fn layout(f: &mut (impl Read + Seek), len: u64) -> io::Result<Layout> {
    let h = at::<26>(f, 0)?;
    if &h[..4] != b"8BPS" || h[6..12] != [0; 6] {
        return Err(invalid());
    }
    let large = match u16::from_be_bytes([h[4], h[5]]) {
        1 => false,
        2 => true,
        _ => return Err(invalid()),
    };
    let channels = u16::from_be_bytes([h[12], h[13]]) as usize;
    let height = u32::from_be_bytes(h[14..18].try_into().unwrap()) as usize;
    let width = u32::from_be_bytes(h[18..22].try_into().unwrap()) as usize;
    let depth = u16::from_be_bytes([h[22], h[23]]);
    let mode = u16::from_be_bytes([h[24], h[25]]);
    let max = if large { 300000 } else { 30000 };
    if !(1..=max).contains(&height)
        || !(1..=max).contains(&width)
        || !(1..=56).contains(&channels)
        || !matches!(depth, 1 | 8 | 16 | 32)
        || !matches!(mode,0..=4|7..=9)
    {
        return Err(invalid());
    }
    let resources = 30 + u64::from(u32::from_be_bytes(at(f, 26)?));
    let end = resources + 4 + u64::from(u32::from_be_bytes(at(f, resources)?));
    if end > len {
        return Err(invalid());
    }
    // Keep header, color data, ICC profile, paths and other resources.
    // Omit the variable resource section length and EXIF/XMP blocks only.
    let mut ranges = vec![(0, resources)];
    let mut pos = resources + 4;
    let mut blocks = 0;
    while pos < end {
        blocks += 1;
        if blocks > 65536 || end - pos < 12 {
            return Err(invalid());
        }
        let block = at::<7>(f, pos)?;
        if &block[..4] != b"8BIM" {
            return Err(invalid());
        }
        let id = u16::from_be_bytes([block[4], block[5]]);
        let size_at = pos + 6 + (u64::from(block[6]) + 1).next_multiple_of(2);
        let next = size_at + 4 + u64::from(u32::from_be_bytes(at(f, size_at)?)).next_multiple_of(2);
        if next > end {
            return Err(invalid());
        }
        if !matches!(id, 1058..=1060) {
            ranges.push((pos, next - pos));
        }
        pos = next;
    }
    let (field, layer_bytes) = if large {
        (8, u64::from_be_bytes(at(f, end)?))
    } else {
        (4, u64::from(u32::from_be_bytes(at(f, end)?)))
    };
    let start = (end + field + 2)
        .checked_add(layer_bytes)
        .filter(|&n| n < len)
        .ok_or_else(invalid)?;
    let compression = u16::from_be_bytes(at(f, start - 2)?);
    let rows = (height * channels) as u64;
    let min = match compression {
        0 => rows * (width as u64 * u64::from(depth)).div_ceil(8),
        1 => rows * (if large { 4 } else { 2 }) + 1,
        2 | 3 => 1,
        _ => return Err(invalid()),
    };
    if len - start < min {
        return Err(invalid());
    }
    // Keep the complete layer/mask section, its length and all channels
    // of the composite in their original encoded representation.
    ranges.push((end, len - end));
    Ok(Layout {
        ranges,
        width,
        height,
        mode,
        depth,
        channels,
        large,
        compression,
        start,
    })
}

pub(super) fn decode(path: &Path) -> Result<ImageData, ImageReaderError> {
    preview(path).map_err(|e| ImageReaderError::new(e.to_string()))
}

fn preview(path: &Path) -> io::Result<ImageData> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let doc = layout(&mut f, len)?;
    let (width, height) = (doc.width, doc.height);
    let colors = match doc.mode {
        1 => 1,
        3 => 3,
        _ => return Err(invalid()),
    };
    if doc.depth != 8 || doc.channels < colors || doc.compression > 1 || width * height > 32_000_000
    {
        return Err(invalid());
    }
    f.seek(SeekFrom::Start(doc.start))?;
    let mut f = io::BufReader::new(f);
    let mut lengths = Vec::new();
    if doc.compression == 1 {
        for _ in 0..height * colors {
            let mut n = [0; 4];
            f.read_exact(if doc.large { &mut n[..] } else { &mut n[2..] })?;
            let count = u32::from_be_bytes(n) as usize;
            if count > 2 * width + 1024 {
                return Err(invalid());
            }
            lengths.push(count);
        }
        f.seek(SeekFrom::Current(
            ((doc.channels - colors) * height * if doc.large { 4 } else { 2 }) as i64,
        ))?;
    }
    let mut data = vec![0; width * height * 3];
    let mut row = vec![0; width];
    let mut packed = Vec::new();
    for channel in 0..colors {
        for y in 0..height {
            if doc.compression == 0 {
                f.read_exact(&mut row)?;
            } else {
                packed.resize(lengths[channel * height + y], 0);
                f.read_exact(&mut packed)?;
                unpack(&packed, &mut row)?;
            }
            for (pixel, &value) in data[y * width * 3..].chunks_exact_mut(3).zip(&row) {
                if colors == 1 {
                    pixel.fill(value)
                } else {
                    pixel[channel] = value
                }
            }
        }
    }
    Ok(ImageData {
        width,
        height,
        cpp: 3,
        data: PixelData::U8(data),
    })
}

fn unpack(mut src: &[u8], mut dst: &mut [u8]) -> io::Result<()> {
    while let Some((&n, rest)) = src.split_first() {
        src = rest;
        if n == 128 {
            continue;
        }
        let count = if n < 128 {
            n as usize + 1
        } else {
            257 - n as usize
        };
        if count > dst.len() {
            return Err(invalid());
        }
        let (out, next) = dst.split_at_mut(count);
        dst = next;
        if n < 128 {
            out.copy_from_slice(src.get(..count).ok_or_else(invalid)?);
            src = &src[count..];
        } else {
            out.fill(*src.first().ok_or_else(invalid)?);
            src = &src[1..];
        }
    }
    if !dst.is_empty() {
        return Err(invalid());
    }
    Ok(())
}
