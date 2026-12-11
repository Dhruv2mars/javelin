//! Format version 1 of the log's bytes: record frames, segment headers and footers, and the
//! small sidecar files. Every byte the log writes is encoded and decoded here, so a format
//! change touches this module alone. The crate docs describe the layout.

use javelin_model::{ContentId, Mode, Position, RepoPath};

use crate::{Error, Result};

/// The format version this module writes and reads.
pub const FORMAT_VERSION: u16 = 1;
/// The first byte of every frame. It also names the format version, so a frame in a batch is
/// self-describing.
pub const FRAME_MAGIC: u8 = 0xA1;
/// magic, type, length, position.
pub const FRAME_HEADER: usize = 14;
/// The header plus the trailing CRC32C.
pub const FRAME_OVERHEAD: usize = FRAME_HEADER + 4;
/// A frame always fits in one batch (node draft section 5: batches are at most 8 MB).
pub const MAX_FRAME: usize = 8 << 20;
pub const MAX_PAYLOAD: usize = MAX_FRAME - FRAME_OVERHEAD;
/// Longest session name in a session-record chunk.
pub const MAX_SESSION: usize = 1024;

pub(crate) const SEGMENT_MAGIC: [u8; 8] = *b"JVLOGSEG";
pub(crate) const SEGMENT_HEADER: usize = 24;
pub(crate) const SEAL_MAGIC: [u8; 8] = *b"JVLSEAL1";
pub(crate) const TRAILER: usize = 16;
const HINT_MAGIC: [u8; 8] = *b"JVLHINT1";
pub(crate) const HINT_LEN: usize = 52;
const UPLOADED_MAGIC: [u8; 8] = *b"JVLUPLD1";
pub(crate) const UPLOADED_LEN: usize = 20;
const INTENT_MAGIC: [u8; 8] = *b"JVLRCLM1";

pub(crate) fn crc(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

pub(crate) fn crc_append(crc: u32, bytes: &[u8]) -> u32 {
    crc32c::crc32c_append(crc, bytes)
}

/// What a frame holds. Every kind but [`Kind::Chunk`] is a record and takes the next position.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Kind {
    Save,
    Delete,
    ModeChange,
    Checkpoint,
    SessionChunk,
    Hold,
    Release,
    Generation,
    /// New bytes of a large file. Not a record: it carries the position of the save that
    /// follows it and names one of that save's chunks by hash.
    Chunk,
}

impl Kind {
    pub const fn byte(self) -> u8 {
        match self {
            Self::Save => 0x01,
            Self::Delete => 0x02,
            Self::ModeChange => 0x03,
            Self::Checkpoint => 0x04,
            Self::SessionChunk => 0x05,
            Self::Hold => 0x06,
            Self::Release => 0x07,
            Self::Generation => 0x08,
            Self::Chunk => 0x10,
        }
    }

    pub const fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0x01 => Self::Save,
            0x02 => Self::Delete,
            0x03 => Self::ModeChange,
            0x04 => Self::Checkpoint,
            0x05 => Self::SessionChunk,
            0x06 => Self::Hold,
            0x07 => Self::Release,
            0x08 => Self::Generation,
            0x10 => Self::Chunk,
            _ => return None,
        })
    }

    pub const fn is_record(self) -> bool {
        !matches!(self, Self::Chunk)
    }
}

/// A frame's fixed header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Head {
    pub kind: Kind,
    pub len: usize,
    pub position: Position,
}

impl Head {
    pub const fn frame_len(&self) -> usize {
        FRAME_OVERHEAD + self.len
    }
}

/// Parses a frame header; `None` for anything that can't start a frame.
pub fn parse_head(bytes: &[u8]) -> Option<Head> {
    if bytes.len() < FRAME_HEADER || bytes[0] != FRAME_MAGIC {
        return None;
    }
    let kind = Kind::from_byte(bytes[1])?;
    let len = u32::from_le_bytes(bytes[2..6].try_into().ok()?) as usize;
    let position = Position(u64::from_le_bytes(bytes[6..14].try_into().ok()?));
    if len > MAX_PAYLOAD || position == Position::ZERO {
        return None;
    }
    Some(Head {
        kind,
        len,
        position,
    })
}

/// True when a whole frame's trailing CRC32C matches its bytes.
pub fn frame_checks(frame: &[u8]) -> bool {
    let n = frame.len();
    n >= FRAME_OVERHEAD && crc(&frame[..n - 4]).to_le_bytes() == frame[n - 4..]
}

/// A save's body: where its bytes are.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Body {
    /// The bytes ride in the record.
    Inline(Vec<u8>),
    /// A pointer: the bytes are held elsewhere on the machine (the base copy or the local
    /// store), named by the save's content ID.
    Elsewhere,
    /// A large file as a chunk list. Chunks marked `local` are in this log's chunk frames.
    Chunks(Vec<ChunkRef>),
    /// Reclaim dropped the bytes after the node acknowledged them. The content ID, size and
    /// any chunk list stay, so a resend can still name the content by hash.
    Reclaimed { chunks: Vec<ChunkRef> },
}

/// One chunk of a large file.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ChunkRef {
    pub id: ContentId,
    pub len: u32,
    /// The bytes are in this log (a chunk frame), not only elsewhere on the machine.
    pub local: bool,
}

/// A save or a release: a path's new content.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Save {
    pub path: RepoPath,
    pub mode: Mode,
    pub content: ContentId,
    /// The whole file's length in bytes.
    pub size: u64,
    pub body: Body,
}

/// The hash of a Layer's state at a checkpoint (vcs.md section 10: the Mac and the node find
/// the last checkpoint whose content hash both hold). The log stores it; the caller computes it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct StateHash(pub [u8; 32]);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pub capture_complete: bool,
    pub state_hash: StateHash,
}

/// A piece of an agent's transcript, linked to the saves it produced.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionChunk {
    pub session: String,
    /// The chunk's place within its session, from 0.
    pub seq: u64,
    pub saves: Vec<Position>,
    pub bytes: Vec<u8>,
}

/// A held save as the node draft names it: no bytes. This crate decodes the type but never
/// writes it, because the locked spec gives a held save no log position (section 7, Holds).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hold {
    pub path: RepoPath,
    pub mode: Mode,
    pub content: ContentId,
    pub size: u64,
}

/// One record of the log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Record {
    Save(Save),
    Delete {
        path: RepoPath,
    },
    ModeChange {
        path: RepoPath,
        mode: Mode,
    },
    Checkpoint(Checkpoint),
    SessionChunk(SessionChunk),
    Hold(Hold),
    /// A held save, released: appended at a new position like a save.
    Release(Save),
    /// The Layer's generation (node draft section 6).
    Generation(u64),
}

impl Record {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Save(_) => Kind::Save,
            Self::Delete { .. } => Kind::Delete,
            Self::ModeChange { .. } => Kind::ModeChange,
            Self::Checkpoint(_) => Kind::Checkpoint,
            Self::SessionChunk(_) => Kind::SessionChunk,
            Self::Hold(_) => Kind::Hold,
            Self::Release(_) => Kind::Release,
            Self::Generation(_) => Kind::Generation,
        }
    }

    /// The save a record carries, for a save or a release.
    pub fn save(&self) -> Option<&Save> {
        match self {
            Self::Save(save) | Self::Release(save) => Some(save),
            _ => None,
        }
    }

    /// The record as one frame at `position`.
    pub fn encode(&self, position: Position) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        match self {
            Self::Save(save) | Self::Release(save) => encode_save(
                &mut buf,
                self.kind(),
                position,
                &save.path,
                save.mode,
                &save.content,
                save.size,
                BodyRef::of(&save.body),
            )?,
            Self::Delete { path } => encode_delete(&mut buf, position, path)?,
            Self::ModeChange { path, mode } => encode_mode_change(&mut buf, position, path, *mode)?,
            Self::Checkpoint(checkpoint) => encode_checkpoint(&mut buf, position, checkpoint)?,
            Self::SessionChunk(chunk) => encode_session(
                &mut buf,
                position,
                &chunk.session,
                chunk.seq,
                &chunk.saves,
                &chunk.bytes,
            )?,
            Self::Hold(hold) => {
                let start = begin(&mut buf, Kind::Hold, position);
                put_path(&mut buf, &hold.path);
                buf.push(hold.mode.as_byte());
                buf.extend_from_slice(hold.content.as_bytes());
                buf.extend_from_slice(&hold.size.to_le_bytes());
                finish(&mut buf, start)?;
            }
            Self::Generation(generation) => encode_generation(&mut buf, position, *generation)?,
        }
        Ok(buf)
    }
}

/// Decodes one whole record frame (as read from a segment or a batch): checks the magic, the
/// checksum and the payload.
pub fn decode_frame(frame: &[u8]) -> Result<(Position, Record)> {
    let head = parse_head(frame).ok_or_else(|| corrupt("not a frame header"))?;
    if frame.len() != head.frame_len() || !frame_checks(frame) {
        return Err(corrupt("frame checksum mismatch"));
    }
    if !head.kind.is_record() {
        return Err(corrupt("a chunk frame is not a record"));
    }
    Ok((head.position, decode_payload(head.kind, payload(frame))?))
}

pub(crate) fn payload(frame: &[u8]) -> &[u8] {
    &frame[FRAME_HEADER..frame.len() - 4]
}

fn corrupt(what: &str) -> Error {
    Error::Corrupt(what.to_owned())
}

/// A borrowed body, so a save is encoded straight from the caller's bytes.
#[derive(Clone, Copy)]
pub(crate) enum BodyRef<'a> {
    Inline(&'a [u8]),
    Elsewhere,
    Chunks(&'a [ChunkRef]),
    Reclaimed(&'a [ChunkRef]),
}

impl<'a> BodyRef<'a> {
    pub(crate) fn of(body: &'a Body) -> Self {
        match body {
            Body::Inline(bytes) => Self::Inline(bytes),
            Body::Elsewhere => Self::Elsewhere,
            Body::Chunks(chunks) => Self::Chunks(chunks),
            Body::Reclaimed { chunks } => Self::Reclaimed(chunks),
        }
    }
}

const BODY_INLINE: u8 = 0;
const BODY_ELSEWHERE: u8 = 1;
const BODY_CHUNKS: u8 = 2;
const BODY_RECLAIMED: u8 = 0x80;
const CHUNK_REF_LEN: usize = 37;

fn begin(buf: &mut Vec<u8>, kind: Kind, position: Position) -> usize {
    let start = buf.len();
    buf.push(FRAME_MAGIC);
    buf.push(kind.byte());
    buf.extend_from_slice(&[0; 4]);
    buf.extend_from_slice(&position.get().to_le_bytes());
    start
}

fn finish(buf: &mut Vec<u8>, start: usize) -> Result<()> {
    let len = buf.len() - start - FRAME_HEADER;
    if len > MAX_PAYLOAD {
        buf.truncate(start);
        return Err(Error::Invalid(format!(
            "a record of {len} bytes is over the {MAX_PAYLOAD}-byte frame limit; save large files as a chunk list"
        )));
    }
    buf[start + 2..start + 6].copy_from_slice(&(len as u32).to_le_bytes());
    let sum = crc(&buf[start..]);
    buf.extend_from_slice(&sum.to_le_bytes());
    Ok(())
}

fn put_path(buf: &mut Vec<u8>, path: &RepoPath) {
    // RepoPath caps a path at 4096 bytes, so its length fits in u16.
    buf.extend_from_slice(&(path.as_str().len() as u16).to_le_bytes());
    buf.extend_from_slice(path.as_str().as_bytes());
}

fn put_chunks(buf: &mut Vec<u8>, chunks: &[ChunkRef]) {
    buf.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    for chunk in chunks {
        buf.extend_from_slice(chunk.id.as_bytes());
        buf.extend_from_slice(&chunk.len.to_le_bytes());
        buf.push(u8::from(chunk.local));
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_save(
    buf: &mut Vec<u8>,
    kind: Kind,
    position: Position,
    path: &RepoPath,
    mode: Mode,
    content: &ContentId,
    size: u64,
    body: BodyRef<'_>,
) -> Result<()> {
    let start = begin(buf, kind, position);
    put_path(buf, path);
    buf.push(mode.as_byte());
    buf.extend_from_slice(content.as_bytes());
    buf.extend_from_slice(&size.to_le_bytes());
    match body {
        BodyRef::Inline(bytes) => {
            buf.push(BODY_INLINE);
            buf.extend_from_slice(bytes);
        }
        BodyRef::Elsewhere => buf.push(BODY_ELSEWHERE),
        BodyRef::Chunks(chunks) => {
            buf.push(BODY_CHUNKS);
            put_chunks(buf, chunks);
        }
        BodyRef::Reclaimed([]) => buf.push(BODY_RECLAIMED | BODY_INLINE),
        BodyRef::Reclaimed(chunks) => {
            buf.push(BODY_RECLAIMED | BODY_CHUNKS);
            put_chunks(buf, chunks);
        }
    }
    finish(buf, start)
}

pub(crate) fn encode_delete(buf: &mut Vec<u8>, position: Position, path: &RepoPath) -> Result<()> {
    let start = begin(buf, Kind::Delete, position);
    put_path(buf, path);
    finish(buf, start)
}

pub(crate) fn encode_mode_change(
    buf: &mut Vec<u8>,
    position: Position,
    path: &RepoPath,
    mode: Mode,
) -> Result<()> {
    let start = begin(buf, Kind::ModeChange, position);
    put_path(buf, path);
    buf.push(mode.as_byte());
    finish(buf, start)
}

pub(crate) fn encode_checkpoint(
    buf: &mut Vec<u8>,
    position: Position,
    checkpoint: &Checkpoint,
) -> Result<()> {
    let start = begin(buf, Kind::Checkpoint, position);
    buf.push(u8::from(checkpoint.capture_complete));
    buf.extend_from_slice(&checkpoint.state_hash.0);
    finish(buf, start)
}

pub(crate) fn encode_session(
    buf: &mut Vec<u8>,
    position: Position,
    session: &str,
    seq: u64,
    saves: &[Position],
    bytes: &[u8],
) -> Result<()> {
    if session.is_empty() || session.len() > MAX_SESSION {
        return Err(Error::Invalid(format!(
            "a session name must be 1 to {MAX_SESSION} bytes"
        )));
    }
    if saves.len() > MAX_PAYLOAD / 8 {
        return Err(Error::Invalid(
            "too many linked saves in one session chunk".into(),
        ));
    }
    let start = begin(buf, Kind::SessionChunk, position);
    buf.extend_from_slice(&(session.len() as u16).to_le_bytes());
    buf.extend_from_slice(session.as_bytes());
    buf.extend_from_slice(&seq.to_le_bytes());
    buf.extend_from_slice(&(saves.len() as u32).to_le_bytes());
    for save in saves {
        buf.extend_from_slice(&save.get().to_le_bytes());
    }
    buf.extend_from_slice(bytes);
    finish(buf, start)
}

pub(crate) fn encode_generation(
    buf: &mut Vec<u8>,
    position: Position,
    generation: u64,
) -> Result<()> {
    let start = begin(buf, Kind::Generation, position);
    buf.extend_from_slice(&generation.to_le_bytes());
    finish(buf, start)
}

pub(crate) fn encode_chunk(
    buf: &mut Vec<u8>,
    position: Position,
    id: &ContentId,
    bytes: &[u8],
) -> Result<()> {
    let start = begin(buf, Kind::Chunk, position);
    buf.extend_from_slice(id.as_bytes());
    buf.extend_from_slice(bytes);
    finish(buf, start)
}

/// Reads a payload field by field; any shortfall or leftover is corruption.
struct Fields<'a> {
    bytes: &'a [u8],
}

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.bytes.len() < n {
            return Err(corrupt("record payload is short"));
        }
        let (head, rest) = self.bytes.split_at(n);
        self.bytes = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn id(&mut self) -> Result<ContentId> {
        Ok(ContentId::from_bytes(self.array()?))
    }

    fn path(&mut self) -> Result<RepoPath> {
        let len = self.u16()? as usize;
        let text =
            std::str::from_utf8(self.take(len)?).map_err(|_| corrupt("path is not UTF-8"))?;
        RepoPath::parse(text).map_err(|_| corrupt("invalid path in record"))
    }

    fn mode(&mut self) -> Result<Mode> {
        Mode::from_byte(self.u8()?).map_err(|_| corrupt("unknown mode byte"))
    }

    fn flag(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(corrupt("bad flag byte")),
        }
    }

    fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.bytes)
    }

    fn done(&self) -> Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(corrupt("record payload has trailing bytes"))
        }
    }

    fn chunks(&mut self, size: u64) -> Result<Vec<ChunkRef>> {
        let count = self.u32()? as usize;
        if count > self.bytes.len() / CHUNK_REF_LEN {
            return Err(corrupt("chunk count exceeds the payload"));
        }
        let mut chunks = Vec::with_capacity(count);
        for _ in 0..count {
            chunks.push(ChunkRef {
                id: self.id()?,
                len: self.u32()?,
                local: self.flag()?,
            });
        }
        if chunks.iter().map(|chunk| u64::from(chunk.len)).sum::<u64>() != size {
            return Err(corrupt("chunk lengths differ from the save's size"));
        }
        Ok(chunks)
    }
}

/// Decodes a record payload of `kind`.
pub(crate) fn decode_payload(kind: Kind, payload: &[u8]) -> Result<Record> {
    let mut r = Fields { bytes: payload };
    let record = match kind {
        Kind::Save | Kind::Release => {
            let path = r.path()?;
            let mode = r.mode()?;
            let content = r.id()?;
            let size = r.u64()?;
            let body = match r.u8()? {
                BODY_INLINE => {
                    let bytes = r.rest();
                    if bytes.len() as u64 != size {
                        return Err(corrupt("inline bytes differ from the save's size"));
                    }
                    Body::Inline(bytes.to_vec())
                }
                BODY_ELSEWHERE => Body::Elsewhere,
                BODY_CHUNKS => Body::Chunks(r.chunks(size)?),
                0x80 => Body::Reclaimed { chunks: Vec::new() },
                0x82 => Body::Reclaimed {
                    chunks: r.chunks(size)?,
                },
                _ => return Err(corrupt("unknown save body kind")),
            };
            let save = Save {
                path,
                mode,
                content,
                size,
                body,
            };
            if kind == Kind::Save {
                Record::Save(save)
            } else {
                Record::Release(save)
            }
        }
        Kind::Delete => Record::Delete { path: r.path()? },
        Kind::ModeChange => Record::ModeChange {
            path: r.path()?,
            mode: r.mode()?,
        },
        Kind::Checkpoint => Record::Checkpoint(Checkpoint {
            capture_complete: r.flag()?,
            state_hash: StateHash(r.array()?),
        }),
        Kind::SessionChunk => {
            let len = r.u16()? as usize;
            let session = std::str::from_utf8(r.take(len)?)
                .map_err(|_| corrupt("session name is not UTF-8"))?
                .to_owned();
            if session.is_empty() || session.len() > MAX_SESSION {
                return Err(corrupt("bad session name length"));
            }
            let seq = r.u64()?;
            let count = r.u32()? as usize;
            if count > r.bytes.len() / 8 {
                return Err(corrupt("save count exceeds the payload"));
            }
            let mut saves = Vec::with_capacity(count);
            for _ in 0..count {
                saves.push(Position(r.u64()?));
            }
            Record::SessionChunk(SessionChunk {
                session,
                seq,
                saves,
                bytes: r.rest().to_vec(),
            })
        }
        Kind::Hold => Record::Hold(Hold {
            path: r.path()?,
            mode: r.mode()?,
            content: r.id()?,
            size: r.u64()?,
        }),
        Kind::Generation => Record::Generation(r.u64()?),
        Kind::Chunk => return Err(corrupt("a chunk frame is not a record")),
    };
    r.done()?;
    Ok(record)
}

/// A chunk frame's payload: the chunk's ID and its bytes.
pub(crate) fn decode_chunk(payload: &[u8]) -> Result<(ContentId, &[u8])> {
    if payload.len() < 32 {
        return Err(corrupt("chunk frame is short"));
    }
    let mut id = [0; 32];
    id.copy_from_slice(&payload[..32]);
    Ok((ContentId::from_bytes(id), &payload[32..]))
}

/// The checkpoint flag from a checkpoint payload, without decoding the rest.
pub(crate) fn checkpoint_complete(payload: &[u8]) -> Option<bool> {
    match payload {
        [0, rest @ ..] if rest.len() == 32 => Some(false),
        [1, rest @ ..] if rest.len() == 32 => Some(true),
        _ => None,
    }
}

/// A segment's header. §part§ tells apart segments that start at the same position: a large
/// save's chunk frames can fill segments that hold no record of their own.
pub(crate) fn segment_header(first: Position, part: u16) -> [u8; SEGMENT_HEADER] {
    let mut header = [0; SEGMENT_HEADER];
    header[..8].copy_from_slice(&SEGMENT_MAGIC);
    header[8..10].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[10..12].copy_from_slice(&part.to_le_bytes());
    header[12..20].copy_from_slice(&first.get().to_le_bytes());
    let sum = crc(&header[..20]);
    header[20..].copy_from_slice(&sum.to_le_bytes());
    header
}

/// The first position and part a segment header names, if it is whole and of this version.
pub(crate) fn parse_segment_header(bytes: &[u8]) -> Option<(Position, u16)> {
    let bytes = bytes.get(..SEGMENT_HEADER)?;
    if bytes[..8] != SEGMENT_MAGIC
        || bytes[8..10] != FORMAT_VERSION.to_le_bytes()
        || crc(&bytes[..20]).to_le_bytes() != bytes[20..24]
    {
        return None;
    }
    let part = u16::from_le_bytes(bytes[10..12].try_into().ok()?);
    Some((
        Position(u64::from_le_bytes(bytes[12..20].try_into().ok()?)),
        part,
    ))
}

/// A sealed segment's footer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Footer {
    pub first: Position,
    /// `first - 1` for a segment with no records.
    pub last: Position,
    /// The latest checkpoint in the log up to this segment's end, and the latest one with
    /// capture complete (0: none), so status never walks back more than one footer.
    pub last_checkpoint: Position,
    pub last_complete: Position,
    /// The byte offset of every record, in position order.
    pub offsets: Vec<u32>,
    /// The byte offset and ID of every chunk frame.
    pub chunks: Vec<(u32, ContentId)>,
    /// CRC32C of every byte before the footer.
    pub segment_crc: u32,
    /// Where the footer starts: the end of the frames.
    pub start: u64,
}

/// The fixed start of a footer body: first, last, last checkpoint, last complete checkpoint.
pub(crate) const FOOTER_SUMMARY: usize = 32;

pub(crate) const fn footer_len(records: usize, chunks: usize) -> usize {
    FOOTER_SUMMARY + 4 + 4 * records + 4 + 36 * chunks + 4 + TRAILER
}

pub(crate) fn encode_footer(footer: &Footer) -> Vec<u8> {
    let mut body = Vec::with_capacity(footer_len(footer.offsets.len(), footer.chunks.len()));
    for value in [
        footer.first.get(),
        footer.last.get(),
        footer.last_checkpoint.get(),
        footer.last_complete.get(),
    ] {
        body.extend_from_slice(&value.to_le_bytes());
    }
    body.extend_from_slice(&(footer.offsets.len() as u32).to_le_bytes());
    for offset in &footer.offsets {
        body.extend_from_slice(&offset.to_le_bytes());
    }
    body.extend_from_slice(&(footer.chunks.len() as u32).to_le_bytes());
    for (offset, id) in &footer.chunks {
        body.extend_from_slice(&offset.to_le_bytes());
        body.extend_from_slice(id.as_bytes());
    }
    body.extend_from_slice(&footer.segment_crc.to_le_bytes());
    let body_len = body.len() as u32;
    let body_crc = crc(&body);
    body.extend_from_slice(&body_len.to_le_bytes());
    body.extend_from_slice(&body_crc.to_le_bytes());
    body.extend_from_slice(&SEAL_MAGIC);
    body
}

/// Reads a trailer: where the footer body starts, its length and checksum.
pub(crate) fn parse_trailer(trailer: &[u8], file_len: u64) -> Option<(u64, usize, u32)> {
    if trailer.len() != TRAILER || trailer[8..] != SEAL_MAGIC {
        return None;
    }
    let body_len = u64::from(u32::from_le_bytes(trailer[..4].try_into().ok()?));
    let body_crc = u32::from_le_bytes(trailer[4..8].try_into().ok()?);
    let start = file_len.checked_sub(TRAILER as u64 + body_len)?;
    if start < SEGMENT_HEADER as u64 || body_len < (FOOTER_SUMMARY + 12) as u64 {
        return None;
    }
    Some((start, body_len as usize, body_crc))
}

pub(crate) fn decode_footer(body: &[u8], body_crc: u32, start: u64) -> Option<Footer> {
    if crc(body) != body_crc {
        return None;
    }
    let mut r = Fields { bytes: body };
    let first = Position(r.u64().ok()?);
    let last = Position(r.u64().ok()?);
    let last_checkpoint = Position(r.u64().ok()?);
    let last_complete = Position(r.u64().ok()?);
    let count = r.u32().ok()? as usize;
    if first == Position::ZERO
        || last.get().checked_add(1)? < first.get()
        || (last.get() + 1 - first.get()) != count as u64
        || count > r.bytes.len() / 4
    {
        return None;
    }
    let mut offsets = Vec::with_capacity(count);
    let mut floor = SEGMENT_HEADER as u64;
    for _ in 0..count {
        let offset = u64::from(r.u32().ok()?);
        if offset < floor || offset + FRAME_OVERHEAD as u64 > start {
            return None;
        }
        floor = offset + FRAME_OVERHEAD as u64;
        offsets.push(offset as u32);
    }
    let chunk_count = r.u32().ok()? as usize;
    if chunk_count > r.bytes.len() / 36 {
        return None;
    }
    let mut chunks = Vec::with_capacity(chunk_count);
    for _ in 0..chunk_count {
        let offset = u64::from(r.u32().ok()?);
        if offset < SEGMENT_HEADER as u64 || offset + FRAME_OVERHEAD as u64 > start {
            return None;
        }
        chunks.push((offset as u32, r.id().ok()?));
    }
    let segment_crc = r.u32().ok()?;
    r.done().ok()?;
    Some(Footer {
        first,
        last,
        last_checkpoint,
        last_complete,
        offsets,
        chunks,
        segment_crc,
        start,
    })
}

/// A footer's summary: (first, last, last checkpoint, last complete checkpoint).
pub(crate) fn decode_summary(bytes: &[u8]) -> Option<[Position; 4]> {
    let bytes = bytes.get(..FOOTER_SUMMARY)?;
    let mut out = [Position::ZERO; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = Position(u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().ok()?));
    }
    Some(out)
}

/// Where the writer last checkpointed, so an open scans only what came after.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Hint {
    pub segment: Position,
    pub part: u16,
    pub offset: u64,
    pub position: Position,
    pub last_complete: Position,
    /// Chunk frames in the segment before `offset`.
    pub chunks_before: u32,
}

pub(crate) fn encode_hint(hint: &Hint) -> [u8; HINT_LEN] {
    let mut bytes = [0; HINT_LEN];
    bytes[..8].copy_from_slice(&HINT_MAGIC);
    bytes[8..16].copy_from_slice(&hint.segment.get().to_le_bytes());
    bytes[16..24].copy_from_slice(&hint.offset.to_le_bytes());
    bytes[24..32].copy_from_slice(&hint.position.get().to_le_bytes());
    bytes[32..40].copy_from_slice(&hint.last_complete.get().to_le_bytes());
    bytes[40..44].copy_from_slice(&hint.chunks_before.to_le_bytes());
    bytes[44..46].copy_from_slice(&hint.part.to_le_bytes());
    let sum = crc(&bytes[..48]);
    bytes[48..].copy_from_slice(&sum.to_le_bytes());
    bytes
}

pub(crate) fn decode_hint(bytes: &[u8]) -> Option<Hint> {
    let bytes = bytes.get(..HINT_LEN)?;
    if bytes[..8] != HINT_MAGIC
        || bytes[46..48] != [0, 0]
        || crc(&bytes[..48]).to_le_bytes() != bytes[48..52]
    {
        return None;
    }
    let u64_at = |i: usize| bytes[i..i + 8].try_into().map(u64::from_le_bytes);
    Some(Hint {
        segment: Position(u64_at(8).ok()?),
        part: u16::from_le_bytes(bytes[44..46].try_into().ok()?),
        offset: u64_at(16).ok()?,
        position: Position(u64_at(24).ok()?),
        last_complete: Position(u64_at(32).ok()?),
        chunks_before: u32::from_le_bytes(bytes[40..44].try_into().ok()?),
    })
}

pub(crate) fn encode_uploaded(position: Position) -> [u8; UPLOADED_LEN] {
    let mut bytes = [0; UPLOADED_LEN];
    bytes[..8].copy_from_slice(&UPLOADED_MAGIC);
    bytes[8..16].copy_from_slice(&position.get().to_le_bytes());
    let sum = crc(&bytes[..16]);
    bytes[16..].copy_from_slice(&sum.to_le_bytes());
    bytes
}

pub(crate) fn decode_uploaded(bytes: &[u8]) -> Option<Position> {
    if bytes.len() != UPLOADED_LEN
        || bytes[..8] != UPLOADED_MAGIC
        || crc(&bytes[..16]).to_le_bytes() != bytes[16..]
    {
        return None;
    }
    Some(Position(u64::from_le_bytes(bytes[8..16].try_into().ok()?)))
}

pub(crate) fn encode_intent(segments: &[Position]) -> Vec<u8> {
    let mut bytes = INTENT_MAGIC.to_vec();
    bytes.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    for first in segments {
        bytes.extend_from_slice(&first.get().to_le_bytes());
    }
    let sum = crc(&bytes);
    bytes.extend_from_slice(&sum.to_le_bytes());
    bytes
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn path(text: &str) -> RepoPath {
        RepoPath::parse(text).unwrap()
    }

    /// One record of every type and body, for round trips here and in the log tests.
    pub(crate) fn every_kind() -> Vec<Record> {
        let bytes = b"fn main() {}\n".to_vec();
        let chunk = |n: u8, local| ChunkRef {
            id: ContentId::of(&[n]),
            len: 1,
            local,
        };
        vec![
            Record::Save(Save {
                path: path("src/main.rs"),
                mode: Mode::File,
                content: ContentId::of(&bytes),
                size: bytes.len() as u64,
                body: Body::Inline(bytes),
            }),
            Record::Save(Save {
                path: path("empty"),
                mode: Mode::File,
                content: ContentId::of(b""),
                size: 0,
                body: Body::Inline(Vec::new()),
            }),
            Record::Save(Save {
                path: path("vendor/blob.bin"),
                mode: Mode::Executable,
                content: ContentId::of(b"elsewhere"),
                size: 9,
                body: Body::Elsewhere,
            }),
            Record::Save(Save {
                path: path("big.iso"),
                mode: Mode::File,
                content: ContentId::of(b"ab"),
                size: 2,
                body: Body::Chunks(vec![chunk(1, true), chunk(2, false)]),
            }),
            Record::Save(Save {
                path: path("old.txt"),
                mode: Mode::Symlink,
                content: ContentId::of(b"x"),
                size: 1,
                body: Body::Reclaimed { chunks: Vec::new() },
            }),
            Record::Save(Save {
                path: path("old.iso"),
                mode: Mode::File,
                content: ContentId::of(b"cd"),
                size: 2,
                body: Body::Reclaimed {
                    chunks: vec![chunk(3, true), chunk(4, true)],
                },
            }),
            Record::Delete { path: path("gone") },
            Record::ModeChange {
                path: path("run.sh"),
                mode: Mode::Executable,
            },
            Record::Checkpoint(Checkpoint {
                capture_complete: true,
                state_hash: StateHash([7; 32]),
            }),
            Record::Checkpoint(Checkpoint {
                capture_complete: false,
                state_hash: StateHash([0; 32]),
            }),
            Record::SessionChunk(SessionChunk {
                session: "claude-1234".into(),
                seq: 3,
                saves: vec![Position(1), Position(4)],
                bytes: b"{\"role\":\"user\"}".to_vec(),
            }),
            Record::Hold(Hold {
                path: path("dist/app.js"),
                mode: Mode::File,
                content: ContentId::of(b"held"),
                size: 4,
            }),
            Record::Release(Save {
                path: path("dist/app.js"),
                mode: Mode::File,
                content: ContentId::of(b"held"),
                size: 4,
                body: Body::Inline(b"held".to_vec()),
            }),
            Record::Generation(u64::MAX),
        ]
    }

    #[test]
    fn every_record_type_round_trips_through_one_frame() {
        for (i, record) in every_kind().into_iter().enumerate() {
            let position = Position(i as u64 + 1);
            let frame = record.encode(position).unwrap();
            assert_eq!(frame[0], FRAME_MAGIC);
            assert_eq!(frame[1], record.kind().byte());
            assert_eq!(decode_frame(&frame).unwrap(), (position, record));
        }
    }

    #[test]
    fn a_frame_with_any_flipped_bit_is_refused() {
        let frame = every_kind()[0].encode(Position(9)).unwrap();
        for byte in 0..frame.len() {
            for bit in 0..8 {
                let mut bad = frame.clone();
                bad[byte] ^= 1 << bit;
                assert!(decode_frame(&bad).is_err(), "byte {byte} bit {bit}");
            }
        }
    }

    #[test]
    fn inconsistent_payloads_are_refused_even_with_a_good_checksum() {
        let save = Record::Save(Save {
            path: path("a"),
            mode: Mode::File,
            content: ContentId::of(b"abc"),
            size: 4,
            body: Body::Inline(b"abc".to_vec()),
        });
        assert!(decode_frame(&save.encode(Position(1)).unwrap()).is_err());
        let chunks = Record::Save(Save {
            path: path("a"),
            mode: Mode::File,
            content: ContentId::of(b"abc"),
            size: 5,
            body: Body::Chunks(vec![ChunkRef {
                id: ContentId::of(b"a"),
                len: 1,
                local: true,
            }]),
        });
        assert!(decode_frame(&chunks.encode(Position(1)).unwrap()).is_err());
        let mut buf = Vec::new();
        encode_chunk(&mut buf, Position(1), &ContentId::of(b"x"), b"x").unwrap();
        assert!(decode_frame(&buf).is_err(), "a chunk frame is not a record");
    }

    #[test]
    fn a_record_over_the_frame_limit_is_refused() {
        let bytes = vec![0; MAX_PAYLOAD];
        let save = Record::Save(Save {
            path: path("huge"),
            mode: Mode::File,
            content: ContentId::of(&bytes),
            size: bytes.len() as u64,
            body: Body::Inline(bytes),
        });
        assert!(matches!(save.encode(Position(1)), Err(Error::Invalid(_))));
    }

    #[test]
    fn footers_headers_and_sidecars_round_trip_and_refuse_damage() {
        let footer = Footer {
            first: Position(10),
            last: Position(12),
            last_checkpoint: Position(11),
            last_complete: Position(8),
            offsets: vec![24, 60, 100],
            chunks: vec![(42, ContentId::of(b"c"))],
            segment_crc: 0xDEAD_BEEF,
            start: 140,
        };
        let bytes = encode_footer(&footer);
        assert_eq!(bytes.len(), footer_len(3, 1));
        let file_len = footer.start + bytes.len() as u64;
        let (start, body_len, body_crc) =
            parse_trailer(&bytes[bytes.len() - TRAILER..], file_len).unwrap();
        assert_eq!(start, 140);
        let body = &bytes[..body_len];
        assert_eq!(decode_footer(body, body_crc, start), Some(footer.clone()));
        let mut bad = body.to_vec();
        bad[3] ^= 1;
        assert_eq!(decode_footer(&bad, body_crc, start), None);

        let header = segment_header(Position(77), 2);
        assert_eq!(parse_segment_header(&header), Some((Position(77), 2)));
        let mut bad = header;
        bad[13] ^= 1;
        assert_eq!(parse_segment_header(&bad), None);

        let hint = Hint {
            segment: Position(1),
            part: 3,
            offset: 99,
            position: Position(5),
            last_complete: Position(3),
            chunks_before: 2,
        };
        assert_eq!(decode_hint(&encode_hint(&hint)), Some(hint));
        assert_eq!(
            decode_uploaded(&encode_uploaded(Position(42))),
            Some(Position(42))
        );
        let mut bad = encode_uploaded(Position(42));
        bad[9] ^= 1;
        assert_eq!(decode_uploaded(&bad), None);
    }
}
