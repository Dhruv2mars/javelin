//! The drain the sender and `javelin sync` share: one Layer log's upload through its tail, and
//! one queued Publish, each by the rules that make two drainers overlapping safe (vcs.md
//! section 8, "One upload per Layer"; section 9, "The frozen request").

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::{Arc, Mutex},
};

use javelin_model::{ActionId, ContentId, DeviceId, ErrorCode, LayerId, Position};
use javelin_os::FileLock;

use crate::{
    logs::LayerLogs,
    node::{
        Appended, Batch, BatchResult, Chunk, LOG_BEHIND, LayerFrames, Node, NodeError,
        PublishOutcome,
    },
    queue::{ItemName, ParkReason, PublishItem, QueueFolder, Why},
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
    /// The node has it and hasn't decided: ask again later, with backoff.
    InFlight,
    /// The node holds less of the log than the request names: not yet, never a refusal.
    Waiting,
    /// Parked behind its Layer's parked log.
    Parked,
    Refused,
    /// The queue no longer holds the request that was sent.
    Gone,
}

/// A queued Publish, looked at under its save lock.
pub(crate) enum Prepared {
    /// Frozen (just now, or by an earlier drainer): send these exact bytes.
    Send {
        item: PublishItem,
        was_sent: bool,
        action: ActionId,
    },
    /// Its log is not on the node through its checkpoint yet.
    Waiting,
    Parked,
    /// No Publish, or not the one the caller asked for.
    Gone,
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

    /// Parks an item under its Layer's save lock.
    pub(crate) fn park(&self, name: ItemName, why: &Why) -> io::Result<()> {
        let lock = FileLock::acquire(&self.logs.save_lock(name.layer()))?;
        self.queue.park(&lock, name, why).map(|_| ())
    }

    /// Parks a queued Publish under its save lock, and only if it is still the action the
    /// caller means (`expect`; any Publish when `None`). Returns whether it parked one.
    pub(crate) fn park_publish(
        &self,
        layer: LayerId,
        expect: Option<ActionId>,
        why: &Why,
    ) -> io::Result<bool> {
        let lock = FileLock::acquire(&self.logs.save_lock(layer))?;
        if let Some(action) = expect {
            let current = self.queue.read_publish(layer)?;
            let still = current
                .and_then(|item| item.request.request().ok())
                .is_some_and(|request| request.action == action);
            if !still {
                return Ok(false);
            }
        }
        self.queue.park(&lock, ItemName::Publish(layer), why)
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

    /// Sends each Layer's log through the tail it has now (or through its bound, when the
    /// caller gives one), in batches of at most `max_batch` bytes, recording every
    /// acknowledgement as it comes, and removes each fully sent Layer's item under its save
    /// lock. A Layer the node refuses outright is parked with the node's reason, alone: a
    /// refused batch of several Layers is retried one Layer at a time, so the healthy ones
    /// drain. Returns whether anything moved.
    pub(crate) fn upload(
        &self,
        node: &dyn Node,
        layers: &[LayerId],
        bounds: Option<&BTreeMap<LayerId, Position>>,
    ) -> Result<bool, SendError> {
        let mut progressed = false;
        let mut targets = Vec::new();
        for &layer in layers {
            match self.logs.positions(layer)? {
                None => {
                    // Sync removes items whose Layer is gone.
                    self.queue.remove(ItemName::Layer(layer))?;
                    progressed = true;
                }
                Some(p) => {
                    let bound = bounds.and_then(|b| b.get(&layer)).copied();
                    targets.push(Target {
                        layer,
                        acked: p.acknowledged,
                        tail: bound.map_or(p.tail, |bound| bound.min(p.tail)),
                        done: false,
                    });
                }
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
                Err(NodeError::Refused { code, detail }) => {
                    self.park_refused(target.layer, &code, detail)?;
                    target.done = true;
                    progressed = true;
                }
                Err(error) => return Err(self.on_node_error(error, &all)),
            }
        }
        // After a refused batch of several Layers, one Layer per batch finds the refused one.
        let mut alone = false;
        loop {
            let mut budget = self.max_batch;
            let mut parts = Vec::new();
            for target in targets.iter().filter(|t| !t.done && t.acked < t.tail) {
                if budget == 0 || (alone && !parts.is_empty()) {
                    break;
                }
                let mut frames = self.logs.read_frames(target.layer, target.acked, budget)?;
                frames.retain(|frame| frame.position <= target.tail);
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
            let batch = Batch {
                id: new_id()?,
                device: self.device,
                layers: parts,
            };
            let result = match self.send(node, &batch) {
                Ok(result) => result,
                Err(SendError::Node(NodeError::Refused { code, detail })) => {
                    if let [part] = batch.layers.as_slice() {
                        self.park_refused(part.layer, &code, detail)?;
                        if let Some(target) = targets.iter_mut().find(|t| t.layer == part.layer) {
                            target.done = true;
                        }
                        progressed = true;
                    }
                    alone = true;
                    continue;
                }
                Err(SendError::Node(error)) => return Err(self.on_node_error(error, &all)),
                Err(error) => return Err(error),
            };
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

    /// One batch: the chunks it names that the node lacks, then the batch itself.
    fn send(&self, node: &dyn Node, batch: &Batch) -> Result<BatchResult, SendError> {
        self.send_chunks(node, &batch.layers)?;
        Ok(node.upload_batch(batch)?)
    }

    /// The node refused a Layer's records outright: parked with its reason, never retried.
    fn park_refused(&self, layer: LayerId, code: &str, detail: String) -> io::Result<()> {
        let why = Why::new(ParkReason::Refused, code, detail);
        self.park(ItemName::Layer(layer), &why)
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

    /// The one step that decides what a drainer sends, under the Layer's save lock: read the
    /// queued Publish, check its checkpoint against what the node acknowledged, and freeze
    /// exactly those bytes, so no replacement can slip in between the check and the freeze.
    /// `expect` limits it to one action (an interactive sync sends only what it recorded).
    pub(crate) fn prepare_publish(
        &self,
        layer: LayerId,
        expect: Option<ActionId>,
    ) -> io::Result<Prepared> {
        let lock = FileLock::acquire(&self.logs.save_lock(layer))?;
        let name = ItemName::Publish(layer);
        let Some(item) = self.queue.read_publish(layer)? else {
            return Ok(Prepared::Gone);
        };
        let Ok(request) = item.request.request() else {
            // Not the action a caller recorded, whatever it is: left for a full drain.
            if expect.is_some() {
                return Ok(Prepared::Gone);
            }
            let why = Why::new(
                ParkReason::Refused,
                ErrorCode::Corrupt.as_str(),
                "the queued Publish does not decode",
            );
            self.queue.park(&lock, name, &why)?;
            return Ok(Prepared::Parked);
        };
        if expect.is_some_and(|action| action != request.action) {
            return Ok(Prepared::Gone);
        }
        match self.logs.positions(layer)? {
            Some(p) if p.acknowledged >= request.checkpoint => {}
            // A sent request is only ever resolved, never parked by a readiness check.
            None if item.sent => {}
            None => {
                let why = Why::new(
                    ParkReason::Refused,
                    ErrorCode::NotFound.as_str(),
                    "the Layer is gone",
                );
                self.queue.park(&lock, name, &why)?;
                return Ok(Prepared::Parked);
            }
            Some(_) => {
                if let Some(parked) = self.queue.parked_why(ItemName::Layer(layer))? {
                    if item.sent {
                        return self.freeze(&lock, layer, item, request.action);
                    }
                    self.queue
                        .park(&lock, name, &Why::behind_parked_log(&parked))?;
                    return Ok(Prepared::Parked);
                }
                // The log must go first; its item may have been lost in a crash.
                self.queue.ensure_layer_item(&lock, layer)?;
                return Ok(Prepared::Waiting);
            }
        }
        self.freeze(&lock, layer, item, request.action)
    }

    fn freeze(
        &self,
        lock: &FileLock,
        layer: LayerId,
        item: PublishItem,
        action: ActionId,
    ) -> io::Result<Prepared> {
        let (item, was_sent) = self.queue.mark_sent(lock, layer, item)?;
        Ok(Prepared::Send {
            item,
            was_sent,
            action,
        })
    }

    /// Sends one frozen Publish from `prepare_publish`. A request already sent (by a killed
    /// process or another drainer) is first resolved by its action ID, and replayed unchanged
    /// only if the node never got it. Its outcome removes or parks the item only while the
    /// queue still holds this exact request, so a late answer never touches a newer one.
    pub(crate) fn publish(
        &self,
        node: &dyn Node,
        layer: LayerId,
        item: &PublishItem,
        was_sent: bool,
    ) -> Result<PublishSent, SendError> {
        let request = item
            .request
            .request()
            .map_err(|e| NodeError::refused(ErrorCode::Corrupt.as_str(), e))?;
        let outcome = (|| {
            if was_sent && let Some(outcome) = node.resolve(request.action)? {
                return Ok(outcome);
            }
            node.publish(self.device, &item.request)
        })();
        let frozen = &item.request;
        let settle = |why: Option<Why>| -> io::Result<bool> {
            let lock = FileLock::acquire(&self.logs.save_lock(layer))?;
            match why {
                None => self.queue.remove_publish_if(&lock, layer, frozen),
                Some(why) => self.queue.park_publish_if(&lock, layer, frozen, &why),
            }
        };
        let settled = |done: bool, sent: PublishSent| if done { sent } else { PublishSent::Gone };
        match outcome {
            Ok(PublishOutcome::Published { .. }) => {
                Ok(settled(settle(None)?, PublishSent::Published))
            }
            Ok(PublishOutcome::Conflict { paths }) => {
                let mut why = Why::new(
                    ParkReason::Conflict,
                    ErrorCode::Conflict.as_str(),
                    "Publish conflicts",
                );
                why.conflicts = paths;
                Ok(settled(settle(Some(why))?, PublishSent::Conflict))
            }
            Ok(PublishOutcome::InFlight) => Ok(PublishSent::InFlight),
            Err(NodeError::Unauthorized(detail)) => {
                let why = Why::new(ParkReason::Unauthorized, "unauthorized", detail.clone());
                settle(Some(why))?;
                Err(SendError::Node(NodeError::Unauthorized(detail)))
            }
            Err(NodeError::Refused { code, .. })
                if code == LOG_BEHIND
                    && self
                        .logs
                        .positions(layer)?
                        .is_some_and(|p| p.acknowledged < request.checkpoint) =>
            {
                let lock = FileLock::acquire(&self.logs.save_lock(layer))?;
                // A log that can't advance parks the Publish with it; it comes back with it.
                if let Some(log) = self.queue.parked_why(ItemName::Layer(layer))? {
                    let why = Why::behind_parked_log(&log);
                    let parked = self.queue.park_publish_if(&lock, layer, frozen, &why)?;
                    return Ok(settled(parked, PublishSent::Parked));
                }
                // The log simply hasn't arrived: send it, then this request again.
                self.queue.ensure_layer_item(&lock, layer)?;
                Ok(PublishSent::Waiting)
            }
            Err(NodeError::Refused { code, detail }) => {
                let why = Why::new(ParkReason::Refused, &code, detail);
                Ok(settled(settle(Some(why))?, PublishSent::Refused))
            }
            Err(error) => Err(SendError::Node(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fake::{FolderLogs, Record},
        mock::MockNode,
        node::PublishRequest,
    };

    /// A queued Publish frozen at a checkpoint the node has not acknowledged, as an
    /// acknowledgement lost to a power cut leaves it.
    fn frozen_ahead_of_its_log() -> (tempfile::TempDir, Shared, MockNode, LayerId) {
        let dir = tempfile::tempdir().unwrap();
        let logs = Arc::new(FolderLogs::new(dir.path().join("logs")).unwrap());
        let queue = QueueFolder::new(dir.path().join("queue"), dir.path().join("unsendable"));
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let checkpoint = logs
            .save(&queue, layer, &Record::payload(b"checkpoint"))
            .unwrap()
            .position;
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        let request = PublishRequest {
            action: ActionId::generate().unwrap(),
            layer,
            observed_base: 0,
            checkpoint,
            changes: Vec::new(),
        };
        queue.queue_publish(&lock, &request).unwrap();
        let read = queue.read_publish(layer).unwrap().unwrap();
        queue.mark_sent(&lock, layer, read).unwrap();
        drop(lock);
        let device = DeviceId::generate().unwrap();
        let shared = Shared::new(queue, logs, device, 1 << 20);
        let node = MockNode::in_memory();
        node.register_layer(ActionId::generate().unwrap(), device, layer)
            .unwrap();
        (dir, shared, node, layer)
    }

    #[test]
    fn a_frozen_publish_waits_for_its_log_before_it_is_sent_again() {
        let (_dir, shared, _node, layer) = frozen_ahead_of_its_log();
        shared.queue.remove(ItemName::Layer(layer)).unwrap();
        assert!(matches!(
            shared.prepare_publish(layer, None).unwrap(),
            Prepared::Waiting
        ));
        assert!(shared.queue.contains(ItemName::Layer(layer)));
        assert!(shared.queue.parked().unwrap().is_empty());
    }

    #[test]
    fn a_publish_whose_log_is_parked_is_parked_with_it_and_comes_back_with_it() {
        let (_dir, shared, node, layer) = frozen_ahead_of_its_log();
        let diverged = Why::new(ParkReason::LayerDiverged, "layer_diverged", "other records");
        shared.park(ItemName::Layer(layer), &diverged).unwrap();
        let Prepared::Send { item, was_sent, .. } = shared.prepare_publish(layer, None).unwrap()
        else {
            panic!("a sent request is resolved, not held back")
        };
        // The node answers log_behind and the log can't advance: the Publish leaves the
        // sendable queue with its prerequisite's reason, so the OS job can exit.
        shared.publish(&node, layer, &item, was_sent).unwrap();
        assert!(shared.queue.is_empty().unwrap());
        let parked = shared
            .queue
            .parked_why(ItemName::Publish(layer))
            .unwrap()
            .unwrap();
        assert_eq!(parked.reason, ParkReason::LayerDiverged);
        // The log unparked (its refusal settled) brings the Publish back with it.
        let lock = FileLock::acquire(&shared.logs.save_lock(layer)).unwrap();
        shared.queue.unpark(&lock, ItemName::Layer(layer)).unwrap();
        assert!(shared.queue.contains(ItemName::Publish(layer)));
        assert_eq!(shared.queue.read_publish(layer).unwrap(), Some(item));
        assert!(shared.queue.parked().unwrap().is_empty());
    }

    #[test]
    fn log_behind_for_a_log_not_yet_sent_is_not_yet_never_a_parking() {
        let (_dir, shared, node, layer) = frozen_ahead_of_its_log();
        let item = shared.queue.read_publish(layer).unwrap().unwrap();
        assert_eq!(
            shared.publish(&node, layer, &item, true).unwrap(),
            PublishSent::Waiting
        );
        assert!(shared.queue.parked().unwrap().is_empty());
        assert_eq!(shared.queue.read_publish(layer).unwrap(), Some(item));
        // Once the log is there, the same request goes.
        assert!(shared.upload(&node, &[layer], None).unwrap());
        let item = shared.queue.read_publish(layer).unwrap().unwrap();
        assert_eq!(
            shared.publish(&node, layer, &item, true).unwrap(),
            PublishSent::Published
        );
        assert!(shared.queue.is_empty().unwrap());
    }
}
