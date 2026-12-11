//! Reclaim: drop the bytes of superseded saves the node has acknowledged, keeping every
//! record, position and hash (vcs.md section 8, "Local log reclaim").

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    ops::RangeInclusive,
};

use javelin_model::{ContentId, Position, RepoPath};

use crate::{
    Error, Log, Result,
    disk::DiskFile,
    format::{
        self, Body, BodyRef, Kind, Record,
        segment::{self, Footer},
        sidecar,
    },
    log::{INTENT_NAME, NEW_SUFFIX},
    store::{self, Cursor, HEADER, SegState, Step},
};

/// What a reclaim did.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReclaimReport {
    /// The acknowledged position it relied on.
    pub uploaded: Position,
    pub saves_reclaimed: u64,
    pub chunks_dropped: u64,
    pub segments_rewritten: usize,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

impl ReclaimReport {
    pub fn bytes_freed(&self) -> u64 {
        self.bytes_before.saturating_sub(self.bytes_after)
    }
}

/// Buffers a new segment's bytes and keeps their running checksum.
struct SegWriter {
    file: std::sync::Arc<dyn DiskFile>,
    written: u64,
    buf: Vec<u8>,
    crc: u32,
}

impl SegWriter {
    fn at(&self) -> u64 {
        self.written + self.buf.len() as u64
    }

    fn put(&mut self, bytes: &[u8], checksummed: bool) -> io::Result<()> {
        if checksummed {
            self.crc = format::crc_append(self.crc, bytes);
        }
        self.buf.extend_from_slice(bytes);
        if self.buf.len() >= 1 << 20 {
            self.drain()?;
        }
        Ok(())
    }

    fn drain(&mut self) -> io::Result<()> {
        self.file.write_all_at(&self.buf, self.written)?;
        self.written += self.buf.len() as u64;
        self.buf.clear();
        Ok(())
    }
}

impl Log {
    /// Drops the bytes of saves that are superseded, acknowledged by the node and not pinned.
    ///
    /// Kept: the bytes of the Layer's current state; the state of every pinned range (for
    /// each path, its last save within the range, so a queued or frozen Publish snapshot at
    /// checkpoint C pins `1..=C`); every save past the uploaded position. Records, positions,
    /// content IDs and chunk lists always stay.
    ///
    /// Each segment is rewritten beside itself, flushed and renamed into place, so a kill or
    /// power loss at any step leaves the old segment or the new one, both whole. Only sealed
    /// segments are rewritten (the open one is sealed first), so a reader in another process
    /// keeps reading the same records through the handles it holds.
    pub fn reclaim(&mut self, pins: &[RangeInclusive<Position>]) -> Result<ReclaimReport> {
        self.usable()?;
        if let Some(pin) = pins.iter().find(|pin| pin.start() > pin.end()) {
            return Err(Error::Invalid(format!(
                "pinned range {}..={} is empty",
                pin.start(),
                pin.end()
            )));
        }
        self.guarded(|log| log.reclaim_inner(pins))
    }

    fn reclaim_inner(&mut self, pins: &[RangeInclusive<Position>]) -> Result<ReclaimReport> {
        let disk = self.store().disk.clone();
        let dir = self.store().dir.clone();
        let mut report = ReclaimReport {
            bytes_before: self.store().bytes()?,
            // Rely only on an acknowledgement that survives power loss.
            uploaded: crate::uploaded::make_durable(&*disk, &dir)?,
            ..ReclaimReport::default()
        };
        let tail = self.store().tail();
        // The open capped an acknowledgement past the surviving tail, so this never exceeds
        // the tail; the clamp keeps reclaim safe whatever the sidecar says.
        report.uploaded = report.uploaded.min(tail);
        let uploaded = report.uploaded;
        let mut pins: Vec<(Position, Position)> = pins
            .iter()
            .map(|pin| (*pin.start(), (*pin.end()).min(tail)))
            .collect();
        pins.sort_by_key(|&(_, end)| end);

        let mut latest: HashMap<RepoPath, Option<Position>> = HashMap::new();
        let mut keep = HashSet::new();
        let mut candidates = Vec::new();
        let mut chunk_lists: HashMap<Position, Vec<ContentId>> = HashMap::new();
        let mut next_pin = pins.partition_point(|&(_, end)| end == Position::ZERO);
        for item in self.store().records(Position(1)) {
            let (position, record) = item?;
            match &record {
                Record::Save(save) | Record::Release(save) => {
                    latest.insert(save.path.clone(), Some(position));
                    let holds_bytes = match &save.body {
                        Body::Inline(bytes) => !bytes.is_empty(),
                        Body::Chunks(chunks) => {
                            let local = chunks
                                .iter()
                                .filter(|chunk| chunk.local)
                                .map(|chunk| chunk.id);
                            chunk_lists.insert(position, local.collect());
                            true
                        }
                        _ => false,
                    };
                    if holds_bytes {
                        if position <= uploaded {
                            candidates.push(position);
                        } else {
                            keep.insert(position);
                        }
                    }
                }
                Record::Delete { path } => {
                    latest.insert(path.clone(), None);
                }
                _ => {}
            }
            while let Some(&(from, end)) = pins.get(next_pin)
                && end == position
            {
                keep.extend(latest.values().flatten().filter(|&&saved| saved >= from));
                next_pin += 1;
            }
        }
        keep.extend(latest.values().flatten());
        let reclaim: BTreeSet<Position> = candidates
            .into_iter()
            .filter(|p| !keep.contains(p))
            .collect();
        let keep_chunks: HashSet<ContentId> = chunk_lists
            .iter()
            .filter(|(position, _)| !reclaim.contains(position))
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();

        let mut targets = BTreeSet::new();
        for &position in &reclaim {
            if let Some(i) = self.store().seg_index(position) {
                targets.insert(i);
            }
        }
        for (id, (i, _)) in self.store().chunk_index()?.iter() {
            if !keep_chunks.contains(id) {
                targets.insert(*i);
            }
        }
        if targets.is_empty() {
            report.bytes_after = report.bytes_before;
            return Ok(report);
        }
        // A payload counts as superseded by later records, which power loss could still take
        // from the open segment: they are flushed before anything they supersede is dropped.
        // Sealing the open segment flushes it; otherwise one flush of the tail does.
        let last = self.store().segs.len() - 1;
        if targets.contains(&last) && matches!(self.store().segs[last].state, SegState::Open(_)) {
            self.roll_over()?;
        } else {
            self.flush_tail()?;
        }

        let intent = dir.join(INTENT_NAME);
        match disk.remove(&intent) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let firsts: Vec<Position> = targets
            .iter()
            .map(|&i| self.store().segs[i].first)
            .collect();
        let file = disk.create_new(&intent)?;
        file.write_all_at(&sidecar::encode_intent(&firsts), 0)?;
        file.full_flush()?;
        disk.flush_dir(&dir)?;

        // Newest first: a chunk frame always comes before every save that names it, so each
        // save is marked reclaimed before its chunks can go, and a kill between two rewrites
        // never leaves a save naming a local chunk that is gone.
        for i in targets.into_iter().rev() {
            let (saves, dropped) = self.compact(i, &reclaim, &keep_chunks)?;
            report.saves_reclaimed += saves;
            report.chunks_dropped += dropped;
            report.segments_rewritten += 1;
        }
        disk.remove(&intent)?;
        self.store().forget_chunk_index();
        report.bytes_after = self.store().bytes()?;
        Ok(report)
    }

    /// Rewrites one sealed segment without the reclaimed bytes and the dropped chunk frames.
    fn compact(
        &mut self,
        i: usize,
        reclaim: &BTreeSet<Position>,
        keep: &HashSet<ContentId>,
    ) -> Result<(u64, u64)> {
        let store = self.store();
        let footer = store.footer(i)?.clone();
        let file = store.file(i)?;
        let path = store.segs[i].path.clone();
        let disk = store.disk.clone();
        let dir = store.dir.clone();
        let mut temp = path.clone().into_os_string();
        temp.push(&NEW_SUFFIX[".jlog".len()..]);
        let temp = std::path::PathBuf::from(temp);
        match disk.remove(&temp) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let out = disk.create_new(&temp)?;
        let mut writer = SegWriter {
            file: out.clone(),
            written: 0,
            buf: Vec::new(),
            crc: 0,
        };
        let mut header = [0; segment::SEGMENT_HEADER];
        file.read_exact_at(&mut header, 0)?;
        let mut old_crc = format::crc(&header);
        writer.put(&header, true)?;
        let (mut offsets, mut chunks, mut written) = (Vec::new(), Vec::new(), HashSet::new());
        let (mut saves, mut dropped) = (0, 0);
        let mut cursor = Cursor::new(file, HEADER, footer.start);
        loop {
            match cursor.step(false)? {
                Step::End => break,
                Step::Bad { offset, why } => {
                    return Err(store::corrupt(
                        &path,
                        format!("{why} at byte {offset}; not reclaimed"),
                    ));
                }
                Step::Frame { head, .. } => {
                    let frame = cursor.frame();
                    old_crc = format::crc_append(old_crc, frame);
                    if head.kind == Kind::Chunk {
                        let (id, _) = format::decode_chunk(format::payload(frame))?;
                        if keep.contains(&id) && written.insert(id) {
                            chunks.push((writer.at() as u32, id));
                            writer.put(frame, true)?;
                        } else {
                            dropped += 1;
                        }
                        continue;
                    }
                    offsets.push(writer.at() as u32);
                    if !reclaim.contains(&head.position) {
                        writer.put(frame, true)?;
                        continue;
                    }
                    let record = format::decode_payload(head.kind, format::payload(frame))?;
                    let save = record.save().ok_or_else(|| {
                        store::corrupt(&path, format!("record {} is not a save", head.position))
                    })?;
                    let mut rewritten = Vec::new();
                    format::encode_save(
                        &mut rewritten,
                        head.kind,
                        head.position,
                        &save.path,
                        save.mode,
                        &save.content,
                        save.size,
                        BodyRef::Reclaimed(save.body.chunks()),
                    )?;
                    writer.put(&rewritten, true)?;
                    saves += 1;
                }
            }
        }
        if old_crc != footer.segment_crc || offsets.len() != footer.offsets.len() {
            return Err(store::corrupt(
                &path,
                "the segment fails its checksum; not reclaimed",
            ));
        }
        let new_footer = Footer {
            offsets,
            chunks,
            segment_crc: writer.crc,
            start: writer.at(),
            ..footer
        };
        writer.put(&segment::encode_footer(&new_footer), false)?;
        writer.drain()?;
        out.full_flush()?;
        disk.rename(&temp, &path)?;
        disk.flush_dir(&dir)?;
        let seg = &mut self.store().segs[i];
        seg.file = Some(out);
        seg.state = SegState::Sealed(Some(new_footer));
        Ok((saves, dropped))
    }
}
