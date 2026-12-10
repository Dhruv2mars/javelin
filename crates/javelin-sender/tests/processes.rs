//! The sender as real processes: one sender from racing starters, exit on idle, and SIGKILL at
//! each step of an upload or a Publish with nothing lost and nothing duplicated.
#![cfg(unix)]

mod common;

use std::{
    fs,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime},
};

use common::{Machine, wait_for};
use javelin_model::{ActionId, LayerId, Position};
use javelin_os::{FileLock, ProcessRef};
use javelin_sender::{
    Ensured, Launch, LayerLogs, Node, PublishOutcome, PublishRequest, StartReason, ensure_running,
    fake::Record,
    mock::{CallKind, Faults, Hold, HoldPoint, MockNode},
};

const HARNESS: &str = env!("CARGO_BIN_EXE_sender-harness");

fn harness(root: &Path, command: &str, flags: &[&str]) -> Command {
    let mut cmd = Command::new(HARNESS);
    cmd.arg(command)
        .arg(root)
        .args(flags)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    cmd
}

/// A sender that sends within milliseconds and stays until killed.
fn long_sender(root: &Path) -> Child {
    harness(root, "run", &["--window-ms", "20", "--idle-ms", "600000"])
        .spawn()
        .unwrap()
}

/// A sender that sends within milliseconds and exits soon after the queue is drained.
fn short_sender(root: &Path) -> Child {
    harness(root, "run", &["--window-ms", "20", "--idle-ms", "300"])
        .spawn()
        .unwrap()
}

fn node(machine: &Machine) -> MockNode {
    MockNode::in_folder(machine.root.join("node")).unwrap()
}

fn assert_delivered(machine: &Machine, node: &MockNode, layer: LayerId) {
    let local: Vec<Vec<u8>> = machine
        .logs
        .all_frames(layer)
        .unwrap()
        .into_iter()
        .map(|f| f.bytes)
        .collect();
    let held: Vec<Vec<u8>> = node
        .frames(layer)
        .unwrap()
        .into_iter()
        .map(|f| f.bytes)
        .collect();
    assert_eq!(held, local, "every record once, in order");
    let positions = machine.logs.positions(layer).unwrap().unwrap();
    assert_eq!(positions.acknowledged, positions.tail);
}

fn save_all(machine: &Machine, layers: &[LayerId], round: &str, count: usize) {
    for layer in layers {
        for i in 0..count {
            let text = format!("{layer} {round} {i}");
            machine
                .logs
                .save(&machine.queue, *layer, &Record::save(text.as_bytes()))
                .unwrap();
        }
    }
}

fn exits_cleanly(mut child: Child) {
    assert!(child.wait().unwrap().success());
}

fn kill(mut child: Child) {
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL));
}

#[test]
fn racing_starters_produce_one_sender() {
    let machine = Machine::new();
    let starters: Vec<Child> = (0..8)
        .map(|_| {
            harness(&machine.root, "start", &["--idle-ms", "600000"])
                .spawn()
                .unwrap()
        })
        .collect();
    for starter in starters {
        exits_cleanly(starter);
    }
    let events = || fs::read_to_string(machine.root.join("events.log")).unwrap_or_default();
    let count = |kind: &str| events().lines().filter(|l| l.starts_with(kind)).count();
    assert!(count("spawned") >= 1);
    wait_for("every spawned sender to win or lose", || {
        count("won") + count("lost") == count("spawned")
    });
    assert_eq!(count("won"), 1, "{}", events());
    let winner: u32 = events()
        .lines()
        .find_map(|l| l.strip_prefix("won "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(FileLock::is_held(&machine.paths().lock).unwrap());
    let process = ProcessRef::of(winner).unwrap().unwrap();
    // SAFETY: kill takes a pid and a signal and touches no memory; the pid is our sender's.
    assert_eq!(
        unsafe { libc::kill(process.pid as libc::pid_t, libc::SIGKILL) },
        0
    );
    wait_for("the lock to be released by the killed sender", || {
        !FileLock::is_held(&machine.paths().lock).unwrap()
    });
}

#[test]
fn a_sender_with_a_short_idle_setting_sends_everything_then_exits_on_its_own() {
    let machine = Machine::new();
    let layers = [machine.layer(), machine.layer()];
    save_all(&machine, &layers, "before", 3);
    exits_cleanly(short_sender(&machine.root));
    let node = node(&machine);
    for layer in layers {
        assert_delivered(&machine, &node, layer);
    }
    assert!(machine.queue.is_empty().unwrap());
    assert!(!FileLock::is_held(&machine.paths().lock).unwrap());
}

fn gate(machine: &Machine) -> (FileLock, std::path::PathBuf, std::path::PathBuf) {
    let gate = machine.root.join("gate");
    let reached = machine.root.join("reached");
    (FileLock::acquire(&gate).unwrap(), gate, reached)
}

fn kill_mid_upload(at: HoldPoint) {
    let machine = Machine::new();
    let layers = [machine.layer(), machine.layer(), machine.layer()];
    save_all(&machine, &layers, "before", 5);
    let (held, gate, reached) = gate(&machine);
    node(&machine)
        .set_faults(Faults {
            hold: Some(Hold {
                call: CallKind::Batch,
                at,
                gate,
                reached: reached.clone(),
            }),
            ..Faults::default()
        })
        .unwrap();
    let sender = long_sender(&machine.root);
    wait_for("the upload to reach the node", || reached.exists());
    kill(sender);
    drop(held);
    // Nothing was acknowledged locally, whatever the node stored.
    for layer in layers {
        assert_eq!(
            machine.logs.positions(layer).unwrap().unwrap().acknowledged,
            Position::ZERO
        );
        assert!(
            machine
                .queue
                .contains(javelin_sender::ItemName::Layer(layer))
        );
    }
    let stored = node(&machine).frames(layers[0]).unwrap().len();
    assert_eq!(stored, if at == HoldPoint::AfterApply { 5 } else { 0 });
    save_all(&machine, &layers, "after", 2);
    exits_cleanly(short_sender(&machine.root));
    let node = node(&machine);
    for layer in layers {
        assert_delivered(&machine, &node, layer);
    }
    assert!(machine.queue.is_empty().unwrap());
}

#[test]
fn sigkill_before_the_node_stores_a_batch_loses_nothing() {
    kill_mid_upload(HoldPoint::BeforeApply);
}

#[test]
fn sigkill_after_the_node_stored_a_batch_duplicates_nothing() {
    kill_mid_upload(HoldPoint::AfterApply);
}

#[test]
fn sigkill_after_the_acknowledgement_before_the_item_goes_leaves_it_for_the_next_sender() {
    let machine = Machine::new();
    let layer = machine.layer();
    save_all(&machine, &[layer], "only", 3);
    let (held, gate, reached) = gate(&machine);
    machine.logs.hold_after_ack(&gate, &reached).unwrap();
    let sender = long_sender(&machine.root);
    wait_for("the acknowledgement to be recorded", || reached.exists());
    kill(sender);
    drop(held);
    assert_eq!(
        machine.logs.positions(layer).unwrap().unwrap().acknowledged,
        Position(3)
    );
    assert!(
        machine
            .queue
            .contains(javelin_sender::ItemName::Layer(layer))
    );
    exits_cleanly(short_sender(&machine.root));
    assert!(machine.queue.is_empty().unwrap());
    let node = node(&machine);
    assert_delivered(&machine, &node, layer);
    assert_eq!(node.batches().unwrap().len(), 1, "nothing was sent again");
}

fn kill_mid_publish(at: HoldPoint) {
    let machine = Machine::new();
    let layer = machine.layer();
    let content = b"fn main() {}";
    machine
        .logs
        .save(&machine.queue, layer, &Record::save(content))
        .unwrap();
    let checkpoint = machine
        .logs
        .save(&machine.queue, layer, &Record::payload(b"checkpoint"))
        .unwrap()
        .position;
    let request = PublishRequest {
        action: ActionId::generate().unwrap(),
        layer,
        observed_base: 0,
        checkpoint,
        changes: vec![javelin_sender::Change {
            path: javelin_model::RepoPath::parse("src/main.rs").unwrap(),
            new: Some(javelin_sender::Entry {
                content: javelin_model::ContentId::of(content),
                mode: javelin_model::Mode::File,
            }),
        }],
    };
    {
        let lock = FileLock::acquire(&machine.logs.save_lock(layer)).unwrap();
        machine.queue.queue_publish(&lock, &request).unwrap();
    }
    let frozen = machine.queue.read_publish(layer).unwrap().unwrap().request;
    let (held, gate, reached) = gate(&machine);
    node(&machine)
        .set_faults(Faults {
            hold: Some(Hold {
                call: CallKind::Publish,
                at,
                gate,
                reached: reached.clone(),
            }),
            ..Faults::default()
        })
        .unwrap();
    let sender = long_sender(&machine.root);
    wait_for("the Publish to reach the node", || reached.exists());
    kill(sender);
    drop(held);
    let item = machine.queue.read_publish(layer).unwrap().unwrap();
    assert!(item.sent, "frozen and marked sent before it went out");
    assert_eq!(item.request, frozen);
    exits_cleanly(short_sender(&machine.root));
    assert!(machine.queue.is_empty().unwrap());
    let node = node(&machine);
    assert_eq!(node.versions().unwrap().len(), 1);
    assert_eq!(
        node.resolve(request.action).unwrap(),
        Some(PublishOutcome::Published { version: 1 })
    );
    let received = node.received_publishes().unwrap();
    // Killed after the node decided it: resolved by action ID, not sent again. Killed before:
    // replayed, byte for byte.
    assert_eq!(
        received.len(),
        if at == HoldPoint::AfterApply { 1 } else { 2 }
    );
    assert!(received.iter().all(|bytes| *bytes == frozen.bytes));
}

#[test]
fn a_frozen_publish_killed_before_the_node_decided_is_replayed_byte_for_byte() {
    kill_mid_publish(HoldPoint::BeforeApply);
}

#[test]
fn a_frozen_publish_killed_after_the_node_decided_resolves_by_its_action_id() {
    kill_mid_publish(HoldPoint::AfterApply);
}

#[test]
fn a_stale_watcher_heartbeat_gets_the_sender_killed_and_restarted() {
    let machine = Machine::new();
    let paths = machine.paths();
    let mut first = long_sender(&machine.root);
    wait_for("the sender to mark itself alive", || {
        fs::read_to_string(&paths.lock).is_ok_and(|text| text.starts_with(&first.id().to_string()))
    });
    let launch = Launch {
        program: HARNESS.into(),
        args: ["run", machine.root.to_str().unwrap(), "--idle-ms", "600000"]
            .map(Into::into)
            .to_vec(),
    };
    // A fresh heartbeat is left alone.
    javelin_sender::touch_heartbeat(&paths.heartbeat).unwrap();
    assert_eq!(
        ensure_running(&paths, &launch, StartReason::QueueNotEmpty).unwrap(),
        Ensured::Running
    );
    let old = SystemTime::now() - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&paths.heartbeat)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let ensured = ensure_running(&paths, &launch, StartReason::QueueNotEmpty).unwrap();
    let Ensured::Restarted { killed, pid } = ensured else {
        panic!("{ensured:?}")
    };
    assert_eq!(killed, first.id());
    assert_eq!(first.wait().unwrap().signal(), Some(libc::SIGKILL));
    wait_for("the new sender to take the lock", || {
        fs::read_to_string(&paths.lock).is_ok_and(|text| text.starts_with(&pid.to_string()))
    });
    let process = ProcessRef::of(pid).unwrap().unwrap();
    // SAFETY: kill takes a pid and a signal and touches no memory; the pid is our sender's.
    assert_eq!(
        unsafe { libc::kill(process.pid as libc::pid_t, libc::SIGKILL) },
        0
    );
}
