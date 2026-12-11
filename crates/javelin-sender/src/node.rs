//! What the machine needs from a repo's node, as one trait. The node's design is not locked
//! (docs/architecture/node-draft.md sections 5 and 6), so this is the contract the local core
//! codes against, not a wire format: the types are what each call carries and answers.
//!
//! Every mutating call carries an ID, so a retry returns the first result. Reads are
//! idempotent by nature and carry none.

use std::{fmt, sync::Arc};

use javelin_model::{ActionId, ContentId, DeviceId, LayerId, Mode, Position, RepoPath};
use serde::{Deserialize, Serialize};

/// One save-log record as it travels in a batch: its position, its raw frame bytes and the
/// facts the node checks without parsing the frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub position: Position,
    /// The SHA-256 of `bytes`, the batch index's per-frame check: the node recomputes it on
    /// receipt and refuses a batch whose frames don't match.
    pub hash: ContentId,
    #[serde(with = "crate::hex")]
    pub bytes: Vec<u8>,
    /// Large-file chunks the record names but doesn't carry. The node must hold every one
    /// before it accepts the record.
    #[serde(default)]
    pub chunks: Vec<ContentId>,
    /// File contents the record saves, inline or by chunk list. A Publish may name only
    /// content the node holds.
    #[serde(default)]
    pub contents: Vec<ContentId>,
    /// For a checkpoint record, the Layer state hash it certifies.
    #[serde(default)]
    pub checkpoint: Option<ContentId>,
}

impl Frame {
    pub fn new(position: Position, bytes: Vec<u8>) -> Self {
        Self {
            position,
            hash: ContentId::of(&bytes),
            bytes,
            chunks: Vec::new(),
            contents: Vec::new(),
            checkpoint: None,
        }
    }
}

/// One Layer's part of a batch: the node's tail the sender expects, then the frames that
/// follow it, at positions `expected + 1` onward.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayerFrames {
    pub layer: LayerId,
    pub expected: Position,
    pub frames: Vec<Frame>,
}

/// One upload: every Layer's new records for one window, at most 8 MB.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Batch {
    pub id: ActionId,
    pub device: DeviceId,
    pub layers: Vec<LayerFrames>,
}

impl Batch {
    /// Frame bytes carried, the number the 8 MB limit counts.
    pub fn size(&self) -> usize {
        self.layers
            .iter()
            .flat_map(|part| &part.frames)
            .map(|frame| frame.bytes.len())
            .sum()
    }

    /// Names the batch's whole content, so a reused batch ID with other content is told apart
    /// from a retry. Frame bytes are covered through their hashes.
    pub fn digest(&self) -> ContentId {
        let mut out = Vec::new();
        out.extend_from_slice(self.id.as_bytes());
        out.extend_from_slice(self.device.as_bytes());
        for part in &self.layers {
            out.extend_from_slice(part.layer.as_bytes());
            out.extend_from_slice(&part.expected.get().to_le_bytes());
            out.extend_from_slice(&(part.frames.len() as u64).to_le_bytes());
            for frame in &part.frames {
                out.extend_from_slice(&frame.position.get().to_le_bytes());
                out.extend_from_slice(frame.hash.as_bytes());
                for list in [&frame.chunks, &frame.contents] {
                    out.extend_from_slice(&(list.len() as u64).to_le_bytes());
                    list.iter()
                        .for_each(|id| out.extend_from_slice(id.as_bytes()));
                }
                match &frame.checkpoint {
                    Some(state) => {
                        out.push(1);
                        out.extend_from_slice(state.as_bytes());
                    }
                    None => out.push(0),
                }
            }
        }
        ContentId::of(&out)
    }
}

/// A Layer's tail on the node: its last position and that record's frame hash.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Tail {
    pub position: Position,
    pub hash: Option<ContentId>,
}

/// What a batch did for one Layer. Every success names the node's tail after it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum Appended {
    /// The frames followed the node's tail and were appended.
    Applied { tail: Position },
    /// The node already held every frame, from this device at these positions.
    AlreadyApplied { tail: Position },
    /// The node held a matching prefix from this device and appended the rest.
    AppendedAfterPrefix { tail: Position },
    /// Anything else at that position: another device writes the Layer, or this device's
    /// frames differ from what the node holds (`layer_diverged`).
    Diverged { tail: Tail },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayerOutcome {
    pub layer: LayerId,
    pub result: Appended,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BatchResult {
    pub layers: Vec<LayerOutcome>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Registered {
    New,
    /// This device already writes the Layer.
    Already,
}

/// A large file's chunk, stored per hash.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Chunk {
    pub id: ContentId,
    pub bytes: Vec<u8>,
}

/// One path's new state in a change list; `None` deletes it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub path: RepoPath,
    pub new: Option<Entry>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub content: ContentId,
    pub mode: Mode,
}

/// A Publish request (vcs.md section 9): what gets published is exactly this change list,
/// against the observed base, once the Layer's log is on the node through `checkpoint`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublishRequest {
    pub action: ActionId,
    pub layer: LayerId,
    /// The version number the Layer was on when the snapshot was taken.
    pub observed_base: u64,
    /// The checkpoint the snapshot was taken at.
    pub checkpoint: Position,
    pub changes: Vec<Change>,
}

impl PublishRequest {
    /// The frozen form: these exact bytes are written, flushed and sent on every try.
    pub fn freeze(&self) -> FrozenRequest {
        FrozenRequest {
            // A struct of IDs, numbers and strings always encodes.
            bytes: serde_json::to_vec(self).expect("a Publish request always encodes"),
        }
    }
}

/// A Publish request in the bytes that go on the wire. Nothing re-encodes it once frozen, so
/// every resend is byte-identical.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrozenRequest {
    pub bytes: Vec<u8>,
}

impl FrozenRequest {
    pub fn request(&self) -> serde_json::Result<PublishRequest> {
        serde_json::from_slice(&self.bytes)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "outcome")]
pub enum PublishOutcome {
    Published {
        version: u64,
    },
    /// Every conflicting path, as data. Nothing changed.
    Conflict {
        paths: Vec<RepoPath>,
    },
    /// The node has the request and hasn't decided it yet; ask again by action ID.
    InFlight,
}

/// A Publish refusal meaning the node holds the Layer's log through less than the request's
/// checkpoint: "not yet", once the log is sent.
pub const LOG_BEHIND: &str = "log_behind";

/// A rebase whose shared checkpoint is not the node's record at that position.
pub const REBASE_MISMATCH: &str = "rebase_mismatch";

/// A node that does not offer a call (a provided method nobody implemented).
pub const UNSUPPORTED: &str = "unsupported";

/// What the node holds of one Layer's log after a position: its frames, oldest first, and its
/// tail.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct NodeLog {
    pub frames: Vec<Frame>,
    pub tail: Tail,
}

/// What a Publish came to, as the Layer records it once the node has answered.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "settled")]
pub enum Settled {
    Published {
        version: u64,
    },
    /// Every conflicting path, as data. The Layer stays unpublished and unchanged.
    Conflict {
        paths: Vec<RepoPath>,
    },
    /// The node refused the request with its own code (`layer_diverged`, `content_missing`,
    /// `operation_id_reused`, a collision, ...). Nothing changed on the node.
    Refused {
        code: String,
        detail: String,
    },
}

/// Why a node call didn't produce an answer. Unreachable means `offline`, and is never a
/// refusal: the same request is retried later.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NodeError {
    /// No answer: the network or the node is down. The command reports `offline`.
    #[error("offline: {0}")]
    Unreachable(String),
    /// The device's sign-in expired; items move to the unsendable folder until it signs in.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// The node answered and refused; `code` is the node's.
    #[error("{code}: {detail}")]
    Refused { code: String, detail: String },
}

impl NodeError {
    pub fn refused(code: &str, detail: impl fmt::Display) -> Self {
        Self::Refused {
            code: code.into(),
            detail: detail.to_string(),
        }
    }
}

/// What the machine needs from one repo's node.
pub trait Node: Send + Sync {
    /// Registers a Layer for this device. Another device's Layer is refused `layer_diverged`.
    fn register_layer(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
    ) -> Result<Registered, NodeError>;

    /// Uploads one batch. Same batch ID, the first result; a reused ID with other content is
    /// refused `operation_id_reused`. A frame whose hash doesn't match, or that names a chunk
    /// the node lacks, refuses the whole batch and stores nothing.
    fn upload_batch(&self, batch: &Batch) -> Result<BatchResult, NodeError>;

    /// The chunk hashes, of those given, that the node lacks.
    fn missing_chunks(
        &self,
        device: DeviceId,
        ids: &[ContentId],
    ) -> Result<Vec<ContentId>, NodeError>;

    /// Stores chunks, each checked against its hash.
    fn upload_chunks(
        &self,
        call: ActionId,
        device: DeviceId,
        chunks: &[Chunk],
    ) -> Result<(), NodeError>;

    /// Sends a frozen Publish. A retry with the same action ID returns the same outcome at
    /// any later time; the same ID with other bytes is refused `operation_id_reused`.
    fn publish(
        &self,
        device: DeviceId,
        request: &FrozenRequest,
    ) -> Result<PublishOutcome, NodeError>;

    /// The outcome recorded for an action ID, or `None` if the node never received it.
    fn resolve(&self, action: ActionId) -> Result<Option<PublishOutcome>, NodeError>;

    /// This device's records of a Layer that the node holds after `after`, oldest first,
    /// totalling at most `max_bytes` (a first frame larger than that still comes alone), and
    /// the node's tail. Unclean-start recovery reads it to append a tail the node holds beyond
    /// the local log (vcs.md section 10, "Node reachable"); a reconnect after an offline
    /// restart reads it to find the last checkpoint both sides hold. Another device's Layer is
    /// refused `layer_diverged`. A read: it carries no ID.
    fn read_log(
        &self,
        device: DeviceId,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> Result<NodeLog, NodeError> {
        let _ = (device, layer, after, max_bytes);
        Err(NodeError::refused(
            UNSUPPORTED,
            "this node cannot read a Layer's log back",
        ))
    }

    /// The reconnect after an offline restart (vcs.md section 10, "Offline-suffix resend"):
    /// the node keeps its records through `shared`, the last checkpoint both sides hold
    /// (position and frame hash; position 0 for none), drops the rest, and appends `frames`,
    /// which follow it. Accepted from the Layer's own device as a rebase, never
    /// `layer_diverged`; a `shared` that is not the node's record at that position is
    /// refused `rebase_mismatch`. Same call ID, the first result. Returns the node's tail.
    /// How the node makes this atomic is the node round's (section 15).
    fn rebase(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
        shared: Tail,
        frames: &[Frame],
    ) -> Result<Position, NodeError> {
        let _ = (call, device, layer, shared, frames);
        Err(NodeError::refused(
            UNSUPPORTED,
            "this node cannot rebase a Layer's log",
        ))
    }
}

/// Which node holds a Layer's repo. `repo` names the repo, so a sender groups one batch per
/// repo per window and backs off per node.
#[derive(Clone)]
pub struct Route {
    pub repo: String,
    pub node: Arc<dyn Node>,
}

/// The machine's routes from Layers to nodes. `None` means no node is known for the Layer
/// (not attached, or signed out); its items are unsendable.
pub trait Nodes: Send + Sync {
    fn route(&self, layer: LayerId) -> std::io::Result<Option<Route>>;
}

/// Every Layer on one node.
#[derive(Clone)]
pub struct OneNode(pub Route);

impl OneNode {
    pub fn new(repo: &str, node: Arc<dyn Node>) -> Self {
        Self(Route {
            repo: repo.into(),
            node,
        })
    }
}

impl Nodes for OneNode {
    fn route(&self, _layer: LayerId) -> std::io::Result<Option<Route>> {
        Ok(Some(self.0.clone()))
    }
}
