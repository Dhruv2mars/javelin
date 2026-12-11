//! A folder-backed stand-in for the save log, so the sender, sync and their kill tests run
//! against real files that several processes share. The real log is javelin-log; this one
//! keeps the same contract ([`LayerLogs`]) with the simplest format that survives a kill: an
//! append-only file of length-prefixed records, cut at a torn tail before the next append.
//!
//! Layout under the root: `layers/<layer>/{log, acked, save.lock}` and `chunks/<hash>`.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use javelin_model::{ContentId, LayerId, Position};
use javelin_os::{FileLock, write_atomic};
use serde::{Deserialize, Serialize};

use crate::{
    logs::{LayerLogs, LogPositions},
    node::{Frame, PublishRequest, Settled},
    queue::QueueFolder,
};

/// What a test saves as one record.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Record {
    pub payload: Vec<u8>,
    pub chunks: Vec<ContentId>,
    pub contents: Vec<ContentId>,
    pub checkpoint: Option<ContentId>,
}

impl Record {
    pub fn payload(bytes: &[u8]) -> Self {
        Self {
            payload: bytes.to_vec(),
            ..Self::default()
        }
    }

    /// A save of `bytes` as one file's content: the record carries it and names its hash.
    pub fn save(bytes: &[u8]) -> Self {
        Self {
            payload: bytes.to_vec(),
            contents: vec![ContentId::of(bytes)],
            ..Self::default()
        }
    }

    pub fn checkpoint(state: ContentId) -> Self {
        Self {
            checkpoint: Some(state),
            ..Self::default()
        }
    }
}

#[derive(Default)]
struct Index {
    parsed: u64,
    /// Offset and length of each record; record `i` is at position `i + 1`.
    records: Vec<(u64, u32)>,
}

#[derive(Serialize, Deserialize)]
struct Hold {
    gate: PathBuf,
    reached: PathBuf,
}

pub struct FolderLogs {
    root: PathBuf,
    index: Mutex<HashMap<LayerId, Index>>,
}

impl FolderLogs {
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("layers"))?;
        fs::create_dir_all(root.join("chunks"))?;
        Ok(Self {
            root,
            index: Mutex::new(HashMap::new()),
        })
    }

    fn dir(&self, layer: LayerId) -> PathBuf {
        self.root.join("layers").join(layer.to_string())
    }

    pub fn create(&self, layer: LayerId) -> io::Result<()> {
        fs::create_dir_all(self.dir(layer))?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir(layer).join("log"))?;
        Ok(())
    }

    /// Removes the Layer entirely, as a close does.
    pub fn remove(&self, layer: LayerId) -> io::Result<()> {
        self.lock_index().remove(&layer);
        fs::remove_dir_all(self.dir(layer))
    }

    fn lock_index(&self) -> std::sync::MutexGuard<'_, HashMap<LayerId, Index>> {
        self.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The save path, as the capture crate will run it: take the save lock, make sure the
    /// Layer has a queue item, append, release.
    pub fn save(&self, queue: &QueueFolder, layer: LayerId, record: &Record) -> io::Result<Frame> {
        let lock = FileLock::acquire(&self.save_lock(layer))?;
        queue.ensure_layer_item(&lock, layer)?;
        self.append(&lock, layer, record)
    }

    /// Appends one record under the caller's save lock and returns its frame.
    pub fn append(
        &self,
        _save_lock: &FileLock,
        layer: LayerId,
        record: &Record,
    ) -> io::Result<Frame> {
        let path = self.dir(layer).join("log");
        let mut index = self.lock_index();
        let entry = index.entry(layer).or_default();
        refresh(&path, entry)?;
        // A torn record left by a killed writer is cut before anything follows it.
        let mut file = OpenOptions::new().read(true).write(true).open(&path)?;
        if file.metadata()?.len() > entry.parsed {
            file.set_len(entry.parsed)?;
        }
        let position = Position(entry.records.len() as u64 + 1);
        let bytes = encode(position, record);
        file.seek(SeekFrom::Start(entry.parsed))?;
        file.write_all(&bytes)?;
        entry.records.push((entry.parsed, bytes.len() as u32));
        entry.parsed += bytes.len() as u64;
        Ok(decode(bytes).expect("a record just encoded decodes"))
    }

    /// Stores a chunk in the machine's content store and returns its hash.
    pub fn add_chunk(&self, bytes: &[u8]) -> io::Result<ContentId> {
        let id = ContentId::of(bytes);
        write_atomic(&self.root.join("chunks").join(id.to_string()), bytes, false)?;
        Ok(id)
    }

    /// Every record in the Layer's log, for checks.
    pub fn all_frames(&self, layer: LayerId) -> io::Result<Vec<Frame>> {
        self.read_frames(layer, Position::ZERO, usize::MAX)
    }

    /// Makes the next `record_acknowledged` (in any process) stop after recording: it creates
    /// `reached`, then waits on the `gate` lock the caller holds. One-shot.
    pub fn hold_after_ack(&self, gate: &Path, reached: &Path) -> io::Result<()> {
        let hold = Hold {
            gate: gate.into(),
            reached: reached.into(),
        };
        write_atomic(
            &self.root.join("hold-after-ack.json"),
            &serde_json::to_vec(&hold).map_err(io::Error::other)?,
            false,
        )
    }

    fn acked(&self, layer: LayerId) -> io::Result<Position> {
        match fs::read_to_string(self.dir(layer).join("acked")) {
            Ok(text) => text
                .trim()
                .parse()
                .map(Position)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Position::ZERO),
            Err(error) => Err(error),
        }
    }
}

fn encode(position: Position, record: &Record) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&position.get().to_le_bytes());
    match &record.checkpoint {
        Some(state) => {
            body.push(1);
            body.extend_from_slice(state.as_bytes());
        }
        None => body.push(0),
    }
    for list in [&record.chunks, &record.contents] {
        body.extend_from_slice(&(list.len() as u32).to_le_bytes());
        list.iter()
            .for_each(|id| body.extend_from_slice(id.as_bytes()));
    }
    body.extend_from_slice(&record.payload);
    let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
    bytes.extend_from_slice(&body);
    bytes
}

fn decode(bytes: Vec<u8>) -> Option<Frame> {
    let mut at = 4;
    let take = |at: &mut usize, n: usize| -> Option<&[u8]> {
        let slice = bytes.get(*at..*at + n)?;
        *at += n;
        Some(slice)
    };
    let id = |slice: &[u8]| Some(ContentId::from_bytes(slice.try_into().ok()?));
    let position = Position(u64::from_le_bytes(take(&mut at, 8)?.try_into().ok()?));
    let checkpoint = match take(&mut at, 1)?[0] {
        0 => None,
        _ => Some(id(take(&mut at, 32)?)?),
    };
    let mut lists = [Vec::new(), Vec::new()];
    for list in &mut lists {
        let count = u32::from_le_bytes(take(&mut at, 4)?.try_into().ok()?) as usize;
        for _ in 0..count {
            list.push(id(take(&mut at, 32)?)?);
        }
    }
    let [chunks, contents] = lists;
    let mut frame = Frame::new(position, bytes);
    frame.chunks = chunks;
    frame.contents = contents;
    frame.checkpoint = checkpoint;
    Some(frame)
}

/// Extends the index over records appended since it was last read. A record still being
/// written is left for the next call.
fn refresh(path: &Path, index: &mut Index) -> io::Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    if len < index.parsed {
        // Cut by another process's append after a torn tail.
        *index = Index::default();
    }
    if len > index.parsed {
        file.seek(SeekFrom::Start(index.parsed))?;
        let mut rest = Vec::new();
        file.read_to_end(&mut rest)?;
        let mut at = 0usize;
        while rest.len() - at >= 4 {
            let body =
                u32::from_le_bytes(rest[at..at + 4].try_into().expect("four bytes")) as usize;
            if rest.len() - at < 4 + body {
                break;
            }
            index
                .records
                .push((index.parsed + at as u64, (4 + body) as u32));
            at += 4 + body;
        }
        index.parsed += at as u64;
    }
    Ok(true)
}

impl LayerLogs for FolderLogs {
    fn unsent_layers(&self) -> io::Result<Vec<LayerId>> {
        let mut unsent = Vec::new();
        for entry in fs::read_dir(self.root.join("layers"))? {
            let name = entry?.file_name();
            let Some(layer) = name.to_str().and_then(|name| LayerId::parse(name).ok()) else {
                continue;
            };
            if let Some(positions) = self.positions(layer)?
                && positions.tail > positions.acknowledged
            {
                unsent.push(layer);
            }
        }
        unsent.sort();
        Ok(unsent)
    }

    fn positions(&self, layer: LayerId) -> io::Result<Option<LogPositions>> {
        let path = self.dir(layer).join("log");
        let mut index = self.lock_index();
        let entry = index.entry(layer).or_default();
        if !refresh(&path, entry)? {
            index.remove(&layer);
            return Ok(None);
        }
        let tail = Position(entry.records.len() as u64);
        drop(index);
        Ok(Some(LogPositions {
            tail,
            acknowledged: self.acked(layer)?,
        }))
    }

    fn read_frames(
        &self,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> io::Result<Vec<Frame>> {
        let path = self.dir(layer).join("log");
        let records: Vec<(u64, u32)> = {
            let mut index = self.lock_index();
            let entry = index.entry(layer).or_default();
            refresh(&path, entry)?;
            entry
                .records
                .iter()
                .skip(after.get() as usize)
                .copied()
                .collect()
        };
        let mut file = File::open(&path)?;
        let mut frames = Vec::new();
        let mut total = 0usize;
        for (offset, len) in records {
            let len = len as usize;
            if !frames.is_empty() && total.saturating_add(len) > max_bytes {
                break;
            }
            let mut bytes = vec![0; len];
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut bytes)?;
            frames.push(decode(bytes).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "unreadable log record")
            })?);
            total += len;
            if total >= max_bytes {
                break;
            }
        }
        Ok(frames)
    }

    fn chunk(&self, id: ContentId) -> io::Result<Vec<u8>> {
        let bytes = fs::read(self.root.join("chunks").join(id.to_string()))?;
        id.verify(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(bytes)
    }

    fn record_acknowledged(&self, layer: LayerId, through: Position) -> io::Result<()> {
        {
            let _lock = FileLock::acquire(&self.dir(layer).join("acked.lock"))?;
            if through > self.acked(layer)? {
                write_atomic(
                    &self.dir(layer).join("acked"),
                    through.get().to_string().as_bytes(),
                    false,
                )?;
            }
        }
        let hold_path = self.root.join("hold-after-ack.json");
        if let Ok(bytes) = fs::read(&hold_path)
            && fs::remove_file(&hold_path).is_ok()
            && let Ok(hold) = serde_json::from_slice::<Hold>(&bytes)
        {
            fs::write(&hold.reached, b"reached")?;
            drop(FileLock::acquire(&hold.gate)?);
        }
        Ok(())
    }

    fn save_lock(&self, layer: LayerId) -> PathBuf {
        self.dir(layer).join("save.lock")
    }

    /// Kept durably under `answers/<action>`, as the real runtime records its versions.
    fn publish_settled(
        &self,
        _layer: LayerId,
        request: &PublishRequest,
        settled: &Settled,
    ) -> io::Result<()> {
        let dir = self.root.join("answers");
        fs::create_dir_all(&dir)?;
        let bytes = serde_json::to_vec(settled).map_err(io::Error::other)?;
        crate::queue::write_atomic(&dir.join(request.action.to_string()), &bytes, true)
    }
}

impl FolderLogs {
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The answer recorded for an action, if any.
    pub fn answer(&self, action: javelin_model::ActionId) -> io::Result<Option<Settled>> {
        match fs::read(self.root.join("answers").join(action.to_string())) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_read_back_in_order_and_a_torn_tail_is_cut() {
        let dir = tempfile::tempdir().unwrap();
        let logs = FolderLogs::new(dir.path()).unwrap();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        let state = ContentId::of(b"state");
        let first = logs.append(&lock, layer, &Record::save(b"one")).unwrap();
        logs.append(&lock, layer, &Record::checkpoint(state))
            .unwrap();
        assert_eq!(first.position, Position(1));
        assert_eq!(first.contents, [ContentId::of(b"one")]);

        // A kill mid-append leaves part of a record; a fresh reader ignores it, the next
        // append cuts it.
        let mut file = OpenOptions::new()
            .append(true)
            .open(
                dir.path()
                    .join("layers")
                    .join(layer.to_string())
                    .join("log"),
            )
            .unwrap();
        file.write_all(&[200, 0, 0, 0, 1, 2]).unwrap();
        let fresh = FolderLogs::new(dir.path()).unwrap();
        assert_eq!(fresh.positions(layer).unwrap().unwrap().tail, Position(2));
        let third = fresh
            .append(&lock, layer, &Record::payload(b"three"))
            .unwrap();
        assert_eq!(third.position, Position(3));
        let frames = FolderLogs::new(dir.path())
            .unwrap()
            .all_frames(layer)
            .unwrap();
        assert_eq!(
            frames.iter().map(|f| f.position.get()).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(frames[1].checkpoint, Some(state));
        // Byte limits: at least one frame, then whole frames that fit.
        let one = logs.read_frames(layer, Position::ZERO, 1).unwrap();
        assert_eq!(one.len(), 1);
        let all = logs.read_frames(layer, Position(1), usize::MAX).unwrap();
        assert_eq!(all.len(), 2);
    }

    #[test]
    fn acknowledgements_never_move_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let logs = FolderLogs::new(dir.path()).unwrap();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        logs.record_acknowledged(layer, Position(3)).unwrap();
        logs.record_acknowledged(layer, Position(2)).unwrap();
        assert_eq!(
            logs.positions(layer).unwrap().unwrap().acknowledged,
            Position(3)
        );
        logs.remove(layer).unwrap();
        assert_eq!(logs.positions(layer).unwrap(), None);
    }
}
