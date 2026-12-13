//! Where a file's image-data stream comes from, and how its bytes are fed
//! to the hashers — either during the full stage's single sequential pass,
//! or by positioned reads (the shallow stage, and streams whose bytes are
//! not in file order).

use std::hash::Hasher;
use std::io::{Read, Seek};

use super::source::{Fail, Parse, Src};

/// Upper bound on the extents one file may declare (the old extractors
/// would have tried to allocate for any count); keeps a hostile header from
/// allocating gigabytes.
pub(super) const MAX_EXTENTS: usize = 1 << 22;

/// Packet size of an M2TS stream and the bytes skipped at the start of
/// each packet (4-byte arrival timestamp + 0x47 sync byte).
pub(super) const M2TS_PACKET: u64 = 192;
const M2TS_SKIP: u64 = 5;

/// The bytes of an image-data stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Source {
    /// File extents `(offset, length)` in stream order.
    Extents(Vec<(u64, u64)>),
    /// MPEG-2 transport stream with 192-byte packets: the last 187 bytes of
    /// every whole packet before `packets_end`, then `[packets_end, len)`
    /// whole (a trailing partial packet, as the old code hashed it).
    M2ts { packets_end: u64, len: u64 },
    /// From `start` through the first `FF D9` (inclusive), or to `len`.
    UntilEoi { start: u64, len: u64 },
    /// Bytes computed in memory (decoded raster pixels).
    Memory(Vec<u8>),
}

/// An image-data stream: its source, truncated to `cap` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Stream {
    pub(super) source: Source,
    pub(super) cap: u64,
}

impl Stream {
    pub(super) fn new(source: Source) -> Self {
        Self {
            source,
            cap: u64::MAX,
        }
    }

    pub(super) fn capped(mut self, cap: u64) -> Self {
        self.cap = self.cap.min(cap);
        self
    }

    /// Whether the bytes come in ascending file order, so the full stage
    /// can hash them during its sequential pass.
    pub(super) fn is_sequential(&self) -> bool {
        match &self.source {
            Source::Extents(list) => list.windows(2).all(|w| w[0].0 + w[0].1 <= w[1].0),
            Source::M2ts { .. } | Source::UntilEoi { .. } => true,
            Source::Memory(_) => false,
        }
    }
}

/// Extents in stream order; contiguous neighbours are merged (the bytes
/// are the same).
#[derive(Default)]
pub(super) struct Extents {
    list: Vec<(u64, u64)>,
    total: u64,
}

impl Extents {
    pub(super) fn total(&self) -> u64 {
        self.total
    }

    pub(super) fn push(&mut self, off: u64, len: u64) -> Parse<()> {
        if len == 0 {
            return Ok(());
        }
        off.checked_add(len).ok_or(Fail::Bad)?;
        self.total = self.total.saturating_add(len);
        if let Some(last) = self.list.last_mut() {
            if last.0 + last.1 == off {
                last.1 += len;
                return Ok(());
            }
        }
        if self.list.len() >= MAX_EXTENTS {
            return Err(Fail::Bad);
        }
        self.list.push((off, len));
        Ok(())
    }

    pub(super) fn stream(self) -> Stream {
        Stream::new(Source::Extents(self.list))
    }
}

/// Receives stream bytes up to a limit, hashing them with seahash (the
/// streaming hasher equals `seahash::hash` of the concatenation) and
/// optionally BLAKE3.
pub(super) struct Sink {
    sea: seahash::SeaHasher,
    blake: Option<blake3::Hasher>,
    fed: u64,
    limit: u64,
}

impl Sink {
    pub(super) fn new(limit: u64, blake: bool) -> Self {
        Self {
            sea: seahash::SeaHasher::new(),
            blake: blake.then(blake3::Hasher::new),
            fed: 0,
            limit,
        }
    }

    pub(super) fn full(&self) -> bool {
        self.fed >= self.limit
    }

    pub(super) fn remaining(&self) -> u64 {
        self.limit - self.fed.min(self.limit)
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        let n = (bytes.len() as u64).min(self.remaining()) as usize;
        let bytes = &bytes[..n];
        self.sea.write(bytes);
        if let Some(b) = &mut self.blake {
            b.update(bytes);
        }
        self.fed += n as u64;
    }

    pub(super) fn sea(&self) -> u64 {
        self.sea.finish()
    }

    pub(super) fn blake(&self) -> Option<super::Digest> {
        self.blake.as_ref().map(super::Digest::from_hasher)
    }
}

const READ_CHUNK: u64 = 256 * 1024;

/// Feed `stream` to `sink` by positioned reads, stopping when the sink is
/// full.
pub(super) fn read_into<R: Read + Seek>(
    src: &mut Src<R>,
    stream: &Stream,
    sink: &mut Sink,
) -> Parse<()> {
    let mut sub = Sink::new(stream.cap, false);
    let mut out = |sink: &mut Sink, bytes: &[u8]| {
        let n = (bytes.len() as u64).min(sub.remaining()) as usize;
        sub.fed += n as u64;
        sink.feed(&bytes[..n]);
        !(sink.full() || sub.full())
    };
    if sink.full() || stream.cap == 0 {
        return Ok(());
    }
    let mut buf = Vec::new();
    match &stream.source {
        Source::Memory(bytes) => {
            out(sink, bytes);
        }
        Source::Extents(list) => {
            'outer: for &(off, len) in list {
                let mut p = off;
                while p < off + len {
                    let want = (off + len - p)
                        .min(READ_CHUNK)
                        .min(sink.remaining())
                        .min(stream.cap);
                    buf.resize(want as usize, 0);
                    src.read_at(p, &mut buf)?;
                    if !out(sink, &buf) {
                        break 'outer;
                    }
                    p += want;
                }
            }
        }
        Source::M2ts { packets_end, len } => {
            let per_read = 341 * M2TS_PACKET;
            let mut p = 0;
            while p < *packets_end {
                let n = per_read.min(packets_end - p);
                buf.resize(n as usize, 0);
                src.read_at(p, &mut buf)?;
                for packet in buf.chunks(M2TS_PACKET as usize) {
                    if !out(sink, &packet[M2TS_SKIP as usize..]) {
                        return Ok(());
                    }
                }
                p += n;
            }
            if p < *len {
                let n = (len - p).min(sink.remaining()).min(READ_CHUNK);
                buf.resize(n as usize, 0);
                src.read_at(p, &mut buf)?;
                out(sink, &buf);
            }
        }
        Source::UntilEoi { start, len } => {
            let mut eoi = Eoi::default();
            let mut p = *start;
            while p < *len && !eoi.done {
                let n = (len - p).min(READ_CHUNK).min(sink.remaining() + 1);
                buf.resize(n as usize, 0);
                src.read_at(p, &mut buf)?;
                let take = eoi.scan(&buf);
                if !out(sink, &buf[..take]) {
                    break;
                }
                p += n;
            }
        }
    }
    Ok(())
}

/// Finds the end of the first `FF D9` across chunk boundaries.
#[derive(Default)]
struct Eoi {
    prev_ff: bool,
    done: bool,
}

impl Eoi {
    /// How many bytes of `chunk` belong to the stream.
    fn scan(&mut self, chunk: &[u8]) -> usize {
        if self.done || chunk.is_empty() {
            return 0;
        }
        if self.prev_ff && chunk[0] == 0xD9 {
            self.done = true;
            return 1;
        }
        if let Some(i) = chunk.windows(2).position(|w| w == [0xFF, 0xD9]) {
            self.done = true;
            return i + 2;
        }
        self.prev_ff = chunk[chunk.len() - 1] == 0xFF;
        chunk.len()
    }
}

/// Feeds a sequential stream from the full stage's single pass.
pub(super) struct Sequential<'s> {
    stream: &'s Stream,
    idx: usize,
    fed: u64,
    eoi: Eoi,
}

impl<'s> Sequential<'s> {
    pub(super) fn new(stream: &'s Stream) -> Self {
        Self {
            stream,
            idx: 0,
            fed: 0,
            eoi: Eoi::default(),
        }
    }

    /// The file bytes `chunk`, which start at file offset `pos`.
    pub(super) fn feed(&mut self, pos: u64, chunk: &[u8], sink: &mut Sink) {
        let end = pos + chunk.len() as u64;
        let cap = self.stream.cap;
        let mut emit = |fed: &mut u64, a: u64, b: u64| {
            let bytes = &chunk[(a - pos) as usize..(b - pos) as usize];
            let n = (bytes.len() as u64).min(cap - (*fed).min(cap)) as usize;
            sink.feed(&bytes[..n]);
            *fed += n as u64;
        };
        match &self.stream.source {
            Source::Extents(list) => {
                while let Some(&(off, len)) = list.get(self.idx) {
                    if off >= end {
                        break;
                    }
                    let (a, b) = (off.max(pos), (off + len).min(end));
                    if a < b {
                        emit(&mut self.fed, a, b);
                    }
                    if off + len <= end {
                        self.idx += 1;
                    } else {
                        break;
                    }
                }
            }
            Source::M2ts { packets_end, len } => {
                let mut p = pos;
                while p < end {
                    if p >= *packets_end {
                        let b = end.min(*len);
                        if p < b {
                            emit(&mut self.fed, p, b);
                        }
                        break;
                    }
                    let first = p / M2TS_PACKET * M2TS_PACKET + M2TS_SKIP;
                    if p < first {
                        p = first;
                        continue;
                    }
                    let b = (p / M2TS_PACKET + 1) * M2TS_PACKET;
                    let b = b.min(end);
                    emit(&mut self.fed, p, b);
                    p = b;
                }
            }
            Source::UntilEoi { start, len } => {
                let a = pos.max(*start);
                if a < end.min(*len) {
                    let slice = &chunk[(a - pos) as usize..(end.min(*len) - pos) as usize];
                    let take = self.eoi.scan(slice) as u64;
                    if take > 0 {
                        emit(&mut self.fed, a, a + take);
                    }
                }
            }
            Source::Memory(_) => {}
        }
    }
}
