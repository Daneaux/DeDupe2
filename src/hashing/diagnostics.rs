//! Read bounded headers only on demand. Never follow a movie's external
//! references or substitute a thumbnail for a missing original.
use super::{
    identity::{FileRef, VolumeId},
    store::MediaFailure,
    HashService,
};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

pub(crate) fn explain(path: &Path, issue: &MediaFailure) -> String {
    if issue.stage == "Read" {
        return issue.reason.clone();
    }
    match inspect(path, issue) {
        Ok(Some(why)) => why.into(),
        Ok(None) => issue.reason.clone(),
        Err(e) => e.to_string(),
    }
}

fn inspect(path: &Path, issue: &MediaFailure) -> io::Result<Option<&'static str>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        return Ok(Some("Empty file (0 bytes)"));
    }
    let mut head = [0; 32];
    let head = &mut head[..len.min(32) as usize];
    file.read_exact(head)?;
    let why = match issue.extension.as_str() {
        "psd" | "psb" if !head.starts_with(b"8BPS") => "Missing Photoshop signature",
        "psd" | "psb" => "Invalid or incomplete Photoshop document structure",
        "jpg" | "jpeg" if head.starts_with(b"Service Unavailable") => {
            "Server error text before JPEG data. Retry with the updated reader."
        }
        "jpg" | "jpeg" if !head.starts_with(&[0xff, 0xd8]) => "Missing JPEG start marker",
        "jpg" | "jpeg" => "JPEG segment structure could not be read",
        "crw" if head.get(6..14) == Some(b"HEAPCCDR") && len >= 14 => {
            let mut tail = [0; 4];
            file.seek(SeekFrom::End(-4))?;
            file.read_exact(&mut tail)?;
            let base = u32::from_le_bytes(head[2..6].try_into().unwrap()) as u64;
            let offset = u32::from_le_bytes(tail) as u64;
            if base + offset + 6 > len {
                "Canon CIFF directory points past the end of the file"
            } else if offset == 0 {
                "Canon CIFF directory offset is zero. Possible missing data."
            } else {
                "Canon CIFF sensor information could not be located"
            }
        }
        "tif" | "tiff" => {
            "TIFF image strips or tiles could not be located. Retry with the updated reader."
        }
        "mov" | "mp4" | "m4v" => return movie(&mut file, len),
        _ => return Ok(None),
    };
    Ok(Some(why))
}

fn movie(file: &mut File, len: u64) -> io::Result<Option<&'static str>> {
    let mut pos = 0;
    let mut alias = false;
    let mut media = false;
    let mut budget = 256 * 1024u64;
    for _ in 0..4096 {
        if len - pos < 8 {
            break;
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut h = [0; 8];
        file.read_exact(&mut h)?;
        let (size, header) = match u32::from_be_bytes(h[..4].try_into().unwrap()) {
            0 => (len - pos, 8),
            1 if len - pos >= 16 => {
                let mut n = [0; 8];
                file.read_exact(&mut n)?;
                (u64::from_be_bytes(n), 16)
            }
            n => (n as u64, 8),
        };
        if size < header || size > len - pos {
            return Ok(Some(if media {
                "Invalid movie box after media data. Full payload cannot be verified."
            } else {
                "Invalid or truncated movie box"
            }));
        }
        if &h[4..] == b"mdat" && size > header {
            media = true
        }
        if &h[4..] == b"moov" && budget > 0 {
            let n = (size - header).min(budget);
            budget -= n;
            let mut data = vec![0; n as usize];
            file.read_exact(&mut data)?;
            alias |= data
                .windows(24)
                .any(|b| &b[..4] == b"dref" && &b[16..20] == b"alis" && b[23] & 1 == 0);
        }
        pos += size;
    }
    if !media && len - pos < 8 {
        return Ok(Some(if alias {
            "Reference movie with an external alias and no embedded media (mdat)"
        } else {
            "No embedded movie data (mdat)"
        }));
    }
    Ok(None)
}

impl HashService {
    pub(crate) fn failure_path(
        &self,
        id: &VolumeId,
        root: &Path,
        issue: &MediaFailure,
    ) -> Result<std::path::PathBuf, String> {
        let file = FileRef {
            volume: id.clone(),
            rel_path: issue.path.clone(),
        };
        let path = self.identity().resolve(&file).ok_or("Volume unavailable")?;
        let located = self.identity().locate(&path).map_err(|e| e.to_string())?;
        if located.file != file || !located.path.starts_with(root) || !located.path.is_file() {
            return Err("File is outside the selected folder or has moved".into());
        }
        Ok(located.path)
    }
}
