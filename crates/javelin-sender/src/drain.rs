//! The drain the sender and `javelin sync` share: one Layer log's upload through its tail, and
//! one queued Publish, each by the rules that make two drainers overlapping safe (vcs.md
//! section 8, "One upload per Layer"; section 9, "The frozen request").

use std::{
    collections::BTreeSet,
    io,
    sync::{Arc, Mutex},
};

use javelin_model::{ActionId, ContentId, DeviceId, ErrorCode, LayerId, Position};
use javelin_os::FileLock;

use crate::{
    logs::LayerLogs,
    node::{Appended, Batch, Chunk, LayerFrames, Node, NodeError, PublishOutcome},
    queue::{ItemName, ParkReason, QueueFolder, Why},
};

#[derive(Debug)]
pub(crate) enum SendError {
    Node(NodeError),
    Io(io::Error),
}

impl From<io::Error> for SendError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<NodeError> for SendError {
    fn from(error: NodeError) -> Self {
        Self::Node(error)
    }
}

impl SendError {
    pub(crate) fn is_offline(&self) -> bool {
        matches!(self, Self::Node(NodeError::Unreachable(_)))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PublishSent {
    Published,
    Conflict,
    InFlight,
    Refused,
    Gone,
}

/// Whether a queued Publish can go: only once its Layer's log is on the node through the
/// request's checkpoint.
pub(crate) enum Ready {
    Now,
    Waiting,
    Parked,
}

pub(crate) fn new_id() -> io::Result<ActionId> {
    ActionId::generate().map_err(io::Error::other)
}

pub(crate) struct Shared {
    pub queue: QueueFolder,
    pub logs: Arc<dyn LayerLogs>,
    pub device: DeviceId,
    pub max_batch: usize,
    /// Layers this process has registered: a speed-up only, rebuilt by asking the node again.
    registered: Mutex<BTreeSet<LayerId>>,
}

struct Target {
    layer: LayerId,
    acked: Position,
    tail: Position,
    done: bool,
}

impl Shared {
    pub(crate) fn new(
        queue: QueueFolder,
        logs: Arc<dyn LayerLogs>,
        device: DeviceId,
        max_batch: usize,
    ) -> Self {
        Self {
            queue,
            logs,
            device,
            max_batch: max_batch.max(1),
            registered: Mutex::new(BTreeSet::new()),
        }
    }

    pub(crate) fn is_registered(&self, layer: LayerId) -> bool {
        self.registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&layer)
    }

    fn mark_registered(&self, layer: LayerId) {
        self.registered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(layer);
    }

    fn park(&self, name: ItemName, why: &Why) -> io::Result<()> {
        self.queue.park(name, why).map(|_| ())
    }

    /// An expired sign-in parks every item it touched, so the OS job stops waking for them.
    fn on_node_error(&self, error: NodeError, layers: &[LayerId]) -> SendError {
        if let NodeError::Unauthorized(detail) = &error {
            let why = Why::new(ParkReason::Unauthorized, "unauthorized", detail.clone());
            for layer in layers {
                if let Err(error) = self.park(ItemName::Layer(*layer), &why) {
                    return SendError::Io(error);
                }
            }
        }
        SendError::Node(error)
    }

    /// Sends each Layer's log through the tail it has now, in batches of at most `max_batch`
    /// bytes, recording every acknowledgement as it comes, and removes each fully sent Layer's
    /// item under its save lock. Returns whether anything moved.
    pub(crate) fn upload(&self, node: &dyn Node, layers: &[LayerId]) -> Result<bool, SendError> {
        let mut progressed = false;
        let mut targets = Vec::new();
        for &layer in layers {
            match self.logs.positions(layer)? {
                None => {
                    // Sync removes items whose Layer is gone.
                    self.queue.remove(ItemName::Layer(layer))?;
                    progressed = true;
                }
                Some(p) => targets.push(Target {
                    layer,
                    acked: p.acknowledged,
                    tail: p.tail,
                    done: false,
                }),
            }
        }
        let all: Vec<LayerId> = targets.iter().map(|t| t.layer).collect();
        for target in &mut targets {
            if target.acked != Position::ZERO || self.is_registered(target.layer) {
                continue;
            }
            // First contact: register (a Layer create with nothing saved yet) before any batch.
            match node.register_layer(new_id()?, self.device, target.layer) {
                Ok(_) => self.mark_registered(target.layer),
                Err(NodeError::Refused { code, detail })
                    if code == ErrorCode::LayerDiverged.as_str() =>
                {
                    let why = Why::new(ParkReason::LayerDiverged, &code, detail);
                    self.park(ItemName::Layer(target.layer), &why)?;
                    target.done = true;
                    progressed = true;
                }
                Err(error) => return Err(self.on_node_error(error, &all)),
            }
        }
        loop {
            let mut budget = self.max_batch;
            let mut parts = Vec::new();
            for target in targets.iter().filter(|t| !t.done && t.acked < t.tail) {
                if budget == 0 {
                    break;
                }
                let frames = self.logs.read_frames(target.layer, target.acked, budget)?;
                let size: usize = frames.iter().map(|f| f.bytes.len()).sum();
                if frames.is_empty() || (!parts.is_empty() && size > budget) {
                    continue;
                }
                budget = budget.saturating_sub(size);
                parts.push(LayerFrames {
                    layer: target.layer,
                    expected: target.acked,
                    frames,
                });
            }
            if parts.is_empty() {
                break;
            }
            self.send_chunks(node, &parts).map_err(|e| match e {
                SendError::Node(error) => self.on_node_error(error, &all),
                other => other,
            })?;
            let batch = Batch {
                id: new_id()?,
                device: self.device,
                layers: parts,
            };
            let result = node
                .upload_batch(&batch)
                .map_err(|error| self.on_node_error(error, &all))?;
            for part in &batch.layers {
                let sent_through = Position(part.expected.get() + part.frames.len() as u64);
                let outcome = result
                    .layers
                    .iter()
                    .find(|o| o.layer == part.layer)
                    .ok_or_else(|| {
                        NodeError::refused("malformed_response", "a Layer has no result")
                    })?;
                let target = targets
                    .iter_mut()
                    .find(|t| t.layer == part.layer)
                    .expect("every batch part is a target");
                match outcome.result {
                    Appended::Applied { tail }
                    | Appended::AlreadyApplied { tail }
                    | Appended::AppendedAfterPrefix { tail } => {
                        // The node may hold more than was sent only after a local loss; never
                        // acknowledge records the local log hasn't sent.
                        let through = tail.min(sent_through);
                        if through > target.acked {
                            self.logs.record_acknowledged(part.layer, through)?;
                            target.acked = through;
                            progressed = true;
                        } else {
                            target.done = true;
                        }
                    }
                    Appended::Diverged { tail } => {
                        let mut why = Why::new(
                            ParkReason::LayerDiverged,
                            ErrorCode::LayerDiverged.as_str(),
                            format!(
                                "the node holds other records at position {}",
                                part.expected.next()
                            ),
                        );
                        why.tail = Some(tail);
                        self.park(ItemName::Layer(part.layer), &why)?;
                        target.done = true;
                        progressed = true;
                    }
                }
            }
        }
        for target in targets.iter().filter(|t| !t.done && t.acked >= t.tail) {
            progressed |= self.finish_layer_item(target.layer)?;
        }
        Ok(progressed)
    }

    /// Chunks the batch names that the node lacks go first, straight to its storage.
    fn send_chunks(&self, node: &dyn Node, parts: &[LayerFrames]) -> Result<(), SendError> {
        let named: BTreeSet<ContentId> = parts
            .iter()
            .flat_map(|part| &part.frames)
            .flat_map(|frame| &frame.chunks)
            .copied()
            .collect();
        if named.is_empty() {
            return Ok(());
        }
        let named: Vec<ContentId> = named.into_iter().collect();
        let mut group = Vec::new();
        let mut size = 0;
        for id in node.missing_chunks(self.device, &named)? {
            let bytes = self.logs.chunk(id)?;
            size += bytes.len();
            group.push(Chunk { id, bytes });
            if size >= self.max_batch {
                node.upload_chunks(new_id()?, self.device, &group)?;
                group.clear();
                size = 0;
            }
        }
        if !group.is_empty() {
            node.upload_chunks(new_id()?, self.device, &group)?;
        }
        Ok(())
    }

    /// Removes a Layer's item once the node has acknowledged its log through the tail, under
    /// its save lock so no record is appended in between.
    pub(crate) fn finish_layer_item(&self, layer: LayerId) -> io::Result<bool> {
        if self.logs.positions(layer)?.is_none() {
            self.queue.remove(ItemName::Layer(layer))?;
            return Ok(true);
        }
        let _lock = FileLock::acquire(&self.logs.save_lock(layer))?;
        match self.logs.positions(layer)? {
            Some(p) if p.tail > p.acknowledged => Ok(false),
            _ => {
                self.queue.remove(ItemName::Layer(layer))?;
                Ok(true)
            }
        }
    }

    pub(crate) fn publish_ready(&self, layer: LayerId, checkpoint: Position) -> io::Result<Ready> {
        let Some(positions) = self.logs.positions(layer)? else {
            let why = Why::new(
                ParkReason::Refused,
                ErrorCode::NotFound.as_str(),
                "the Layer is gone",
            );
            self.park(ItemName::Publish(layer), &why)?;
            return Ok(Ready::Parked);
        };
        if positions.acknowledged >= checkpoint {
            return Ok(Ready::Now);
        }
        if let Some(parked) = self.queue.parked_why(ItemName::Layer(layer))? {
            let mut why = parked.clone();
            why.detail = format!(
                "waits on its Layer's log, which is parked: {}",
                parked.detail
            );
            self.park(ItemName::Publish(layer), &why)?;
            return Ok(Ready::Parked);
        }
        if !self.queue.contains(ItemName::Layer(layer)) {
            // The log must go first; its item may have been lost in a crash.
            let lock = FileLock::acquire(&self.logs.save_lock(layer))?;
            self.queue.ensure_layer_item(&lock, layer)?;
        }
        Ok(Ready::Waiting)
    }

    /// Sends one queued Publish exactly as frozen. Before its first send the "sent" mark is
    /// set and flushed under the save lock; a request already sent (by a killed process) is
    /// first resolved by its action ID, and replayed unchanged only if the node never got it.
    pub(crate) fn publish(
        &self,
        node: &dyn Node,
        layer: LayerId,
    ) -> Result<PublishSent, SendError> {
        let (item, was_sent) = {
            let lock = FileLock::acquire(&self.logs.save_lock(layer))?;
            match self.queue.mark_sent(&lock, layer)? {
                Some(found) => found,
                None => return Ok(PublishSent::Gone),
            }
        };
        let name = ItemName::Publish(layer);
        let outcome = (|| {
            if was_sent
                && let Some(outcome) = node.resolve(
                    item.request
                        .request()
                        .map_err(|e| NodeError::refused(ErrorCode::Corrupt.as_str(), e))?
                        .action,
                )?
            {
                return Ok(outcome);
            }
            node.publish(self.device, &item.request)
        })();
        match outcome {
            Ok(PublishOutcome::Published { .. }) => {
                let _lock = FileLock::acquire(&self.logs.save_lock(layer))?;
                self.queue.remove(name)?;
                Ok(PublishSent::Published)
            }
            Ok(PublishOutcome::Conflict { paths }) => {
                let mut why = Why::new(
                    ParkReason::Conflict,
                    ErrorCode::Conflict.as_str(),
                    "Publish conflicts",
                );
                why.conflicts = paths;
                self.park(name, &why)?;
                Ok(PublishSent::Conflict)
            }
            Ok(PublishOutcome::InFlight) => Ok(PublishSent::InFlight),
            Err(NodeError::Unauthorized(detail)) => {
                let why = Why::new(ParkReason::Unauthorized, "unauthorized", detail.clone());
                self.park(name, &why)?;
                Err(SendError::Node(NodeError::Unauthorized(detail)))
            }
            Err(NodeError::Refused { code, detail }) => {
                self.park(name, &Why::new(ParkReason::Refused, &code, detail))?;
                Ok(PublishSent::Refused)
            }
            Err(error) => Err(SendError::Node(error)),
        }
    }
}
