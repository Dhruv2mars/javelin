//! The sender's loop as a state machine over an injected clock: coalescing, the checkpoint
//! bypass, one upload per Layer, backoff and the lifetime rules, with no real waiting.

mod common;

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{Machine, wait_for};
use javelin_model::{ActionId, ContentId, DeviceId, LayerId, Mode, Position, RepoPath};
use javelin_os::FileLock;
use javelin_sender::{
    Batch, BatchResult, Change, Chunk, Entry, FrozenRequest, Job, JobContext, LayerLogs, Node,
    NodeError, PublishOutcome, PublishRequest, Registered, Sender, Settings, Step,
    fake::Record,
    mock::{CallKind, Faults, Hold, HoldPoint, MockNode},
};

fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

fn sender(
    machine: &Machine,
    node: &Arc<MockNode>,
    settings: Settings,
    jobs: Vec<Box<dyn Job>>,
) -> Sender {
    Sender::new(machine.parts(node.clone()), settings, jobs)
}

/// One step at clock time `at`, then wait for what it started.
fn step_at(machine: &Machine, sender: &mut Sender, at: f64) -> Step {
    machine.clock.set(secs(at));
    let step = sender.step().unwrap();
    sender.settle();
    step
}

fn save(machine: &Machine, layer: LayerId, text: &str) -> Position {
    machine
        .logs
        .save(&machine.queue, layer, &Record::save(text.as_bytes()))
        .unwrap()
        .position
}

fn send_now(machine: &Machine, layer: LayerId, through: Position) {
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    machine
        .queue
        .request_send_now(&lock, layer, through)
        .unwrap();
}

fn frame_counts(node: &MockNode) -> Vec<usize> {
    node.batches()
        .unwrap()
        .iter()
        .map(|b| b.layers.iter().map(|l| l.2).sum())
        .collect()
}

#[test]
fn saves_coalesce_into_one_batch_per_layer_per_two_second_window() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let mut sender = sender(&machine, &node, Settings::default(), Vec::new());
    let (one, two) = (machine.layer(), machine.layer());
    for (at, layer, text) in [
        (0.1, one, "a"),
        (0.5, two, "b"),
        (1.2, one, "c"),
        (1.9, one, "d"),
    ] {
        save(&machine, layer, text);
        step_at(&machine, &mut sender, at);
        assert!(
            node.batches().unwrap().is_empty(),
            "nothing goes inside the window"
        );
    }
    step_at(&machine, &mut sender, 2.0);
    assert_eq!(frame_counts(&node), [4]);
    let batch = &node.batches().unwrap()[0];
    assert_eq!(batch.layers.len(), 2);
    save(&machine, one, "e");
    step_at(&machine, &mut sender, 3.9);
    assert_eq!(frame_counts(&node), [4]);
    step_at(&machine, &mut sender, 4.0);
    assert_eq!(frame_counts(&node), [4, 1]);
    assert!(machine.queue.is_empty().unwrap());
}

#[test]
fn a_checkpoint_sends_its_log_at_once_outside_the_window() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let mut sender = sender(&machine, &node, Settings::default(), Vec::new());
    let layer = machine.layer();
    save(&machine, layer, "a");
    let checkpoint = save(&machine, layer, "checkpoint");
    send_now(&machine, layer, checkpoint);
    step_at(&machine, &mut sender, 0.5);
    assert_eq!(frame_counts(&node), [2]);
    // A request already satisfied changes nothing; later saves wait for the window.
    save(&machine, layer, "b");
    step_at(&machine, &mut sender, 0.7);
    assert_eq!(frame_counts(&node), [2]);
    step_at(&machine, &mut sender, 2.0);
    assert_eq!(frame_counts(&node), [2, 1]);
}

#[test]
fn a_layer_has_at_most_one_upload_in_flight() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let gate_path = machine.root.join("gate");
    let reached = machine.root.join("reached");
    let gate = FileLock::acquire(&gate_path).unwrap();
    node.set_faults(Faults {
        hold: Some(Hold {
            call: CallKind::Batch,
            at: HoldPoint::BeforeApply,
            gate: gate_path,
            reached: reached.clone(),
        }),
        ..Faults::default()
    })
    .unwrap();
    let mut sender = sender(&machine, &node, Settings::default(), Vec::new());
    let (held, other) = (machine.layer(), machine.layer());
    let first = save(&machine, held, "a");
    send_now(&machine, held, first);
    machine.clock.set(secs(0.1));
    sender.step().unwrap();
    wait_for("the first upload to reach the node", || reached.exists());
    assert_eq!(sender.uploading(), [held]);

    // A checkpoint asks again while the upload is held: no second upload opens.
    let second = save(&machine, held, "b");
    send_now(&machine, held, second);
    machine.clock.set(secs(0.2));
    sender.step().unwrap();
    assert_eq!(sender.uploading(), [held]);

    // Another Layer is not held up behind it.
    let theirs = save(&machine, other, "c");
    send_now(&machine, other, theirs);
    machine.clock.set(secs(0.3));
    sender.step().unwrap();
    wait_for("the other Layer's batch", || {
        node.batches()
            .unwrap()
            .iter()
            .any(|b| b.layers.iter().any(|l| l.0 == other))
    });
    drop(gate);
    sender.settle();
    step_at(&machine, &mut sender, 0.4);
    assert_eq!(node.max_concurrent_uploads_per_layer(), 1);
    assert_eq!(node.frames(held).unwrap().len(), 2);
    assert_eq!(node.frames(other).unwrap().len(), 1);
    assert!(machine.queue.is_empty().unwrap());
}

struct Flag(Arc<AtomicBool>);

impl Job for Flag {
    fn name(&self) -> &str {
        "flag"
    }

    fn has_work(&mut self, _context: &JobContext<'_>) -> io::Result<bool> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

#[test]
fn it_exits_after_thirty_seconds_with_nothing_to_do_and_not_before() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let mut sender = sender(&machine, &node, Settings::default(), Vec::new());
    assert!(matches!(
        step_at(&machine, &mut sender, 0.0),
        Step::Sleep(_)
    ));
    assert!(matches!(
        step_at(&machine, &mut sender, 29.9),
        Step::Sleep(_)
    ));
    assert_eq!(step_at(&machine, &mut sender, 30.0), Step::Exit);

    // Work resets the clock: a save at 10 s is sent, then 30 s of nothing.
    let mut sender = sender_at(&machine, &node, 0.0);
    let layer = machine.layer();
    save(&machine, layer, "a");
    step_at(&machine, &mut sender, 10.0);
    assert!(machine.queue.is_empty().unwrap());
    assert!(matches!(
        step_at(&machine, &mut sender, 39.9),
        Step::Sleep(_)
    ));
    assert_eq!(step_at(&machine, &mut sender, 40.0), Step::Exit);
}

fn sender_at(machine: &Machine, node: &Arc<MockNode>, at: f64) -> Sender {
    machine.clock.set(secs(at));
    sender(machine, node, Settings::default(), Vec::new())
}

#[test]
fn a_job_with_work_keeps_it_alive() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    let busy = Arc::new(AtomicBool::new(true));
    let mut sender = sender(
        &machine,
        &node,
        Settings::default(),
        vec![Box::new(Flag(busy.clone()))],
    );
    assert!(matches!(
        step_at(&machine, &mut sender, 100.0),
        Step::Sleep(_)
    ));
    busy.store(false, Ordering::SeqCst);
    assert!(matches!(
        step_at(&machine, &mut sender, 101.0),
        Step::Sleep(_)
    ));
    assert!(matches!(
        step_at(&machine, &mut sender, 129.9),
        Step::Sleep(_)
    ));
    assert_eq!(step_at(&machine, &mut sender, 130.0), Step::Exit);
}

#[test]
fn queued_work_for_a_down_node_keeps_it_alive_only_without_the_retry_job() {
    for installed in [false, true] {
        let machine = Machine::new();
        let node = Arc::new(MockNode::in_memory());
        node.set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
        let settings = Settings {
            retry_job_installed: installed,
            ..Settings::default()
        };
        let mut sender = sender(&machine, &node, settings, Vec::new());
        let layer = machine.layer();
        save(&machine, layer, "a");
        // The first try finds the node down.
        step_at(&machine, &mut sender, 2.0);
        let mut at = 2.0;
        let mut exited = None;
        while at < 200.0 {
            at += 0.5;
            if step_at(&machine, &mut sender, at) == Step::Exit {
                exited = Some(at);
                break;
            }
        }
        if installed {
            // Retries while alive don't count: 30 s after the last reason (the first send).
            assert_eq!(exited, Some(32.0));
        } else {
            assert_eq!(
                exited, None,
                "without the OS job the sender stays while the queue has items"
            );
        }
        assert!(
            machine
                .queue
                .contains(javelin_sender::ItemName::Layer(layer))
        );
    }
}

#[test]
fn parked_items_are_no_reason_to_stay() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    node.set_faults(Faults {
        unauthorized: true,
        ..Faults::default()
    })
    .unwrap();
    let mut sender = sender(&machine, &node, Settings::default(), Vec::new());
    let layer = machine.layer();
    save(&machine, layer, "a");
    step_at(&machine, &mut sender, 2.0);
    assert!(machine.queue.is_empty().unwrap());
    assert_eq!(machine.queue.parked().unwrap().len(), 1);
    assert!(matches!(
        step_at(&machine, &mut sender, 31.9),
        Step::Sleep(_)
    ));
    assert_eq!(step_at(&machine, &mut sender, 32.0), Step::Exit);
}

#[test]
fn retries_back_off_and_are_never_more_than_sixty_seconds_apart() {
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    node.set_faults(Faults {
        unreachable: true,
        ..Faults::default()
    })
    .unwrap();
    let mut sender = sender(&machine, &node, Settings::default(), Vec::new());
    let layer = machine.layer();
    save(&machine, layer, "a");
    let mut attempts = Vec::new();
    let mut at = Duration::ZERO;
    while attempts.len() < 14 {
        machine.clock.set(at);
        let step = sender.step().unwrap();
        if !sender.uploading().is_empty() {
            attempts.push(at);
        }
        sender.settle();
        let Step::Sleep(until) = step else {
            panic!("exited while work was queued")
        };
        // A step right after the attempt schedules the retry; sleep to it.
        machine.clock.set(at);
        let Step::Sleep(next) = sender.step().unwrap() else {
            panic!("exited")
        };
        at = next.max(until).max(at + Duration::from_millis(1));
    }
    let gaps: Vec<Duration> = attempts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(
        gaps.iter().all(|gap| *gap <= Duration::from_secs(60)),
        "{gaps:?}"
    );
    assert!(gaps.last().unwrap() >= &Duration::from_secs(30), "{gaps:?}");
    assert!(gaps.windows(2).take(6).all(|w| w[1] >= w[0]), "{gaps:?}");
    node.set_faults(Faults::default()).unwrap();
    machine.clock.set(at + Duration::from_secs(60));
    sender.step().unwrap();
    sender.settle();
    assert_eq!(
        machine.logs.positions(layer).unwrap().unwrap().acknowledged,
        Position(1)
    );
}

#[test]
fn an_offline_retry_is_not_started_at_the_idle_deadline() {
    // Backoff never longer than a step apart: a retry is due at every step, the deadline too.
    let machine = Machine::new();
    let node = Arc::new(MockNode::in_memory());
    node.set_faults(Faults {
        unreachable: true,
        ..Faults::default()
    })
    .unwrap();
    let settings = Settings {
        retry_job_installed: true,
        max_backoff: Duration::from_millis(500),
        ..Settings::default()
    };
    let mut sender = sender(&machine, &node, settings, Vec::new());
    let layer = machine.layer();
    save(&machine, layer, "a");
    step_at(&machine, &mut sender, 2.0);
    let mut at = 2.0;
    let exited = loop {
        at += 0.5;
        if step_at(&machine, &mut sender, at) == Step::Exit {
            break at;
        }
        assert!(at < 100.0, "never exited");
    };
    assert_eq!(exited, 32.0);
}

/// Counts the Publish calls that reach the node: sends and resolves.
struct Counting {
    inner: Arc<MockNode>,
    publish_calls: AtomicUsize,
}

impl Node for Counting {
    fn register_layer(
        &self,
        call: ActionId,
        device: DeviceId,
        layer: LayerId,
    ) -> Result<Registered, NodeError> {
        self.inner.register_layer(call, device, layer)
    }
    fn upload_batch(&self, batch: &Batch) -> Result<BatchResult, NodeError> {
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
        self.publish_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.publish(device, request)
    }
    fn resolve(&self, action: ActionId) -> Result<Option<PublishOutcome>, NodeError> {
        self.publish_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.resolve(action)
    }
}

#[test]
fn an_unresolved_publish_is_asked_again_with_backoff_and_the_sender_still_exits() {
    let machine = Machine::new();
    let mock = Arc::new(MockNode::in_memory());
    mock.set_faults(Faults {
        hold_publishes: true,
        ..Faults::default()
    })
    .unwrap();
    let node = Arc::new(Counting {
        inner: mock.clone(),
        publish_calls: AtomicUsize::new(0),
    });
    let mut sender = Sender::new(machine.parts(node.clone()), Settings::default(), Vec::new());
    let layer = machine.layer();
    save(&machine, layer, "a");
    let checkpoint = save(&machine, layer, "checkpoint");
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    let request = PublishRequest {
        action: ActionId::generate().unwrap(),
        layer,
        observed_base: 0,
        checkpoint,
        changes: vec![Change {
            path: RepoPath::parse("src/a.rs").unwrap(),
            new: Some(Entry {
                content: ContentId::of(b"a"),
                mode: Mode::File,
            }),
        }],
    };
    machine.queue.queue_publish(&lock, &request).unwrap();
    drop(lock);
    // The log goes in the window, then the Publish, which the node keeps undecided.
    step_at(&machine, &mut sender, 2.0);
    step_at(&machine, &mut sender, 2.0);
    assert_eq!(node.publish_calls.load(Ordering::SeqCst), 1);
    // Looking again at once (a finished worker wakes the sender) asks nothing.
    for _ in 0..3 {
        let Step::Sleep(wake) = step_at(&machine, &mut sender, 2.0) else {
            panic!("exited with a Publish unresolved")
        };
        assert!(wake > secs(2.0), "{wake:?}");
    }
    assert_eq!(node.publish_calls.load(Ordering::SeqCst), 1);
    // Once decided, it settles, and 30 s later the sender exits.
    mock.set_faults(Faults::default()).unwrap();
    step_at(&machine, &mut sender, 62.0);
    assert!(machine.queue.is_empty().unwrap());
    assert_eq!(mock.versions().unwrap().len(), 1);
    assert!(matches!(
        step_at(&machine, &mut sender, 91.9),
        Step::Sleep(_)
    ));
    assert_eq!(step_at(&machine, &mut sender, 92.0), Step::Exit);
}

#[test]
fn a_new_publish_on_a_layer_owes_nothing_to_the_backoff_of_one_settled_elsewhere() {
    let machine = Machine::new();
    let mock = Arc::new(MockNode::in_memory());
    mock.set_faults(Faults {
        hold_publishes: true,
        ..Faults::default()
    })
    .unwrap();
    let node = Arc::new(Counting {
        inner: mock.clone(),
        publish_calls: AtomicUsize::new(0),
    });
    let mut sender = Sender::new(machine.parts(node.clone()), Settings::default(), Vec::new());
    let layer = machine.layer();
    save(&machine, layer, "a");
    let checkpoint = save(&machine, layer, "checkpoint");
    let request = |path: &str| PublishRequest {
        action: ActionId::generate().unwrap(),
        layer,
        observed_base: 0,
        checkpoint,
        changes: vec![Change {
            path: RepoPath::parse(path).unwrap(),
            new: Some(Entry {
                content: ContentId::of(b"a"),
                mode: Mode::File,
            }),
        }],
    };
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    machine
        .queue
        .queue_publish(&lock, &request("src/a.rs"))
        .unwrap();
    drop(lock);
    step_at(&machine, &mut sender, 2.0);
    step_at(&machine, &mut sender, 2.0);
    assert_eq!(node.publish_calls.load(Ordering::SeqCst), 1);
    // A sync settles it between the sender's looks, and the agent publishes again.
    mock.set_faults(Faults::default()).unwrap();
    let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
    machine
        .queue
        .remove(javelin_sender::ItemName::Publish(layer))
        .unwrap();
    let next = request("src/b.rs");
    machine.queue.queue_publish(&lock, &next).unwrap();
    drop(lock);
    step_at(&machine, &mut sender, 2.0);
    assert_eq!(node.publish_calls.load(Ordering::SeqCst), 2);
    assert_eq!(mock.versions().unwrap()[0].action, next.action);
    assert!(machine.queue.is_empty().unwrap());
}
