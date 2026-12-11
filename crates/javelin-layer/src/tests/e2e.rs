//! End to end, with real components and the mock node: create from a base, edit, hook,
//! checkpoint, and the sender delivers.

use javelin_capture::Checkpoint;
use javelin_log::{LogReader, Record};
use javelin_machine::{CreateOptions, LayerState, Scope};
use javelin_model::{LayerId, Position};
use javelin_sender::{Interactive, ItemName, LayerLogs, mock::Faults};

use super::support::*;
use crate::{MachineLogs, Shape};

fn frames_on_node(fx: &Fixture, id: LayerId) -> Vec<Vec<u8>> {
    fx.node
        .frames(id)
        .unwrap()
        .into_iter()
        .map(|frame| frame.bytes)
        .collect()
}

#[test]
fn a_layer_saves_checkpoints_and_reaches_the_node_in_order() {
    let fx = Fixture::new(&[text("a.txt", "a\n"), text("src/lib.rs", "fn main() {}\n")]);
    let created = fx
        .runtime
        .create(CreateOptions {
            scope: fx.whole(),
            ..CreateOptions::default()
        })
        .unwrap();
    // Create returns before the clone.
    assert_eq!(created.record.state, LayerState::Materializing);
    assert!(!fx.folder(&created.id).exists());
    let id = created.id;
    fx.runtime.materialize(&id).unwrap();
    assert_eq!(fx.runtime.status(&id).unwrap().shape, fx.whole_shape());

    let a = fx.write(&id, "a.txt", b"a, edited\n");
    let b = fx.write(&id, "notes/b.txt", b"new\n");
    let hook = fx.runtime.hook(&id, &[a, b]).unwrap();
    assert_eq!(hook.saved.as_ref().unwrap().saved.len(), 2);
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(status.saved, Position(2));
    assert_eq!(status.checkpointed, Position::ZERO);
    assert_eq!(status.uploaded, Position::ZERO);
    assert!(status.queue.item);
    assert!(!status.unsaved);

    let Checkpoint::Complete { position, .. } = fx.runtime.checkpoint(&id, None).unwrap() else {
        panic!("the checkpoint did not complete");
    };
    assert_eq!(position, Position(3));
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(
        (status.saved, status.checkpointed),
        (Position(3), Position(3))
    );
    assert_eq!(status.uploaded, Position::ZERO);
    assert_eq!(status.queue.send_now, Some(Position(3)));

    // The node takes the batch but its answer is lost: nothing is acknowledged locally, and
    // the item stays.
    fx.node
        .set_faults(Faults {
            lose_acks: 1,
            ..Faults::default()
        })
        .unwrap();
    assert_eq!(fx.sync(), Interactive::Offline { remaining: 1 });
    assert!(fx.runtime.queue().contains(ItemName::Layer(id)));
    assert_eq!(fx.runtime.status(&id).unwrap().uploaded, Position::ZERO);

    fx.node.set_faults(Faults::default()).unwrap();
    assert_eq!(
        fx.sync(),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(status.uploaded, Position(3));
    assert!(!status.queue.item);
    assert!(!fx.runtime.queue().contains(ItemName::Layer(id)));

    // The node holds exactly the local log's frames, in order: two saves, then the checkpoint.
    let logs = MachineLogs::new(fx.machine.layout().clone());
    let local: Vec<Vec<u8>> = logs
        .read_frames(id, Position::ZERO, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|frame| frame.bytes)
        .collect();
    assert_eq!(local.len(), 3);
    assert_eq!(frames_on_node(&fx, id), local);
    let mut reader = LogReader::open(fx.runtime.paths(&id).log_dir()).unwrap();
    let kinds: Vec<bool> = reader
        .records(Position(1))
        .map(|record| matches!(record.unwrap().1, Record::Checkpoint(_)))
        .collect();
    assert_eq!(kinds, [false, false, true]);
}

#[test]
fn a_large_file_goes_in_as_chunks_the_sender_carries_beside_the_records() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(fx.whole());
    let big = noise(9 << 20, 3);
    let at = fx.write(&id, "data/big.bin", &big);
    fx.runtime.hook(&id, &[at]).unwrap();
    let logs = MachineLogs::new(fx.machine.layout().clone());
    let frames = logs.read_frames(id, Position::ZERO, usize::MAX).unwrap();
    assert_eq!(frames.len(), 1);
    assert!(
        frames[0].chunks.len() > 1,
        "a 9 MiB file is cut into chunks"
    );
    let mut joined = Vec::new();
    for chunk in &frames[0].chunks {
        joined.extend(logs.chunk(*chunk).unwrap());
    }
    assert_eq!(joined, big);
    fx.runtime.checkpoint(&id, None).unwrap();
    assert_eq!(
        fx.sync(),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    assert_eq!(frames_on_node(&fx, id).len(), 2);
}

#[test]
fn status_reports_holds_pending_paths_and_the_sparse_count() {
    let fx = Fixture::new(&[
        text("app/main.rs", "fn main() {}"),
        text("docs/a.md", "a"),
        text("docs/b.md", "b"),
    ]);
    let id = fx.layer(Scope::sparse([p("app")]));
    let status = fx.runtime.status(&id).unwrap();
    let Shape::Sparse { not_on_disk } = status.shape else {
        panic!("{:?}", status.shape);
    };
    assert!(not_on_disk >= 2, "{not_on_disk}");
    // A secret is held, never saved.
    let key = fx.write(
        &id,
        "app/key.pem",
        b"-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n",
    );
    fx.runtime.hook(&id, &[key]).unwrap();
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(status.holds.len(), 1, "{status:?}");
    assert_eq!(status.saved, Position::ZERO);
    assert!(status.budget.layer > 0);
    assert!(status.budget.used <= status.budget.total);
}
