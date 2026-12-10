//! Proof-gate numbers for the core model (vcs.md section 13): chunking throughput, chunk churn
//! after a small edit, and prolly-tree build, apply and diff cost at 1M entries. Run in release
//! by tools/vcs-probes/model.sh; prints `name key=value ...` lines.

use std::{collections::HashSet, time::Instant};

use javelin_model::{
    Change, ChangeList, Chunker, ContentId, ContentLayout, FileState, MemoryStore, Mode, Node,
    NodeId, NodeStore, RepoPath, Tree,
};

const MIB: usize = 1024 * 1024;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

fn chunk(bytes: &[u8]) -> ContentLayout {
    let mut chunker = Chunker::new();
    for piece in bytes.chunks(MIB) {
        chunker.update(piece);
    }
    chunker.finish().layout
}

fn chunk_ids(layout: &ContentLayout) -> Vec<ContentId> {
    match layout {
        ContentLayout::Chunked(list) => list.chunks().iter().map(|c| c.id).collect(),
        ContentLayout::Whole { id, .. } => vec![*id],
    }
}

fn file(seed: u64) -> FileState {
    FileState {
        content: ContentId::of(&seed.to_be_bytes()),
        mode: Mode::File,
        size: seed % 100_000,
    }
}

fn ms(start: Instant) -> String {
    format!("{:.2}", start.elapsed().as_secs_f64() * 1000.0)
}

fn levels(store: &MemoryStore, root: NodeId) -> u8 {
    Node::decode(&store.get(&root).unwrap().unwrap())
        .unwrap()
        .level()
        + 1
}

fn chunking() {
    let data = Rng(1).bytes(256 * MIB);
    let start = Instant::now();
    let layout = chunk(&data);
    let secs = start.elapsed().as_secs_f64();
    let count = chunk_ids(&layout).len();
    println!(
        "chunk_throughput bytes={} chunks={count} mean_chunk={} mb_per_s={:.0}",
        data.len(),
        data.len() / count,
        data.len() as f64 / 1e6 / secs
    );
    let start = Instant::now();
    let _ = ContentId::of(&data);
    let sha = data.len() as f64 / 1e6 / start.elapsed().as_secs_f64();
    println!("sha256_alone mb_per_s={sha:.0}");

    let original = Rng(2).bytes(64 * MIB);
    let before: HashSet<ContentId> = chunk_ids(&chunk(&original)).into_iter().collect();
    for offset in [1_000usize, 10 * MIB, 63 * MIB] {
        let mut edited = original.clone();
        edited.insert(offset, 0x42);
        let after = chunk_ids(&chunk(&edited));
        let changed = after.iter().filter(|id| !before.contains(id)).count();
        println!(
            "chunks_after_1_byte_insert file_bytes={} offset={offset} chunks={} changed={changed}",
            original.len(),
            after.len()
        );
    }
}

fn flat_path(i: u64) -> RepoPath {
    RepoPath::parse(&format!("file-{i:07}.ts")).unwrap()
}

fn nested_path(i: u64) -> RepoPath {
    // 1M files over 4 folder levels: 20 packages, 50 folders, 10 subfolders, 100 files.
    RepoPath::parse(&format!(
        "pkg{}/src/dir{}/sub{}/file{i}.ts",
        i % 20,
        (i / 20) % 50,
        (i / 1000) % 10
    ))
    .unwrap()
}

fn trees(shape: &str, path: fn(u64) -> RepoPath) {
    const N: u64 = 1_000_000;
    let store = MemoryStore::new();
    let tree = Tree::new(&store);
    let files: Vec<(RepoPath, FileState)> = (0..N).map(|i| (path(i), file(i))).collect();
    let start = Instant::now();
    let root = tree.build(files.clone()).unwrap();
    println!(
        "tree_build shape={shape} entries={N} nodes={} root_levels={} ms={}",
        store.len(),
        levels(&store, root),
        ms(start)
    );

    for (what, change) in [("edit", Some(file(u64::MAX))), ("delete", None)] {
        let changes = ChangeList::new([Change {
            path: path(N / 2 + 1),
            state: change,
        }])
        .unwrap();
        store.reset_counts();
        let start = Instant::now();
        tree.apply(root, &changes).unwrap();
        println!(
            "tree_one_change shape={shape} entries={N} change={what} nodes_written={} nodes_read={} ms={}",
            store.writes(),
            store.reads(),
            ms(start)
        );
    }
    let insert = ChangeList::new([Change {
        path: RepoPath::parse(&format!("{}x", path(N / 3))).unwrap(),
        state: Some(file(7)),
    }])
    .unwrap();
    store.reset_counts();
    let start = Instant::now();
    tree.apply(root, &insert).unwrap();
    println!(
        "tree_one_change shape={shape} entries={N} change=insert nodes_written={} nodes_read={} ms={}",
        store.writes(),
        store.reads(),
        ms(start)
    );

    let mut rng = Rng(3);
    let changes = ChangeList::new((0..100).map(|_| Change {
        path: path(rng.next() % N),
        state: Some(file(rng.next())),
    }))
    .unwrap();
    let other = tree.apply(root, &changes).unwrap();
    store.reset_counts();
    let start = Instant::now();
    let diff = tree.diff(root, other).unwrap();
    println!(
        "tree_diff shape={shape} entries={N} differing_paths={} nodes_read={} ms={}",
        diff.len(),
        store.reads(),
        ms(start)
    );
    assert_eq!(diff, changes);
}

fn main() {
    chunking();
    trees("flat", flat_path);
    trees("nested", nested_path);
}
