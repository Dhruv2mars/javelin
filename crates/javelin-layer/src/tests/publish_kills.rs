//! SIGKILL at every named step of Publish and of unclean-start recovery (docs/architecture/
//! vcs.md section 9, "The frozen request"; section 10, "Unclean-start recovery", "restartable";
//! section 13, "Crash and recovery"). A child process runs the step and is killed there; the
//! next command, in a fresh process view, finishes or undoes it. The node, shared through a
//! folder, never sees two different requests for one action.

use std::{
    env, fs,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use javelin_capture::Checkpoint;
use javelin_machine::{Machine, Scope};
use javelin_model::LayerId;
use javelin_sender::{Settings as SenderSettings, mock::MockNode, sync_interactive};

use super::{
    publish::{edit, publish, quick},
    support::*,
};
use crate::{Publication, Runtime, recover::restart, recover_machine};

const CHILD: &str = "tests::publish_kills::child_entry";

/// Without a role this does nothing; a kill test runs it as a child with one.
#[test]
fn child_entry() {
    let Ok(role) = env::var(ROLE) else { return };
    let var = |name: &str| env::var(name).unwrap();
    let machine = Machine::open(var("ROOT")).unwrap();
    let node = Arc::new(MockNode::in_folder(var("NODE")).unwrap());
    let parts = parts_with(&machine, node);
    let id = LayerId::parse(&var("LAYER")).unwrap();
    let settings = SenderSettings::default();
    match role.as_str() {
        "publish" => {
            let runtime = Runtime::new(&machine, &repo_name()).unwrap();
            drop(runtime.publish(&id, &parts, &settings, &quick()).unwrap());
        }
        "sync" => drop(sync_interactive(&parts, &settings).unwrap()),
        "recover" => drop(recover_machine(&machine, Some(&parts), &settings).unwrap()),
        other => panic!("unknown role {other}"),
    }
}

fn kill_at(fx: &Fixture, id: &LayerId, role: &str, var: &str, point: &str) {
    let status = run_child(
        CHILD,
        &[
            (ROLE, role.to_owned()),
            ("ROOT", fx.root.display().to_string()),
            ("NODE", fx.node_dir().display().to_string()),
            ("LAYER", id.to_string()),
            (var, point.to_owned()),
        ],
    );
    assert!(killed(status), "{role} was not killed at {point}: {status}");
}

const LAYER: &str = "JAVELIN_LAYER_KILL_AT";
const SENDER: &str = "JAVELIN_SENDER_KILL_AT";

/// Every named step of a Publish, in order: before the snapshot is durable, after it is
/// queued, after the frozen request and its sent mark are durable (nothing sent), after the
/// node answered, and around recording that answer.
const PUBLISH_POINTS: [(&str, &str); 6] = [
    ("publish:snapshot", LAYER),
    ("publish:queued", LAYER),
    ("publish:frozen", SENDER),
    ("publish:sent", SENDER),
    ("publish:answered", SENDER),
    ("publish:recorded", SENDER),
];

#[test]
fn a_publish_killed_at_any_step_is_finished_by_the_next_command_and_sent_as_one_request() {
    for (point, var) in PUBLISH_POINTS {
        let fx = Fixture::shared_node(&[text("a.txt", "a")]);
        let id = fx.layer(Scope::full());
        edit(&fx, &id, "a.txt", b"published once");
        kill_at(&fx, &id, "publish", var, point);
        // The next command: the machine's pass first, then the queue drains.
        let runtime = fx.reopened();
        recover_machine(
            &Machine::open(&fx.root).unwrap(),
            Some(&fx.parts()),
            &SenderSettings::default(),
        )
        .unwrap();
        fx.sync();
        if runtime
            .publish_status(&id)
            .unwrap()
            .last_published
            .is_none()
        {
            // Killed before the snapshot was durable: nothing was queued or sent, and asking
            // again publishes.
            assert_eq!(point, "publish:snapshot");
            assert!(fx.node.received_publishes().unwrap().is_empty());
            assert_eq!(runtime.queue().read_publish(id).unwrap(), None);
            let published = publish(&fx, &runtime, &id).unwrap();
            assert!(
                matches!(published, Publication::Published { .. }),
                "{published:?}"
            );
        }
        let versions: Vec<_> = fx
            .node
            .versions()
            .unwrap()
            .into_iter()
            .filter(|v| v.layer == id)
            .collect();
        assert_eq!(versions.len(), 1, "{point}: {versions:?}");
        let status = runtime.publish_status(&id).unwrap();
        assert_eq!(status.outstanding, None, "{point}");
        let last = status.last_published.unwrap();
        assert_eq!(
            (last.action, last.version),
            (versions[0].action, versions[0].number),
            "{point}"
        );
        one_request_per_action(&fx.node);
        assert!(
            received(&fx.node).iter().all(|r| r.action == last.action),
            "{point}: a second action reached the node"
        );
        assert_eq!(runtime.queue().read_publish(id).unwrap(), None, "{point}");
        assert!(runtime.queue().parked().unwrap().is_empty(), "{point}");
    }
}

/// Every named step of the recovery pass: the Layer's intent, the log opened (torn tail cut)
/// and settled with the node, the machine's log step, its Publish step, a disk copy stashed
/// before its restore, and the folder checked. The next pass finishes it, restoring each path
/// once and keeping its disk copy.
#[test]
fn a_recovery_killed_at_any_step_is_finished_by_the_next() {
    for point in [
        "recover:intent",
        "recover:log-opened",
        "recover:log-appended",
        "recover:logs",
        "recover:publishes",
        "recover:stashed",
        "recover:checked",
    ] {
        let fx = Fixture::shared_node(&[text("torn.txt", "base")]);
        let id = fx.layer(Scope::full());
        edit(&fx, &id, "torn.txt", b"logged");
        let Checkpoint::Complete { .. } = fx.runtime.checkpoint(&id, None).unwrap() else {
            panic!("pending");
        };
        fx.sync();
        let at = fx.write(&id, "torn.txt", b"garbage");
        fs::File::options()
            .write(true)
            .open(&at)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        let booted = {
            use std::os::unix::fs::MetadataExt;
            let meta = fs::metadata(&at).unwrap();
            UNIX_EPOCH + Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32)
        };
        restart::pretend(&fx.runtime.paths(&id), Some(booted));
        restart::forget_machine(&fx.machine);
        kill_at(&fx, &id, "recover", LAYER, point);
        let report = recover_machine(
            &Machine::open(&fx.root).unwrap(),
            Some(&fx.parts()),
            &SenderSettings::default(),
        )
        .unwrap();
        assert!(report.failed.is_empty(), "{point}: {report:?}");
        assert_eq!(
            fs::read(fx.folder(&id).join("torn.txt")).unwrap(),
            b"logged",
            "{point}"
        );
        let last = fx.runtime.last_recovery(&id).unwrap().unwrap();
        assert_eq!(last.restored.len(), 1, "{point}: {last:?}");
        let stashed = last.restored[0].stashed.as_ref().unwrap();
        assert_eq!(fs::read(stashed).unwrap(), b"garbage", "{point}");
        assert!(last.kept.is_empty(), "{point}: the torn copy was saved");
        assert!(!fx.runtime.status(&id).unwrap().recovery.unclean, "{point}");
        assert!(
            recover_machine(&fx.machine, None, &SenderSettings::default())
                .unwrap()
                .already_done
        );
    }
}
