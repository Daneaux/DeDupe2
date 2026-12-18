use std::path::Path;

#[cfg(test)]
use super::types::ReadLimit;
use super::types::{ImageData, ImageReaderError, PixelData};

// Some exports start with an HTTP error immediately followed by the
// original JPEG. Never search arbitrarily for embedded thumbnails.
const ERROR_PREFIX: &[u8] = b"Service Unavailable";
const WRAPPED_HEAD: usize = ERROR_PREFIX.len() + 3;

pub(crate) fn wrapped_jpeg_start(head: &[u8]) -> Option<usize> {
    head.strip_prefix(ERROR_PREFIX)?
        .starts_with(&[0xff, 0xd8, 0xff])
        .then_some(ERROR_PREFIX.len())
}

pub(crate) fn is_wrapped_jpeg(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; WRAPPED_HEAD];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && wrapped_jpeg_start(&head).is_some()
}

pub fn decode(path: &Path) -> Result<ImageData, ImageReaderError> {
    let img = image::open(path)
        .or_else(|original| {
            use std::io::Read;
            let mut file = std::fs::File::open(path)?;
            let mut head = [0u8; WRAPPED_HEAD];
            if file.read_exact(&mut head).is_err() || wrapped_jpeg_start(&head).is_none() {
                return Err(original);
            }
            let mut bytes = head[ERROR_PREFIX.len()..].to_vec();
            file.read_to_end(&mut bytes)?;
            image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
        })
        .map_err(|e| ImageReaderError::new(e.to_string()))?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();

    Ok(ImageData {
        width: width as usize,
        height: height as usize,
        cpp: 4,
        data: PixelData::U8(rgba.into_raw()),
    })
}

#[cfg(test)]
pub fn image_data(path: &Path, limit: ReadLimit) -> Result<Vec<u8>, ImageReaderError> {
    let data = std::fs::read(path).map_err(|e| ImageReaderError::new(e.to_string()))?;
    let stripped = strip_metadata(&data)?;

    Ok(match limit {
        ReadLimit::All => stripped,
        ReadLimit::First(n) => stripped[..stripped.len().min(n)].to_vec(),
    })
}

#[cfg(test)]
fn strip_metadata(data: &[u8]) -> Result<Vec<u8>, ImageReaderError> {
    if data.len() < 2 || data[0] != 0xFF || data[1] != 0xD8 {
        return Err(ImageReaderError::new("not a JPEG file"));
    }

    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..2]);

    let mut i = 2;
    while i < data.len() {
        if data[i] != 0xFF {
            out.push(data[i]);
            i += 1;
            continue;
        }

        if i + 1 >= data.len() {
            break;
        }
        let marker = data[i + 1];

        if marker == 0x01 || (0xD0..=0xD7).contains(&marker) || marker == 0xD9 {
            out.extend_from_slice(&data[i..i + 2]);
            if marker == 0xD9 {
                break;
            }
            i += 2;
            continue;
        }

        if i + 4 > data.len() {
            break;
        }
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if len < 2 || i + 2 + len > data.len() {
            return Err(ImageReaderError::new("malformed JPEG segment"));
        }

        if marker != 0xE1 {
            out.extend_from_slice(&data[i..i + 2 + len]);
        }

        if marker == 0xDA {
            out.extend_from_slice(&data[i + 2 + len..]);
            break;
        }

        i += 2 + len;
    }

    Ok(out)
}
