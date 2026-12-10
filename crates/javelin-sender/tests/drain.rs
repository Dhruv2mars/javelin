//! The drain the sender and `javelin sync` share, run through sync: logs first, then queued
//! Publishes, every rule that makes retries and overlapping drainers safe.

mod common;

use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};

use common::{Machine, harness_device};
use javelin_model::{ActionId, ContentId, DeviceId, ErrorCode, LayerId, Mode, Position, RepoPath};
use javelin_os::FileLock;
use javelin_sender::{
    Batch, BatchResult, Change, CheckpointMark, Chunk, Entry, Error, Frame, FrozenRequest,
    Interactive, ItemName, LayerFrames, LayerLogs, Node, NodeError, ParkReason, PublishOutcome,
    PublishRequest, Registered, Seal, SealOutcome, Settings, SuffixOutcome, SuffixUpload, Tail,
    fake::Record,
    mock::{Faults, MockNode},
    resend_offline_suffix, sync_interactive, sync_os_job,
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
    assert_eq!(machine.queue.restore_unsendable().unwrap(), 1);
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
    fn layer_tail(&self, layer: LayerId) -> Result<Tail, NodeError> {
        self.note("tail");
        self.inner.layer_tail(layer)
    }
    fn checkpoints(&self, layer: LayerId) -> Result<Vec<CheckpointMark>, NodeError> {
        self.note("checkpoints");
        self.inner.checkpoints(layer)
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
    fn upload_suffix(&self, upload: &SuffixUpload) -> Result<(), NodeError> {
        self.note("suffix");
        self.inner.upload_suffix(upload)
    }
    fn seal_suffix(&self, seal: &Seal) -> Result<SealOutcome, NodeError> {
        self.note("seal");
        self.inner.seal_suffix(seal)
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
fn the_offline_suffix_resend_makes_the_local_log_the_tail() {
    let machine = Machine::new();
    let node = MockNode::in_memory();
    let device = harness_device(&machine.root);
    let layer = machine.layer();
    let state = ContentId::of(b"state at 2");
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    let mut local = vec![
        machine
            .logs
            .append(&lock, layer, &Record::save(b"a"))
            .unwrap(),
    ];
    local.push(
        machine
            .logs
            .append(&lock, layer, &Record::checkpoint(state))
            .unwrap(),
    );
    // The node also holds two records the crash lost locally.
    let mut held = local.clone();
    held.push(Frame::new(Position(3), b"lost locally 3".to_vec()));
    held.push(Frame::new(Position(4), b"lost locally 4".to_vec()));
    node.upload_batch(&Batch {
        id: ActionId::generate().unwrap(),
        device,
        layers: vec![LayerFrames {
            layer,
            expected: Position::ZERO,
            frames: held,
        }],
    })
    .unwrap();
    for text in ["after restart 3", "after restart 4", "after restart 5"] {
        machine
            .logs
            .append(&lock, layer, &Record::save(text.as_bytes()))
            .unwrap();
    }
    drop(lock);
    let outcome = resend_offline_suffix(&node, &*machine.logs, device, layer, 1 << 20).unwrap();
    assert_eq!(
        outcome,
        SuffixOutcome::Sealed {
            checkpoint: Position(2),
            tail: Position(5),
            stashed: 2
        }
    );
    assert_eq!(
        bytes_of(node.frames(layer).unwrap()),
        bytes_of(machine.logs.all_frames(layer).unwrap())
    );
    assert_eq!(node.stash().unwrap()[0].frames.len(), 2);
    assert_eq!(
        machine.logs.positions(layer).unwrap().unwrap().acknowledged,
        Position(5)
    );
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
