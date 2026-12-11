//! The drain the sender and `javelin sync` share, run through sync: logs first, then queued
//! Publishes, every rule that makes retries and overlapping drainers safe.

mod common;

use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{Machine, harness_device, wait_for};
use javelin_model::{ActionId, ContentId, DeviceId, ErrorCode, LayerId, Mode, Position, RepoPath};
use javelin_os::FileLock;
use javelin_sender::{
    Batch, BatchResult, Change, Chunk, Entry, Error, Frame, FrozenRequest, Interactive, ItemName,
    LayerFrames, LayerLogs, Node, NodeError, Nodes, ParkReason, PublishOutcome, PublishRequest,
    Registered, Route, Settings,
    fake::Record,
    mock::{CallKind, Faults, Hold, HoldPoint, MockNode},
    sync_interactive, sync_os_job,
};

fn interactive(machine: &Machine, node: &Arc<MockNode>) -> Interactive {
    sync_interactive(&machine.parts(node.clone()), &Settings::default()).unwrap()
}

fn bytes_of(frames: Vec<Frame>) -> Vec<Vec<u8>> {
    frames.into_iter().map(|f| f.bytes).collect()
}

/// The node holds exactly the local log: every record once, in order.
fn assert_delivered(machine: &Machine, node: &MockNode, layer: LayerId) {
    let local = machine.logs.all_frames(layer).unwrap();
    assert_eq!(
        bytes_of(node.frames(layer).unwrap()),
        bytes_of(local.clone())
    );
    let positions = machine.logs.positions(layer).unwrap().unwrap();
    assert_eq!(positions.acknowledged, positions.tail);
}

fn save(machine: &Machine, layer: LayerId, text: &str) -> Frame {
    machine
        .logs
        .save(&machine.queue, layer, &Record::save(text.as_bytes()))
        .unwrap()
}

#[test]
fn an_item_goes_only_after_the_node_acknowledged_the_log_through_its_tail() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    for text in ["a", "b", "c"] {
        save(&machine, layer, text);
    }
    assert!(machine.queue.contains(ItemName::Layer(layer)));
    node.set_faults(Faults {
        unreachable: true,
        ..Faults::default()
    })
    .unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Offline { remaining: 1 }
    );
    assert!(machine.queue.contains(ItemName::Layer(layer)));
    node.set_faults(Faults::default()).unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert_delivered(&machine, &node, layer);
    assert!(machine.queue.is_empty().unwrap());
}

#[test]
fn an_item_without_unsent_records_is_removed_and_a_new_layer_is_registered() {
    // A save killed between creating its item and appending, and a Layer created with
    // nothing saved yet: both leave an item and an empty log.
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    machine.queue.ensure_layer_item(&lock, layer).unwrap();
    drop(lock);
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert!(machine.queue.is_empty().unwrap());
    assert!(node.batches().unwrap().is_empty());
    let device = harness_device(&machine.root);
    assert_eq!(
        node.register_layer(ActionId::generate().unwrap(), device, layer)
            .unwrap(),
        Registered::Already
    );
}

#[test]
fn a_lost_acknowledgement_is_healed_by_the_retry() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    for text in ["a", "b"] {
        save(&machine, layer, text);
    }
    node.set_faults(Faults {
        lose_acks: 1,
        ..Faults::default()
    })
    .unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Offline { remaining: 1 }
    );
    assert_eq!(
        machine.logs.positions(layer).unwrap().unwrap().acknowledged,
        Position::ZERO
    );
    save(&machine, layer, "c");
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert_delivered(&machine, &node, layer);
    // The retry was a new batch whose first two frames the node already held.
    let batches = node.batches().unwrap();
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[1].layers[0], (layer, Position::ZERO, 3));
}

#[test]
fn a_second_devices_append_gets_layer_diverged_and_parks_the_layer() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let other = DeviceId::generate().unwrap();
    node.upload_batch(&Batch {
        id: ActionId::generate().unwrap(),
        device: other,
        layers: vec![LayerFrames {
            layer,
            expected: Position::ZERO,
            frames: vec![Frame::new(Position(1), b"theirs".to_vec())],
        }],
    })
    .unwrap();
    save(&machine, layer, "ours");
    let parts = machine.parts(node.clone());
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(3)).unwrap(),
        0
    );
    let parked = machine.queue.parked().unwrap();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].0, ItemName::Layer(layer));
    assert_eq!(parked[0].1.reason, ParkReason::LayerDiverged);
    assert_eq!(parked[0].1.code, ErrorCode::LayerDiverged.as_str());
    // Further saves stay out of the queue folder, so the OS job doesn't wake for them.
    save(&machine, layer, "more");
    assert!(machine.queue.is_empty().unwrap());
}

#[test]
fn a_matching_prefix_on_the_node_is_completed_not_refused() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let frames: Vec<Frame> = ["a", "b", "c", "d", "e"]
        .iter()
        .map(|t| save(&machine, layer, t))
        .collect();
    // The node holds the first three from this device; the acknowledgement never arrived.
    node.upload_batch(&Batch {
        id: ActionId::generate().unwrap(),
        device: harness_device(&machine.root),
        layers: vec![LayerFrames {
            layer,
            expected: Position::ZERO,
            frames: frames[..3].to_vec(),
        }],
    })
    .unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert_delivered(&machine, &node, layer);
}

#[test]
fn a_window_over_eight_megabytes_is_split_into_batches_sent_in_order() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let (big, small) = (machine.layer(), machine.layer());
    let mib = vec![7u8; 1 << 20];
    for _ in 0..18 {
        machine
            .logs
            .save(&machine.queue, big, &Record::payload(&mib))
            .unwrap();
    }
    save(&machine, small, "s");
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 2,
            publishes: 0
        }
    );
    assert_delivered(&machine, &node, big);
    assert_delivered(&machine, &node, small);
    let batches = node.batches().unwrap();
    assert!(
        batches.iter().all(|b| b.size <= 8 * 1024 * 1024),
        "{batches:?}"
    );
    assert_eq!(batches.len(), 3);
    // Each Layer's frames go in order: every batch for it starts where the last ended.
    let mut next = Position::ZERO;
    for batch in &batches {
        for (layer, expected, count) in &batch.layers {
            if *layer == big {
                assert_eq!(*expected, next);
                next = Position(expected.get() + *count as u64);
            }
        }
    }
    assert_eq!(next, Position(18));
}

#[test]
fn chunks_the_node_lacks_go_before_the_batch_that_names_them() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let chunk = vec![3u8; 64 * 1024];
    let id = machine.logs.add_chunk(&chunk).unwrap();
    let record = Record {
        payload: b"large file".to_vec(),
        chunks: vec![id],
        ..Record::default()
    };
    machine.logs.save(&machine.queue, layer, &record).unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert_eq!(
        node.missing_chunks(DeviceId::generate().unwrap(), &[id])
            .unwrap(),
        []
    );
    assert_delivered(&machine, &node, layer);
}

#[test]
fn an_expired_sign_in_parks_items_until_signing_in_again() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    save(&machine, layer, "a");
    node.set_faults(Faults {
        unauthorized: true,
        ..Faults::default()
    })
    .unwrap();
    let parts = machine.parts(node.clone());
    // Unsendable items never sit in the queue folder, so the OS job's sync exits 0.
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(3)).unwrap(),
        0
    );
    assert!(machine.queue.is_empty().unwrap());
    assert_eq!(
        machine.queue.parked().unwrap()[0].1.reason,
        ParkReason::Unauthorized
    );
    save(&machine, layer, "b");
    assert!(machine.queue.is_empty().unwrap());

    node.set_faults(Faults::default()).unwrap();
    assert_eq!(machine.queue.restore_unsendable(&*machine.logs).unwrap(), 1);
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(3)).unwrap(),
        0
    );
    assert_delivered(&machine, &node, layer);
    assert!(machine.queue.parked().unwrap().is_empty());
}

fn publish_request(layer: LayerId, checkpoint: Position, changes: Vec<Change>) -> PublishRequest {
    PublishRequest {
        action: ActionId::generate().unwrap(),
        layer,
        observed_base: 0,
        checkpoint,
        changes,
    }
}

fn change(path: &str, text: &str) -> Change {
    Change {
        path: RepoPath::parse(path).unwrap(),
        new: Some(Entry {
            content: ContentId::of(text.as_bytes()),
            mode: Mode::File,
        }),
    }
}

/// Saves a file, checkpoints and queues a Publish of it, as an offline Publish does.
fn queue_publish(machine: &Machine, layer: LayerId, path: &str, text: &str) -> PublishRequest {
    save(machine, layer, text);
    let checkpoint = save(machine, layer, "checkpoint").position;
    let request = publish_request(layer, checkpoint, vec![change(path, text)]);
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    machine.queue.queue_publish(&lock, &request).unwrap();
    request
}

#[test]
fn a_queued_publish_goes_after_its_log_exactly_as_frozen() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    // Queued while the log is unsent: the node refuses a Publish whose content it lacks, so
    // this succeeds only because the drain sends the log first.
    let request = queue_publish(&machine, layer, "src/a.rs", "fn a() {}");
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 1
        }
    );
    assert_eq!(
        node.resolve(request.action).unwrap(),
        Some(PublishOutcome::Published { version: 1 })
    );

    // The next one's answer is lost after the node applied it; the retry resolves it by its
    // action ID, and nothing is published twice.
    let next = queue_publish(&machine, layer, "src/b.rs", "fn b() {}");
    let frozen = machine.queue.read_publish(layer).unwrap().unwrap().request;
    assert_eq!(frozen, next.freeze());
    node.set_faults(Faults {
        lose_publish_acks: 1,
        ..Faults::default()
    })
    .unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Offline { remaining: 1 }
    );
    let item = machine.queue.read_publish(layer).unwrap().unwrap();
    assert!(item.sent);
    assert_eq!(item.request, frozen);
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 1,
            publishes: 1
        }
    );
    assert!(machine.queue.is_empty().unwrap());
    assert_eq!(node.versions().unwrap().len(), 2);
    let received = node.received_publishes().unwrap();
    assert!(
        received[1..].iter().all(|bytes| *bytes == frozen.bytes),
        "every send of the frozen request is byte-identical"
    );
}

#[test]
fn a_conflict_comes_back_as_data_and_holds_the_layers_next_publish() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let (first, second) = (machine.layer(), machine.layer());
    queue_publish(&machine, first, "src/a.rs", "one");
    queue_publish(&machine, second, "src/a.rs", "two");
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Done {
            layers: 2,
            publishes: 2
        }
    );
    let parked = machine.queue.parked().unwrap();
    assert_eq!(parked.len(), 1);
    // Whichever drained second conflicts with the first.
    let loser = parked[0].0.layer();
    assert!(loser == first || loser == second);
    assert_eq!(parked[0].0, ItemName::Publish(loser));
    assert_eq!(parked[0].1.reason, ParkReason::Conflict);
    assert_eq!(
        parked[0].1.conflicts,
        [RepoPath::parse("src/a.rs").unwrap()]
    );
    let lock = FileLock::acquire(&machine.logs.save_lock(loser)).unwrap();
    let next = publish_request(loser, Position(2), vec![change("src/b.rs", "b")]);
    assert!(matches!(
        machine.queue.queue_publish(&lock, &next),
        Err(Error::Conflicted { .. })
    ));
}

#[test]
fn the_os_job_sync_exits_zero_only_on_an_empty_queue_and_backs_off_at_most_sixty_seconds() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    save(&machine, layer, "a");
    node.set_faults(Faults {
        unreachable: true,
        ..Faults::default()
    })
    .unwrap();
    let parts = machine.parts(node.clone());
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(12)).unwrap(),
        1
    );
    let slept = machine.clock.slept();
    assert_eq!(slept.len(), 11);
    assert!(
        slept.iter().all(|wait| *wait <= Duration::from_secs(60)),
        "{slept:?}"
    );
    assert!(
        slept.last().unwrap() >= &Duration::from_secs(30),
        "{slept:?}"
    );
    node.set_faults(Faults::default()).unwrap();
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(12)).unwrap(),
        0
    );
    assert!(machine.queue.is_empty().unwrap());
    assert_delivered(&machine, &node, layer);
}

/// Records each call's place in an ordered log, beside the test's own events.
struct Recording {
    inner: MockNode,
    log: Arc<Mutex<Vec<String>>>,
}

impl Recording {
    fn note(&self, call: &str) {
        self.log.lock().unwrap().push(call.into());
    }
}

impl Node for Recording {
    fn register_layer(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
    ) -> Result<Registered, NodeError> {
        self.note("register");
        self.inner.register_layer(call, device, layer)
    }
    fn upload_batch(&self, batch: &Batch) -> Result<BatchResult, NodeError> {
        self.note("batch");
        self.inner.upload_batch(batch)
    }
    fn missing_chunks(
        &self,
        device: DeviceId,
        ids: &[ContentId],
    ) -> Result<Vec<ContentId>, NodeError> {
        self.note("missing_chunks");
        self.inner.missing_chunks(device, ids)
    }
    fn upload_chunks(
        &self,
        call: ActionId,
        device: DeviceId,
        chunks: &[Chunk],
    ) -> Result<(), NodeError> {
        self.note("chunks");
        self.inner.upload_chunks(call, device, chunks)
    }
    fn publish(
        &self,
        device: DeviceId,
        request: &FrozenRequest,
    ) -> Result<PublishOutcome, NodeError> {
        self.note("publish");
        self.inner.publish(device, request)
    }
    fn resolve(&self, action: ActionId) -> Result<Option<PublishOutcome>, NodeError> {
        self.note("resolve");
        self.inner.resolve(action)
    }
}

#[test]
fn the_os_job_sync_sends_nothing_while_a_sender_holds_the_lock() {
    let machine = Machine::new();
    let layer = machine.layer();
    save(&machine, layer, "a");
    let log = Arc::new(Mutex::new(Vec::new()));
    let node = Arc::new(Recording {
        inner: MockNode::in_memory(),
        log: log.clone(),
    });
    let parts = machine.parts(node);
    let sender = FileLock::acquire(&parts.paths.lock).unwrap();
    let sync =
        std::thread::spawn(move || sync_os_job(&parts, &Settings::default(), Some(3)).unwrap());
    log.lock().unwrap().push("sender exits".into());
    drop(sender);
    assert_eq!(sync.join().unwrap(), 0);
    let log = log.lock().unwrap();
    assert_eq!(log[0], "sender exits", "{log:?}");
    assert!(log.len() > 1);
}

#[test]
fn interactive_sync_offline_returns_offline_with_the_count_after_one_try() {
    let machine = Machine::new();
    let log = Arc::new(Mutex::new(Vec::new()));
    let inner = MockNode::in_memory();
    inner
        .set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
    let node = Arc::new(Recording {
        inner,
        log: log.clone(),
    });
    let (one, two) = (machine.layer(), machine.layer());
    save(&machine, one, "a");
    queue_publish(&machine, two, "b", "b");
    let outcome = sync_interactive(&machine.parts(node), &Settings::default()).unwrap();
    assert_eq!(outcome, Interactive::Offline { remaining: 3 });
    assert_eq!(outcome.code(), Some(ErrorCode::Offline));
    assert_eq!(log.lock().unwrap().len(), 1, "{:?}", log.lock().unwrap());
    assert!(machine.clock.slept().is_empty());
}

#[test]
fn recreated_items_come_back_for_logs_ahead_of_the_node() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    save(&machine, layer, "a");
    fs::remove_dir_all(machine.queue.queue_dir()).unwrap();
    // The OS job's login run repairs before it drains.
    assert_eq!(
        sync_os_job(&machine.parts(node.clone()), &Settings::default(), Some(3)).unwrap(),
        0
    );
    assert_delivered(&machine, &node, layer);
}

#[test]
fn a_late_acknowledgement_never_removes_a_newer_publish() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    queue_publish(&machine, layer, "src/a.rs", "a");
    let gate_path = machine.root.join("gate");
    let reached = machine.root.join("reached");
    let gate = FileLock::acquire(&gate_path).unwrap();
    node.set_faults(Faults {
        hold: Some(Hold {
            call: CallKind::Publish,
            at: HoldPoint::AfterApply,
            gate: gate_path,
            reached: reached.clone(),
        }),
        ..Faults::default()
    })
    .unwrap();
    // The first drainer's Publish is applied on the node; its answer is held.
    let parts = machine.parts(node.clone());
    let late = std::thread::spawn(move || sync_interactive(&parts, &Settings::default()).unwrap());
    wait_for("the first drainer's Publish to be applied", || {
        reached.exists()
    });
    // A second drainer resolves it by its action ID and removes it; the agent queues the next.
    assert!(matches!(
        interactive(&machine, &node),
        Interactive::Done { publishes: 1, .. }
    ));
    let newer = queue_publish(&machine, layer, "src/b.rs", "b");
    drop(gate);
    late.join().unwrap();
    let item = machine.queue.read_publish(layer).unwrap().unwrap();
    assert_eq!(item.request.request().unwrap().action, newer.action);
    assert!(machine.queue.parked().unwrap().is_empty());
}

/// The fake log, with a hook that runs once when a drainer asks for the save lock while the
/// Layer's log is fully sent and its Publish unsent: the moment between checking readiness
/// and freezing.
struct ReplaceOnFreeze {
    logs: Arc<javelin_sender::fake::FolderLogs>,
    queue: javelin_sender::QueueFolder,
    layer: LayerId,
    armed: Mutex<bool>,
}

impl LayerLogs for ReplaceOnFreeze {
    fn unsent_layers(&self) -> std::io::Result<Vec<LayerId>> {
        self.logs.unsent_layers()
    }
    fn positions(&self, layer: LayerId) -> std::io::Result<Option<javelin_sender::LogPositions>> {
        self.logs.positions(layer)
    }
    fn read_frames(
        &self,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> std::io::Result<Vec<Frame>> {
        self.logs.read_frames(layer, after, max_bytes)
    }
    fn chunk(&self, id: ContentId) -> std::io::Result<Vec<u8>> {
        self.logs.chunk(id)
    }
    fn record_acknowledged(&self, layer: LayerId, through: Position) -> std::io::Result<()> {
        self.logs.record_acknowledged(layer, through)
    }
    fn save_lock(&self, layer: LayerId) -> std::path::PathBuf {
        let fire = layer == self.layer
            && !self.queue.contains(ItemName::Layer(layer))
            && self
                .queue
                .read_publish(layer)
                .unwrap()
                .is_some_and(|item| !item.sent)
            && std::mem::take(&mut *self.armed.lock().unwrap());
        if fire {
            // The agent publishes again: a newer snapshot at a checkpoint not yet sent.
            self.logs
                .save(&self.queue, layer, &Record::save(b"b"))
                .unwrap();
            let checkpoint = self
                .logs
                .save(&self.queue, layer, &Record::payload(b"checkpoint"))
                .unwrap()
                .position;
            let lock = FileLock::acquire(&self.logs.save_lock(layer)).unwrap();
            let request = publish_request(layer, checkpoint, vec![change("src/b.rs", "b")]);
            self.queue.queue_publish(&lock, &request).unwrap();
        }
        self.logs.save_lock(layer)
    }
}

#[test]
fn a_snapshot_replaced_after_a_readiness_check_waits_for_its_own_log() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    queue_publish(&machine, layer, "src/a.rs", "a");
    let mut parts = machine.parts(node.clone());
    parts.logs = Arc::new(ReplaceOnFreeze {
        logs: machine.logs.clone(),
        queue: machine.queue.clone(),
        layer,
        armed: Mutex::new(true),
    });
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(5)).unwrap(),
        0
    );
    assert!(machine.queue.parked().unwrap().is_empty());
    let versions = node.versions().unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].paths, [RepoPath::parse("src/b.rs").unwrap()]);
    assert_delivered(&machine, &node, layer);
}

/// Routes every Layer to one node, running a hook on the first lookup: after an interactive
/// sync recorded what it waits for, before it sends anything.
struct HookedRoute {
    route: Route,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Nodes for HookedRoute {
    fn route(&self, _layer: LayerId) -> std::io::Result<Option<Route>> {
        if let Some(hook) = self.hook.lock().unwrap().take() {
            hook();
        }
        Ok(Some(self.route.clone()))
    }
}

fn hooked(
    machine: &Machine,
    node: &Arc<MockNode>,
    hook: impl FnOnce() + Send + 'static,
) -> javelin_sender::Parts {
    let mut parts = machine.parts(node.clone());
    parts.nodes = Arc::new(HookedRoute {
        route: Route {
            repo: "repo".into(),
            node: node.clone(),
        },
        hook: Mutex::new(Some(Box::new(hook))),
    });
    parts
}

#[test]
fn interactive_sync_sends_only_the_saves_it_recorded() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    save(&machine, layer, "a");
    save(&machine, layer, "b");
    let (logs, queue) = (machine.logs.clone(), machine.queue.clone());
    let parts = hooked(&machine, &node, move || {
        logs.save(&queue, layer, &Record::save(b"after start"))
            .unwrap();
    });
    assert_eq!(
        sync_interactive(&parts, &Settings::default()).unwrap(),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert_eq!(node.frames(layer).unwrap().len(), 2);
    assert!(machine.queue.contains(ItemName::Layer(layer)));
}

#[test]
fn interactive_sync_never_sends_a_publish_queued_after_it_started() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let first = queue_publish(&machine, layer, "src/a.rs", "a");
    let (logs, queue) = (machine.logs.clone(), machine.queue.clone());
    let later = publish_request(layer, first.checkpoint, vec![change("src/b.rs", "a")]);
    let queued = later.clone();
    let parts = hooked(&machine, &node, move || {
        // Another drainer settled the recorded Publish; the agent queued a new one.
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        queue.remove(ItemName::Publish(layer)).unwrap();
        queue.queue_publish(&lock, &queued).unwrap();
    });
    assert!(matches!(
        sync_interactive(&parts, &Settings::default()).unwrap(),
        Interactive::Done { .. }
    ));
    assert!(node.versions().unwrap().is_empty());
    let item = machine.queue.read_publish(layer).unwrap().unwrap();
    assert_eq!(item.request.request().unwrap().action, later.action);
    assert!(!item.sent);
}

/// Refuses, as the node would a damaged frame, every batch that carries one Layer.
struct RefuseLayer {
    inner: MockNode,
    bad: LayerId,
}

impl Node for RefuseLayer {
    fn register_layer(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
    ) -> Result<Registered, NodeError> {
        self.inner.register_layer(call, device, layer)
    }
    fn upload_batch(&self, batch: &Batch) -> Result<BatchResult, NodeError> {
        if batch.layers.iter().any(|part| part.layer == self.bad) {
            return Err(NodeError::refused(
                javelin_sender::mock::FRAME_CHECKSUM_MISMATCH,
                "a frame does not match its hash",
            ));
        }
        self.inner.upload_batch(batch)
    }
    fn missing_chunks(
        &self,
        device: DeviceId,
        ids: &[ContentId],
    ) -> Result<Vec<ContentId>, NodeError> {
        self.inner.missing_chunks(device, ids)
    }
    fn upload_chunks(
        &self,
        call: ActionId,
        device: DeviceId,
        chunks: &[Chunk],
    ) -> Result<(), NodeError> {
        self.inner.upload_chunks(call, device, chunks)
    }
    fn publish(
        &self,
        device: DeviceId,
        request: &FrozenRequest,
    ) -> Result<PublishOutcome, NodeError> {
        self.inner.publish(device, request)
    }
    fn resolve(&self, action: ActionId) -> Result<Option<PublishOutcome>, NodeError> {
        self.inner.resolve(action)
    }
}

#[test]
fn a_refused_layer_is_parked_alone_and_the_healthy_layers_drain() {
    let machine = Machine::new();
    let (bad, good) = (machine.layer(), machine.layer());
    save(&machine, bad, "damaged");
    save(&machine, good, "fine");
    let node = Arc::new(RefuseLayer {
        inner: MockNode::in_memory(),
        bad,
    });
    let parts = machine.parts(node.clone());
    assert_eq!(
        sync_os_job(&parts, &Settings::default(), Some(5)).unwrap(),
        0
    );
    assert_eq!(
        bytes_of(node.inner.frames(good).unwrap()),
        bytes_of(machine.logs.all_frames(good).unwrap())
    );
    let parked = machine.queue.parked().unwrap();
    assert_eq!(parked.len(), 1);
    assert_eq!(parked[0].0, ItemName::Layer(bad));
    assert_eq!(parked[0].1.reason, ParkReason::Refused);
    assert_eq!(
        parked[0].1.code,
        javelin_sender::mock::FRAME_CHECKSUM_MISMATCH
    );
}

#[test]
fn an_unregistered_empty_layer_is_remaining_work_when_offline() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    machine.queue.ensure_layer_item(&lock, layer).unwrap();
    drop(lock);
    node.set_faults(Faults {
        unreachable: true,
        ..Faults::default()
    })
    .unwrap();
    assert_eq!(
        interactive(&machine, &node),
        Interactive::Offline { remaining: 1 }
    );
    assert!(machine.queue.contains(ItemName::Layer(layer)));
}

/// No node is known for any Layer; a hook runs on the first lookup.
struct NoRouteAfter {
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Nodes for NoRouteAfter {
    fn route(&self, _layer: LayerId) -> std::io::Result<Option<Route>> {
        if let Some(hook) = self.hook.lock().unwrap().take() {
            hook();
        }
        Ok(None)
    }
}

#[test]
fn interactive_sync_never_parks_a_publish_queued_after_it_started() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let first = queue_publish(&machine, layer, "src/a.rs", "a");
    machine
        .logs
        .record_acknowledged(layer, first.checkpoint)
        .unwrap();
    machine.queue.remove(ItemName::Layer(layer)).unwrap();
    let later = publish_request(layer, first.checkpoint, vec![change("src/b.rs", "a")]);
    let (logs, queue, queued) = (machine.logs.clone(), machine.queue.clone(), later.clone());
    let mut parts = machine.parts(node);
    parts.nodes = Arc::new(NoRouteAfter {
        hook: Mutex::new(Some(Box::new(move || {
            // Another drainer settled the recorded Publish; the agent queued a new one.
            let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
            queue.remove(ItemName::Publish(layer)).unwrap();
            queue.queue_publish(&lock, &queued).unwrap();
        }))),
    });
    assert!(matches!(
        sync_interactive(&parts, &Settings::default()).unwrap(),
        Interactive::Done { .. }
    ));
    assert!(machine.queue.parked().unwrap().is_empty());
    let item = machine.queue.read_publish(layer).unwrap().unwrap();
    assert_eq!(item.request.request().unwrap().action, later.action);
}

#[test]
fn interactive_sync_never_parks_an_item_it_did_not_record() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let layer = machine.layer();
    let first = queue_publish(&machine, layer, "src/a.rs", "a");
    machine
        .logs
        .record_acknowledged(layer, first.checkpoint)
        .unwrap();
    machine.queue.remove(ItemName::Layer(layer)).unwrap();
    let path = machine
        .queue
        .queue_dir()
        .join(ItemName::Publish(layer).file_name());
    let replaced = path.clone();
    let parts = hooked(&machine, &node, move || {
        // Replaced, after the sync recorded it, by an item that checks out but doesn't decode
        // (a newer writer's format, say).
        let mut body = b"JVPUBQ1\n".to_vec();
        body.push(0);
        body.extend_from_slice(&8u64.to_le_bytes());
        body.extend_from_slice(b"not json");
        let sum = ContentId::of(&body);
        body.extend_from_slice(sum.as_bytes());
        fs::write(&replaced, body).unwrap();
    });
    assert!(matches!(
        sync_interactive(&parts, &Settings::default()).unwrap(),
        Interactive::Done { .. }
    ));
    assert!(machine.queue.parked().unwrap().is_empty());
    assert!(path.exists());
}
