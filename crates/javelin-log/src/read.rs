//! Reading a log: the Layer's current state, raw frames for the sender, content for a rebuild,
//! and the full check for doctor. The writer and a reader share all of it.

use std::{
    collections::{BTreeMap, HashSet},
    ops::RangeInclusive,
};

use javelin_model::{ContentId, Mode, Position, RepoPath};

use crate::{
    Error, Result,
    format::{self, Body, Kind, Record, segment},
    store::{self, Cursor, HEADER, SegState, Step, Store},
};

/// A path's state in the Layer according to the log.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathState {
    /// The latest content came from the save at `saved_at`; `mode` includes later mode changes.
    Saved {
        content: ContentId,
        mode: Mode,
        size: u64,
        saved_at: Position,
    },
    Deleted {
        at: Position,
    },
    /// Only the mode changed; the content is still the base version's.
    ModeChanged {
        mode: Mode,
        at: Position,
    },
}

/// The Layer's changes over its base, by path, as of the log's tail.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LayerState {
    pub paths: BTreeMap<RepoPath, PathState>,
    /// The position this state is as of.
    pub through: Position,
}

impl LayerState {
    /// Applies one record, in position order.
    pub fn apply(&mut self, position: Position, record: &Record) {
        match record {
            Record::Save(save) | Record::Release(save) => {
                self.paths.insert(
                    save.path.clone(),
                    PathState::Saved {
                        content: save.content,
                        mode: save.mode,
                        size: save.size,
                        saved_at: position,
                    },
                );
            }
            Record::Delete { path } => {
                self.paths
                    .insert(path.clone(), PathState::Deleted { at: position });
            }
            Record::ModeChange { path, mode } => {
                let next = match self.paths.get(path) {
                    Some(PathState::Saved {
                        content,
                        size,
                        saved_at,
                        ..
                    }) => PathState::Saved {
                        content: *content,
                        mode: *mode,
                        size: *size,
                        saved_at: *saved_at,
                    },
                    _ => PathState::ModeChanged {
                        mode: *mode,
                        at: position,
                    },
                };
                self.paths.insert(path.clone(), next);
            }
            _ => {}
        }
        self.through = position;
    }
}

/// A save's content as this log can supply it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ContentRead {
    /// Every byte, verified against the content ID.
    Bytes(Vec<u8>),
    /// Not all of it is here: held elsewhere on the machine, or reclaimed after the node
    /// acknowledged it. `missing` names what to fetch: the whole content, or its chunks.
    NotLocal {
        content: ContentId,
        missing: Vec<ContentId>,
    },
}

/// Record frames exactly as stored, for the sender to put straight into a batch.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RawFrames {
    pub bytes: Vec<u8>,
    pub frames: Vec<RawFrame>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawFrame {
    pub position: Position,
    /// Where the frame is in `bytes`.
    pub offset: usize,
    pub len: usize,
}

/// What a full check found.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VerifyReport {
    pub segments: usize,
    pub records: u64,
    pub chunks: u64,
    pub problems: Vec<String>,
}

impl VerifyReport {
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

/// The current three positions of a log.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Positions {
    /// The tail: every record through it survives a process crash.
    pub saved: Position,
    /// The last checkpoint with capture complete: everything through it survives power loss.
    pub checkpointed: Position,
    /// What the node has acknowledged, as far as the log trusts it and at most `saved`.
    pub uploaded: Position,
}

pub(crate) type Fetch<'a> = &'a mut dyn FnMut(&ContentId) -> Result<Option<Vec<u8>>>;

impl Store {
    pub(crate) fn positions(&self) -> Result<Positions> {
        Ok(Positions {
            saved: self.tail(),
            checkpointed: self.checkpointed,
            // Never past this view's tail: an acknowledgement beyond it names records this
            // view doesn't hold (not yet read, or lost to power loss).
            uploaded: crate::uploaded::read(&*self.disk, &self.dir)?.min(self.tail()),
        })
    }

    pub(crate) fn state(&mut self) -> Result<LayerState> {
        let mut state = LayerState::default();
        for item in self.records(Position(1)) {
            let (position, record) = item?;
            state.apply(position, &record);
        }
        Ok(state)
    }

    pub(crate) fn raw_frames(
        &mut self,
        range: RangeInclusive<Position>,
        max_bytes: usize,
    ) -> Result<RawFrames> {
        let mut out = RawFrames::default();
        let (from, to) = (*range.start(), (*range.end()).min(self.tail()));
        if from > to || from == Position::ZERO {
            return Ok(out);
        }
        let mut records = self.records(from);
        while records.peek_position() <= to {
            let mut frame = Vec::new();
            let Some((position, len)) = records.next_frame(&mut frame)? else {
                break;
            };
            // At least one frame, so the sender always makes progress.
            if !out.frames.is_empty() && out.bytes.len() + len > max_bytes {
                break;
            }
            out.frames.push(RawFrame {
                position,
                offset: out.bytes.len(),
                len,
            });
            out.bytes.extend_from_slice(&frame);
        }
        Ok(out)
    }

    pub(crate) fn find_content(&mut self, content: &ContentId) -> Result<Option<Position>> {
        let mut found = None;
        for item in self.records(Position(1)) {
            let (position, record) = item?;
            if record.save().is_some_and(|save| save.content == *content) {
                found = Some(position);
            }
        }
        Ok(found)
    }

    pub(crate) fn read_content(&mut self, at: Position, fetch: Fetch<'_>) -> Result<ContentRead> {
        let record = self.record(at)?;
        let save = record
            .save()
            .ok_or_else(|| Error::Invalid(format!("position {at} is not a save")))?;
        // Every piece is checked against its hash and the length the save records: a hash
        // alone would let a save hand out more or fewer bytes than its size.
        let verified = |bytes: Vec<u8>, id: &ContentId, len: u64| -> Result<Vec<u8>> {
            id.verify(&bytes)
                .map_err(|error| Error::Corrupt(format!("save {at}: {error}")))?;
            if bytes.len() as u64 != len {
                return Err(Error::Corrupt(format!(
                    "save {at}: {id} is {} bytes where the save records {len}",
                    bytes.len()
                )));
            }
            Ok(bytes)
        };
        let whole = |fetch: Fetch<'_>| -> Result<ContentRead> {
            Ok(match fetch(&save.content)? {
                Some(bytes) => ContentRead::Bytes(verified(bytes, &save.content, save.size)?),
                None => ContentRead::NotLocal {
                    content: save.content,
                    missing: vec![save.content],
                },
            })
        };
        let chunks = match &save.body {
            Body::Inline(bytes) => {
                return Ok(ContentRead::Bytes(verified(
                    bytes.clone(),
                    &save.content,
                    save.size,
                )?));
            }
            Body::Elsewhere | Body::Reclaimed { chunks: _ } if save.body.chunks().is_empty() => {
                return whole(fetch);
            }
            body => body.chunks(),
        };
        let mut bytes = Vec::with_capacity(save.size as usize);
        let mut missing = Vec::new();
        for chunk in chunks {
            let piece = match self.chunk(&chunk.id)? {
                Some(piece) => Some(piece),
                None => fetch(&chunk.id)?,
            };
            let piece = piece
                .map(|piece| verified(piece, &chunk.id, u64::from(chunk.len)))
                .transpose()?;
            match piece {
                Some(piece) if missing.is_empty() => bytes.extend_from_slice(&piece),
                Some(_) => {}
                None => missing.push(chunk.id),
            }
        }
        if !missing.is_empty() {
            return Ok(ContentRead::NotLocal {
                content: save.content,
                missing,
            });
        }
        Ok(ContentRead::Bytes(verified(
            bytes,
            &save.content,
            save.size,
        )?))
    }

    /// Reads every byte of the log and checks it all: headers, footers, whole-segment
    /// checksums, every frame, position order, chunk and content hashes.
    pub(crate) fn verify(&mut self) -> Result<VerifyReport> {
        let mut report = VerifyReport {
            segments: self.segs.len(),
            ..VerifyReport::default()
        };
        let mut chunks_held = HashSet::new();
        let mut chunks_named = Vec::new();
        let mut next = self.segs.first().map_or(Position(1), |seg| seg.first);
        for i in 0..self.segs.len() {
            let path = self.segs[i].path.clone();
            let problem = |what: String| format!("{}: {what}", path.display());
            if self.segs[i].first != next {
                report.problems.push(problem(format!(
                    "starts at position {} where {next} belongs",
                    self.segs[i].first
                )));
            }
            next = self.segs[i].first;
            let file = self.file(i)?;
            let len = file.len()?;
            let mut header = [0; segment::SEGMENT_HEADER];
            if len < HEADER
                || file.read_exact_at(&mut header, 0).is_err()
                || segment::parse_segment_header(&header)
                    != Some((self.segs[i].first, self.segs[i].part))
            {
                report.problems.push(problem("bad segment header".into()));
                continue;
            }
            let (end, footer) = match &self.segs[i].state {
                SegState::Open(open) => (open.end, None),
                SegState::Sealed(_) => match self.footer(i) {
                    Ok(footer) => (footer.start, Some(footer.clone())),
                    Err(error) => {
                        report.problems.push(error.to_string());
                        continue;
                    }
                },
            };
            if let Some(footer) = &footer
                && store::checksum(&*file, end)? != footer.segment_crc
            {
                report
                    .problems
                    .push(problem("the whole-segment checksum does not match".into()));
            }
            let (mut offsets, mut chunk_offsets) = (Vec::new(), Vec::new());
            let mut cursor = Cursor::new(file, HEADER, end);
            loop {
                match cursor.step(false)? {
                    Step::End => break,
                    Step::Bad { offset, why } => {
                        report
                            .problems
                            .push(problem(format!("{why} at byte {offset}")));
                        break;
                    }
                    Step::Frame { offset, head, .. } => {
                        let payload = format::payload(cursor.frame());
                        if head.position != next {
                            report.problems.push(problem(format!(
                                "byte {offset} holds position {} where {next} belongs",
                                head.position
                            )));
                        }
                        if head.kind == Kind::Chunk {
                            report.chunks += 1;
                            chunk_offsets.push(offset as u32);
                            match format::decode_chunk(payload) {
                                Ok((id, bytes)) if id.verify(bytes).is_ok() => {
                                    chunks_held.insert(id);
                                }
                                _ => report.problems.push(problem(format!(
                                    "chunk at byte {offset} fails its hash"
                                ))),
                            }
                            continue;
                        }
                        report.records += 1;
                        offsets.push(offset as u32);
                        next = head.position.next();
                        match format::decode_payload(head.kind, payload) {
                            Ok(record) => {
                                match record.save().map(|save| (&save.body, save.content)) {
                                    Some((Body::Inline(bytes), content))
                                        if content.verify(bytes).is_err() =>
                                    {
                                        report.problems.push(problem(format!(
                                            "save {} fails its content hash",
                                            head.position
                                        )));
                                    }
                                    Some((Body::Chunks(chunks), _)) => chunks_named.extend(
                                        chunks
                                            .iter()
                                            .filter(|chunk| chunk.local)
                                            .map(|chunk| (head.position, chunk.id)),
                                    ),
                                    _ => {}
                                }
                            }
                            Err(error) => report
                                .problems
                                .push(problem(format!("record {}: {error}", head.position))),
                        }
                    }
                }
            }
            if let Some(footer) = &footer
                && (footer.offsets != offsets
                    || footer
                        .chunks
                        .iter()
                        .map(|(offset, _)| *offset)
                        .ne(chunk_offsets))
            {
                report.problems.push(problem(
                    "the footer's offsets do not match the frames".into(),
                ));
            }
        }
        for (position, id) in chunks_named {
            if !chunks_held.contains(&id) {
                report.problems.push(format!(
                    "save {position} names chunk {id}, which the log does not hold"
                ));
            }
        }
        Ok(report)
    }
}

impl Body {
    /// The chunk list of a chunked or reclaimed-chunked body; empty otherwise.
    pub fn chunks(&self) -> &[format::ChunkRef] {
        match self {
            Self::Chunks(chunks) | Self::Reclaimed { chunks } => chunks,
            _ => &[],
        }
    }
}

/// The read side, shared by the writer ([`crate::Log`]) and a reader ([`crate::LogReader`]).
macro_rules! read_api {
    () => {
        /// The log's folder.
        pub fn dir(&self) -> &std::path::Path {
            &self.store.dir
        }

        /// The saved, checkpointed and uploaded positions. Cheap: no record is read.
        pub fn positions(&self) -> $crate::Result<$crate::Positions> {
            self.store.positions()
        }

        /// Records from `from` (at least 1) to the tail, each checked as it is read.
        pub fn records(&mut self, from: javelin_model::Position) -> $crate::Records<'_> {
            self.store.records(from)
        }

        /// One record.
        pub fn record(
            &mut self,
            position: javelin_model::Position,
        ) -> $crate::Result<$crate::Record> {
            self.store.record(position)
        }

        /// The record frames in `range`, as stored, up to `max_bytes` (always at least one
        /// frame when the range holds any). Chunk frames are not included: the sender stores
        /// large-file chunks per hash, read with `read_chunk`.
        pub fn raw_frames(
            &mut self,
            range: std::ops::RangeInclusive<javelin_model::Position>,
            max_bytes: usize,
        ) -> $crate::Result<$crate::RawFrames> {
            self.store.raw_frames(range, max_bytes)
        }

        /// For each path the log touched: its latest content and mode, or deleted.
        pub fn state(&mut self) -> $crate::Result<$crate::LayerState> {
            self.store.state()
        }

        /// The content of the save at `at`, from this log alone, verified against its hash.
        pub fn read_content(
            &mut self,
            at: javelin_model::Position,
        ) -> $crate::Result<$crate::ContentRead> {
            self.store.read_content(at, &mut |_| Ok(None))
        }

        /// Like `read_content`, asking `fetch` (the local store, say) for whatever this log
        /// doesn't hold. Fetched bytes are verified too.
        pub fn read_content_with(
            &mut self,
            at: javelin_model::Position,
            fetch: &mut dyn FnMut(&javelin_model::ContentId) -> $crate::Result<Option<Vec<u8>>>,
        ) -> $crate::Result<$crate::ContentRead> {
            self.store.read_content(at, fetch)
        }

        /// The latest save of this content, if any.
        pub fn find_content(
            &mut self,
            content: &javelin_model::ContentId,
        ) -> $crate::Result<Option<javelin_model::Position>> {
            self.store.find_content(content)
        }

        /// A large file's chunk from this log, verified; `None` when the log doesn't hold it.
        pub fn read_chunk(
            &mut self,
            id: &javelin_model::ContentId,
        ) -> $crate::Result<Option<Vec<u8>>> {
            self.store.chunk(id)
        }

        /// Reads and checks every byte (for doctor). Damage is listed, never repaired.
        pub fn verify(&mut self) -> $crate::Result<$crate::VerifyReport> {
            self.store.verify()
        }

        /// The bytes the log's segments take on disk.
        pub fn disk_bytes(&mut self) -> $crate::Result<u64> {
            self.store.bytes()
        }
    };
}

pub(crate) use read_api;
