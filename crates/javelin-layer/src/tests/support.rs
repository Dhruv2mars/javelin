//! The fixture every runtime test uses: a machine in a temporary folder, one repo with a base,
//! the real sender parts wired to the mock node, and a child-process runner for kill tests.
#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    sync::Arc,
};

use javelin_machine::{
    Change, CreateOptions, Machine, MemoryContent, RepoName, Scope, Tier,
    trash::Trash as TrashQueue,
};
use javelin_model::{DeviceId, LayerId, Mode, RepoPath};
use javelin_sender::{
    Interactive, ManualClock, OneNode, Parts, Settings as SenderSettings, mock::MockNode,
    sync_interactive,
};

use crate::{MachineLogs, Runtime, sender_paths};

pub fn p(path: &str) -> RepoPath {
    RepoPath::parse(path).unwrap()
}

/// One file of a base: path, bytes, mode.
pub type BaseFile = (&'static str, Vec<u8>, Mode);

pub fn text(path: &'static str, body: &str) -> BaseFile {
    (path, body.as_bytes().to_vec(), Mode::File)
}

/// A Layer holding everything under the top-level names `tops`: full where the volume clones.
/// Where it can't (ext4, HFS+), a full Layer is refused by design, so there it is the sparse
/// scope that names them all.
pub fn whole_scope(machine: &Machine, tops: &[&str]) -> Scope {
    match machine.volume().tier() {
        Tier::Clone => Scope::full(),
        Tier::SparseOnly => Scope::sparse(tops.iter().map(|top| p(top))),
    }
}

pub struct Fixture {
    /// The top-level names of the base.
    pub tops: Vec<&'static str>,
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub machine: Machine,
    pub runtime: Runtime,
    pub node: Arc<MockNode>,
}

pub fn repo_name() -> RepoName {
    RepoName::parse("repo").unwrap()
}

impl Fixture {
    /// A machine whose repo has base version 1 holding `files`.
    pub fn new(files: &[BaseFile]) -> Self {
        Self::with_node(files, None)
    }

    /// The same, with the mock node's state in a folder every process shares, so a child
    /// killed mid-call and the next command see one node.
    pub fn shared_node(files: &[BaseFile]) -> Self {
        Self::with_node(files, Some("node"))
    }

    fn with_node(files: &[BaseFile], folder: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("javelin");
        let machine = Machine::init(&root).unwrap();
        let runtime = Runtime::new(&machine, &repo_name()).unwrap();
        let mut content = MemoryContent::default();
        let changes: Vec<Change> = files
            .iter()
            .map(|(path, bytes, mode)| Change::Put {
                path: p(path),
                content: content.put(bytes.clone()),
                mode: *mode,
            })
            .collect();
        let mut trash = runtime.trash().clone();
        runtime
            .repo()
            .bases()
            .build(1, &changes, &content, &mut trash)
            .unwrap();
        let node = match folder {
            Some(name) => MockNode::in_folder(dir.path().join(name)).unwrap(),
            None => MockNode::in_memory(),
        };
        // The base built above is the World's version 1.
        node.set_head(1).unwrap();
        Self {
            tops: files
                .iter()
                .map(|(path, _, _)| path.split('/').next().unwrap_or(path))
                .collect(),
            dir,
            root,
            machine,
            runtime,
            node: Arc::new(node),
        }
    }

    /// Where a shared node keeps its state.
    pub fn node_dir(&self) -> PathBuf {
        self.dir.path().join("node")
    }

    /// A fresh runtime over the same machine, as a later process would open it.
    pub fn reopened(&self) -> Runtime {
        Runtime::new(&Machine::open(&self.root).unwrap(), &repo_name()).unwrap()
    }

    /// The whole base as one Layer, in the shape this volume allows (see [`whole_scope`]).
    pub fn whole(&self) -> Scope {
        whole_scope(&self.machine, &self.tops)
    }

    /// The shape status reports for [`Fixture::whole`] once it is on disk.
    pub fn whole_shape(&self) -> crate::Shape {
        match self.machine.volume().tier() {
            Tier::Clone => crate::Shape::Full,
            Tier::SparseOnly => crate::Shape::Sparse { not_on_disk: 0 },
        }
    }

    pub fn layer(&self, scope: Scope) -> LayerId {
        let created = self
            .runtime
            .create(CreateOptions {
                scope,
                ..CreateOptions::default()
            })
            .unwrap();
        self.runtime.materialize(&created.id).unwrap();
        created.id
    }

    pub fn folder(&self, id: &LayerId) -> PathBuf {
        self.runtime.paths(id).folder
    }

    pub fn write(&self, id: &LayerId, path: &str, bytes: &[u8]) -> PathBuf {
        let at = self.folder(id).join(path);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        // A file the clone shares with the base is replaced, never written through.
        let _ = fs::remove_file(&at);
        fs::write(&at, bytes).unwrap();
        at
    }

    pub fn parts(&self) -> Parts {
        parts_with(&self.machine, self.node.clone())
    }

    /// `javelin sync`: everything queued now goes to the node.
    pub fn sync(&self) -> Interactive {
        sync_interactive(&self.parts(), &SenderSettings::default()).unwrap()
    }

    pub fn trash(&self) -> &TrashQueue {
        self.runtime.trash()
    }
}

/// The sender's parts for a machine and a node, as every command builds them.
pub fn parts_with(machine: &Machine, node: Arc<MockNode>) -> Parts {
    Parts {
        paths: sender_paths(machine.layout()),
        logs: Arc::new(MachineLogs::new(machine.layout().clone())),
        nodes: Arc::new(OneNode::new("repo", node)),
        device: DeviceId::from_bytes([7; 16]),
        clock: Arc::new(ManualClock::new()),
    }
}

/// Copies a folder tree (a log, to stand for what a crash left of it).
pub fn copy_tree(from: &Path, to: &Path) {
    let _ = fs::remove_dir_all(to);
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Every Publish request the node received, decoded.
pub fn received(node: &MockNode) -> Vec<javelin_sender::PublishRequest> {
    node.received_publishes()
        .unwrap()
        .iter()
        .map(|bytes| serde_json::from_slice(bytes).unwrap())
        .collect()
}

/// The node never saw two different requests under one action ID.
pub fn one_request_per_action(node: &MockNode) {
    let mut seen: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for bytes in node.received_publishes().unwrap() {
        let request: javelin_sender::PublishRequest = serde_json::from_slice(&bytes).unwrap();
        let first = seen
            .entry(request.action.to_string())
            .or_insert(bytes.clone());
        assert_eq!(
            *first, bytes,
            "two different requests under {}",
            request.action
        );
    }
}

/// What a folder holds at every tracked path, ignoring Javelin's own control folder: the
/// bytes of each file (a link's target) and its mode.
pub fn snapshot(folder: &Path) -> BTreeMap<String, (Vec<u8>, Mode)> {
    let mut out = BTreeMap::new();
    let mut pending = vec![(folder.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            if prefix.is_empty()
                && (name == ".javelin" || name == javelin_machine::hibernate::MARKER)
            {
                continue;
            }
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            if meta.file_type().is_symlink() {
                let target = fs::read_link(entry.path()).unwrap();
                out.insert(
                    rel,
                    (target.into_os_string().into_encoded_bytes(), Mode::Symlink),
                );
            } else if meta.is_dir() {
                pending.push((entry.path(), rel));
            } else {
                let mode = if executable(&meta) {
                    Mode::Executable
                } else {
                    Mode::File
                };
                out.insert(rel, (fs::read(entry.path()).unwrap(), mode));
            }
        }
    }
    out
}

fn executable(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// Bytes no compressor or chunk boundary lines up by accident.
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

pub const ROLE: &str = "JAVELIN_LAYER_TEST_ROLE";

/// Runs one test of this binary as a child process with `env` set, and waits for it.
pub fn run_child(test: &str, env: &[(&str, String)]) -> ExitStatus {
    let mut command = Command::new(env::current_exe().unwrap());
    command.args([test, "--exact", "--nocapture", "--test-threads=1"]);
    for (name, value) in env {
        command.env(name, value);
    }
    command.status().unwrap()
}

#[cfg(unix)]
pub fn killed(status: ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    status.signal() == Some(libc::SIGKILL)
}
