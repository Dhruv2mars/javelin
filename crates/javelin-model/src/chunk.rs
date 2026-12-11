//! Content-defined chunking of large files (vcs.md section 2, "Identity and hashes").
//!
//! A file is always named by the SHA-256 of its whole bytes. A file over [`CHUNK_THRESHOLD`]
//! is also stored as chunks of about 1 MiB, so an edit re-sends only the chunks around it and
//! equal chunks are stored once. Boundaries come from a FastCDC-style gear hash with
//! normalized chunking:
//!
//! - The gear hash is `fp = (fp << 1) + GEAR[byte]`. Bit k of `fp` depends on the last k + 1
//!   bytes, so the top bits, which the masks test, depend on a 43- to 64-byte window.
//! - No cut comes before [`MIN_CHUNK`] bytes. Hashing starts 64 bytes before that, so the
//!   window is full at the first possible cut and the first `MIN_CHUNK - 64` bytes of each
//!   chunk are skipped, as FastCDC does.
//! - Between `MIN_CHUNK` and [`AVG_CHUNK`] a cut needs the top 22 bits zero; after it, the top
//!   18 bits (normalization level 2). That narrows sizes around the average.
//! - [`MAX_CHUNK`] always cuts.
//!
//! Sizes: 256 KiB / 1 MiB / 4 MiB. The minimum skips a quarter of the gear work and bounds the
//! chunk count; the average is the spec's 1 MB; the maximum bounds the memory and upload unit
//! of one chunk and equals the threshold, so a chunked file always has at least two chunks.
//!
//! Everything here is part of the format: the gear table, the sizes, the masks and the order
//! of the tests. Changing any of them changes chunk IDs, so it would need a new format.

use sha2::{Digest, Sha256};

use crate::{
    ContentId, Error, Result,
    wire::{Reader, Writer},
};

pub const MIN_CHUNK: u32 = 256 * 1024;
pub const AVG_CHUNK: u32 = 1024 * 1024;
pub const MAX_CHUNK: u32 = 4 * 1024 * 1024;
/// Files larger than this are chunked; files up to it are stored whole.
pub const CHUNK_THRESHOLD: u64 = 4 * 1024 * 1024;

/// Bytes of history the gear hash needs before its top bit covers a full window.
const WINDOW: u32 = 64;
const HASH_FROM: u32 = MIN_CHUNK - WINDOW;
/// Top 22 bits before the average, top 18 after.
const MASK_SMALL: u64 = !0 << (64 - 22);
const MASK_LARGE: u64 = !0 << (64 - 18);

/// The seed of the gear table: the bytes "javelin\0" read big-endian.
pub const GEAR_SEED: u64 = u64::from_be_bytes(*b"javelin\0");

/// The gear table: 256 consecutive SplitMix64 outputs from [`GEAR_SEED`]. A fixed generator
/// rather than a pasted table, so anyone can regenerate and check it.
pub const GEAR: [u64; 256] = gear_table();

const fn gear_table() -> [u64; 256] {
    let mut table = [0; 256];
    let mut state = GEAR_SEED;
    let mut i = 0;
    while i < 256 {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = z ^ (z >> 31);
        i += 1;
    }
    table
}

/// One chunk found while streaming: where it lies in the file and its ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChunkRef {
    pub id: ContentId,
    pub offset: u64,
    pub len: u32,
}

/// One entry of a chunk list.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ChunkEntry {
    pub id: ContentId,
    pub len: u32,
}

/// How a file's content is stored: whole, or as a chunk list under the whole-file ID.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum ContentLayout {
    /// Stored as one object named by its ID. Always the case up to [`CHUNK_THRESHOLD`].
    Whole { id: ContentId, size: u64 },
    /// Stored as chunks. Always the case above [`CHUNK_THRESHOLD`].
    Chunked(ChunkList),
}

/// The chunks of one large file, in order. Construction checks the shape (sizes, total,
/// threshold); [`ContentVerifier`] checks that bytes reassemble to it.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct ChunkList {
    id: ContentId,
    size: u64,
    chunks: Vec<ChunkEntry>,
}

impl ChunkList {
    /// Checks the shape every canonical chunk list has: more than the threshold in total, every
    /// chunk 1 to `MAX_CHUNK` bytes, and every chunk but the last at least `MIN_CHUNK`.
    pub fn new(id: ContentId, chunks: Vec<ChunkEntry>) -> Result<Self> {
        let bad = |why: &str| Err(Error::Invalid(format!("invalid chunk list: {why}")));
        let size = chunks.iter().map(|c| u64::from(c.len)).sum::<u64>();
        if size <= CHUNK_THRESHOLD {
            return bad("a file up to the threshold is stored whole");
        }
        if chunks.iter().any(|c| c.len == 0 || c.len > MAX_CHUNK) {
            return bad("a chunk is empty or over the maximum");
        }
        if chunks[..chunks.len() - 1].iter().any(|c| c.len < MIN_CHUNK) {
            return bad("a chunk before the last is under the minimum");
        }
        Ok(Self { id, size, chunks })
    }

    pub fn id(&self) -> ContentId {
        self.id
    }
    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn chunks(&self) -> &[ChunkEntry] {
        &self.chunks
    }
}

const LAYOUT_DOMAIN: &[u8] = b"javelin-chunks\0";
const LAYOUT_FORMAT: u8 = 1;

impl ContentLayout {
    pub fn id(&self) -> ContentId {
        match self {
            Self::Whole { id, .. } => *id,
            Self::Chunked(list) => list.id,
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Self::Whole { size, .. } => *size,
            Self::Chunked(list) => list.size,
        }
    }

    /// Canonical bytes: domain tag, format, then `0, id, size` for whole content or
    /// `1, id, count, (chunk id, len)*` for a chunk list.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(LAYOUT_DOMAIN);
        w.u8(LAYOUT_FORMAT);
        match self {
            Self::Whole { id, size } => {
                w.u8(0);
                w.bytes(id.as_bytes());
                w.u64(*size);
            }
            Self::Chunked(list) => {
                w.u8(1);
                w.bytes(list.id.as_bytes());
                // A chunk list over u32::MAX entries would be a 4 PiB file.
                w.u32(list.chunks.len() as u32);
                for chunk in &list.chunks {
                    w.bytes(chunk.id.as_bytes());
                    w.u32(chunk.len);
                }
            }
        }
        w.finish()
    }

    /// Reads `encode` output and refuses anything else, including a whole layout over the
    /// threshold and a chunk list of the wrong shape.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes, "content layout");
        r.expect(LAYOUT_DOMAIN)?;
        if r.u8()? != LAYOUT_FORMAT {
            return Err(r.bad("unknown format"));
        }
        let layout = match r.u8()? {
            0 => {
                let id = ContentId::from_bytes(r.array()?);
                let size = r.u64()?;
                if size > CHUNK_THRESHOLD {
                    return Err(r.bad("a file over the threshold is chunked"));
                }
                Self::Whole { id, size }
            }
            1 => {
                let id = ContentId::from_bytes(r.array()?);
                let count = r.u32()? as usize;
                // Each entry is 36 bytes; check before allocating for a claimed count.
                if r.remaining() as u64 != count as u64 * 36 {
                    return Err(r.bad("chunk count does not match the bytes"));
                }
                let mut chunks = Vec::with_capacity(count);
                for _ in 0..count {
                    let id = ContentId::from_bytes(r.array()?);
                    chunks.push(ChunkEntry { id, len: r.u32()? });
                }
                Self::Chunked(ChunkList::new(id, chunks)?)
            }
            other => return Err(r.bad(format_args!("layout kind {other}"))),
        };
        r.end()?;
        Ok(layout)
    }

    /// A verifier for the reassembled bytes of this content.
    pub fn verifier(&self) -> ContentVerifier {
        ContentVerifier {
            expected: self.clone(),
            chunker: Chunker::new(),
            seen: 0,
            error: None,
        }
    }
}

/// Splits a stream of bytes into chunks while hashing the whole file, in one pass. Bytes may
/// arrive in pieces of any size; the result never depends on how the stream was split. Memory
/// is the hash states plus the chunk list, never the file.
pub struct Chunker {
    whole: Sha256,
    /// The current chunk's hash. None while in the first chunk, whose hash is the whole-file
    /// hash at its end, so the first chunk is hashed once.
    chunk: Option<Sha256>,
    fp: u64,
    /// Bytes in the current chunk so far.
    len: u32,
    /// Offset of the current chunk in the file.
    start: u64,
    chunks: Vec<ChunkEntry>,
    /// Chunk refs not yet reported, held until the file is known to be over the threshold.
    pending: Vec<ChunkRef>,
}

impl Default for Chunker {
    fn default() -> Self {
        Self::new()
    }
}

/// The result of a finished stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chunked {
    /// The last chunk, when the file is chunked; every earlier one was returned by `update`.
    pub last: Option<ChunkRef>,
    pub layout: ContentLayout,
}

impl Chunker {
    pub fn new() -> Self {
        Self {
            whole: Sha256::new(),
            chunk: None,
            fp: 0,
            len: 0,
            start: 0,
            chunks: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// Bytes so far.
    pub fn size(&self) -> u64 {
        self.start + u64::from(self.len)
    }

    /// Feeds the next piece. Returns the chunks completed by it, but only once the file is
    /// known to be over the threshold: chunks of a file stored whole are never reported.
    pub fn update(&mut self, piece: &[u8]) -> Vec<ChunkRef> {
        let mut at = 0;
        // Start of the bytes of `piece` not yet given to the hashers.
        let mut hashed = 0;
        while at < piece.len() {
            if self.len < HASH_FROM {
                let skip = ((HASH_FROM - self.len) as usize).min(piece.len() - at);
                self.len += skip as u32;
                at += skip;
                continue;
            }
            // One region at a time, so the loop tests one mask: up to the minimum (no cut),
            // up to the average (the small mask), then up to the maximum (the large one).
            let (mask, stop) = if self.len < MIN_CHUNK {
                (0, MIN_CHUNK)
            } else if self.len < AVG_CHUNK {
                (MASK_SMALL, AVG_CHUNK)
            } else {
                (MASK_LARGE, MAX_CHUNK)
            };
            let room = ((stop - self.len) as usize).min(piece.len() - at);
            let region = &piece[at..at + room];
            let mut fp = self.fp;
            let mut found = None;
            for (i, &byte) in region.iter().enumerate() {
                fp = (fp << 1).wrapping_add(GEAR[byte as usize]);
                // Regions with a mask start at MIN_CHUNK, so any match here may cut.
                if mask != 0 && fp & mask == 0 {
                    found = Some(i + 1);
                    break;
                }
            }
            let used = found.unwrap_or(room);
            self.fp = fp;
            self.len += used as u32;
            at += used;
            let cut = found.is_some() || self.len == MAX_CHUNK;
            if cut {
                self.hash(&piece[hashed..at]);
                hashed = at;
                self.cut();
            }
        }
        self.hash(&piece[hashed..]);
        if self.size() > CHUNK_THRESHOLD {
            std::mem::take(&mut self.pending)
        } else {
            Vec::new()
        }
    }

    fn hash(&mut self, bytes: &[u8]) {
        self.whole.update(bytes);
        if let Some(chunk) = &mut self.chunk {
            chunk.update(bytes);
        }
    }

    fn cut(&mut self) {
        let digest = match self.chunk.replace(Sha256::new()) {
            Some(chunk) => chunk.finalize(),
            None => self.whole.clone().finalize(),
        };
        let id = ContentId::from_bytes(digest.into());
        self.chunks.push(ChunkEntry { id, len: self.len });
        self.pending.push(ChunkRef {
            id,
            offset: self.start,
            len: self.len,
        });
        self.start += u64::from(self.len);
        self.len = 0;
        self.fp = 0;
    }

    /// Ends the stream: the whole-file ID and how the content is stored.
    pub fn finish(mut self) -> Chunked {
        let size = self.size();
        if size <= CHUNK_THRESHOLD {
            let id = ContentId::from_bytes(self.whole.finalize().into());
            return Chunked {
                last: None,
                layout: ContentLayout::Whole { id, size },
            };
        }
        let last = (self.len > 0).then(|| {
            self.cut();
            *self.pending.last().expect("cut pushed a ref")
        });
        let id = ContentId::from_bytes(self.whole.finalize().into());
        let list = ChunkList {
            id,
            size,
            chunks: self.chunks,
        };
        Chunked {
            last,
            layout: ContentLayout::Chunked(list),
        }
    }
}

/// Checks that bytes, fed in order in pieces of any size, are exactly a stated content: the
/// whole-file ID and size, and for a chunk list every chunk's ID and length, with boundaries
/// re-derived from the bytes, so only the canonical list for those bytes passes.
pub struct ContentVerifier {
    expected: ContentLayout,
    chunker: Chunker,
    seen: usize,
    error: Option<Error>,
}

impl ContentVerifier {
    pub fn update(&mut self, piece: &[u8]) {
        if self.error.is_some() {
            return;
        }
        for found in self.chunker.update(piece) {
            self.check(found);
        }
    }

    fn check(&mut self, found: ChunkRef) {
        let expected = match &self.expected {
            ContentLayout::Chunked(list) => list.chunks.get(self.seen).copied(),
            ContentLayout::Whole { .. } => None,
        };
        self.seen += 1;
        if expected
            != Some(ChunkEntry {
                id: found.id,
                len: found.len,
            })
        {
            self.error = Some(Error::Corrupt(format!(
                "content {}: chunk {} at offset {} is {} ({} bytes), not the listed chunk",
                self.expected.id(),
                self.seen - 1,
                found.offset,
                found.id,
                found.len
            )));
        }
    }

    pub fn finish(mut self) -> Result<()> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        let expected = self.expected.clone();
        let chunked = std::mem::take(&mut self.chunker).finish();
        if let Some(last) = chunked.last {
            self.check(last);
            if let Some(error) = self.error.take() {
                return Err(error);
            }
        }
        let actual = chunked.layout;
        if actual.id() != expected.id() {
            return Err(Error::HashMismatch {
                expected: expected.id(),
                actual: actual.id(),
            });
        }
        if actual != expected {
            return Err(Error::Corrupt(format!(
                "content {}: {} bytes do not reassemble to the stated layout",
                expected.id(),
                actual.size()
            )));
        }
        Ok(())
    }
}
