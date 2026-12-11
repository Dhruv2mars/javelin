//! The segments of one log as a reader or the writer sees them: opening, the torn-tail scan,
//! footers, locating and reading records. Writing lives in `log.rs`; this module only cuts a
//! torn tail, and only for the writer.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use javelin_model::{ContentId, Position};

use crate::{
    Cut, Error, Result,
    disk::{Disk, DiskFile},
    format::{
        self, FRAME_HEADER, FRAME_OVERHEAD, Head, Kind, Record,
        segment::{self, Footer, SEGMENT_HEADER, TRAILER},
        sidecar::{self, Hint},
    },
};

/// Sequential reads go through a buffer of this size.
const BLOCK: usize = 1 << 20;
pub(crate) const HEADER: u64 = SEGMENT_HEADER as u64;
pub(crate) const HINT_NAME: &str = "tail.hint";
pub(crate) const CUT_DIR: &str = "cut";

/// A segment's name: its first position, then its part (0 unless earlier segments that start
/// at the same position hold only chunk frames).
pub(crate) fn seg_name(first: Position, part: u16) -> String {
    format!("seg-{:020}-{part:05}.jlog", first.get())
}

pub(crate) fn parse_seg_name(name: &str) -> Option<(Position, u16)> {
    let stem = name.strip_prefix("seg-")?.strip_suffix(".jlog")?;
    let (first, part) = stem.split_once('-')?;
    if first.len() != 20
        || part.len() != 5
        || !stem.bytes().all(|b| b.is_ascii_digit() || b == b'-')
    {
        return None;
    }
    let first = first.parse().ok().filter(|&n| n > 0).map(Position)?;
    Some((first, part.parse().ok()?))
}

pub(crate) fn corrupt(path: &Path, what: impl std::fmt::Display) -> Error {
    Error::Corrupt(format!("{}: {what}", path.display()))
}

/// One step of a sequential walk over a segment's frames.
pub(crate) enum Step {
    End,
    /// Bytes at `offset` that are not a whole, checksummed frame.
    Bad {
        offset: u64,
        why: &'static str,
    },
    /// A frame. `loaded` is false for a chunk frame skipped unread.
    Frame {
        offset: u64,
        head: Head,
        loaded: bool,
    },
}

/// Walks frames from a byte offset to an end, reading through a buffer.
pub(crate) struct Cursor {
    file: Arc<dyn DiskFile>,
    at: u64,
    end: u64,
    buf: Vec<u8>,
    buf_at: u64,
    current: (u64, usize),
}

impl Cursor {
    pub(crate) fn new(file: Arc<dyn DiskFile>, at: u64, end: u64) -> Self {
        Self {
            file,
            at,
            end,
            buf: Vec::new(),
            buf_at: 0,
            current: (0, 0),
        }
    }

    fn fill(&mut self, need: usize) -> io::Result<()> {
        let have = self.buf_at + self.buf.len() as u64;
        if self.at >= self.buf_at && self.at + need as u64 <= have {
            return Ok(());
        }
        let want = (need.max(BLOCK) as u64).min(self.end - self.at) as usize;
        self.buf.resize(want, 0);
        self.file.read_exact_at(&mut self.buf, self.at)?;
        self.buf_at = self.at;
        Ok(())
    }

    pub(crate) fn step(&mut self, skip_chunks: bool) -> io::Result<Step> {
        if self.at >= self.end {
            return Ok(Step::End);
        }
        let offset = self.at;
        if self.end - offset < FRAME_HEADER as u64 {
            return Ok(Step::Bad {
                offset,
                why: "torn frame header",
            });
        }
        self.fill(FRAME_HEADER)?;
        let start = (offset - self.buf_at) as usize;
        let Some(head) = format::parse_head(&self.buf[start..start + FRAME_HEADER]) else {
            return Ok(Step::Bad {
                offset,
                why: "not a frame header",
            });
        };
        let len = head.frame_len();
        if self.end - offset < len as u64 {
            return Ok(Step::Bad {
                offset,
                why: "torn frame",
            });
        }
        if skip_chunks && head.kind == Kind::Chunk {
            self.at += len as u64;
            return Ok(Step::Frame {
                offset,
                head,
                loaded: false,
            });
        }
        self.fill(len)?;
        let start = (offset - self.buf_at) as usize;
        if !format::frame_checks(&self.buf[start..start + len]) {
            return Ok(Step::Bad {
                offset,
                why: "frame checksum mismatch",
            });
        }
        self.current = (offset, len);
        self.at += len as u64;
        Ok(Step::Frame {
            offset,
            head,
            loaded: true,
        })
    }

    /// The bytes of the frame the last loaded step returned.
    pub(crate) fn frame(&self) -> &[u8] {
        let start = (self.current.0 - self.buf_at) as usize;
        &self.buf[start..start + self.current.1]
    }
}

/// What a scan of an unsealed segment found.
#[derive(Default)]
pub(crate) struct Scan {
    pub offsets: Vec<u32>,
    pub chunks: Vec<(u32, ContentId)>,
    /// The end of the last record frame: everything after it is cut or not yet visible.
    pub end: u64,
    /// The last record's position; one before the first expected when there is none.
    pub last: Position,
    pub last_checkpoint: Option<(Position, u64)>,
    pub last_complete: Position,
    pub damage: Option<(u64, &'static str)>,
}

/// Scans frames from `from` to `len`, expecting positions from `expected`. Stops at the first
/// frame that is torn, fails its checksum or breaks the position order. Chunk frames after the
/// last record belong to a save that never landed, so they end the valid part too.
pub(crate) fn scan(
    file: &Arc<dyn DiskFile>,
    from: u64,
    len: u64,
    expected: Position,
) -> io::Result<Scan> {
    let mut cursor = Cursor::new(file.clone(), from, len);
    let mut out = Scan {
        end: from,
        last: Position(expected.get() - 1),
        ..Scan::default()
    };
    let mut next = expected;
    let mut pending: Vec<(u32, ContentId)> = Vec::new();
    loop {
        match cursor.step(false)? {
            Step::End => break,
            Step::Bad { offset, why } => {
                out.damage = Some((offset, why));
                break;
            }
            Step::Frame { offset, head, .. } => {
                if head.position != next {
                    out.damage = Some((offset, "position out of order"));
                    break;
                }
                let payload = format::payload(cursor.frame());
                if head.kind == Kind::Chunk {
                    match format::decode_chunk(payload) {
                        Ok((id, _)) => pending.push((offset as u32, id)),
                        Err(_) => {
                            out.damage = Some((offset, "chunk frame is short"));
                            break;
                        }
                    }
                    continue;
                }
                if head.kind == Kind::Checkpoint {
                    let Some(complete) = format::checkpoint_complete(payload) else {
                        out.damage = Some((offset, "bad checkpoint record"));
                        break;
                    };
                    out.last_checkpoint = Some((head.position, offset));
                    if complete {
                        out.last_complete = head.position;
                    }
                }
                out.chunks.append(&mut pending);
                out.offsets.push(offset as u32);
                out.end = offset + head.frame_len() as u64;
                out.last = head.position;
                next = next.next();
            }
        }
    }
    if let Some(&(offset, _)) = pending.first()
        && out.damage.is_none()
    {
        out.damage = Some((u64::from(offset), "chunk frames with no save after them"));
    }
    Ok(out)
}

pub(crate) fn read_footer(file: &dyn DiskFile, len: u64) -> io::Result<Option<Footer>> {
    if len < HEADER + TRAILER as u64 {
        return Ok(None);
    }
    let mut trailer = [0; TRAILER];
    file.read_exact_at(&mut trailer, len - TRAILER as u64)?;
    let Some((start, body_len, body_crc)) = segment::parse_trailer(&trailer, len) else {
        return Ok(None);
    };
    let mut body = vec![0; body_len];
    file.read_exact_at(&mut body, start)?;
    Ok(segment::decode_footer(&body, body_crc, start))
}

/// CRC32C of a file's bytes before `end`.
pub(crate) fn checksum(file: &dyn DiskFile, end: u64) -> io::Result<u32> {
    let mut sum = 0;
    let mut buf = vec![0; BLOCK.min(end as usize)];
    let mut at = 0;
    while at < end {
        let n = BLOCK.min((end - at) as usize);
        file.read_exact_at(&mut buf[..n], at)?;
        sum = format::crc_append(sum, &buf[..n]);
        at += n as u64;
    }
    Ok(sum)
}

/// Reads one whole frame at `offset` and checks it.
pub(crate) fn read_frame(file: &dyn DiskFile, path: &Path, offset: u64) -> Result<(Head, Vec<u8>)> {
    let mut header = [0; FRAME_HEADER];
    file.read_exact_at(&mut header, offset)
        .map_err(|error| short(error, path, offset))?;
    let head = format::parse_head(&header)
        .ok_or_else(|| corrupt(path, format!("no frame at byte {offset}")))?;
    let mut frame = vec![0; head.frame_len()];
    file.read_exact_at(&mut frame, offset)
        .map_err(|error| short(error, path, offset))?;
    if !format::frame_checks(&frame) {
        return Err(corrupt(
            path,
            format!("frame at byte {offset} fails its checksum"),
        ));
    }
    Ok((head, frame))
}

fn short(error: io::Error, path: &Path, offset: u64) -> Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        corrupt(
            path,
            format!("frame at byte {offset} runs past the end of the file"),
        )
    } else {
        Error::Io(error)
    }
}

pub(crate) fn read_hint(disk: &dyn Disk, dir: &Path) -> Option<Hint> {
    let file = disk.open(&dir.join(HINT_NAME), false).ok()?;
    let mut bytes = [0; sidecar::HINT_LEN];
    file.read_exact_at(&mut bytes, 0).ok()?;
    sidecar::decode_hint(&bytes)
}

/// True when a whole, checksummed frame follows a segment's header.
fn holds_a_frame(file: &Arc<dyn DiskFile>, len: u64) -> io::Result<bool> {
    if len <= HEADER {
        return Ok(false);
    }
    Ok(matches!(
        Cursor::new(file.clone(), HEADER, len).step(false)?,
        Step::Frame { .. }
    ))
}

/// True when the hint's checkpoint frame is where it says, whole and checksummed.
fn hint_holds(file: &dyn DiskFile, path: &Path, len: u64, hint: &Hint, first: Position) -> bool {
    hint.offset >= HEADER
        && hint.position >= first
        && hint.offset + FRAME_OVERHEAD as u64 <= len
        && matches!(
            read_frame(file, path, hint.offset),
            Ok((head, _)) if head.kind == Kind::Checkpoint
                && head.position == hint.position
                && hint.offset + head.frame_len() as u64 <= len
        )
}

pub(crate) struct Seg {
    pub first: Position,
    pub part: u16,
    pub path: PathBuf,
    pub file: Option<Arc<dyn DiskFile>>,
    pub state: SegState,
}

pub(crate) enum SegState {
    /// Sealed: the footer, read on first use.
    Sealed(Option<Footer>),
    Open(OpenSeg),
}

/// The segment the writer appends to.
pub(crate) struct OpenSeg {
    pub end: u64,
    pub last: Position,
    /// Offsets are known from this byte (and position) on; an open from the hint leaves the
    /// prefix unread until something needs it.
    pub known_from: u64,
    pub known_first: Position,
    pub offsets: Vec<u32>,
    pub chunks: Vec<(u32, ContentId)>,
    /// Chunk frames in the whole segment, including the unread prefix.
    pub chunk_count: usize,
    /// The last checkpoint in this segment: position and byte offset.
    pub checkpoint: Option<(Position, u64)>,
}

impl OpenSeg {
    pub(crate) fn empty(first: Position) -> Self {
        Self {
            end: HEADER,
            last: Position(first.get() - 1),
            known_from: HEADER,
            known_first: first,
            offsets: Vec::new(),
            chunks: Vec::new(),
            chunk_count: 0,
            checkpoint: None,
        }
    }

    pub(crate) fn records(&self, first: Position) -> usize {
        (self.last.get() + 1 - first.get()) as usize
    }
}

/// What opening the writer repaired.
#[derive(Default)]
pub(crate) struct Repairs {
    pub cut: Option<Cut>,
    pub set_aside: Vec<PathBuf>,
}

pub(crate) struct Store {
    pub disk: Arc<dyn Disk>,
    pub dir: PathBuf,
    pub segs: Vec<Seg>,
    pub writable: bool,
    /// The last checkpoint with capture complete, and the last checkpoint of either kind, of
    /// those known flushed: the flush returned (the writer's own, or one a footer or the tail
    /// hint vouches for, both written after it). Everything through them survives power loss.
    pub checkpointed: Position,
    pub last_checkpoint: Position,
    /// The last checkpoint, and the last with capture complete, that a scan of the open
    /// segment found past the flushed ones (0: none). A killed writer may have died before
    /// their flush, so they count only once a flush covers them ([`Store::confirm`]).
    pub unconfirmed_checkpoint: Position,
    pub unconfirmed_complete: Position,
    /// The open segment's folder entry is known flushed: the writer made the segment, or a
    /// checkpoint in it was confirmed. A segment a killed writer made may not be.
    pub entry_durable: bool,
    /// Chunk ID to (segment index, byte offset).
    chunk_index: Option<HashMap<ContentId, (usize, u32)>>,
}

impl Store {
    /// Opens the segments in `dir`. A writer (`writable`) cuts a torn tail and sets aside a
    /// last segment whose header never landed; a reader changes nothing and sees up to the
    /// last whole record.
    pub(crate) fn load(disk: Arc<dyn Disk>, dir: &Path, writable: bool) -> Result<(Self, Repairs)> {
        let names = disk.list(dir).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Error::NotFound(format!("no log at {}", dir.display())),
            _ => Error::Io(error),
        })?;
        let mut firsts: Vec<(Position, u16)> = names
            .iter()
            .filter_map(|name| parse_seg_name(name))
            .collect();
        firsts.sort();
        let hint = read_hint(&*disk, dir);
        let mut repairs = Repairs::default();
        let mut tail = None;
        // Checkpoints known flushed (from a footer or the hint, written only after a flush), and
        // checkpoints a scan found that no flush is known to cover.
        let mut tail_complete = Position::ZERO;
        let mut tail_checkpoint = Position::ZERO;
        let mut unconfirmed = (Position::ZERO, Position::ZERO);
        let mut entry_durable = true;
        // A reader opens every segment now, oldest first. Reclaim rewrites segments newest
        // first, and a chunk frame always comes before the saves that name it, so a set of
        // handles opened in this order never holds a save whose local chunk is missing from
        // the older handle it lives in. Opening lazily, a reader could pair an old save with a
        // rewritten chunk segment. The writer reclaims itself, so it opens lazily.
        let mut opened: Vec<Option<Arc<dyn DiskFile>>> = Vec::with_capacity(firsts.len());
        for &(first, part) in &firsts {
            opened.push(if writable {
                None
            } else {
                match disk.open(&dir.join(seg_name(first, part)), false) {
                    Ok(file) => Some(file),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.into()),
                }
            });
        }
        while let Some(&(first, part)) = firsts.last() {
            let path = dir.join(seg_name(first, part));
            let preopened = opened.get_mut(firsts.len() - 1).and_then(Option::take);
            let file = match preopened.map_or_else(|| disk.open(&path, writable), Ok) {
                Ok(file) => file,
                // A reader can race a writer that is setting a broken segment aside.
                Err(error) if !writable && error.kind() == io::ErrorKind::NotFound => {
                    firsts.pop();
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let len = file.len()?;
            // The hint names a checkpoint in this segment that a flush covered.
            let hinted = hint.filter(|hint| hint.segment == first && hint.part == part);
            let mut header = [0; SEGMENT_HEADER];
            let header_ok = len >= HEADER && {
                file.read_exact_at(&mut header, 0)?;
                segment::parse_segment_header(&header) == Some((first, part))
            };
            if !header_ok {
                // A segment's header lands before any of its records, and a checkpoint in the
                // segment flushes it. A bad one with nothing after it means the segment was
                // being created; with records after it, or a flushed checkpoint in it, the
                // header was damaged.
                if hinted.is_some() || holds_a_frame(&file, len)? {
                    return Err(corrupt(
                        &path,
                        "the segment header is damaged, and records follow it",
                    ));
                }
                if writable {
                    repairs.set_aside.push(set_aside(&*disk, dir, &path, len)?);
                }
                firsts.pop();
                continue;
            }
            // A sealed last segment is checked whole: power can fail before its seal is flushed.
            if let Some(footer) = read_footer(&*file, len)?.filter(|footer| footer.first == first)
                && checksum(&*file, footer.start)? == footer.segment_crc
            {
                tail_complete = footer.last_complete;
                tail_checkpoint = footer.last_checkpoint;
                tail = Some(Seg {
                    first,
                    part,
                    path,
                    file: Some(file),
                    state: SegState::Sealed(Some(footer)),
                });
                break;
            }
            // Bytes through the hinted checkpoint were flushed, so damage there is corruption,
            // never a torn tail; only what follows it can be torn.
            if let Some(hint) = hinted
                && !hint_holds(&*file, &path, len, &hint, first)
            {
                return Err(corrupt(
                    &path,
                    format!(
                        "the flushed checkpoint {} at byte {} is damaged",
                        hint.position, hint.offset
                    ),
                ));
            }
            let start = hinted;
            let (from, expected) =
                start.map_or((HEADER, first), |hint| (hint.offset, hint.position));
            let found = scan(&file, from, len, expected)?;
            if let Some(hint) = start {
                tail_complete = hint.last_complete;
                tail_checkpoint = hint.position;
            }
            // A checkpoint confirmed in this segment means its folder entry was flushed too.
            entry_durable = start.is_some();
            if let Some((position, _)) = found.last_checkpoint
                && position > tail_checkpoint
            {
                unconfirmed = (position, found.last_complete);
            }
            if found.end < len && writable {
                let why = found
                    .damage
                    .map_or("bytes after the last record", |(_, why)| why);
                repairs.cut = Some(cut(
                    &*disk, dir, &file, &path, found.end, len, found.last, why,
                )?);
            }
            let chunk_count =
                start.map_or(0, |hint| hint.chunks_before as usize) + found.chunks.len();
            tail = Some(Seg {
                first,
                part,
                path,
                file: Some(file),
                state: SegState::Open(OpenSeg {
                    end: found.end,
                    last: found.last,
                    known_from: from,
                    known_first: expected,
                    offsets: found.offsets,
                    chunks: found.chunks,
                    chunk_count,
                    checkpoint: found
                        .last_checkpoint
                        .or(start.map(|hint| (hint.position, hint.offset))),
                }),
            });
            break;
        }
        let mut segs: Vec<Seg> = firsts
            .iter()
            .zip(&mut opened)
            .take(firsts.len().saturating_sub(1))
            .map(|(&(first, part), file)| Seg {
                first,
                part,
                path: dir.join(seg_name(first, part)),
                file: file.take(),
                state: SegState::Sealed(None),
            })
            .collect();
        let mut store = Self {
            disk,
            dir: dir.to_owned(),
            segs: Vec::new(),
            writable,
            checkpointed: tail_complete,
            last_checkpoint: tail_checkpoint,
            unconfirmed_checkpoint: unconfirmed.0,
            unconfirmed_complete: unconfirmed.1,
            entry_durable,
            chunk_index: None,
        };
        if let Some(tail) = tail {
            segs.push(tail);
            store.segs = segs;
            if store.segs.len() >= 2 {
                // The footer before the open segment, checked whole: its checkpoints are the
                // flushed ones the open segment builds on.
                let prev = store.segs.len() - 2;
                let footer = store.footer(prev)?;
                let (checkpoint, complete) = (footer.last_checkpoint, footer.last_complete);
                store.checkpointed = store.checkpointed.max(complete);
                store.last_checkpoint = store.last_checkpoint.max(checkpoint);
            }
        }
        Ok((store, repairs))
    }

    /// Counts the checkpoints a scan found, once a flush covers the whole open segment.
    pub(crate) fn confirm(&mut self) {
        self.last_checkpoint = self.last_checkpoint.max(self.unconfirmed_checkpoint);
        self.checkpointed = self.checkpointed.max(self.unconfirmed_complete);
        self.unconfirmed_checkpoint = Position::ZERO;
        self.unconfirmed_complete = Position::ZERO;
    }

    pub(crate) fn file(&mut self, i: usize) -> Result<Arc<dyn DiskFile>> {
        if let Some(file) = &self.segs[i].file {
            return Ok(file.clone());
        }
        let file = self.disk.open(&self.segs[i].path, self.writable)?;
        self.segs[i].file = Some(file.clone());
        Ok(file)
    }

    pub(crate) fn footer(&mut self, i: usize) -> Result<&Footer> {
        if matches!(self.segs[i].state, SegState::Sealed(None)) {
            let file = self.file(i)?;
            let path = &self.segs[i].path;
            let footer = read_footer(&*file, file.len()?)?
                .ok_or_else(|| corrupt(path, "a sealed segment has no valid footer"))?;
            let next = self.segs.get(i + 1).map(|seg| seg.first);
            if footer.first != self.segs[i].first
                || next.is_some_and(|next| footer.last.next() != next)
            {
                return Err(corrupt(
                    path,
                    "the footer's positions do not match the segment names",
                ));
            }
            if footer.last_checkpoint > footer.last || footer.last_complete > footer.last_checkpoint
            {
                return Err(corrupt(
                    path,
                    "the footer's checkpoints lie outside the positions it covers",
                ));
            }
            self.segs[i].state = SegState::Sealed(Some(footer));
        }
        match &self.segs[i].state {
            SegState::Sealed(Some(footer)) => Ok(footer),
            _ => Err(corrupt(&self.segs[i].path, "expected a sealed segment")),
        }
    }

    /// The last position in segment `i`, without reading a footer when the next segment's name
    /// tells it.
    pub(crate) fn last_of(&self, i: usize) -> Position {
        if let Some(next) = self.segs.get(i + 1) {
            return Position(next.first.get() - 1);
        }
        match &self.segs[i].state {
            SegState::Open(open) => open.last,
            SegState::Sealed(Some(footer)) => footer.last,
            SegState::Sealed(None) => Position(self.segs[i].first.get() - 1),
        }
    }

    /// The last record's position: the saved position.
    pub(crate) fn tail(&self) -> Position {
        self.segs
            .len()
            .checked_sub(1)
            .map_or(Position::ZERO, |i| self.last_of(i))
    }

    pub(crate) fn end_of(&mut self, i: usize) -> Result<u64> {
        match &self.segs[i].state {
            SegState::Open(open) => Ok(open.end),
            SegState::Sealed(_) => Ok(self.footer(i)?.start),
        }
    }

    /// Reads the part of the open segment the hint let an open skip.
    pub(crate) fn ensure_prefix(&mut self, i: usize) -> Result<()> {
        let (from, first) = match &self.segs[i].state {
            SegState::Open(open) if open.known_from > HEADER => (open.known_from, open.known_first),
            _ => return Ok(()),
        };
        let file = self.file(i)?;
        let seg_first = self.segs[i].first;
        let found = scan(&file, HEADER, from, seg_first)?;
        let seg = &mut self.segs[i];
        let SegState::Open(open) = &mut seg.state else {
            return Ok(());
        };
        let path = &seg.path;
        if found.damage.is_some()
            || found.end != from
            || found.last.next() != first
            || found.chunks.len() + open.chunks.len() != open.chunk_count
        {
            return Err(corrupt(
                path,
                "the flushed part of the open segment does not scan",
            ));
        }
        let mut offsets = found.offsets;
        offsets.append(&mut open.offsets);
        open.offsets = offsets;
        let mut chunks = found.chunks;
        chunks.append(&mut open.chunks);
        open.chunks = chunks;
        open.known_from = HEADER;
        open.known_first = seg_first;
        Ok(())
    }

    pub(crate) fn seg_index(&self, position: Position) -> Option<usize> {
        self.segs
            .partition_point(|seg| seg.first <= position)
            .checked_sub(1)
    }

    /// The segment and byte offset of a record.
    pub(crate) fn locate(&mut self, position: Position) -> Result<(usize, u64)> {
        if position == Position::ZERO || position > self.tail() {
            return Err(Error::NotFound(format!("no record at position {position}")));
        }
        let i = self
            .seg_index(position)
            .ok_or_else(|| Error::NotFound(format!("no record at position {position}")))?;
        let first = self.segs[i].first;
        if let SegState::Open(open) = &self.segs[i].state
            && position < open.known_first
        {
            self.ensure_prefix(i)?;
        }
        let offset = match &self.segs[i].state {
            SegState::Open(open) => {
                open.offsets[(position.get() - open.known_first.get()) as usize]
            }
            SegState::Sealed(_) => self.footer(i)?.offsets[(position.get() - first.get()) as usize],
        };
        Ok((i, u64::from(offset)))
    }

    /// The record frame at a position, checked.
    pub(crate) fn frame(&mut self, position: Position) -> Result<(Head, Vec<u8>)> {
        let (i, offset) = self.locate(position)?;
        let file = self.file(i)?;
        let (head, frame) = read_frame(&*file, &self.segs[i].path, offset)?;
        if head.position != position || !head.kind.is_record() {
            return Err(corrupt(
                &self.segs[i].path,
                format!("byte {offset} is not record {position}"),
            ));
        }
        Ok((head, frame))
    }

    pub(crate) fn record(&mut self, position: Position) -> Result<Record> {
        let (head, frame) = self.frame(position)?;
        format::decode_payload(head.kind, format::payload(&frame))
    }

    /// Where each chunk frame is, by ID, built on first use.
    pub(crate) fn chunk_index(&mut self) -> Result<&mut HashMap<ContentId, (usize, u32)>> {
        if self.chunk_index.is_none() {
            let mut index = HashMap::new();
            for i in 0..self.segs.len() {
                let chunks = match &self.segs[i].state {
                    SegState::Sealed(_) => &self.footer(i)?.chunks,
                    SegState::Open(_) => {
                        self.ensure_prefix(i)?;
                        match &self.segs[i].state {
                            SegState::Open(open) => &open.chunks,
                            SegState::Sealed(_) => continue,
                        }
                    }
                };
                for (offset, id) in chunks {
                    index.insert(*id, (i, *offset));
                }
            }
            self.chunk_index = Some(index);
        }
        Ok(self.chunk_index.get_or_insert_with(HashMap::new))
    }

    pub(crate) fn forget_chunk_index(&mut self) {
        self.chunk_index = None;
    }

    pub(crate) fn note_chunk(&mut self, id: ContentId, segment: usize, offset: u32) {
        if let Some(index) = &mut self.chunk_index {
            index.insert(id, (segment, offset));
        }
    }

    /// The length of a chunk this log holds, read from its frame header; `None` when the log
    /// holds none.
    pub(crate) fn chunk_len(&mut self, id: &ContentId) -> Result<Option<u32>> {
        let Some(&(i, offset)) = self.chunk_index()?.get(id) else {
            return Ok(None);
        };
        let file = self.file(i)?;
        let path = &self.segs[i].path;
        let mut header = [0; FRAME_HEADER];
        file.read_exact_at(&mut header, u64::from(offset))
            .map_err(|error| short(error, path, u64::from(offset)))?;
        match format::parse_head(&header) {
            Some(head) if head.kind == Kind::Chunk && head.len >= 32 => {
                Ok(Some((head.len - 32) as u32))
            }
            _ => Err(corrupt(path, format!("byte {offset} is not a chunk frame"))),
        }
    }

    /// A chunk's bytes from this log, verified against its ID; `None` when the log has none.
    pub(crate) fn chunk(&mut self, id: &ContentId) -> Result<Option<Vec<u8>>> {
        let Some(&(i, offset)) = self.chunk_index()?.get(id) else {
            return Ok(None);
        };
        let file = self.file(i)?;
        let path = &self.segs[i].path;
        let (head, frame) = read_frame(&*file, path, u64::from(offset))?;
        if head.kind != Kind::Chunk {
            return Err(corrupt(path, format!("byte {offset} is not a chunk frame")));
        }
        let (found, bytes) = format::decode_chunk(format::payload(&frame))?;
        if found != *id {
            return Err(corrupt(
                path,
                format!("byte {offset} holds chunk {found}, not {id}"),
            ));
        }
        id.verify(bytes).map_err(|error| corrupt(path, error))?;
        Ok(Some(bytes.to_vec()))
    }

    pub(crate) fn records(&mut self, from: Position) -> Records<'_> {
        let last = self.tail();
        Records {
            store: self,
            next: from.max(Position(1)),
            last,
            cursor: None,
        }
    }

    /// Total bytes of every segment file.
    pub(crate) fn bytes(&mut self) -> Result<u64> {
        let mut total = 0;
        for i in 0..self.segs.len() {
            total += self.file(i)?.len()?;
        }
        Ok(total)
    }
}

/// Moves a segment whose header is missing or wrong out of the way.
fn set_aside(disk: &dyn Disk, dir: &Path, path: &Path, len: u64) -> Result<PathBuf> {
    if len <= HEADER {
        disk.remove(path)?;
        return Ok(path.to_owned());
    }
    let cut_dir = dir.join(CUT_DIR);
    disk.create_dir_all(&cut_dir)?;
    let to = unique(disk, &cut_dir, &format!("{}-header", stem(path)))?;
    disk.rename(path, &to)?;
    Ok(to)
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
}

fn unique(disk: &dyn Disk, dir: &Path, stem: &str) -> Result<PathBuf> {
    let names = disk.list(dir)?;
    let mut name = format!("{stem}.bin");
    let mut n = 1;
    while names.contains(&name) {
        name = format!("{stem}-{n}.bin");
        n += 1;
    }
    Ok(dir.join(name))
}

/// Cuts a torn tail at `end`, keeping the cut bytes in the cut folder for doctor.
#[allow(clippy::too_many_arguments)]
fn cut(
    disk: &dyn Disk,
    dir: &Path,
    file: &Arc<dyn DiskFile>,
    path: &Path,
    end: u64,
    len: u64,
    kept_through: Position,
    why: &str,
) -> Result<Cut> {
    let cut_dir = dir.join(CUT_DIR);
    disk.create_dir_all(&cut_dir)?;
    let to = unique(disk, &cut_dir, &format!("{}-at-{end}", stem(path)))?;
    let out = disk.create_new(&to)?;
    let mut buf = vec![0; BLOCK.min((len - end) as usize)];
    let mut at = end;
    while at < len {
        let n = BLOCK.min((len - at) as usize);
        file.read_exact_at(&mut buf[..n], at)?;
        out.write_all_at(&buf[..n], at - end)?;
        at += n as u64;
    }
    file.set_len(end)?;
    Ok(Cut {
        kept_through,
        segment: path.to_owned(),
        offset: end,
        bytes: len - end,
        reason: why.to_owned(),
        saved_to: to,
    })
}

/// Records in position order, read sequentially and checked as they are read.
pub struct Records<'a> {
    store: &'a mut Store,
    next: Position,
    last: Position,
    cursor: Option<Cursor>,
}

impl Records<'_> {
    /// Moves to the next record frame, checked: whole, checksummed, a record, at the next
    /// position. Chunk frames are skipped unread. The frame's bytes are then [`Self::frame`].
    fn advance(&mut self) -> Result<Head> {
        loop {
            let cursor = match &mut self.cursor {
                Some(cursor) => cursor,
                None => {
                    let (i, offset) = self.store.locate(self.next)?;
                    let end = self.store.end_of(i)?;
                    let file = self.store.file(i)?;
                    self.cursor.insert(Cursor::new(file, offset, end))
                }
            };
            match cursor.step(true)? {
                Step::End => self.cursor = None,
                Step::Frame { loaded: false, .. } => {}
                Step::Frame { offset, head, .. } => {
                    if head.position != self.next || !head.kind.is_record() {
                        return Err(Error::Corrupt(format!(
                            "byte {offset} holds position {} where {} belongs",
                            head.position, self.next
                        )));
                    }
                    self.next = self.next.next();
                    return Ok(head);
                }
                Step::Bad { offset, why } => {
                    return Err(Error::Corrupt(format!(
                        "{why} at byte {offset} before position {}",
                        self.next
                    )));
                }
            }
        }
    }

    /// The bytes of the frame the last `advance` returned.
    fn frame(&self) -> &[u8] {
        self.cursor.as_ref().map_or(&[], Cursor::frame)
    }

    /// Like iteration, but hands out each record's raw frame instead of decoding it.
    pub(crate) fn next_frame(&mut self, out: &mut Vec<u8>) -> Result<Option<(Position, usize)>> {
        if self.next > self.last {
            return Ok(None);
        }
        let head = self.advance()?;
        out.extend_from_slice(self.frame());
        Ok(Some((head.position, head.frame_len())))
    }

    /// The position the next item will have.
    pub(crate) fn peek_position(&self) -> Position {
        self.next
    }
}

impl Iterator for Records<'_> {
    type Item = Result<(Position, Record)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next > self.last {
            return None;
        }
        let item = self.advance().and_then(|head| {
            Ok((
                head.position,
                format::decode_payload(head.kind, format::payload(self.frame()))?,
            ))
        });
        if item.is_err() {
            // Damage ends the walk: nothing after it is handed out.
            self.next = Position(u64::MAX);
        }
        Some(item)
    }
}
