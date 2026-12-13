//! Generic rasters (WebP, GIF, BMP, ICO, PNM, QOI, HDR, EXR, farbfeld),
//! identical to the old `image_reader::raster`: the stream is the decoded
//! RGBA8 pixels, so container metadata never matters. Decoding needs the
//! whole file, so these formats are read whole even in the shallow stage
//! (the caller buffers them; see `RASTER_MAX`).

use std::io::{Cursor, Read, Seek};
use std::path::Path;

use image::{ImageFormat, ImageReader};

use super::source::{Fail, Parse, Src};
use super::stream::{Source, Stream};

pub(super) fn stream<R: Read + Seek>(src: &mut Src<R>, name: &Path, max: u64) -> Parse<Stream> {
    // `image::open`: the format comes from the extension alone.
    let format = name
        .extension()
        .filter(|e| !e.is_empty())
        .and_then(ImageFormat::from_extension)
        .ok_or(Fail::Bad)?;
    let bytes = src.vec_at(0, src.len(), max)?;
    let img = ImageReader::with_format(Cursor::new(bytes), format)
        .decode()
        .map_err(|_| Fail::Bad)?;
    Ok(Stream::new(Source::Memory(img.to_rgba8().into_raw())))
}
