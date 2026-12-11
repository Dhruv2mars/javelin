//! The writer: one per log folder, holding the folder's writer lock.

use std::{path::Path, sync::Arc};

use javelin_model::{ContentId, Mode, Position, RepoPath};

use crate::{
    Error, OpenReport, Result,
    disk::{Disk, DiskFile, Guard, RealDisk},
    format::{
        self, BodyRef, Checkpoint, ChunkRef, FRAME_OVERHEAD, Kind, MAX_PAYLOAD, StateHash,
        segment::{self, Footer},
        sidecar::{self, Hint},
    },
    read::read_api,
    store::{self, HEADER, HINT_NAME, OpenSeg, Seg, SegState, Store, seg_name},
};

pub(crate) const LOCK_NAME: &str = "writer.lock";
pub(crate) const INTENT_NAME: &str = "reclaim.intent";
pub(crate) const NEW_SUFFIX: &str = ".jlog.new";

/// How the writer lays out segments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Options {
    /// A segment is sealed before a record would take it past this size (footer included).
    /// A single record larger than this gets a segment of its own.
    pub segment_bytes: u32,
}

impl Options {
    pub const DEFAULT_SEGMENT_BYTES: u32 = 64 << 20;
    const MIN_SEGMENT_BYTES: u32 = 1024;
}

impl Default for Options {
    fn default() -> Self {
        Self {
            segment_bytes: Self::DEFAULT_SEGMENT_BYTES,
        }
    }
}

/// One record to append.
#[derive(Clone, Copy, Debug)]
pub enum Append<'a> {
    Save(NewSave<'a>),
    /// A held save, released (vcs.md section 7): a save at a new position.
    Release(NewSave<'a>),
    Delete(&'a RepoPath),
    ModeChange(&'a RepoPath, Mode),
    SessionChunk {
        session: &'a str,
        seq: u64,
        saves: &'a [Position],
        bytes: &'a [u8],
    },
    Generation(u64),
}

#[derive(Clone, Copy, Debug)]
pub struct NewSave<'a> {
    pub path: &'a RepoPath,
    pub mode: Mode,
    /// The SHA-256 of the whole file. The log checks it against every byte it is given.
    pub content: ContentId,
    pub data: Data<'a>,
}

/// Where a save's bytes are.
#[derive(Clone, Copy, Debug)]
pub enum Data<'a> {
    /// The bytes, carried in the record. A record must fit in one frame (8 MiB); larger files
    /// are chunk lists.
    Inline(&'a [u8]),
    /// The bytes are already held elsewhere on the machine (the base copy, the local store).
    Elsewhere { size: u64 },
    /// A large file, cut by the caller's chunker, in order.
    Chunks(&'a [NewChunk<'a>]),
}

/// One chunk of a large file. Give `bytes` for every chunk the base or local store doesn't
/// already hold: the log stores each such chunk once, in a chunk frame before the save, so the
/// Layer can be rebuilt offline. A chunk the log already holds is not written again.
#[derive(Clone, Copy, Debug)]
pub struct NewChunk<'a> {
    pub id: ContentId,
    pub len: u32,
    pub bytes: Option<&'a [u8]>,
}

/// The writer of one Layer's log. Appends never flush; [`Log::checkpoint`] does one full flush.
/// The caller holds the Layer's save lock; the log also refuses a second writer on the folder.
pub struct Log {
    store: Store,
    options: Options,
    _lock: Guard,
    hint: Option<Arc<dyn DiskFile>>,
    /// Set after a failed write: the in-memory view may no longer match the disk.
    broken: bool,
}

impl Log {
    /// Opens (creating it if absent) the log in `dir` for writing, with default options.
    pub fn open(dir: impl AsRef<Path>) -> Result<(Self, OpenReport)> {
        Self::open_with(dir, Options::default())
    }

    pub fn open_with(dir: impl AsRef<Path>, options: Options) -> Result<(Self, OpenReport)> {
        Self::open_on(RealDisk::shared(), dir.as_ref(), options)
    }

    /// Opens for writing: takes the writer lock (`Busy` if another writer has it), finishes
    /// or rolls back an interrupted reclaim, and cuts a torn tail at the last good record.
    pub(crate) fn open_on(
        disk: Arc<dyn Disk>,
        dir: &Path,
        options: Options,
    ) -> Result<(Self, OpenReport)> {
        if options.segment_bytes < Options::MIN_SEGMENT_BYTES {
            return Err(Error::Invalid(format!(
                "segments must be at least {} bytes",
                Options::MIN_SEGMENT_BYTES
            )));
        }
        disk.create_dir_all(dir)?;
        let lock = disk
            .try_lock(&dir.join(LOCK_NAME))?
            .ok_or_else(|| Error::Busy(dir.to_owned()))?;
        let mut report = OpenReport::default();
        let names = disk.list(dir)?;
        // A reclaim writes each new segment beside the old one and renames it into place, so
        // a leftover is an unfinished copy and the old segment is still whole.
        for name in &names {
            if name.ends_with(NEW_SUFFIX) {
                disk.remove(&dir.join(name))?;
            }
        }
        if names.iter().any(|name| name == INTENT_NAME) {
            report.interrupted_reclaim = true;
            disk.remove(&dir.join(INTENT_NAME))?;
        }
        let (store, repairs) = Store::load(disk, dir, true)?;
        report.cut = repairs.cut;
        report.set_aside = repairs.set_aside;
        report.uploaded_beyond_tail =
            crate::uploaded::cap_at_tail(&*store.disk, dir, store.tail())?;
        Ok((
            Self {
                store,
                options,
                _lock: lock,
                hint: None,
                broken: false,
            },
            report,
        ))
    }

    read_api!();

    pub fn options(&self) -> Options {
        self.options
    }

    /// The tail: the last record's position.
    pub fn saved(&self) -> Position {
        self.store.tail()
    }

    /// The last checkpoint with capture complete whose flush returned: everything through it
    /// survives power loss. A checkpoint a killed writer left unflushed counts once the next
    /// checkpoint's flush covers it.
    pub fn checkpointed(&self) -> Position {
        self.store.checkpointed
    }

    /// Appends one record and returns its position. Never flushes: once this returns, the
    /// record survives a process kill, and the next checkpoint makes it survive power loss.
    pub fn append(&mut self, entry: Append<'_>) -> Result<Position> {
        self.usable()?;
        let position = self.store.tail().next();
        let mut frame = Vec::new();
        let mut new_chunks: Vec<(ContentId, &[u8])> = Vec::new();
        match entry {
            Append::Save(save) | Append::Release(save) => {
                let kind = if matches!(entry, Append::Save(_)) {
                    Kind::Save
                } else {
                    Kind::Release
                };
                self.encode_save(&mut frame, &mut new_chunks, kind, position, &save)?;
            }
            Append::Delete(path) => format::encode_delete(&mut frame, position, path)?,
            Append::ModeChange(path, mode) => {
                format::encode_mode_change(&mut frame, position, path, mode)?
            }
            Append::SessionChunk {
                session,
                seq,
                saves,
                bytes,
            } => format::encode_session(&mut frame, position, session, seq, saves, bytes)?,
            Append::Generation(generation) => {
                format::encode_generation(&mut frame, position, generation)?
            }
        }
        let kind = format::parse_head(&frame).map_or(Kind::Save, |head| head.kind);
        self.guarded(|log| {
            // Content before anything points to it: chunk frames land before their save.
            let mut buf = Vec::new();
            for (id, bytes) in &new_chunks {
                buf.clear();
                format::encode_chunk(&mut buf, position, id, bytes)?;
                log.put(&buf, Kind::Chunk, position, Some(*id))?;
            }
            log.put(&frame, kind, position, None)
        })?;
        Ok(position)
    }

    fn encode_save<'a>(
        &mut self,
        frame: &mut Vec<u8>,
        new_chunks: &mut Vec<(ContentId, &'a [u8])>,
        kind: Kind,
        position: Position,
        save: &NewSave<'a>,
    ) -> Result<()> {
        let invalid =
            |error: javelin_model::Error| Error::Invalid(format!("{}: {error}", save.path));
        match save.data {
            Data::Inline(bytes) => {
                save.content.verify(bytes).map_err(invalid)?;
                format::encode_save(
                    frame,
                    kind,
                    position,
                    save.path,
                    save.mode,
                    &save.content,
                    bytes.len() as u64,
                    BodyRef::Inline(bytes),
                )
            }
            Data::Elsewhere { size } => format::encode_save(
                frame,
                kind,
                position,
                save.path,
                save.mode,
                &save.content,
                size,
                BodyRef::Elsewhere,
            ),
            Data::Chunks(chunks) => {
                if chunks.is_empty() {
                    return Err(Error::Invalid(format!(
                        "{}: an empty chunk list",
                        save.path
                    )));
                }
                for chunk in chunks {
                    if let Some(bytes) = chunk.bytes {
                        if bytes.len() != chunk.len as usize || bytes.len() + 32 > MAX_PAYLOAD {
                            return Err(Error::Invalid(format!(
                                "{}: chunk {} has the wrong length or is over the frame limit",
                                save.path, chunk.id
                            )));
                        }
                        chunk.id.verify(bytes).map_err(invalid)?;
                    }
                }
                // A chunk the log already holds is named, not written again; it must have the
                // length the caller declares, or the save would promise bytes it doesn't hold.
                let held = self.guarded(|log| {
                    chunks
                        .iter()
                        .map(|chunk| log.store.chunk_len(&chunk.id))
                        .collect::<Result<Vec<_>>>()
                })?;
                if let Some((chunk, len)) = chunks.iter().zip(&held).find_map(|(chunk, held)| {
                    held.filter(|&len| len != chunk.len).map(|len| (chunk, len))
                }) {
                    return Err(Error::Invalid(format!(
                        "{}: chunk {} is {len} bytes in this log, not {}",
                        save.path, chunk.id, chunk.len
                    )));
                }
                let mut refs = Vec::with_capacity(chunks.len());
                for (chunk, held) in chunks.iter().zip(held.iter().map(Option::is_some)) {
                    if let Some(bytes) = chunk.bytes
                        && !held
                        && !new_chunks.iter().any(|(id, _)| *id == chunk.id)
                    {
                        new_chunks.push((chunk.id, bytes));
                    }
                    refs.push(ChunkRef {
                        id: chunk.id,
                        len: chunk.len,
                        local: held || chunk.bytes.is_some(),
                    });
                }
                let size = chunks.iter().map(|chunk| u64::from(chunk.len)).sum();
                format::encode_save(
                    frame,
                    kind,
                    position,
                    save.path,
                    save.mode,
                    &save.content,
                    size,
                    BodyRef::Chunks(&refs),
                )
            }
        }
    }

    /// Appends a checkpoint and fully flushes the log before returning: once this returns,
    /// every record through the checkpoint survives power loss.
    pub fn checkpoint(
        &mut self,
        capture_complete: bool,
        state_hash: StateHash,
    ) -> Result<Position> {
        self.usable()?;
        let position = self.store.tail().next();
        let mut frame = Vec::with_capacity(FRAME_OVERHEAD + 33);
        format::encode_checkpoint(
            &mut frame,
            position,
            &Checkpoint {
                capture_complete,
                state_hash,
            },
        )?;
        self.guarded(|log| {
            log.put(&frame, Kind::Checkpoint, position, None)?;
            log.flush_tail()?;
            log.store.last_checkpoint = position;
            if capture_complete {
                log.store.checkpointed = position;
            }
            // After the flush, so a hint always names a flushed checkpoint.
            log.write_hint();
            Ok(position)
        })
    }

    /// Makes every record through the tail survive power loss. Every segment but the open one
    /// was flushed when it was sealed, so one full flush of the open one covers the log, plus,
    /// once per segment at most, its folder entry when no flush of it is known (a killed
    /// writer made the segment and died before flushing the folder).
    pub(crate) fn flush_tail(&mut self) -> Result<()> {
        let Some(i) = self.store.segs.len().checked_sub(1) else {
            return Ok(());
        };
        self.store.file(i)?.full_flush()?;
        if !self.store.entry_durable {
            self.flush_folder(i == 0)?;
            self.store.entry_durable = true;
        }
        self.store.confirm();
        Ok(())
    }

    /// Flushes the log folder's entries, and on its first segment the folder's own entry in
    /// its parent, since the log folder may be new.
    fn flush_folder(&self, first_segment: bool) -> Result<()> {
        self.store.disk.flush_dir(&self.store.dir)?;
        if first_segment
            && let Some(parent) = self
                .store
                .dir
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
        {
            self.store.disk.flush_dir(parent)?;
        }
        Ok(())
    }

    pub(crate) fn usable(&self) -> Result<()> {
        if self.broken {
            Err(Error::Broken)
        } else {
            Ok(())
        }
    }

    pub(crate) fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let result = f(self);
        if matches!(result, Err(Error::Io(_) | Error::Corrupt(_))) {
            self.broken = true;
        }
        result
    }

    pub(crate) fn store(&mut self) -> &mut Store {
        &mut self.store
    }

    /// Writes one frame at the end of the open segment, starting a new segment first when the
    /// frame wouldn't fit.
    fn put(
        &mut self,
        frame: &[u8],
        kind: Kind,
        position: Position,
        chunk: Option<ContentId>,
    ) -> Result<()> {
        self.make_room(frame.len())?;
        let i = self.store.segs.len() - 1;
        let file = self.store.file(i)?;
        let SegState::Open(open) = &mut self.store.segs[i].state else {
            return Err(Error::Corrupt("the last segment is sealed".into()));
        };
        let offset = open.end;
        file.write_all_at(frame, offset)?;
        open.end += frame.len() as u64;
        match chunk {
            Some(id) => {
                open.chunks.push((offset as u32, id));
                open.chunk_count += 1;
                self.store.note_chunk(id, i, offset as u32);
            }
            None => {
                open.offsets.push(offset as u32);
                open.last = position;
                if kind == Kind::Checkpoint {
                    open.checkpoint = Some((position, offset));
                }
            }
        }
        Ok(())
    }

    fn make_room(&mut self, frame_len: usize) -> Result<()> {
        let full = match self.store.segs.last() {
            None => true,
            Some(seg) => match &seg.state {
                SegState::Sealed(_) => true,
                SegState::Open(open) => {
                    let footer =
                        segment::footer_len(open.records(seg.first) + 1, open.chunk_count + 1);
                    open.end > HEADER
                        && open.end + (frame_len + footer) as u64
                            > u64::from(self.options.segment_bytes)
                }
            },
        };
        if full { self.roll_over() } else { Ok(()) }
    }

    /// Seals the open segment (footer, then a full flush) and starts the next one (header,
    /// then a folder flush). This is the one flush outside a checkpoint, once per segment: it
    /// keeps every segment but the last durable, so damage anywhere else is corruption, never
    /// a torn tail.
    pub(crate) fn roll_over(&mut self) -> Result<()> {
        let next = self.store.tail().next();
        if let Some(i) = self.store.segs.len().checked_sub(1) {
            if matches!(self.store.segs[i].state, SegState::Open(_)) {
                self.seal(i)?;
            } else {
                self.store.file(i)?.full_flush()?;
            }
        }
        let first_segment = self.store.segs.is_empty();
        // A segment that filled up with a large save's chunks holds no record, so the next
        // one starts at the same position.
        let part = match self.store.segs.last() {
            Some(last) if last.first == next => last.part.checked_add(1).ok_or_else(|| {
                Error::Invalid("one save spans more segments than a segment name can count".into())
            })?,
            _ => 0,
        };
        let path = self.store.dir.join(seg_name(next, part));
        let file = self.store.disk.create_new(&path)?;
        file.write_all_at(&segment::segment_header(next, part), 0)?;
        self.flush_folder(first_segment)?;
        self.store.entry_durable = true;
        self.store.segs.push(Seg {
            first: next,
            part,
            path,
            file: Some(file),
            state: SegState::Open(OpenSeg::empty(next)),
        });
        Ok(())
    }

    fn seal(&mut self, i: usize) -> Result<()> {
        // The footer carries flushed checkpoints only, so a recovered checkpoint no flush
        // covered yet gets one first (once per recovery at most).
        if self.store.unconfirmed_checkpoint != Position::ZERO {
            self.flush_tail()?;
        }
        self.store.ensure_prefix(i)?;
        let file = self.store.file(i)?;
        let first = self.store.segs[i].first;
        let SegState::Open(open) = &self.store.segs[i].state else {
            return Ok(());
        };
        let footer = Footer {
            first,
            last: open.last,
            last_checkpoint: self.store.last_checkpoint,
            last_complete: self.store.checkpointed,
            offsets: open.offsets.clone(),
            chunks: open.chunks.clone(),
            segment_crc: store::checksum(&*file, open.end)?,
            start: open.end,
        };
        file.write_all_at(&segment::encode_footer(&footer), open.end)?;
        file.full_flush()?;
        self.store.segs[i].state = SegState::Sealed(Some(footer));
        Ok(())
    }

    /// Records where the last checkpoint is, so the next open scans only what follows it. A
    /// speed-up only: a missing or stale hint is detected and costs one scan of the segment.
    fn write_hint(&mut self) {
        let Some(seg) = self.store.segs.last() else {
            return;
        };
        let SegState::Open(open) = &seg.state else {
            return;
        };
        let Some((position, offset)) = open.checkpoint else {
            return;
        };
        let hint = Hint {
            segment: seg.first,
            part: seg.part,
            offset,
            position,
            last_complete: self.store.checkpointed,
            // The checkpoint is the last frame, so every chunk frame is before it.
            chunks_before: open.chunk_count as u32,
        };
        if self.hint.is_none() {
            self.hint = self
                .store
                .disk
                .open_or_create(&self.store.dir.join(HINT_NAME))
                .ok();
        }
        if let Some(file) = &self.hint
            && file.write_all_at(&sidecar::encode_hint(&hint), 0).is_err()
        {
            self.hint = None;
        }
    }
}
