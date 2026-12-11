//! Kill tests: a child process runs one operation and is killed with SIGKILL at a named step
//! (this crate's points and the machine's), then the next call in a fresh process recovers.
//! Checked every time: no saved record lost, no file lost, the folder's contents as expected.

use std::{collections::BTreeMap, env, fs, path::PathBuf};

use javelin_capture::Checkpoint;
use javelin_log::{LogReader, PathState};
use javelin_machine::{Machine, Scope};
use javelin_model::{LayerId, Mode, Position};
use javelin_sender::Interactive;

use super::{
    hibernation::{base_files, idle_layer, later},
    outside::{assert_consistent, outside_fixture},
    support::*,
};
use crate::{Hibernation, Narrowed, Reopen, Runtime};

const CHILD: &str = "tests::kills::child_entry";

/// Without a role this does nothing; a kill test runs it as a child with one.
#[test]
fn child_entry() {
    let Ok(role) = env::var(ROLE) else { return };
    let var = |name: &str| env::var(name).unwrap();
    let runtime = Runtime::new(&Machine::open(var("ROOT")).unwrap(), &repo_name()).unwrap();
    let id = LayerId::parse(&var("LAYER")).unwrap();
    match role.as_str() {
        "save" => drop(runtime.hook(&id, &[PathBuf::from("saved.txt")]).unwrap()),
        "checkpoint" => drop(runtime.checkpoint(&id, None).unwrap()),
        "hibernate" => drop(runtime.hibernate(&id, later()).unwrap()),
        "reopen" => drop(runtime.reopen(&id).unwrap()),
        "widen" => drop(runtime.widen(&id, &[p("docs")]).unwrap()),
        "narrow" => drop(runtime.narrow(&id, &[p("docs")]).unwrap()),
        other => panic!("unknown role {other}"),
    }
}

/// Runs `role` in a child killed at `point` (ours, or the machine's when it has a `:` and
/// `machine` is set), and checks the child really died there.
fn kill_at(fx: &Fixture, id: &LayerId, role: &str, point: &str, machine: bool) {
    let var = if machine {
        "JAVELIN_MACHINE_KILL_AT"
    } else {
        "JAVELIN_LAYER_KILL_AT"
    };
    let status = run_child(
        CHILD,
        &[
            (ROLE, role.to_owned()),
            ("ROOT", fx.root.display().to_string()),
            ("LAYER", id.to_string()),
            (var, point.to_owned()),
        ],
    );
    assert!(killed(status), "{role} was not killed at {point}: {status}");
}

fn saved(fx: &Fixture, id: &LayerId) -> BTreeMap<String, PathState> {
    let dir = fx.runtime.paths(id).log_dir();
    let mut reader = LogReader::open(dir).unwrap();
    reader
        .state()
        .unwrap()
        .paths
        .into_iter()
        .map(|(path, state)| (path.to_string(), state))
        .collect()
}

fn saved_bytes(fx: &Fixture, id: &LayerId, path: &str) -> Vec<u8> {
    let dir = fx.runtime.paths(id).log_dir();
    let mut reader = LogReader::open(dir).unwrap();
    let state = reader.state().unwrap();
    let Some(PathState::Saved { saved_at, .. }) = state.paths.get(&p(path)) else {
        panic!("{path} is not saved");
    };
    match reader.read_content(*saved_at).unwrap() {
        javelin_log::ContentRead::Bytes(bytes) => bytes,
        other => panic!("{other:?}"),
    }
}

fn complete(runtime: &Runtime, id: &LayerId) -> Position {
    match runtime.checkpoint(id, None).unwrap() {
        Checkpoint::Complete { position, .. } => position,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_save_killed_at_any_step_is_recovered_by_the_next_call() {
    for point in ["save:queued", "save:appended", "save:hooked"] {
        let fx = Fixture::new(&[text("a.txt", "a")]);
        let id = fx.layer(fx.whole());
        fx.write(&id, "saved.txt", b"must survive");
        kill_at(&fx, &id, "save", point, false);
        let runtime = fx.reopened();
        complete(&runtime, &id);
        assert_eq!(
            saved_bytes(&fx, &id, "saved.txt"),
            b"must survive",
            "{point}"
        );
        assert_eq!(
            fs::read(fx.folder(&id).join("saved.txt")).unwrap(),
            b"must survive"
        );
        assert_eq!(
            fx.sync(),
            Interactive::Done {
                layers: 1,
                publishes: 0
            },
            "{point}"
        );
        assert_eq!(
            runtime.status(&id).unwrap().uploaded,
            runtime.status(&id).unwrap().saved
        );
    }
}

#[test]
fn a_checkpoint_killed_at_any_step_is_finished_by_the_next() {
    for point in [
        "checkpoint:captured",
        "checkpoint:flushed",
        "checkpoint:requested",
        "checkpoint:returned",
    ] {
        let fx = Fixture::new(&[text("a.txt", "a")]);
        let id = fx.layer(fx.whole());
        let at = fx.write(&id, "a.txt", b"edited");
        fx.runtime.hook(&id, &[at]).unwrap();
        fx.write(&id, "unhooked.txt", b"found by the scan");
        kill_at(&fx, &id, "checkpoint", point, false);
        let runtime = fx.reopened();
        let position = complete(&runtime, &id);
        let status = runtime.status(&id).unwrap();
        assert_eq!(status.checkpointed, position, "{point}");
        assert_eq!(saved_bytes(&fx, &id, "a.txt"), b"edited", "{point}");
        assert_eq!(saved_bytes(&fx, &id, "unhooked.txt"), b"found by the scan");
        assert_eq!(
            fx.sync(),
            Interactive::Done {
                layers: 1,
                publishes: 0
            },
            "{point}"
        );
        let local = fx
            .parts()
            .logs
            .read_frames(id, Position::ZERO, usize::MAX)
            .unwrap();
        let remote = fx.node.frames(id).unwrap();
        assert_eq!(remote, local, "{point}");
    }
}

/// After a killed hibernation or reopen: the next call settles it, a reopen brings the folder
/// back, and it holds exactly what it held before (plus `extra`), with the log intact.
fn assert_recovered(
    fx: &Fixture,
    id: &LayerId,
    before: &BTreeMap<String, (Vec<u8>, Mode)>,
    log_before: &BTreeMap<String, PathState>,
    point: &str,
) {
    let runtime = fx.reopened();
    match runtime.reopen(id).unwrap() {
        Reopen::Reopened { .. } | Reopen::NotHibernated => {}
    }
    // Draining the trash now must not take anything the folder still needs.
    runtime.drain_trash().unwrap();
    assert_eq!(
        &snapshot(&fx.folder(id)),
        before,
        "folder after a kill at {point}"
    );
    let log_after = saved(fx, id);
    for (path, state) in log_before {
        assert_eq!(
            log_after.get(path),
            Some(state),
            "{path} after a kill at {point}"
        );
    }
    let status = runtime.status(id).unwrap();
    assert_eq!(status.shape, fx.whole_shape(), "{point}");
    assert!(status.budget.used <= status.budget.total);
}

const HIBERNATE_OURS: [&str; 3] = [
    "hibernate:locked",
    "hibernate:reconciled",
    "hibernate:returned",
];
const HIBERNATE_MACHINE: [&str; 10] = [
    "hibernate:intent",
    "hibernate:aside",
    "hibernate:stub",
    "hibernate:swapped",
    "hibernate:scanned",
    "hibernate:checked",
    "hibernate:stashing",
    "hibernate:stashed",
    "hibernate:trashed",
    "hibernate:marked",
];

#[test]
fn a_hibernation_killed_at_any_step_loses_nothing() {
    let points = HIBERNATE_OURS
        .iter()
        .map(|point| (*point, false))
        .chain(HIBERNATE_MACHINE.iter().map(|point| (*point, true)));
    for (point, machine) in points {
        let fx = Fixture::new(&base_files());
        let id = idle_layer(&fx);
        let before = snapshot(&fx.folder(&id));
        let log_before = saved(&fx, &id);
        kill_at(&fx, &id, "hibernate", point, machine);
        assert_recovered(&fx, &id, &before, &log_before, point);
    }
}

#[test]
fn a_reopen_killed_at_any_step_loses_nothing_and_saves_the_stub_write() {
    let points = [
        ("reopen:rebuilding", false),
        ("reopen:returned", false),
        ("reopen:rebuilt", true),
        ("reopen:restored", true),
        ("reopen:put-back", true),
        ("reopen:swapped", true),
        ("stub:unmarked", true),
    ];
    for (point, machine) in points {
        let fx = Fixture::new(&base_files());
        let id = idle_layer(&fx);
        let mut before = snapshot(&fx.folder(&id));
        let log_before = saved(&fx, &id);
        let Hibernation::Hibernated { .. } = fx.runtime.hibernate(&id, later()).unwrap() else {
            panic!("the Layer did not hibernate");
        };
        fs::write(fx.folder(&id).join("stub.txt"), b"written while asleep").unwrap();
        before.insert(
            "stub.txt".into(),
            (b"written while asleep".to_vec(), Mode::File),
        );
        kill_at(&fx, &id, "reopen", point, machine);
        assert_recovered(&fx, &id, &before, &log_before, point);
        // The stub's write is saved by the next checkpoint at the latest.
        complete(&fx.reopened(), &id);
        assert_eq!(
            saved_bytes(&fx, &id, "stub.txt"),
            b"written while asleep",
            "{point}"
        );
    }
}

fn sparse_files() -> Vec<BaseFile> {
    vec![
        text("app/main.rs", "fn main() {}\n"),
        text("app/lib.rs", "// lib\n"),
        text("docs/a.md", "# a\n"),
        text("docs/deep/b.md", "# b\n"),
    ]
}

#[test]
fn a_widen_killed_at_any_step_is_finished_by_the_next() {
    for point in ["widen:merged", "widen:committed"] {
        let fx = Fixture::new(&sparse_files());
        let id = fx.layer(Scope::sparse([p("app")]));
        let at = fx.write(&id, "app/main.rs", b"fn main() { edited() }\n");
        fx.runtime.hook(&id, &[at]).unwrap();
        let mut expected = snapshot(&fx.folder(&id));
        expected.insert("docs/a.md".into(), (b"# a\n".to_vec(), Mode::File));
        expected.insert("docs/deep/b.md".into(), (b"# b\n".to_vec(), Mode::File));
        kill_at(&fx, &id, "widen", point, true);
        let runtime = fx.reopened();
        let scope = runtime.widen(&id, &[p("docs")]).unwrap();
        assert!(scope.in_scope(&p("docs/a.md")), "{point}");
        assert_eq!(snapshot(&fx.folder(&id)), expected, "{point}");
        assert_eq!(runtime.repo().layer(&id).unwrap().scope, scope);
        assert_eq!(
            saved_bytes(&fx, &id, "app/main.rs"),
            b"fn main() { edited() }\n"
        );
    }
}

#[test]
fn a_narrow_killed_at_any_step_is_finished_or_undone_by_the_next() {
    for point in [
        "narrow:intent",
        "narrow:recorded",
        "narrow:committed",
        "narrow:moved",
    ] {
        let fx = Fixture::new(&sparse_files());
        let id = fx.layer(Scope::sparse([p("app"), p("docs")]));
        let at = fx.write(&id, "docs/a.md", b"# a, saved before the narrow\n");
        fx.runtime.hook(&id, &[at]).unwrap();
        let log_before = saved(&fx, &id);
        kill_at(&fx, &id, "narrow", point, true);
        let runtime = fx.reopened();
        match runtime.narrow(&id, &[p("docs")]).unwrap() {
            Narrowed::Narrowed { .. } => {}
            Narrowed::Refused(paths) => panic!("refused after a kill at {point}: {paths:?}"),
        }
        let record = runtime.repo().layer(&id).unwrap();
        assert!(!record.scope.in_scope(&p("docs/a.md")), "{point}");
        let folder = snapshot(&fx.folder(&id));
        assert!(
            folder.keys().all(|path| path.starts_with("app/")),
            "{point}: {folder:?}"
        );
        assert_eq!(folder.len(), 2, "{point}");
        runtime.drain_trash().unwrap();
        // The narrowed-away save is still in the log: nothing saved is lost.
        assert_eq!(saved(&fx, &id), log_before, "{point}");
    }
}

/// A write outside a sparse Layer's scope, killed anywhere between its save and the scope
/// change, by the hook or by the checkpoint's scan: the next call saves it and widens the
/// scope (with its charge and marker), so its later delete is recorded.
#[test]
fn a_write_outside_the_scope_killed_at_any_step_is_saved_and_widened_by_the_next() {
    let points = [
        ("save:queued", false),
        ("widen:merged", true),
        ("widen:committed", true),
        ("save:widened", false),
        ("save:appended", false),
        ("save:hooked", false),
    ];
    for role in ["save", "checkpoint"] {
        for (point, machine) in points {
            if role == "checkpoint" && point == "save:hooked" {
                continue;
            }
            let (fx, id) = outside_fixture();
            fx.write(&id, "saved.txt", b"outside the scope");
            kill_at(&fx, &id, role, point, machine);
            let runtime = fx.reopened();
            complete(&runtime, &id);
            assert_eq!(
                saved_bytes(&fx, &id, "saved.txt"),
                b"outside the scope",
                "{role} at {point}"
            );
            let record = runtime.repo().layer(&id).unwrap();
            assert!(
                record.scope.in_scope(&p("saved.txt")),
                "{role} at {point}: {:?}",
                record.scope
            );
            assert!(
                !runtime.paths(&id).scope_intent().exists(),
                "{role} at {point}"
            );
            assert_consistent(&fx, &id);
            fs::remove_file(fx.folder(&id).join("saved.txt")).unwrap();
            complete(&runtime, &id);
            assert!(
                matches!(
                    saved(&fx, &id).get("saved.txt"),
                    Some(PathState::Deleted { .. })
                ),
                "{role} at {point}"
            );
        }
    }
}
