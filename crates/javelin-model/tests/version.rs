//! Version records: the hash covers exactly the listed fields, encodings are canonical, and a
//! tampered chain or a root that does not derive is caught.

mod common;

use std::collections::HashSet;

use common::{file, path};
use javelin_model::{
    ActionId, Change, ChangeList, Error, LayerId, MemoryStore, NewVersion, Publisher,
    SessionRecordId, Tree, VersionHash, VersionRecord, empty_root, verify_chain,
};

fn changes(seed: u64) -> ChangeList {
    ChangeList::new([
        Change {
            path: path(&format!("src/f{seed}.rs")),
            state: Some(file(seed)),
        },
        Change {
            path: path("gone.txt"),
            state: None,
        },
    ])
    .unwrap()
}

fn fields(number: u64, previous: Option<VersionHash>) -> NewVersion {
    NewVersion {
        number,
        previous,
        layer: LayerId::from_bytes([1; 16]),
        publisher: Publisher::parse("dev@example").unwrap(),
        sessions: vec![SessionRecordId::from_bytes([5; 32])],
        changes: changes(number),
        action: ActionId::from_bytes([2; 16]),
    }
}

fn node_id(n: u8) -> javelin_model::NodeId {
    javelin_model::NodeId::from_bytes([n; 32])
}

fn record(fields: NewVersion) -> VersionRecord {
    VersionRecord::new(fields).unwrap()
}

#[test]
fn the_hash_changes_with_every_covered_field() {
    let base = fields(5, Some(VersionHash::from_bytes([9; 32])));
    let mut variants: Vec<(&str, NewVersion)> = Vec::new();
    let mut v = base.clone();
    v.number = 6;
    variants.push(("number", v));
    let mut v = base.clone();
    v.previous = Some(VersionHash::from_bytes([8; 32]));
    variants.push(("previous", v));
    let mut v = base.clone();
    v.publisher = Publisher::parse("other@example").unwrap();
    variants.push(("publisher", v));
    let mut v = base.clone();
    v.layer = LayerId::from_bytes([3; 16]);
    variants.push(("layer", v));
    let mut v = base.clone();
    v.action = ActionId::from_bytes([4; 16]);
    variants.push(("action", v));
    let mut v = base.clone();
    v.sessions.push(SessionRecordId::from_bytes([6; 32]));
    variants.push(("sessions", v));
    let mut v = base.clone();
    v.sessions.clear();
    variants.push(("no sessions", v));
    let edit = |f: &dyn Fn(&mut Change)| {
        let mut v = base.clone();
        let mut list: Vec<Change> = v.changes.changes().to_vec();
        f(&mut list[1]);
        v.changes = ChangeList::new(list).unwrap();
        v
    };
    variants.push((
        "content",
        edit(&|c| c.state.as_mut().unwrap().content = file(99).content),
    ));
    variants.push((
        "mode",
        edit(&|c| c.state.as_mut().unwrap().mode = javelin_model::Mode::Symlink),
    ));
    variants.push(("size", edit(&|c| c.state.as_mut().unwrap().size += 1)));
    variants.push(("path", edit(&|c| c.path = path("src/other.rs"))));
    variants.push(("delete", edit(&|c| c.state = None)));
    let mut v = base.clone();
    v.changes = ChangeList::default();
    variants.push(("empty changes", v));

    let base_hash = record(base).hash();
    let mut seen = HashSet::from([base_hash]);
    for (what, fields) in variants {
        assert!(
            seen.insert(record(fields).hash()),
            "{what} did not change the hash"
        );
    }
}

#[test]
fn the_hash_ignores_the_root_and_the_order_sessions_were_given_in() {
    let mut a = record(fields(1, None));
    let hash = a.hash();
    let encoded = a.encode();
    a.set_root(node_id(7));
    assert_eq!(a.hash(), hash);
    assert_ne!(a.encode(), encoded, "the root is recorded, just not hashed");
    let mut f = fields(1, None);
    let (x, y) = (
        SessionRecordId::from_bytes([1; 32]),
        SessionRecordId::from_bytes([2; 32]),
    );
    f.sessions = vec![y, x, y];
    let b = record(f.clone());
    f.sessions = vec![x, y];
    assert_eq!(b.hash(), record(f).hash());
    assert_eq!(b.sessions(), [x, y]);
}

#[test]
fn records_round_trip_and_only_canonical_bytes_decode() {
    let mut with_root = record(fields(3, Some(VersionHash::from_bytes([7; 32]))));
    with_root.set_root(node_id(4));
    for r in [record(fields(1, None)), with_root] {
        let bytes = r.encode();
        let back = VersionRecord::decode(&bytes).unwrap();
        assert_eq!(back, r);
        assert_eq!(back.hash(), r.hash());
        for cut in 0..bytes.len() {
            assert!(
                VersionRecord::decode(&bytes[..cut]).is_err(),
                "cut at {cut}"
            );
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(VersionRecord::decode(&trailing).is_err());
        // Any single-bit change either fails or is a different, re-encodable record.
        for i in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[i] ^= 0x10;
            if let Ok(other) = VersionRecord::decode(&flipped) {
                assert_eq!(other.encode(), flipped, "byte {i}");
            }
        }
    }
    let bytes = record(fields(1, None)).encode();
    let at = 16 + 1 + 8;
    let mut flag = bytes.clone();
    flag[at] = 2;
    assert!(VersionRecord::decode(&flag).is_err(), "presence flag 2");
    let mut status = bytes.clone();
    *status.last_mut().unwrap() = 1;
    assert!(
        VersionRecord::decode(&status).is_err(),
        "unknown check status"
    );
    let mut format = bytes.clone();
    format[16] = 2;
    assert!(VersionRecord::decode(&format).is_err());
    let mut number = bytes.clone();
    number[16 + 1 + 7] = 2;
    assert!(
        VersionRecord::decode(&number).is_err(),
        "version 2 without a previous hash"
    );
}

#[test]
fn records_refuse_broken_chain_fields_and_bad_publishers() {
    assert!(VersionRecord::new(fields(0, None)).is_err());
    assert!(VersionRecord::new(fields(1, Some(VersionHash::from_bytes([1; 32])))).is_err());
    assert!(VersionRecord::new(fields(2, None)).is_err());
    for bad in ["", "a\nb", &"x".repeat(256)] {
        assert!(Publisher::parse(bad).is_err(), "{bad:?}");
    }
    assert!(Publisher::parse(&"x".repeat(255)).is_ok());
    // Unsorted sessions in the bytes.
    let mut f = fields(1, None);
    f.sessions = vec![
        SessionRecordId::from_bytes([1; 32]),
        SessionRecordId::from_bytes([2; 32]),
    ];
    let mut bytes = record(f).encode();
    let first = bytes.windows(32).position(|w| w == [1; 32]).unwrap();
    bytes[first..first + 32].copy_from_slice(&[3; 32]);
    assert!(VersionRecord::decode(&bytes).is_err());
}

/// A chain of five versions with their roots built.
fn chain(store: &MemoryStore) -> Vec<VersionRecord> {
    let tree = Tree::new(store);
    let mut records: Vec<VersionRecord> = Vec::new();
    let mut root = empty_root();
    for number in 1..=5 {
        let previous = records.last().map(VersionRecord::hash);
        let mut r = record(fields(number, previous));
        root = r.verify_root(&tree, root).unwrap();
        r.set_root(root);
        records.push(r);
    }
    records
}

#[test]
fn a_chain_verifies_and_any_tampering_is_caught() {
    let store = MemoryStore::new();
    let records = chain(&store);
    let tip = verify_chain(&records, None).unwrap().unwrap();
    assert_eq!(tip, (5, records[4].hash()));
    // Resuming from a known point.
    assert_eq!(
        verify_chain(&records[3..], Some((3, records[2].hash()))).unwrap(),
        Some(tip)
    );

    // Rewriting version 3 (another publisher) breaks the link from 4.
    let mut rewritten = records.clone();
    let mut f = fields(3, Some(records[1].hash()));
    f.publisher = Publisher::parse("mallory").unwrap();
    rewritten[2] = record(f);
    assert!(matches!(
        verify_chain(&rewritten, None),
        Err(Error::Corrupt(_))
    ));
    // A rewritten tail is caught against the tip the client already trusts.
    assert!(
        rewritten[2]
            .verify_follows(Some((2, records[1].hash())))
            .is_ok()
    );
    assert_ne!(rewritten[2].hash(), records[2].hash());

    assert!(
        records[1]
            .verify_follows(Some((u64::MAX, records[0].hash())))
            .is_err()
    );
    let mut dropped = records.clone();
    dropped.remove(2);
    assert!(verify_chain(&dropped, None).is_err(), "a gap");
    let mut swapped = records.clone();
    swapped.swap(1, 2);
    assert!(verify_chain(&swapped, None).is_err(), "out of order");
    assert!(
        verify_chain(&records[1..], None).is_err(),
        "must start at 1"
    );
    assert!(
        records[1]
            .verify_follows(Some((1, VersionHash::from_bytes([0; 32]))))
            .is_err()
    );
}

#[test]
fn a_root_must_derive_from_the_previous_root_and_the_changes() {
    let store = MemoryStore::new();
    let records = chain(&store);
    let tree = Tree::new(&store);
    let mut root = empty_root();
    for r in &records {
        root = r.verify_root(&tree, root).unwrap();
        assert_eq!(Some(root), r.root());
    }
    assert_eq!(tree.files(root).unwrap().len(), 5);
    // A stated root that is not what the changes derive.
    let mut wrong = records[2].clone();
    wrong.set_root(records[1].root().unwrap());
    assert!(matches!(
        wrong.verify_root(&tree, records[1].root().unwrap()),
        Err(Error::Corrupt(_))
    ));
    // Derived from the wrong previous root.
    assert!(records[2].verify_root(&tree, empty_root()).is_err());
    // A version whose tree is not built yet: the client derives it itself.
    let mut unbuilt = record(fields(3, Some(records[1].hash())));
    assert_eq!(unbuilt.root(), None);
    let derived = unbuilt
        .verify_root(&tree, records[1].root().unwrap())
        .unwrap();
    unbuilt.set_root(derived);
    assert_eq!(unbuilt, records[2]);
}
