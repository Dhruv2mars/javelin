//! A node in memory, or in a folder several processes share, that enforces the upload and
//! Publish rules for real (vcs.md sections 8 and 9; node-draft.md sections 5 and 6): frame
//! hashes and chunk hashes are checked, the same batch ID returns the first result, a matching
//! prefix gets the rest appended and anything else at that position diverges, and a Publish
//! retry returns the same version. Faults are injected per call: unreachable, slow, refused,
//! an acknowledgement lost after applying, and a hold at a gate so a test can kill the caller
//! mid-call.
//!
//! The folder form keeps the whole state in one JSON file replaced atomically under a lock
//! file, so a caller killed at any point leaves the state before or after its call.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use javelin_model::{ActionId, ContentId, DeviceId, ErrorCode, LayerId, Position, RepoPath};
use javelin_os::{FileLock, write_atomic};
use serde::{Deserialize, Serialize};

use crate::node::{
    Appended, Batch, BatchResult, Chunk, Frame, FrozenRequest, LayerFrames, LayerOutcome, Node,
    NodeError, NodeLog, PublishOutcome, PublishRequest, REBASE_MISMATCH, Registered, Tail,
};

pub const OPERATION_ID_REUSED: &str = "operation_id_reused";
pub const FRAME_CHECKSUM_MISMATCH: &str = "frame_checksum_mismatch";
pub const CONTENT_HASH_MISMATCH: &str = "content_hash_mismatch";
pub const CONTENT_MISSING: &str = "content_missing";
pub const MALFORMED_BATCH: &str = "malformed_batch";
pub const LOG_BEHIND: &str = crate::node::LOG_BEHIND;

/// Which calls a hold or a lost acknowledgement applies to.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum CallKind {
    Batch,
    Publish,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HoldPoint {
    /// Before anything is stored.
    BeforeApply,
    /// After the call is stored, before the caller hears: killing it there loses the
    /// acknowledgement.
    AfterApply,
}

/// Stops the next matching call at a point: the mock creates `reached`, then waits on the
/// `gate` lock file the test holds. One-shot: it is cleared when it fires.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    pub call: CallKind,
    pub at: HoldPoint,
    pub gate: PathBuf,
    pub reached: PathBuf,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Faults {
    /// Every call fails as offline.
    pub unreachable: bool,
    /// Every call fails as an expired sign-in.
    pub unauthorized: bool,
    /// Every call is refused with this code.
    pub refuse: Option<String>,
    /// Every call takes this long first.
    pub delay_ms: u64,
    /// The next this-many batches are applied, then answered as offline.
    pub lose_acks: u32,
    /// The same for Publishes.
    pub lose_publish_acks: u32,
    pub hold: Option<Hold>,
    /// Publishes are kept undecided (`InFlight`) while set.
    pub hold_publishes: bool,
    /// New Publishes are refused with this code (a node-side check the mock doesn't model,
    /// such as the case-collision check). Other calls go through.
    #[serde(default)]
    pub refuse_publishes: Option<String>,
}

/// One received batch, for checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BatchRecord {
    pub id: ActionId,
    pub device: DeviceId,
    pub size: usize,
    /// Each Layer's expected position and frame count.
    pub layers: Vec<(LayerId, Position, usize)>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VersionRecord {
    pub number: u64,
    pub layer: LayerId,
    pub action: ActionId,
    pub paths: Vec<RepoPath>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct NodeLayer {
    writer: Option<DeviceId>,
    /// `frames[i]` is at position `i + 1`.
    frames: Vec<Frame>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PublishRecord {
    digest: ContentId,
    device: DeviceId,
    #[serde(with = "crate::hex")]
    request: Vec<u8>,
    outcome: PublishOutcome,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Bytes(#[serde(with = "crate::hex")] Vec<u8>);

#[derive(Default, Serialize, Deserialize)]
struct State {
    faults: Faults,
    layers: BTreeMap<LayerId, NodeLayer>,
    batches: BTreeMap<ActionId, (ContentId, BatchResult)>,
    registrations: BTreeMap<ActionId, (ContentId, Registered)>,
    chunk_calls: BTreeMap<ActionId, ContentId>,
    chunks: BTreeMap<ContentId, Bytes>,
    publishes: BTreeMap<ActionId, PublishRecord>,
    versions: Vec<VersionRecord>,
    batch_log: Vec<BatchRecord>,
    received_publishes: Vec<Bytes>,
    /// Content the World already holds (a base's files), which a Publish may name.
    #[serde(default)]
    known: BTreeSet<ContentId>,
    #[serde(default)]
    rebases: BTreeMap<ActionId, (ContentId, Position)>,
    #[serde(default)]
    rebase_log: Vec<RebaseRecord>,
    /// The World already holds versions `1..=head` (bases a test built on the machine), so a
    /// Publish becomes version `head + 1` and later.
    #[serde(default)]
    head: u64,
}

/// One applied rebase, for checks.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RebaseRecord {
    pub layer: LayerId,
    pub shared: Position,
    /// Records the node dropped after the shared checkpoint.
    pub dropped: usize,
    pub appended: usize,
}

enum Store {
    Memory(Box<Mutex<State>>),
    Folder(PathBuf),
}

#[derive(Default)]
struct Active {
    now: BTreeMap<LayerId, u32>,
    max: u32,
}

pub struct MockNode {
    store: Store,
    active: Mutex<Active>,
}

fn reused(id: ActionId) -> NodeError {
    NodeError::refused(
        OPERATION_ID_REUSED,
        format!("{id} was used with different input"),
    )
}

fn diverged() -> &'static str {
    ErrorCode::LayerDiverged.as_str()
}

impl MockNode {
    pub fn in_memory() -> Self {
        Self {
            store: Store::Memory(Box::new(Mutex::new(State::default()))),
            active: Mutex::new(Active::default()),
        }
    }

    /// A node whose state lives in `dir`: every `MockNode` opened on the same folder, in any
    /// process, is the same node.
    pub fn in_folder(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            store: Store::Folder(dir),
            active: Mutex::new(Active::default()),
        })
    }

    /// Runs `f` on the state, writing it back when `f` says it changed.
    fn state<T>(&self, f: impl FnOnce(&mut State) -> (T, bool)) -> io::Result<T> {
        match &self.store {
            Store::Memory(state) => Ok(f(&mut state.lock().unwrap_or_else(|e| e.into_inner())).0),
            Store::Folder(dir) => {
                let _lock = FileLock::acquire(&dir.join("state.lock"))?;
                let path = dir.join("state.json");
                let mut state: State = match fs::read(&path) {
                    Ok(bytes) => serde_json::from_slice(&bytes)
                        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => State::default(),
                    Err(error) => return Err(error),
                };
                let (value, dirty) = f(&mut state);
                if dirty {
                    let bytes = serde_json::to_vec(&state).map_err(io::Error::other)?;
                    write_atomic(&path, &bytes, false)?;
                }
                Ok(value)
            }
        }
    }

    fn read<T>(&self, f: impl FnOnce(&State) -> T) -> io::Result<T> {
        self.state(|state| (f(state), false))
    }

    pub fn set_faults(&self, faults: Faults) -> io::Result<()> {
        self.state(|state| {
            state.faults = faults;
            ((), true)
        })
    }

    pub fn faults(&self) -> io::Result<Faults> {
        self.read(|state| state.faults.clone())
    }

    /// The frames the node holds for a Layer, in position order.
    pub fn frames(&self, layer: LayerId) -> io::Result<Vec<Frame>> {
        self.read(|state| {
            state
                .layers
                .get(&layer)
                .map_or_else(Vec::new, |layer| layer.frames.clone())
        })
    }

    pub fn batches(&self) -> io::Result<Vec<BatchRecord>> {
        self.read(|state| state.batch_log.clone())
    }

    /// Every Publish request received, as the bytes that arrived, in order.
    pub fn received_publishes(&self) -> io::Result<Vec<Vec<u8>>> {
        self.read(|state| {
            state
                .received_publishes
                .iter()
                .map(|b| b.0.clone())
                .collect()
        })
    }

    pub fn versions(&self) -> io::Result<Vec<VersionRecord>> {
        self.read(|state| state.versions.clone())
    }

    /// Marks content as held by the World (the base's files), so a Publish may name it.
    pub fn hold_contents(&self, ids: &[ContentId]) -> io::Result<()> {
        self.state(|state| {
            state.known.extend(ids.iter().copied());
            ((), true)
        })
    }

    /// The World already holds versions `1..=head`: the next Publish becomes `head + 1`.
    pub fn set_head(&self, head: u64) -> io::Result<()> {
        self.state(|state| {
            state.head = head;
            ((), true)
        })
    }

    pub fn rebases(&self) -> io::Result<Vec<RebaseRecord>> {
        self.read(|state| state.rebase_log.clone())
    }

    /// Appends frames to a Layer's log on the node as if this device had uploaded them, then
    /// lost them locally (the tail a power cut leaves the node ahead by).
    pub fn force_frames(
        &self,
        device: DeviceId,
        layer: LayerId,
        frames: &[Frame],
    ) -> io::Result<()> {
        self.state(|state| {
            let entry = state.layers.entry(layer).or_default();
            entry.writer.get_or_insert(device);
            entry.frames.extend_from_slice(frames);
            ((), true)
        })
    }

    /// The most uploads this process saw in flight for one Layer at once.
    pub fn max_concurrent_uploads_per_layer(&self) -> u32 {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).max
    }

    fn lock_active(&self) -> MutexGuard<'_, Active> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn call<T>(
        &self,
        kind: Option<CallKind>,
        layers: &[LayerId],
        receipt: Option<&[u8]>,
        apply: impl FnOnce(&mut State) -> Result<T, NodeError>,
    ) -> Result<T, NodeError> {
        let storage =
            |error: io::Error| NodeError::Unreachable(format!("mock node storage: {error}"));
        let (faults, hold) = self
            .state(|state| {
                let fires =
                    kind.is_some() && state.faults.hold.as_ref().map(|hold| hold.call) == kind;
                let hold = if fires {
                    state.faults.hold.take()
                } else {
                    None
                };
                // A request that reaches the node is recorded on arrival, before any hold, so
                // a caller killed mid-call still leaves its bytes for a test to compare.
                let arrived = receipt.is_some() && !state.faults.unreachable;
                if let Some(bytes) = receipt.filter(|_| arrived) {
                    state.received_publishes.push(Bytes(bytes.to_vec()));
                    #[cfg(test)]
                    crate::queue::probe::record(crate::queue::probe::Op::Received {
                        bytes: bytes.to_vec(),
                    });
                }
                ((state.faults.clone(), hold), fires || arrived)
            })
            .map_err(storage)?;
        if faults.delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(faults.delay_ms));
        }
        if faults.unreachable {
            return Err(NodeError::Unreachable("mock node: unreachable".into()));
        }
        if faults.unauthorized {
            return Err(NodeError::Unauthorized("mock node: sign in again".into()));
        }
        if let Some(code) = &faults.refuse {
            return Err(NodeError::refused(code, "mock node: refused"));
        }
        let _active = ActiveGuard::enter(self, layers);
        if let Some(hold) = hold
            .as_ref()
            .filter(|hold| hold.at == HoldPoint::BeforeApply)
        {
            wait_at(hold);
        }
        let (result, lost) = self
            .state(|state| {
                let result = apply(state);
                let counter = match kind {
                    Some(CallKind::Batch) => Some(&mut state.faults.lose_acks),
                    Some(CallKind::Publish) => Some(&mut state.faults.lose_publish_acks),
                    None => None,
                };
                let lost = match counter {
                    Some(left) if result.is_ok() && *left > 0 => {
                        *left -= 1;
                        true
                    }
                    _ => false,
                };
                ((result, lost), true)
            })
            .map_err(storage)?;
        if let Some(hold) = hold
            .as_ref()
            .filter(|hold| hold.at == HoldPoint::AfterApply)
        {
            wait_at(hold);
        }
        if lost {
            return Err(NodeError::Unreachable(
                "mock node: the acknowledgement was lost".into(),
            ));
        }
        result
    }
}

fn wait_at(hold: &Hold) {
    // The test learns the call is here, then holds it at the gate until it kills the caller
    // or lets go. Waiting on a lock costs no CPU.
    let _ = fs::write(&hold.reached, b"reached");
    let _ = FileLock::acquire(&hold.gate);
}

struct ActiveGuard<'a> {
    node: &'a MockNode,
    layers: Vec<LayerId>,
}

impl<'a> ActiveGuard<'a> {
    fn enter(node: &'a MockNode, layers: &[LayerId]) -> Self {
        let mut active = node.lock_active();
        for layer in layers {
            let count = active.now.entry(*layer).or_default();
            *count += 1;
            let count = *count;
            active.max = active.max.max(count);
        }
        Self {
            node,
            layers: layers.to_vec(),
        }
    }
}

impl Drop for ActiveGuard<'_> {
    fn drop(&mut self) {
        let mut active = self.node.lock_active();
        for layer in &self.layers {
            if let Some(count) = active.now.get_mut(layer) {
                *count -= 1;
            }
        }
    }
}

fn tail_of(layer: Option<&NodeLayer>) -> Tail {
    layer.map_or_else(Tail::default, |layer| Tail {
        position: Position(layer.frames.len() as u64),
        hash: layer.frames.last().map(|frame| frame.hash),
    })
}

/// Checks frames as the node does on receipt: contiguous after `after`, each hash matching its
/// bytes, every named chunk held.
fn check_frames(state: &State, after: Position, frames: &[Frame]) -> Result<(), NodeError> {
    for (i, frame) in frames.iter().enumerate() {
        if frame.position.get() != after.get() + 1 + i as u64 {
            return Err(NodeError::refused(
                MALFORMED_BATCH,
                format!("frame at {} does not follow {after}", frame.position),
            ));
        }
        if ContentId::of(&frame.bytes) != frame.hash {
            return Err(NodeError::refused(
                FRAME_CHECKSUM_MISMATCH,
                format!("frame at {} does not match its hash", frame.position),
            ));
        }
        if let Some(missing) = frame
            .chunks
            .iter()
            .find(|id| !state.chunks.contains_key(id))
        {
            return Err(NodeError::refused(
                CONTENT_MISSING,
                format!("chunk {missing} is not on the node"),
            ));
        }
    }
    Ok(())
}

impl State {
    fn register(
        &mut self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
    ) -> Result<Registered, NodeError> {
        let digest = ContentId::of(&[device.as_bytes().as_slice(), layer.as_bytes()].concat());
        if let Some((seen, result)) = self.registrations.get(&call) {
            return if *seen == digest {
                Ok(*result)
            } else {
                Err(reused(call))
            };
        }
        let entry = self.layers.entry(layer).or_default();
        let result = match entry.writer {
            None => {
                entry.writer = Some(device);
                Registered::New
            }
            Some(writer) if writer == device => Registered::Already,
            Some(_) => {
                return Err(NodeError::refused(
                    diverged(),
                    "another device writes this Layer",
                ));
            }
        };
        self.registrations.insert(call, (digest, result));
        Ok(result)
    }

    fn batch(&mut self, batch: &Batch) -> Result<BatchResult, NodeError> {
        let digest = batch.digest();
        if let Some((seen, result)) = self.batches.get(&batch.id) {
            return if *seen == digest {
                Ok(result.clone())
            } else {
                Err(reused(batch.id))
            };
        }
        let mut seen = BTreeSet::new();
        for part in &batch.layers {
            if !seen.insert(part.layer) {
                return Err(NodeError::refused(MALFORMED_BATCH, "a Layer appears twice"));
            }
            check_frames(self, part.expected, &part.frames)?;
        }
        let layers = batch
            .layers
            .iter()
            .map(|part| LayerOutcome {
                layer: part.layer,
                result: self.append(batch.device, part),
            })
            .collect();
        let result = BatchResult { layers };
        self.batches.insert(batch.id, (digest, result.clone()));
        self.batch_log.push(BatchRecord {
            id: batch.id,
            device: batch.device,
            size: batch.size(),
            layers: batch
                .layers
                .iter()
                .map(|part| (part.layer, part.expected, part.frames.len()))
                .collect(),
        });
        Ok(result)
    }

    /// The one-writer rule (vcs.md section 8, "One upload per Layer").
    fn append(&mut self, device: DeviceId, part: &LayerFrames) -> Appended {
        let layer = self.layers.entry(part.layer).or_default();
        // A Layer's first batch claims it.
        let writer = *layer.writer.get_or_insert(device);
        let tail = tail_of(Some(layer));
        let held = tail.position.get();
        let expected = part.expected.get();
        if writer != device || expected > held {
            return Appended::Diverged { tail };
        }
        let overlap = (held - expected).min(part.frames.len() as u64) as usize;
        let matches = part.frames[..overlap]
            .iter()
            .zip(&layer.frames[expected as usize..])
            .all(|(sent, stored)| sent.hash == stored.hash);
        if !matches {
            return Appended::Diverged { tail };
        }
        if overlap == part.frames.len() {
            return Appended::AlreadyApplied {
                tail: tail.position,
            };
        }
        layer.frames.extend_from_slice(&part.frames[overlap..]);
        let tail = Position(layer.frames.len() as u64);
        if overlap == 0 && expected == held {
            Appended::Applied { tail }
        } else {
            Appended::AppendedAfterPrefix { tail }
        }
    }

    fn store_chunks(
        &mut self,
        call: ActionId,
        device: DeviceId,
        chunks: &[Chunk],
    ) -> Result<(), NodeError> {
        let mut digest = device.as_bytes().to_vec();
        chunks
            .iter()
            .for_each(|c| digest.extend_from_slice(c.id.as_bytes()));
        let digest = ContentId::of(&digest);
        if let Some(seen) = self.chunk_calls.get(&call) {
            return if *seen == digest {
                Ok(())
            } else {
                Err(reused(call))
            };
        }
        if let Some(bad) = chunks.iter().find(|c| ContentId::of(&c.bytes) != c.id) {
            return Err(NodeError::refused(
                CONTENT_HASH_MISMATCH,
                format!("chunk {} does not match its bytes", bad.id),
            ));
        }
        for chunk in chunks {
            self.chunks.insert(chunk.id, Bytes(chunk.bytes.clone()));
        }
        self.chunk_calls.insert(call, digest);
        Ok(())
    }

    fn decide(
        &mut self,
        device: DeviceId,
        request: &PublishRequest,
    ) -> Result<PublishOutcome, NodeError> {
        let Some(layer) = self.layers.get(&request.layer) else {
            return Err(NodeError::refused(
                ErrorCode::NotFound.as_str(),
                "unknown Layer",
            ));
        };
        if layer.writer != Some(device) {
            return Err(NodeError::refused(
                diverged(),
                "another device writes this Layer",
            ));
        }
        let through = request.checkpoint.get() as usize;
        if layer.frames.len() < through {
            return Err(NodeError::refused(
                LOG_BEHIND,
                format!(
                    "the log is on the node through {}, not {through}",
                    layer.frames.len()
                ),
            ));
        }
        let held: BTreeSet<ContentId> = layer.frames[..through]
            .iter()
            .flat_map(|frame| frame.contents.iter().chain(&frame.chunks))
            .copied()
            .chain(self.chunks.keys().copied())
            .chain(self.known.iter().copied())
            .collect();
        if let Some(missing) = request
            .changes
            .iter()
            .filter_map(|change| change.new)
            .find(|entry| !held.contains(&entry.content))
        {
            return Err(NodeError::refused(
                CONTENT_MISSING,
                format!("content {} is not on the node", missing.content),
            ));
        }
        // A path changed by a later version from another Layer, or its ancestor or descendant.
        // Versions from this same Layer never count (the own-version exemption).
        let mut conflicts = BTreeSet::new();
        for version in self
            .versions
            .iter()
            .filter(|v| v.number > request.observed_base && v.layer != request.layer)
        {
            for change in &request.changes {
                if version
                    .paths
                    .iter()
                    .any(|path| path.contains(&change.path) || change.path.contains(path))
                {
                    conflicts.insert(change.path.clone());
                }
            }
        }
        if !conflicts.is_empty() {
            return Ok(PublishOutcome::Conflict {
                paths: conflicts.into_iter().collect(),
            });
        }
        let number = self.head + self.versions.len() as u64 + 1;
        self.versions.push(VersionRecord {
            number,
            layer: request.layer,
            action: request.action,
            paths: request.changes.iter().map(|c| c.path.clone()).collect(),
        });
        Ok(PublishOutcome::Published { version: number })
    }

    fn publish(
        &mut self,
        device: DeviceId,
        frozen: &FrozenRequest,
    ) -> Result<PublishOutcome, NodeError> {
        let request = frozen
            .request()
            .map_err(|error| NodeError::refused(ErrorCode::InvalidInput.as_str(), error))?;
        let digest = ContentId::of(&frozen.bytes);
        if let Some(record) = self.publishes.get(&request.action) {
            if record.digest != digest {
                return Err(reused(request.action));
            }
            return self.settle(request.action);
        }
        if let Some(code) = &self.faults.refuse_publishes {
            return Err(NodeError::refused(code, "mock node: Publish refused"));
        }
        let outcome = if self.faults.hold_publishes {
            PublishOutcome::InFlight
        } else {
            self.decide(device, &request)?
        };
        self.publishes.insert(
            request.action,
            PublishRecord {
                digest,
                device,
                request: frozen.bytes.clone(),
                outcome: outcome.clone(),
            },
        );
        Ok(outcome)
    }

    /// The recorded outcome, deciding a held one once holds are off.
    fn settle(&mut self, action: ActionId) -> Result<PublishOutcome, NodeError> {
        let record = self.publishes[&action].clone();
        if record.outcome != PublishOutcome::InFlight || self.faults.hold_publishes {
            return Ok(record.outcome);
        }
        let request = FrozenRequest {
            bytes: record.request,
        }
        .request()
        .map_err(|error| NodeError::refused(ErrorCode::InvalidInput.as_str(), error))?;
        let outcome = self.decide(record.device, &request)?;
        if let Some(stored) = self.publishes.get_mut(&action) {
            stored.outcome = outcome.clone();
        }
        Ok(outcome)
    }

    fn read_log(
        &self,
        device: DeviceId,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> Result<NodeLog, NodeError> {
        let Some(entry) = self.layers.get(&layer) else {
            return Ok(NodeLog::default());
        };
        if entry.writer.is_some_and(|writer| writer != device) {
            return Err(NodeError::refused(
                diverged(),
                "another device writes this Layer",
            ));
        }
        let mut frames = Vec::new();
        let mut size = 0;
        for frame in entry.frames.iter().skip(after.get() as usize) {
            if !frames.is_empty() && size + frame.bytes.len() > max_bytes {
                break;
            }
            size += frame.bytes.len();
            frames.push(frame.clone());
        }
        Ok(NodeLog {
            frames,
            tail: tail_of(Some(entry)),
        })
    }

    fn rebase(
        &mut self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
        shared: Tail,
        frames: &[Frame],
    ) -> Result<Position, NodeError> {
        let mut digest = Vec::new();
        digest.extend_from_slice(device.as_bytes());
        digest.extend_from_slice(layer.as_bytes());
        digest.extend_from_slice(&shared.position.get().to_le_bytes());
        if let Some(hash) = &shared.hash {
            digest.extend_from_slice(hash.as_bytes());
        }
        frames
            .iter()
            .for_each(|frame| digest.extend_from_slice(frame.hash.as_bytes()));
        let digest = ContentId::of(&digest);
        if let Some((seen, tail)) = self.rebases.get(&call) {
            return if *seen == digest {
                Ok(*tail)
            } else {
                Err(reused(call))
            };
        }
        let Some(entry) = self.layers.get(&layer) else {
            return Err(NodeError::refused(
                ErrorCode::NotFound.as_str(),
                "unknown Layer",
            ));
        };
        if entry.writer != Some(device) {
            return Err(NodeError::refused(
                diverged(),
                "another device writes this Layer",
            ));
        }
        let at = shared.position.get() as usize;
        let matches = match at {
            0 => true,
            _ => entry
                .frames
                .get(at - 1)
                .is_some_and(|frame| Some(frame.hash) == shared.hash),
        };
        if !matches {
            return Err(NodeError::refused(
                REBASE_MISMATCH,
                format!("the node holds another record at {}", shared.position),
            ));
        }
        check_frames(self, shared.position, frames)?;
        let entry = self.layers.get_mut(&layer).expect("checked above");
        let dropped = entry.frames.len() - at;
        entry.frames.truncate(at);
        entry.frames.extend_from_slice(frames);
        let tail = Position(entry.frames.len() as u64);
        self.rebases.insert(call, (digest, tail));
        self.rebase_log.push(RebaseRecord {
            layer,
            shared: shared.position,
            dropped,
            appended: frames.len(),
        });
        Ok(tail)
    }

    fn resolve(&mut self, action: ActionId) -> Result<Option<PublishOutcome>, NodeError> {
        if !self.publishes.contains_key(&action) {
            return Ok(None);
        }
        self.settle(action).map(Some)
    }
}

impl Node for MockNode {
    fn register_layer(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
    ) -> Result<Registered, NodeError> {
        self.call(None, &[], None, |state| state.register(call, device, layer))
    }

    fn upload_batch(&self, batch: &Batch) -> Result<BatchResult, NodeError> {
        let layers: Vec<LayerId> = batch.layers.iter().map(|part| part.layer).collect();
        self.call(Some(CallKind::Batch), &layers, None, |state| {
            state.batch(batch)
        })
    }

    fn missing_chunks(
        &self,
        _device: DeviceId,
        ids: &[ContentId],
    ) -> Result<Vec<ContentId>, NodeError> {
        self.call(None, &[], None, |state| {
            Ok(ids
                .iter()
                .filter(|id| !state.chunks.contains_key(id))
                .copied()
                .collect())
        })
    }

    fn upload_chunks(
        &self,
        call: ActionId,
        device: DeviceId,
        chunks: &[Chunk],
    ) -> Result<(), NodeError> {
        self.call(None, &[], None, |state| {
            state.store_chunks(call, device, chunks)
        })
    }

    fn publish(
        &self,
        device: DeviceId,
        request: &FrozenRequest,
    ) -> Result<PublishOutcome, NodeError> {
        self.call(
            Some(CallKind::Publish),
            &[],
            Some(&request.bytes),
            |state| state.publish(device, request),
        )
    }

    fn resolve(&self, action: ActionId) -> Result<Option<PublishOutcome>, NodeError> {
        self.call(None, &[], None, |state| state.resolve(action))
    }

    fn read_log(
        &self,
        device: DeviceId,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> Result<NodeLog, NodeError> {
        self.call(None, &[], None, |state| {
            state.read_log(device, layer, after, max_bytes)
        })
    }

    fn rebase(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
        shared: Tail,
        frames: &[Frame],
    ) -> Result<Position, NodeError> {
        self.call(None, &[layer], None, |state| {
            state.rebase(call, device, layer, shared, frames)
        })
    }
}
