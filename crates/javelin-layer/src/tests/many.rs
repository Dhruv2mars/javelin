//! 100 Layers, each created, saved and checkpointed from its own process at the same time:
//! every save lands in its own log, the budget is never exceeded, and one sender uploads them all.

use std::{
    env, fs,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
    time::Duration,
};

use javelin_capture::Checkpoint;
use javelin_log::{ContentRead, LogReader, PathState};
use javelin_machine::{CreateOptions, Machine};
use javelin_model::{LayerId, Position};
use javelin_sender::{RunEnd, Settings, SystemClock, run_sender};

use super::support::*;
use crate::Runtime;

const LAYERS: usize = 100;
/// Each Layer here is charged two entries: room for all 100 and a quarter more.
const TOTAL: u64 = 250;
const CHILD: &str = "tests::many::child_entry";

/// Without a role this does nothing; the test runs it as 100 children at once.
#[test]
fn child_entry() {
    let Ok(role) = env::var(ROLE) else { return };
    assert_eq!(role, "one-layer");
    let var = |name: &str| env::var(name).unwrap();
    let n = var("N");
    let machine = Machine::open(var("ROOT")).unwrap();
    let runtime = Runtime::new(&machine, &repo_name()).unwrap();
    let created = runtime
        .create(CreateOptions {
            scope: whole_scope(&machine, &["README.md", "own"]),
            ..CreateOptions::default()
        })
        .unwrap();
    let id = created.id;
    runtime.materialize(&id).unwrap();
    let folder = runtime.paths(&id).folder;
    let own = folder.join(format!("own/{n}.txt"));
    fs::create_dir_all(own.parent().unwrap()).unwrap();
    fs::write(&own, format!("layer {n}")).unwrap();
    runtime.hook(&id, &[own]).unwrap();
    let Checkpoint::Complete { .. } = runtime.checkpoint(&id, None).unwrap() else {
        panic!("layer {n}: the checkpoint did not complete");
    };
    let budget = runtime.status(&id).unwrap().budget;
    assert!(budget.used <= budget.total, "layer {n}: {budget:?}");
    fs::write(PathBuf::from(var("OUT")).join(&n), id.to_string()).unwrap();
}

#[test]
fn a_hundred_layers_from_a_hundred_processes_each_save_into_their_own_log() {
    let fx = Fixture::new(&[text("README.md", "shared base\n")]);
    // Room for every Layer and little more, so 100 admissions at once contend for it.
    fx.machine.budget().set_total(TOTAL).unwrap();
    let out = fx.dir.path().join("ids");
    fs::create_dir(&out).unwrap();
    let children: Vec<(usize, Child)> = (0..LAYERS)
        .map(|n| {
            let child = Command::new(env::current_exe().unwrap())
                .args([CHILD, "--exact", "--nocapture", "--test-threads=1"])
                .env(ROLE, "one-layer")
                .env("ROOT", &fx.root)
                .env("OUT", &out)
                .env("N", n.to_string())
                .spawn()
                .unwrap();
            (n, child)
        })
        .collect();
    for (n, mut child) in children {
        let status = child.wait().unwrap();
        assert!(status.success(), "layer {n}'s process failed: {status}");
    }

    let budget = fx.machine.budget().record().unwrap();
    assert!(
        budget.used() <= budget.total,
        "the budget was exceeded: {}",
        budget.used()
    );
    eprintln!("budget used {} of {}", budget.used(), budget.total);

    let ids: Vec<(usize, LayerId)> = (0..LAYERS)
        .map(|n| {
            let id = fs::read_to_string(out.join(n.to_string())).unwrap();
            (n, LayerId::parse(&id).unwrap())
        })
        .collect();
    for (n, id) in &ids {
        let mut reader = LogReader::open(fx.runtime.paths(id).log_dir()).unwrap();
        let state = reader.state().unwrap();
        let paths: Vec<String> = state.paths.keys().map(ToString::to_string).collect();
        assert_eq!(paths, [format!("own/{n}.txt")], "layer {n}'s log");
        let Some(PathState::Saved { saved_at, .. }) = state.paths.values().next() else {
            panic!("layer {n}: not saved");
        };
        let ContentRead::Bytes(bytes) = reader.read_content(*saved_at).unwrap() else {
            panic!("layer {n}: no inline bytes");
        };
        assert_eq!(bytes, format!("layer {n}").into_bytes());
    }

    // One sender, started once every Layer has queued its work, carries all of it.
    let mut parts = fx.parts();
    parts.clock = Arc::new(SystemClock::new());
    let settings = Settings {
        window: Duration::from_millis(20),
        idle_exit: Duration::from_millis(200),
        ..Settings::default()
    };
    assert!(matches!(
        run_sender(parts.clone(), settings, vec![]).unwrap(),
        RunEnd::Exited
    ));
    for (n, id) in &ids {
        let local = parts
            .logs
            .read_frames(*id, Position::ZERO, usize::MAX)
            .unwrap();
        assert!(!local.is_empty(), "layer {n}");
        assert_eq!(fx.node.frames(*id).unwrap(), local, "layer {n} on the node");
        let status = fx.runtime.status(id).unwrap();
        assert_eq!(status.uploaded, status.saved, "layer {n}");
    }
}
