//! Seeds a machine root with one repo whose base is a folder's files, for trying `javelin
//! core` by hand before the node can serve a base: `cargo run -p javelin-agent --example
//! seed_base -- <root> <repo> <folder> [<mock node folder>]`. The root is made if missing.
//! With a mock node folder, the node's World is told it already holds that base as version 1,
//! so `javelin core publish --node mock:<folder>` makes version 2.

use std::{env, fs, path::Path};

use javelin_layer::Runtime;
use javelin_machine::{Change, Machine, MemoryContent, RepoName};
use javelin_model::{Mode, RepoPath};
use javelin_sender::mock::MockNode;

fn walk(dir: &Path, prefix: &str, content: &mut MemoryContent, out: &mut Vec<Change>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read the folder")
        .flatten()
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().into_string().expect("UTF-8 names");
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let meta = fs::symlink_metadata(entry.path()).expect("stat");
        if meta.is_dir() {
            walk(&entry.path(), &rel, content, out);
        } else if meta.is_file() {
            let bytes = fs::read(entry.path()).expect("read a file");
            out.push(Change::Put {
                path: RepoPath::parse(&rel).expect("a repo path"),
                content: content.put(bytes),
                mode: Mode::File,
            });
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let (root, repo, folder, node) = match args.as_slice() {
        [root, repo, folder] => (root, repo, folder, None),
        [root, repo, folder, node] => (root, repo, folder, Some(node)),
        _ => {
            eprintln!("usage: seed_base <root> <repo> <folder> [<mock node folder>]");
            std::process::exit(2);
        }
    };
    let machine = Machine::init(root).expect("init the root");
    let runtime = Runtime::new(&machine, &RepoName::parse(repo).expect("a repo name"))
        .expect("open the repo");
    let mut content = MemoryContent::default();
    let mut changes = Vec::new();
    walk(Path::new(folder), "", &mut content, &mut changes);
    let mut trash = runtime.trash().clone();
    runtime
        .repo()
        .bases()
        .build(1, &changes, &content, &mut trash)
        .expect("build base 1");
    if let Some(node) = node {
        let node = MockNode::in_folder(node).expect("open the mock node");
        node.set_head(1).expect("the World holds version 1");
        let held: Vec<_> = changes
            .iter()
            .filter_map(|change| match change {
                Change::Put { content, .. } => Some(*content),
                _ => None,
            })
            .collect();
        node.hold_contents(&held).expect("the base's contents");
    }
    println!("base 1 of {repo}: {} files", changes.len());
}
