//! Positioned, unbuffered reads for the format parsers, and the parse error
//! type they share.
//!
//! Parsers never read a file sequentially: they ask for exactly the header
//! bytes they need at exact offsets, so the bytes delivered by the
//! underlying reader are the bytes the parser looked at (plus the small
//! sniffing head, read once and served from memory afterwards).

use std::io::{self, Read, Seek, SeekFrom};

/// Bytes read once up front for format sniffing; later reads that fall
/// entirely inside it are served from memory.
pub(super) const HEAD_LEN: usize = 1024;

/// Why a parser gave up.
#[derive(Debug)]
pub(super) enum Fail {
    /// The reader failed: the caller reports this as an error.
    Io(io::Error),
    /// The content is not the format the parser expected (or the old
    /// extractor would have rejected or panicked on it): the file is not
    /// recognized as that format.
    Bad,
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Self {
        Fail::Io(e)
    }
}

pub(super) type Parse<T> = Result<T, Fail>;

/// A reader with a known length and a cached head.
pub(super) struct Src<'a, R: Read + Seek> {
    reader: &'a mut R,
    len: u64,
    head: Vec<u8>,
}

impl<'a, R: Read + Seek> Src<'a, R> {
    /// Wraps `reader` (whose length is `len`) and reads its head.
    pub(super) fn new(reader: &'a mut R, len: u64) -> io::Result<Self> {
        let want = (len.min(HEAD_LEN as u64)) as usize;
        let mut head = vec![0u8; want];
        reader.seek(SeekFrom::Start(0))?;
        let got = fill(reader, &mut head)?;
        head.truncate(got);
        Ok(Self { reader, len, head })
    }

    pub(super) fn len(&self) -> u64 {
        self.len
    }

    /// The first bytes of the file (up to [`HEAD_LEN`]).
    pub(super) fn head(&self) -> &[u8] {
        &self.head
    }

    /// Fill `buf` from offset `off`. A range beyond the end of the file, or
    /// a short read, is [`Fail::Bad`].
    pub(super) fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Parse<()> {
        let end = off.checked_add(buf.len() as u64).ok_or(Fail::Bad)?;
        if end > self.len {
            return Err(Fail::Bad);
        }
        if end <= self.head.len() as u64 {
            buf.copy_from_slice(&self.head[off as usize..end as usize]);
            return Ok(());
        }
        self.reader.seek(SeekFrom::Start(off))?;
        if fill(self.reader, buf)? == buf.len() {
            Ok(())
        } else {
            Err(Fail::Bad)
        }
    }

    /// `n` bytes at `off`; `n` above `cap` is [`Fail::Bad`] so an absurd
    /// header length can never allocate more than `cap`.
    pub(super) fn vec_at(&mut self, off: u64, n: u64, cap: u64) -> Parse<Vec<u8>> {
        if n > cap || n > self.len {
            return Err(Fail::Bad);
        }
        let mut v = vec![0u8; n as usize];
        self.read_at(off, &mut v)?;
        Ok(v)
    }

    pub(super) fn array<const N: usize>(&mut self, off: u64) -> Parse<[u8; N]> {
        let mut b = [0u8; N];
        self.read_at(off, &mut b)?;
        Ok(b)
    }

    pub(super) fn be_u32(&mut self, off: u64) -> Parse<u32> {
        Ok(u32::from_be_bytes(self.array(off)?))
    }
}

/// Read until `buf` is full or EOF; returns the byte count.
pub(super) fn fill(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Random access to a file region by absolute `usize` position, for parsers
/// ported from the old whole-file-in-memory extractors: `get` returns
/// `None` exactly where the old `data.get(..)` did (past the end of the
/// file). A window (typically one box) is loaded up front; anything outside
/// it is read on demand.
pub(super) struct View<'s, 'a, R: Read + Seek> {
    src: &'s mut Src<'a, R>,
    win_start: u64,
    win: Vec<u8>,
    err: Option<io::Error>,
    /// Set when the old code would have panicked (arithmetic overflow).
    poisoned: bool,
}

impl<'s, 'a, R: Read + Seek> View<'s, 'a, R> {
    /// A view whose window is `[start, start + len)`, clipped to the file
    /// and to `cap` bytes.
    pub(super) fn new(src: &'s mut Src<'a, R>, start: u64, len: u64, cap: u64) -> Parse<Self> {
        let start = start.min(src.len());
        let n = len.min(src.len() - start).min(cap);
        let win = src.vec_at(start, n, cap)?;
        Ok(Self {
            src,
            win_start: start,
            win,
            err: None,
            poisoned: false,
        })
    }

    pub(super) fn file_len(&self) -> usize {
        self.src.len() as usize
    }

    pub(super) fn get<const N: usize>(&mut self, pos: usize) -> Option<[u8; N]> {
        let end = pos.checked_add(N)? as u64;
        if end > self.src.len() {
            return None;
        }
        let pos = pos as u64;
        if pos >= self.win_start && end <= self.win_start + self.win.len() as u64 {
            let at = (pos - self.win_start) as usize;
            return self.win[at..at + N].try_into().ok();
        }
        match self.src.array::<N>(pos) {
            Ok(b) => Some(b),
            Err(Fail::Io(e)) => {
                self.err.get_or_insert(e);
                None
            }
            Err(Fail::Bad) => None,
        }
    }

    /// `n` bytes at `pos` (n at most `cap`), or `None` past the end.
    pub(super) fn bulk(&mut self, pos: usize, n: usize, cap: usize) -> Option<Vec<u8>> {
        if n > cap {
            self.poisoned = true;
            return None;
        }
        match self.src.vec_at(pos as u64, n as u64, cap as u64) {
            Ok(v) => Some(v),
            Err(Fail::Io(e)) => {
                self.err.get_or_insert(e);
                None
            }
            Err(Fail::Bad) => None,
        }
    }

    pub(super) fn u8(&mut self, pos: usize) -> Option<u8> {
        self.get::<1>(pos).map(|b| b[0])
    }

    pub(super) fn u16(&mut self, pos: usize) -> Option<u16> {
        self.get(pos).map(u16::from_be_bytes)
    }

    pub(super) fn u32(&mut self, pos: usize) -> Option<u32> {
        self.get(pos).map(u32::from_be_bytes)
    }

    pub(super) fn u64(&mut self, pos: usize) -> Option<u64> {
        self.get(pos).map(u64::from_be_bytes)
    }

    pub(super) fn le_u16(&mut self, pos: usize) -> Option<u16> {
        self.get(pos).map(u16::from_le_bytes)
    }

    pub(super) fn le_u32(&mut self, pos: usize) -> Option<u32> {
        self.get(pos).map(u32::from_le_bytes)
    }

    /// Big-endian integer of `size` bytes (sizes above 8 keep the low 64
    /// bits, as the old shift-and-or loop did).
    pub(super) fn uint(&mut self, pos: usize, size: u8) -> Option<u64> {
        let mut v = 0u64;
        for i in 0..size as usize {
            v = (v << 8) | u64::from(self.u8(pos.checked_add(i)?)?);
        }
        Some(v)
    }

    /// Record that the old code would have panicked here.
    pub(super) fn poison<T>(&mut self) -> Option<T> {
        self.poisoned = true;
        None
    }

    /// Checked `a + b`, poisoning on overflow (the old code's debug panic).
    pub(super) fn add(&mut self, a: usize, b: usize) -> Option<usize> {
        match a.checked_add(b) {
            Some(v) => Some(v),
            None => self.poison(),
        }
    }

    /// The parse result: I/O errors win, then poisoning, then `None` is
    /// [`Fail::Bad`].
    pub(super) fn finish<T>(self, result: Option<T>) -> Parse<T> {
        if let Some(e) = self.err {
            return Err(Fail::Io(e));
        }
        if self.poisoned {
            return Err(Fail::Bad);
        }
        result.ok_or(Fail::Bad)
    }
}

/// `Read + Seek` over a [`Src`] for third-party parsers (rawler's TIFF
/// reader), with a one-block cache so their many small reads don't each
/// hit the underlying reader.
///
/// Reads of [`SKIP_LARGE`] bytes or more are bounds-checked exactly like a
/// real read but filled with zeros instead: they are tag values (embedded
/// JPEG previews, maker notes, XMP) the caller never looks at. A caller that
/// does need such a value re-reads it (see `tiff::real_longs`).
pub(super) struct SrcReader<'s, 'a, R: Read + Seek> {
    src: &'s mut Src<'a, R>,
    pos: u64,
    block_start: u64,
    block: Vec<u8>,
    pub(super) err: Option<io::Error>,
}

const BLOCK: u64 = 4096;

/// Reads at least this large are not performed (see [`SrcReader`]).
pub(super) const SKIP_LARGE: u64 = 64 * 1024;

impl<'s, 'a, R: Read + Seek> SrcReader<'s, 'a, R> {
    pub(super) fn new(src: &'s mut Src<'a, R>) -> Self {
        Self {
            src,
            pos: 0,
            block_start: 0,
            block: Vec::new(),
            err: None,
        }
    }

    fn io_fail(&mut self, e: Fail) -> io::Error {
        match e {
            Fail::Io(e) => {
                let kind = e.kind();
                self.err.get_or_insert(e);
                io::Error::new(kind, "read failed")
            }
            Fail::Bad => io::Error::new(io::ErrorKind::UnexpectedEof, "past end of file"),
        }
    }
}

impl<R: Read + Seek> Read for SrcReader<'_, '_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let len = self.src.len();
        if self.pos >= len || buf.is_empty() {
            return Ok(0);
        }
        let avail = (len - self.pos).min(buf.len() as u64) as usize;
        if avail as u64 >= SKIP_LARGE {
            buf[..avail].fill(0);
            self.pos += avail as u64;
            return Ok(avail);
        }
        if avail as u64 >= BLOCK {
            // Large value: read it directly.
            let pos = self.pos;
            if let Err(e) = self.src.read_at(pos, &mut buf[..avail]) {
                return Err(self.io_fail(e));
            }
            self.pos += avail as u64;
            return Ok(avail);
        }
        let in_block =
            self.pos >= self.block_start && self.pos < self.block_start + self.block.len() as u64;
        if !in_block {
            let start = self.pos / BLOCK * BLOCK;
            let n = BLOCK.min(len - start);
            match self.src.vec_at(start, n, BLOCK) {
                Ok(v) => {
                    self.block_start = start;
                    self.block = v;
                }
                Err(e) => return Err(self.io_fail(e)),
            }
        }
        let at = (self.pos - self.block_start) as usize;
        let n = avail.min(self.block.len() - at);
        buf[..n].copy_from_slice(&self.block[at..at + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for SrcReader<'_, '_, R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.src.len().checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        match target {
            Some(p) => {
                self.pos = p;
                Ok(p)
            }
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek before start",
            )),
        }
    }
}
