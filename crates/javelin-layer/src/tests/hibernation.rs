//! Hibernate then reopen, with ignored and local files and a write into the stub.

use std::{
    fs,
    path::PathBuf,
    time::{Duration, SystemTime},
};

use javelin_capture::Checkpoint;
use javelin_log::{LogReader, PathState};
use javelin_machine::{LayerState, Scope};
use javelin_sender::Interactive;

use super::support::*;
use crate::{Hibernation, Reopen, Shape};

/// Past the 15-minute quiet window.
pub fn later() -> SystemTime {
    SystemTime::now() + Duration::from_secs(20 * 60)
}

/// A Layer with a saved change, a repo-ignored log, a default-ignored `.env` and a dependency
/// tree, checkpointed and on the node: ready to hibernate.
pub fn idle_layer(fx: &Fixture) -> javelin_model::LayerId {
    let id = fx.layer(Scope::full());
    let edited = fx.write(&id, "src/lib.rs", b"pub fn edited() {}\n");
    let rules = fx.write(&id, ".javelinignore", b"*.log\n");
    fx.write(&id, "debug.log", b"ignored by the repo's rules");
    fx.write(&id, ".env", b"SECRET=local-only");
    fx.write(
        &id,
        "node_modules/left-pad/index.js",
        b"module.exports = 1;",
    );
    fx.runtime.hook(&id, &[edited, rules]).unwrap();
    let Checkpoint::Complete { .. } = fx.runtime.checkpoint(&id, None).unwrap() else {
        panic!("the checkpoint did not complete");
    };
    assert_eq!(
        fx.sync(),
        Interactive::Done {
            layers: 1,
            publishes: 0
        }
    );
    id
}

pub fn base_files() -> Vec<BaseFile> {
    vec![
        text("README.md", "# readme\n"),
        text("src/lib.rs", "pub fn base() {}\n"),
        text("src/util/mod.rs", "// util\n"),
    ]
}

#[test]
fn hibernate_then_reopen_restores_ignored_and_local_files_and_hands_back_a_stub_write() {
    let fx = Fixture::new(&base_files());
    let id = idle_layer(&fx);
    let before = snapshot(&fx.folder(&id));
    assert!(before.contains_key(".env") && before.contains_key("debug.log"));

    // Not idle yet by the clock: refused, nothing changed.
    let Hibernation::Ineligible(reasons) = fx.runtime.hibernate(&id, SystemTime::now()).unwrap()
    else {
        panic!("a Layer written a moment ago hibernated");
    };
    assert!(!reasons.is_empty());

    let Hibernation::Hibernated { stashed, .. } = fx.runtime.hibernate(&id, later()).unwrap()
    else {
        panic!("the Layer did not hibernate");
    };
    let stashed: Vec<String> = stashed.iter().map(|p| p.display().to_string()).collect();
    for kept in [".env", "debug.log", "node_modules"] {
        assert!(
            stashed.iter().any(|p| p == kept),
            "{kept} not stashed: {stashed:?}"
        );
    }
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(status.shape, Shape::Hibernated);
    assert_eq!(
        fx.runtime.repo().layer(&id).unwrap().state,
        LayerState::Hibernated
    );
    // Only the stub and its marker are left in the folder.
    assert!(snapshot(&fx.folder(&id)).is_empty());

    // The trash item drains with the byte check and gives its entries back.
    let used_before = fx.machine.budget().record().unwrap().used();
    let report = fx.runtime.drain_trash().unwrap();
    assert_eq!(report.retired.len(), 1, "{report:?}");
    assert!(report.stashed.is_empty(), "{report:?}");
    assert!(fx.machine.budget().record().unwrap().used() < used_before);

    // A tool writes into the stub while the Layer sleeps.
    fs::write(fx.folder(&id).join("from-the-stub.txt"), b"handed back").unwrap();

    let Reopen::Reopened { handed_back, .. } = fx.runtime.reopen(&id).unwrap() else {
        panic!("the Layer did not reopen");
    };
    assert_eq!(handed_back, [PathBuf::from("from-the-stub.txt")]);
    let mut expected = before.clone();
    expected.insert(
        "from-the-stub.txt".into(),
        (b"handed back".to_vec(), javelin_model::Mode::File),
    );
    assert_eq!(snapshot(&fx.folder(&id)), expected);
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(status.shape, Shape::Full);
    // The handed-back write is saved.
    let mut reader = LogReader::open(fx.runtime.paths(&id).log_dir()).unwrap();
    let state = reader.state().unwrap();
    assert!(matches!(
        state.paths.get(&p("from-the-stub.txt")),
        Some(PathState::Saved { .. })
    ));
    assert!(status.budget.used <= status.budget.total);
}
