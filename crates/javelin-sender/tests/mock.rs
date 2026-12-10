//! The mock node enforces the upload and Publish rules for real (vcs.md sections 8 and 9).

use javelin_model::{ActionId, ContentId, DeviceId, LayerId, Mode, Position, RepoPath};
use javelin_sender::{
    Appended, Batch, Change, Chunk, Entry, Frame, LayerFrames, Node, NodeError, PublishOutcome,
    PublishRequest, Registered, Seal, SealOutcome, SuffixUpload, Tail,
    mock::{Faults, MockNode},
    suffix_hash,
};

fn id() -> ActionId {
    ActionId::generate().unwrap()
}

fn frames(from: u64, payloads: &[&str]) -> Vec<Frame> {
    payloads
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut frame = Frame::new(Position(from + i as u64), p.as_bytes().to_vec());
            frame.contents = vec![ContentId::of(p.as_bytes())];
            frame
        })
        .collect()
}

fn batch(device: DeviceId, layer: LayerId, expected: u64, frames: Vec<Frame>) -> Batch {
    Batch {
        id: id(),
        device,
        layers: vec![LayerFrames {
            layer,
            expected: Position(expected),
            frames,
        }],
    }
}

fn result(node: &MockNode, batch: &Batch) -> Appended {
    node.upload_batch(batch).unwrap().layers[0].result
}

fn refused_code(error: NodeError) -> String {
    match error {
        NodeError::Refused { code, .. } => code,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[test]
fn same_batch_id_returns_the_first_result_and_a_reused_id_is_refused() {
    let node = MockNode::in_memory();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    let first = batch(device, layer, 0, frames(1, &["a", "b"]));
    assert_eq!(
        result(&node, &first),
        Appended::Applied { tail: Position(2) }
    );
    node.upload_batch(&batch(device, layer, 2, frames(3, &["c"])))
        .unwrap();
    // A retry of the first batch, after the Layer moved on, still gets its first answer.
    assert_eq!(
        result(&node, &first),
        Appended::Applied { tail: Position(2) }
    );
    let mut changed = first.clone();
    changed.layers[0].frames = frames(1, &["x", "y"]);
    assert_eq!(
        refused_code(node.upload_batch(&changed).unwrap_err()),
        "operation_id_reused"
    );
    assert_eq!(node.frames(layer).unwrap().len(), 3);
}

#[test]
fn bad_frames_and_missing_or_wrong_chunks_refuse_the_whole_batch() {
    let node = MockNode::in_memory();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    let mut torn = frames(1, &["a", "b"]);
    torn[1].bytes[0] ^= 1;
    let code = refused_code(
        node.upload_batch(&batch(device, layer, 0, torn))
            .unwrap_err(),
    );
    assert_eq!(code, "frame_checksum_mismatch");

    let chunk = b"a large file's chunk".to_vec();
    let chunk_id = ContentId::of(&chunk);
    let mut naming = frames(1, &["big"]);
    naming[0].chunks = vec![chunk_id];
    let code = refused_code(
        node.upload_batch(&batch(device, layer, 0, naming.clone()))
            .unwrap_err(),
    );
    assert_eq!(code, "content_missing");
    assert_eq!(node.frames(layer).unwrap(), []);

    let wrong = Chunk {
        id: chunk_id,
        bytes: b"other bytes".to_vec(),
    };
    let code = refused_code(node.upload_chunks(id(), device, &[wrong]).unwrap_err());
    assert_eq!(code, "content_hash_mismatch");
    assert_eq!(
        node.missing_chunks(device, &[chunk_id]).unwrap(),
        [chunk_id]
    );
    node.upload_chunks(
        id(),
        device,
        &[Chunk {
            id: chunk_id,
            bytes: chunk,
        }],
    )
    .unwrap();
    assert_eq!(node.missing_chunks(device, &[chunk_id]).unwrap(), []);
    assert_eq!(
        result(&node, &batch(device, layer, 0, naming)),
        Appended::Applied { tail: Position(1) }
    );
}

#[test]
fn a_matching_prefix_is_completed_and_anything_else_diverges() {
    let node = MockNode::in_memory();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    node.upload_batch(&batch(device, layer, 0, frames(1, &["a", "b", "c"])))
        .unwrap();

    // The acknowledgement was lost; the device resends from 0 with two more records.
    let resend = batch(device, layer, 0, frames(1, &["a", "b", "c", "d", "e"]));
    assert_eq!(
        result(&node, &resend),
        Appended::AppendedAfterPrefix { tail: Position(5) }
    );
    let again = batch(device, layer, 3, frames(4, &["d", "e"]));
    assert_eq!(
        result(&node, &again),
        Appended::AlreadyApplied { tail: Position(5) }
    );

    let tail = Tail {
        position: Position(5),
        hash: Some(ContentId::of(&node.frames(layer).unwrap()[4].bytes)),
    };
    // The same device with other content at a held position.
    let other = batch(device, layer, 3, frames(4, &["D"]));
    assert_eq!(result(&node, &other), Appended::Diverged { tail });
    // A gap past the tail.
    let gap = batch(device, layer, 7, frames(8, &["h"]));
    assert_eq!(result(&node, &gap), Appended::Diverged { tail });
    // A second device appending to the same Layer.
    let second = DeviceId::generate().unwrap();
    assert_eq!(
        result(&node, &batch(second, layer, 5, frames(6, &["f"]))),
        Appended::Diverged { tail }
    );
    assert!(matches!(
        node.register_layer(id(), second, layer),
        Err(NodeError::Refused { code, .. }) if code == "layer_diverged"
    ));
    assert_eq!(node.frames(layer).unwrap().len(), 5);
}

#[test]
fn registration_is_idempotent_by_call_id() {
    let node = MockNode::in_memory();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    let call = id();
    assert_eq!(
        node.register_layer(call, device, layer).unwrap(),
        Registered::New
    );
    assert_eq!(
        node.register_layer(call, device, layer).unwrap(),
        Registered::New
    );
    assert_eq!(
        node.register_layer(id(), device, layer).unwrap(),
        Registered::Already
    );
    let other = LayerId::generate().unwrap();
    assert_eq!(
        refused_code(node.register_layer(call, device, other).unwrap_err()),
        "operation_id_reused"
    );
}

fn change(path: &str, content: &str) -> Change {
    Change {
        path: RepoPath::parse(path).unwrap(),
        new: Some(Entry {
            content: ContentId::of(content.as_bytes()),
            mode: Mode::File,
        }),
    }
}

fn request(layer: LayerId, base: u64, checkpoint: u64, changes: Vec<Change>) -> PublishRequest {
    PublishRequest {
        action: id(),
        layer,
        observed_base: base,
        checkpoint: Position(checkpoint),
        changes,
    }
}

#[test]
fn publish_retries_return_the_same_version_and_conflicts_come_back_as_data() {
    let node = MockNode::in_memory();
    let device = DeviceId::generate().unwrap();
    let (one, two) = (LayerId::generate().unwrap(), LayerId::generate().unwrap());
    for layer in [one, two] {
        node.upload_batch(&batch(device, layer, 0, frames(1, &["a", "b"])))
            .unwrap();
    }
    // Content the log hasn't carried, or a log not on the node through the checkpoint, refuses.
    let missing = request(one, 0, 2, vec![change("src/x.rs", "zz")]);
    assert_eq!(
        refused_code(node.publish(device, &missing.freeze()).unwrap_err()),
        "content_missing"
    );
    let behind = request(one, 0, 9, vec![change("src/a.rs", "a")]);
    assert_eq!(
        refused_code(node.publish(device, &behind.freeze()).unwrap_err()),
        "log_behind"
    );

    let first = request(one, 0, 2, vec![change("src/a.rs", "a")]).freeze();
    assert_eq!(
        node.publish(device, &first).unwrap(),
        PublishOutcome::Published { version: 1 }
    );
    assert_eq!(
        node.publish(device, &first).unwrap(),
        PublishOutcome::Published { version: 1 }
    );
    let action = first.request().unwrap().action;
    assert_eq!(
        node.resolve(action).unwrap(),
        Some(PublishOutcome::Published { version: 1 })
    );
    assert_eq!(node.resolve(id()).unwrap(), None);
    let mut other_bytes = first.request().unwrap();
    other_bytes.observed_base = 1;
    assert_eq!(
        refused_code(node.publish(device, &other_bytes.freeze()).unwrap_err()),
        "operation_id_reused"
    );

    // Another Layer changing src/ (an ancestor) from base 0 conflicts; its own later Publish
    // never conflicts with its earlier one.
    let clash = request(
        two,
        0,
        2,
        vec![Change {
            path: RepoPath::parse("src").unwrap(),
            new: None,
        }],
    );
    assert_eq!(
        node.publish(device, &clash.freeze()).unwrap(),
        PublishOutcome::Conflict {
            paths: vec![RepoPath::parse("src").unwrap()]
        }
    );
    let own = request(one, 0, 2, vec![change("src/a.rs", "b")]);
    assert_eq!(
        node.publish(device, &own.freeze()).unwrap(),
        PublishOutcome::Published { version: 2 }
    );
    assert_eq!(node.versions().unwrap().len(), 2);
}

#[test]
fn a_held_publish_is_in_flight_until_the_node_decides_it() {
    let node = MockNode::in_memory();
    let device = DeviceId::generate().unwrap();
    let layer = LayerId::generate().unwrap();
    node.upload_batch(&batch(device, layer, 0, frames(1, &["a"])))
        .unwrap();
    node.set_faults(Faults {
        hold_publishes: true,
        ..Faults::default()
    })
    .unwrap();
    let frozen = request(layer, 0, 1, vec![change("a", "a")]).freeze();
    let action = frozen.request().unwrap().action;
    assert_eq!(
        node.publish(device, &frozen).unwrap(),
        PublishOutcome::InFlight
    );
    assert_eq!(
        node.resolve(action).unwrap(),
        Some(PublishOutcome::InFlight)
    );
    node.set_faults(Faults::default()).unwrap();
    assert_eq!(
        node.resolve(action).unwrap(),
        Some(PublishOutcome::Published { version: 1 })
    );
    assert_eq!(
        node.publish(device, &frozen).unwrap(),
        PublishOutcome::Published { version: 1 }
    );
}

#[test]
fn faults_unreachable_refused_and_a_lost_acknowledgement() {
    let node = MockNode::in_memory();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    node.set_faults(Faults {
        unreachable: true,
        ..Faults::default()
    })
    .unwrap();
    assert!(matches!(
        node.layer_tail(layer),
        Err(NodeError::Unreachable(_))
    ));
    node.set_faults(Faults {
        unauthorized: true,
        ..Faults::default()
    })
    .unwrap();
    assert!(matches!(
        node.layer_tail(layer),
        Err(NodeError::Unauthorized(_))
    ));
    node.set_faults(Faults {
        refuse: Some("storage_failed".into()),
        ..Faults::default()
    })
    .unwrap();
    assert_eq!(
        refused_code(node.layer_tail(layer).unwrap_err()),
        "storage_failed"
    );

    node.set_faults(Faults {
        lose_acks: 1,
        ..Faults::default()
    })
    .unwrap();
    let sent = batch(device, layer, 0, frames(1, &["a"]));
    assert!(matches!(
        node.upload_batch(&sent),
        Err(NodeError::Unreachable(_))
    ));
    // It was applied: the retry gets the first result.
    assert_eq!(
        result(&node, &sent),
        Appended::Applied { tail: Position(1) }
    );
    assert_eq!(node.frames(layer).unwrap().len(), 1);
}

#[test]
fn a_folder_backed_node_is_one_node_for_every_opener() {
    let dir = tempfile::tempdir().unwrap();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    let first = MockNode::in_folder(dir.path()).unwrap();
    first
        .upload_batch(&batch(device, layer, 0, frames(1, &["a", "b"])))
        .unwrap();
    let second = MockNode::in_folder(dir.path()).unwrap();
    assert_eq!(second.frames(layer).unwrap(), first.frames(layer).unwrap());
    second
        .set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
    assert!(matches!(
        first.layer_tail(layer),
        Err(NodeError::Unreachable(_))
    ));
}

#[test]
fn the_offline_suffix_seal_stashes_the_node_tail_and_replays_by_recovery_id() {
    let node = MockNode::in_memory();
    let (device, layer) = (DeviceId::generate().unwrap(), LayerId::generate().unwrap());
    let mut held = frames(1, &["a", "b", "cp", "d", "e"]);
    held[2].checkpoint = Some(ContentId::of(b"state-3"));
    node.upload_batch(&batch(device, layer, 0, held)).unwrap();
    let tail = node.layer_tail(layer).unwrap();
    assert_eq!(tail.position, Position(5));

    let recovery = id();
    let suffix = frames(4, &["D", "E", "F"]);
    node.upload_suffix(&SuffixUpload {
        recovery,
        device,
        layer,
        checkpoint: Position(3),
        frames: suffix.clone(),
    })
    .unwrap();
    let hashes: Vec<ContentId> = suffix.iter().map(|f| f.hash).collect();
    let seal = Seal {
        recovery,
        device,
        layer,
        checkpoint: Position(3),
        expected_tail: tail,
        last: Position(6),
        suffix_hash: suffix_hash(&hashes),
    };
    let sealed = SealOutcome::Sealed {
        tail: Position(6),
        stashed: 2,
    };
    assert_eq!(node.seal_suffix(&seal).unwrap(), sealed);
    assert_eq!(node.seal_suffix(&seal).unwrap(), sealed);
    let now: Vec<Vec<u8>> = node
        .frames(layer)
        .unwrap()
        .into_iter()
        .map(|f| f.bytes)
        .collect();
    assert_eq!(now, [&b"a"[..], b"b", b"cp", b"D", b"E", b"F"]);
    assert_eq!(node.stash().unwrap()[0].frames.len(), 2);

    // A seal that expected another tail is told the tail moved.
    let stale = Seal {
        recovery: id(),
        expected_tail: tail,
        ..seal
    };
    assert!(matches!(
        node.seal_suffix(&stale).unwrap(),
        SealOutcome::TailMoved { .. }
    ));
}
