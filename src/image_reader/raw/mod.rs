use std::path::Path;

#[cfg(test)]
use super::types::ReadLimit;
use super::types::{ImageData, ImageReaderError, PixelData};

#[cfg(test)]
mod cr3;
#[cfg(test)]
mod crw;
#[cfg(test)]
mod raf;
#[cfg(test)]
mod tiff;

fn load_raw(path: &Path) -> Result<rawler::RawImage, ImageReaderError> {
    let loader = rawler::RawLoader::new();
    loader
        .decode_file(path)
        .map_err(|e| ImageReaderError::new(e.to_string()))
}

pub fn decode(path: &Path) -> Result<ImageData, ImageReaderError> {
    let mut raw = load_raw(path)?;
    raw.data.force_integer();

    Ok(ImageData {
        width: raw.width,
        height: raw.height,
        cpp: raw.cpp,
        data: PixelData::U16(raw.pixels_u16().to_vec()),
    })
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
enum RawFormat {
    Tiff,
    Raf,
    Cr3,
    Crw,
}

#[cfg(test)]
pub fn image_data(path: &Path, limit: ReadLimit) -> Result<Vec<u8>, ImageReaderError> {
    let data = std::fs::read(path).map_err(|e| ImageReaderError::new(e.to_string()))?;

    let raw = match detect(&data) {
        Some(RawFormat::Tiff) => tiff::raw_data(&data),
        Some(RawFormat::Raf) => raf::raw_data(&data),
        Some(RawFormat::Cr3) => cr3::raw_data(&data),
        Some(RawFormat::Crw) => crw::raw_data(&data),
        None => None,
    }
    .ok_or_else(|| ImageReaderError::new("could not locate raw image data"))?;

    Ok(match limit {
        ReadLimit::All => raw,
        ReadLimit::First(n) => raw[..raw.len().min(n)].to_vec(),
    })
}

#[cfg(test)]
fn detect(data: &[u8]) -> Option<RawFormat> {
    if data.len() >= 16 && &data[0..16] == b"FUJIFILMCCD-RAW " {
        return Some(RawFormat::Raf);
    }
    if data.len() >= 14 && &data[0..2] == b"II" && &data[6..14] == b"HEAPCCDR" {
        return Some(RawFormat::Crw);
    }
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        return Some(RawFormat::Cr3);
    }
    if is_tiff(data) {
        return Some(RawFormat::Tiff);
    }
    None
}

#[cfg(test)]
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
