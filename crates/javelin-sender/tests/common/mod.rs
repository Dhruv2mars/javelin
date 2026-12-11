//! Shared test setup: one root folder in the sender harness's layout, the fake log and a node.
#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use javelin_model::{ContentId, DeviceId, LayerId};
use javelin_sender::{
    Clock, ManualClock, Node, OneNode, Parts, QueueFolder, SenderPaths, fake::FolderLogs,
};

pub fn paths(root: &Path) -> SenderPaths {
    SenderPaths {
        queue: root.join("queue"),
        unsendable: root.join("unsendable"),
        lock: root.join("sender.lock"),
        wake: root.join("wake.sock"),
        limits: root.join("limits.json"),
        heartbeat: root.join("heartbeat"),
    }
}

/// The harness binary's device for a root.
pub fn harness_device(root: &Path) -> DeviceId {
    let hash = ContentId::of(root.as_os_str().as_encoded_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash.as_bytes()[..16]);
    DeviceId::from_bytes(bytes)
}

pub struct Machine {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub logs: Arc<FolderLogs>,
    pub queue: QueueFolder,
    pub clock: Arc<ManualClock>,
}

impl Machine {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Canonical, so the harness and the test agree on the root (and the device).
        let root = dir.path().canonicalize().unwrap();
        let logs = Arc::new(FolderLogs::new(root.join("logs")).unwrap());
        let queue = paths(&root).queue_folder();
        Self {
            dir,
            root,
            logs,
            queue,
            clock: Arc::new(ManualClock::new()),
        }
    }

    pub fn paths(&self) -> SenderPaths {
        paths(&self.root)
    }

    pub fn layer(&self) -> LayerId {
        let layer = LayerId::generate().unwrap();
        self.logs.create(layer).unwrap();
        layer
    }

    pub fn parts(&self, node: Arc<dyn Node>) -> Parts {
        let clock: Arc<dyn Clock> = self.clock.clone();
        Parts {
            paths: self.paths(),
            logs: self.logs.clone(),
            nodes: Arc::new(OneNode::new("repo", node)),
            device: harness_device(&self.root),
            clock,
        }
    }
}

/// Waits for a condition another thread or process makes true. The deadline is a hang guard,
/// not a timing assumption: the condition is checked, never slept on.
pub fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}
