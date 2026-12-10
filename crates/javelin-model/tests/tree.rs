//! Prolly-tree folders and change lists: one tree per state, incremental work bounded by the
//! change, diffs bounded by the difference, every read verified, and section 9's reference
//! state.

mod common;

use std::collections::BTreeMap;

use common::{Rng, file, path};
use javelin_model::{
    Change, ChangeList, Entry, Error, FileState, MemoryStore, Mode, Node, NodeId, NodeStore,
    RepoPath, Tree, empty_root,
};

type State = BTreeMap<RepoPath, FileState>;

fn set(p: &str, state: FileState) -> Change {
    Change {
        path: path(p),
        state: Some(state),
    }
}

fn delete(p: &str) -> Change {
    Change {
        path: path(p),
        state: None,
    }
}

fn list(changes: impl IntoIterator<Item = Change>) -> ChangeList {
    ChangeList::new(changes).unwrap()
}

/// What a change list does to a plain map: the model the tree must match.
fn apply_model(state: &mut State, changes: &ChangeList) {
    for change in changes.changes() {
        match change.state {
            Some(file) => state.insert(change.path.clone(), file),
            None => state.remove(&change.path),
        };
    }
}

fn model_diff(from: &State, to: &State) -> ChangeList {
    let mut changes = Vec::new();
    for (path, file) in to {
        if from.get(path) != Some(file) {
            changes.push(Change {
                path: path.clone(),
                state: Some(*file),
            });
        }
    }
    for path in from.keys().filter(|p| !to.contains_key(*p)) {
        changes.push(Change {
            path: path.clone(),
            state: None,
        });
    }
    ChangeList::new(changes).unwrap()
}

/// A random path in a small namespace, so paths collide, nest and get replaced. Names
/// include `-` so path byte order and folder order differ.
fn random_path(rng: &mut Rng) -> String {
    let depth = 1 + rng.below(4);
    (0..depth)
        .map(|_| {
            let names = ["a", "a-b", "b", "c.rs", "d", "e_f", "g"];
            format!("{}{}", names[rng.below(7) as usize], rng.below(6))
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Random valid changes to `state`: edits, deletes and adds, with adds that would put a file
/// inside a file, or a folder at a file, dropped.
fn random_changes(rng: &mut Rng, state: &State, count: usize) -> ChangeList {
    let mut next = state.clone();
    let mut changes: BTreeMap<RepoPath, Option<FileState>> = BTreeMap::new();
    let existing: Vec<&RepoPath> = state.keys().collect();
    for _ in 0..count {
        if !existing.is_empty() && rng.chance(40) {
            let p = existing[rng.below(existing.len() as u64) as usize].clone();
            let new = if rng.chance(50) {
                None
            } else {
                Some(file(rng.next()))
            };
            let clash = new.is_some()
                && (next.keys().any(|k| p.contains(k) && *k != p)
                    || p.ancestors().any(|a| next.contains_key(&a)));
            if clash {
                continue;
            }
            match new {
                Some(f) => next.insert(p.clone(), f),
                None => next.remove(&p),
            };
            changes.insert(p, new);
        } else {
            let p = path(&random_path(rng));
            let blocked = p.ancestors().any(|a| next.contains_key(&a))
                || next.keys().any(|k| p.contains(k) && *k != p);
            if !blocked {
                let f = file(rng.next());
                next.insert(p.clone(), f);
                changes.insert(p, Some(f));
            }
        }
    }
    // Keep only what still differs, so deletes of files re-added are not lost.
    let changes: Vec<Change> = changes
        .into_keys()
        .map(|path| {
            let state = next.get(&path).copied();
            Change { path, state }
        })
        .collect();
    ChangeList::new(changes).unwrap()
}

fn build(store: &MemoryStore, state: &State) -> NodeId {
    Tree::new(store)
        .build(state.iter().map(|(p, f)| (p.clone(), *f)))
        .unwrap()
}

#[test]
fn build_lookup_list_and_walk() {
    let store = MemoryStore::new();
    let tree = Tree::new(&store);
    assert_eq!(tree.build([]).unwrap(), empty_root());
    assert_eq!(tree.files(empty_root()).unwrap(), State::new());
    let state: State = [
        ("README.md", file(1)),
        ("src/main.rs", file(2)),
        ("src/a-b.rs", file(3)),
        ("src/a/x.rs", file(4)),
        ("bin/run", file(7)),
    ]
    .into_iter()
    .map(|(p, f)| (path(p), f))
    .collect();
    let root = build(&store, &state);
    assert_eq!(tree.files(root).unwrap(), state);
    assert_eq!(
        tree.lookup(root, &path("src/a/x.rs")).unwrap(),
        Some(Entry::File(file(4)))
    );
    assert_eq!(tree.lookup(root, &path("src/nope")).unwrap(), None);
    assert_eq!(tree.lookup(root, &path("README.md/x")).unwrap(), None);
    let Some(Entry::Folder(src)) = tree.lookup(root, &path("src")).unwrap() else {
        panic!("src is a folder");
    };
    let names: Vec<String> = tree
        .list(src)
        .unwrap()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, ["a", "a-b.rs", "main.rs"]);
    // Walk goes folder by folder: a/x.rs before a-b.rs.
    let mut walked = Vec::new();
    tree.walk(root, |p, _| {
        walked.push(p.to_string());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        walked,
        [
            "README.md",
            "bin/run",
            "src/a/x.rs",
            "src/a-b.rs",
            "src/main.rs"
        ]
    );
    assert!(
        tree.build([(path("a"), file(1)), (path("a/b"), file(2))])
            .is_err()
    );
    assert!(
        tree.build([(path("a"), file(1)), (path("a"), file(2))])
            .is_err()
    );
}

#[test]
fn the_tree_for_a_state_is_the_same_whatever_the_edit_history() {
    for seed in 0..6 {
        let mut rng = Rng::new(100 + seed);
        let mut target = State::new();
        while target.len() < 1_500 {
            let p = path(&random_path(&mut rng));
            let blocked = p.ancestors().any(|a| target.contains_key(&a))
                || target.keys().any(|k| p.contains(k));
            if !blocked {
                target.insert(p, file(rng.next()));
            }
        }
        let store = MemoryStore::new();
        let tree = Tree::new(&store);
        let expected = build(&store, &target);
        // Reach the same state by a random route: add in shuffled batches, with decoys and
        // wrong contents that later batches fix.
        let mut paths: Vec<&RepoPath> = target.keys().collect();
        for i in (1..paths.len()).rev() {
            paths.swap(i, rng.below(i as u64 + 1) as usize);
        }
        let mut root = empty_root();
        let mut current = State::new();
        for batch in paths.chunks(97) {
            let changes = list(batch.iter().map(|p| Change {
                path: (*p).clone(),
                state: Some(if rng.chance(20) {
                    file(rng.next())
                } else {
                    target[*p]
                }),
            }));
            root = tree.apply(root, &changes).unwrap();
            apply_model(&mut current, &changes);
        }
        let fix = model_diff(&current, &target);
        root = tree.apply(root, &fix).unwrap();
        assert_eq!(root, expected, "seed {seed}");
    }
}

#[test]
fn incremental_apply_equals_a_build_and_diff_matches_the_model() {
    for seed in 0..8 {
        let mut rng = Rng::new(200 + seed);
        let store = MemoryStore::new();
        let tree = Tree::new(&store);
        let mut state = State::new();
        let mut root = empty_root();
        let mut history = vec![(root, state.clone())];
        for step in 0..25 {
            let count = 1 + rng.below(200) as usize;
            let changes = random_changes(&mut rng, &state, count);
            root = tree.apply(root, &changes).unwrap();
            apply_model(&mut state, &changes);
            assert_eq!(root, build(&store, &state), "seed {seed} step {step}");
            history.push((root, state.clone()));
        }
        assert_eq!(tree.files(root).unwrap(), state);
        for _ in 0..10 {
            let (a, sa) = &history[rng.below(history.len() as u64) as usize];
            let (b, sb) = &history[rng.below(history.len() as u64) as usize];
            let diff = tree.diff(*a, *b).unwrap();
            assert_eq!(diff, model_diff(sa, sb), "seed {seed}");
            assert_eq!(tree.apply(*a, &diff).unwrap(), *b, "seed {seed}");
        }
    }
}

/// A flat folder of `n` files, as a store and a root.
fn flat(n: u64) -> (MemoryStore, NodeId, State) {
    let store = MemoryStore::new();
    let state: State = (0..n)
        .map(|i| (path(&format!("file-{i:07}.ts")), file(i)))
        .collect();
    let root = build(&store, &state);
    (store, root, state)
}

/// Levels of the folder tree at `root`.
fn levels(store: &MemoryStore, root: NodeId) -> u64 {
    let bytes = store.get(&root).unwrap().unwrap();
    u64::from(Node::decode(&bytes).unwrap().level()) + 1
}

#[test]
fn one_change_in_a_100k_entry_folder_rewrites_only_its_ancestors() {
    let (store, root, _) = flat(100_000);
    let tree = Tree::new(&store);
    let levels = levels(&store, root);
    assert!((3..=5).contains(&levels), "{levels} levels");
    let cases = [
        ("edit", list([set("file-0050000.ts", file(1 << 40))])),
        ("insert", list([set("file-0050000.tsx", file(5))])),
        ("delete", list([delete("file-0050000.ts")])),
    ];
    for (what, changes) in cases {
        store.reset_counts();
        let next = tree.apply(root, &changes).unwrap();
        // An edit rewrites one node per level; an insert or delete may re-cut a neighbour.
        let bound = if what == "edit" {
            levels
        } else {
            2 * levels + 1
        };
        assert!(
            store.writes() <= bound,
            "{what}: {} nodes written, {levels} levels",
            store.writes()
        );
        assert!(
            store.reads() <= 2 * levels + 2,
            "{what}: {} reads",
            store.reads()
        );
        assert_ne!(next, root);
    }
}

#[test]
fn one_change_deep_in_a_nested_100k_tree_rewrites_one_path_of_nodes() {
    let store = MemoryStore::new();
    let state: State = (0..100_000u64)
        .map(|i| {
            let p = format!("pkg{}/src/mod{}/file{}.rs", i % 50, (i / 50) % 40, i);
            (path(&p), file(i))
        })
        .collect();
    let root = build(&store, &state);
    let tree = Tree::new(&store);
    store.reset_counts();
    tree.apply(root, &list([set("pkg7/src/mod3/file7357.rs", file(9))]))
        .unwrap();
    // Four folders on the path (root, pkg7, src, mod3), each one or two levels high here.
    assert!(store.writes() <= 8, "{} nodes written", store.writes());
}

#[test]
fn diff_reads_only_the_subtrees_that_differ() {
    let (store, root, state) = flat(100_000);
    let tree = Tree::new(&store);
    let levels = levels(&store, root);
    let mut rng = Rng::new(9);
    let changes = list((0..10).map(|_| {
        let p = format!("file-{:07}.ts", rng.below(100_000));
        set(&p, file(rng.next() | 1 << 50))
    }));
    let other = tree.apply(root, &changes).unwrap();
    store.reset_counts();
    let diff = tree.diff(root, other).unwrap();
    assert_eq!(diff, changes);
    // Each changed entry costs at most one path of nodes on each side.
    let bound = 2 * levels * changes.len() as u64;
    assert!(
        store.reads() <= bound,
        "{} reads, bound {bound}",
        store.reads()
    );
    store.reset_counts();
    assert!(tree.diff(root, root).unwrap().is_empty());
    assert_eq!(store.reads(), 0);
    assert_eq!(state.len(), 100_000);
}

/// A store that hands back altered bytes for one node.
struct Tampered<'a> {
    inner: &'a MemoryStore,
    victim: NodeId,
    replace: Vec<u8>,
}

impl NodeStore for Tampered<'_> {
    fn get(&self, id: &NodeId) -> javelin_model::Result<Option<Vec<u8>>> {
        if *id == self.victim {
            return Ok(Some(self.replace.clone()));
        }
        self.inner.get(id)
    }
    fn put(&self, id: &NodeId, bytes: &[u8]) -> javelin_model::Result<()> {
        self.inner.put(id, bytes)
    }
}

#[test]
fn every_read_is_verified_against_its_id() {
    let (store, root, _) = flat(2_000);
    let good = store.get(&root).unwrap().unwrap();
    let mut flipped = good.clone();
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    let tampered = Tampered {
        inner: &store,
        victim: root,
        replace: flipped,
    };
    let tree = Tree::new(&tampered);
    assert!(matches!(
        tree.lookup(root, &path("file-0000001.ts")),
        Err(Error::Corrupt(_))
    ));
    assert!(matches!(tree.files(root), Err(Error::Corrupt(_))));
    assert!(matches!(
        tree.diff(empty_root(), root),
        Err(Error::Corrupt(_))
    ));
    let missing = MemoryStore::new();
    assert!(matches!(
        Tree::new(&missing).files(root),
        Err(Error::NotFound(_))
    ));
    // A subfolder pointing at the empty node is refused: folders are never empty.
    let store = MemoryStore::new();
    let fake = Node::decode(&forged_folder(empty_root())).unwrap();
    let bytes = fake.encode();
    let id = NodeId::of(&bytes);
    store.put(&id, &bytes).unwrap();
    assert!(matches!(
        Tree::new(&store).files(id),
        Err(Error::Corrupt(_))
    ));
}

/// The bytes of a root node holding one subfolder entry `x` pointing at `target`.
fn forged_folder(target: NodeId) -> Vec<u8> {
    let mut bytes = b"javelin-node\0".to_vec();
    bytes.extend([1, 0, 4, 0, 1, b'x']);
    bytes.extend(target.as_bytes());
    bytes
}

#[test]
fn nodes_decode_only_from_canonical_bytes() {
    let (store, root, _) = flat(3_000);
    let bytes = store.get(&root).unwrap().unwrap();
    let node = Node::decode(&bytes).unwrap();
    assert_eq!(node.encode(), bytes);
    assert!(node.references().count() >= 2);
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(Node::decode(&trailing).is_err());
    let mut domain = bytes.clone();
    domain[0] = b'J';
    assert!(Node::decode(&domain).is_err());
    let mut format = bytes.clone();
    format[13] = 2;
    assert!(Node::decode(&format).is_err());
    // A folder entry inside a node above level 0.
    let mut kind = bytes.clone();
    kind[15] = 4;
    assert!(Node::decode(&kind).is_err());
    // Names out of order.
    let mut leaf = b"javelin-node\0".to_vec();
    leaf.extend([1, 0]);
    for name in *b"ba" {
        leaf.extend([1, 0, 1, name]);
        leaf.extend([0; 32]);
    }
    assert!(Node::decode(&leaf).is_err());
    leaf.truncate(15 + 36);
    assert!(Node::decode(&leaf).is_ok());
    let mut bad_name = leaf.clone();
    bad_name[18] = b'/';
    assert!(Node::decode(&bad_name).is_err());
    let mut bad_mode = leaf.clone();
    bad_mode[15] = 9;
    assert!(Node::decode(&bad_mode).is_err());
}

/// Two children that each decode and hash correctly, but whose name ranges overlap: "b" could
/// live in either. A read that reaches the second child refuses the tree.
#[test]
fn children_with_overlapping_name_ranges_are_refused() {
    fn node(level: u8, items: &[(u8, &str, [u8; 32])]) -> Vec<u8> {
        let mut bytes = b"javelin-node\0".to_vec();
        bytes.extend([1, level]);
        for (kind, name, payload) in items {
            bytes.push(*kind);
            bytes.extend((name.len() as u16).to_be_bytes());
            bytes.extend(name.as_bytes());
            bytes.extend(payload);
        }
        bytes
    }
    let store = MemoryStore::new();
    let put = |bytes: Vec<u8>| {
        let id = NodeId::of(&bytes);
        store.put(&id, &bytes).unwrap();
        *id.as_bytes()
    };
    let left = put(node(0, &[(1, "a", [1; 32]), (1, "c", [2; 32])]));
    let right = put(node(0, &[(1, "b", [3; 32]), (1, "d", [4; 32])]));
    let root = NodeId::from_bytes(put(node(1, &[(0, "c", left), (0, "d", right)])));
    let tree = Tree::new(&store);
    assert!(matches!(tree.files(root), Err(Error::Corrupt(_))));
    assert!(matches!(
        tree.lookup(root, &path("d")),
        Err(Error::Corrupt(_))
    ));
    // The same overlap one level down: the right branch's own separator "d" is after "c", but
    // its first leaf starts at "b". A first child inherits its parent's bound.
    let branch = |last: &'static str, leaf| put(node(1, &[(0, last, leaf)]));
    let deep = NodeId::from_bytes(put(node(
        2,
        &[(0, "c", branch("c", left)), (0, "d", branch("d", right))],
    )));
    assert!(matches!(tree.files(deep), Err(Error::Corrupt(_))));
    assert!(matches!(
        tree.lookup(deep, &path("d")),
        Err(Error::Corrupt(_))
    ));
    let sound = tree.build([(path("a"), file(1))]).unwrap();
    assert!(matches!(tree.diff(sound, deep), Err(Error::Corrupt(_))));
}

#[test]
fn apply_refuses_folder_deletes_and_file_folder_clashes() {
    let store = MemoryStore::new();
    let tree = Tree::new(&store);
    let root = tree
        .build([(path("a/b"), file(1)), (path("c"), file(2))])
        .unwrap();
    assert!(matches!(
        tree.apply(root, &list([delete("a")])),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        tree.apply(root, &list([set("c/d", file(3))])),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        tree.apply(root, &list([set("a", file(3))])),
        Err(Error::Invalid(_))
    ));
    // A folder replaced by a file, and a file by a folder, in one list each.
    let swapped = tree
        .apply(root, &list([set("a", file(3)), delete("a/b")]))
        .unwrap();
    let back = tree
        .apply(swapped, &list([delete("a"), set("a/b", file(1))]))
        .unwrap();
    assert_eq!(back, root);
    // No-ops change nothing.
    assert_eq!(
        tree.apply(root, &list([delete("zz"), set("c", file(2))]))
            .unwrap(),
        root
    );
    assert_eq!(
        tree.apply(root, &list([delete("a/b"), delete("c")]))
            .unwrap(),
        empty_root()
    );
}

#[test]
fn change_lists_are_sorted_unique_and_never_put_a_file_and_folder_at_one_path() {
    let l = list([set("b", file(1)), delete("a/x"), set("a-b", file(2))]);
    let paths: Vec<&str> = l.changes().iter().map(|c| c.path.as_str()).collect();
    assert_eq!(paths, ["a-b", "a/x", "b"]);
    assert!(ChangeList::new([set("a", file(1)), delete("a")]).is_err());
    assert!(ChangeList::new([set("a", file(1)), set("a/b/c", file(2))]).is_err());
    assert!(ChangeList::new([set("a", file(1)), delete("a/b")]).is_ok());
    assert!(ChangeList::from_sorted(vec![set("b", file(1)), set("a", file(1))]).is_err());
    assert_eq!(l.get(&path("a/x")), Some(&delete("a/x")));
    assert_eq!(l.get(&path("a")), None);

    let encoded = l.encode();
    assert_eq!(ChangeList::decode(&encoded).unwrap(), l);
    for cut in 0..encoded.len() {
        assert!(ChangeList::decode(&encoded[..cut]).is_err(), "cut at {cut}");
    }
    let mut trailing = encoded.clone();
    trailing.push(0);
    assert!(ChangeList::decode(&trailing).is_err());
    // Swap the first two entries' order by re-encoding them reversed.
    let reversed = ChangeList::from_sorted(vec![delete("b"), delete("c")]).unwrap();
    let mut bytes = reversed.encode();
    let (one, two) = (
        bytes.iter().position(|&b| b == b'b').unwrap(),
        bytes.len() - 2,
    );
    bytes.swap(one, two);
    assert!(ChangeList::decode(&bytes).is_err());

    let json = serde_json::to_string(&l).unwrap();
    assert_eq!(serde_json::from_str::<ChangeList>(&json).unwrap(), l);
    let unsorted = r#"[{"path":"b","state":null},{"path":"a","state":null}]"#;
    assert!(serde_json::from_str::<ChangeList>(unsorted).is_err());
}

#[test]
fn the_publish_change_list_uses_the_reference_state_of_section_9() {
    let store = MemoryStore::new();
    let tree = Tree::new(&store);
    let content = |n| FileState {
        content: javelin_model::ContentId::of(&[n]),
        mode: Mode::File,
    };
    // V1 is the base B: x holds 1.
    let v1 = tree.build([(path("x"), content(1))]).unwrap();
    // The Layer publishes V2 from B: adds "new", sets x to 2.
    let own_v2 = list([set("new", content(9)), set("x", content(2))]);
    let v2 = tree.apply(v1, &own_v2).unwrap();
    let own = [(2, &own_v2)];

    // Still on base V1, the Layer deletes "new" and restores x to B's content.
    let current = tree.build([(path("x"), content(1))]).unwrap();
    let sent = tree.change_list(v1, 1, &own, current).unwrap();
    assert_eq!(sent, list([delete("new"), set("x", content(1))]));
    // Nothing touched since its Publish: nothing to send.
    assert!(tree.change_list(v1, 1, &own, v2).unwrap().is_empty());

    // After updating to V2 (now its base), a re-edit back to 1 is a change against V2.
    let sent = tree.change_list(v2, 2, &own, current).unwrap();
    assert_eq!(sent, list([delete("new"), set("x", content(1))]));
    let back = tree
        .build([(path("x"), content(2)), (path("new"), content(9))])
        .unwrap();
    assert!(tree.change_list(v2, 2, &own, back).unwrap().is_empty());
    assert!(
        tree.reference(v1, 1, &[(2, &own_v2), (2, &own_v2)])
            .is_err()
    );
}
