//! Unclean-start recovery and offline work (docs/architecture/vcs.md section 10, "What works
//! offline", "Queued Publish", "Unclean-start recovery", "Offline-suffix resend", "Local log
//! wins"; section 13, "Crash and recovery"). A restart is stood in for by what it leaves: each
//! Layer's open mark from an earlier boot, and the machine's pass for this boot not yet run.

use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use javelin_capture::Checkpoint;
use javelin_log::{ContentRead, LogReader, PathState};
use javelin_machine::{Machine, Scope};
use javelin_model::{LayerId, Position};
use javelin_sender::{Interactive, Parts, Settings as SenderSettings, mock::Faults};

use super::{
    hibernation::{base_files, idle_layer, later},
    publish::{edit, publish},
    support::*,
};
use crate::{
    Hibernation, MachineRecovery, Publication, Reopen, Runtime, Shape, recover::restart,
    recover_machine,
};

fn restart_layers(fx: &Fixture, ids: &[LayerId], booted_at: Option<SystemTime>) {
    for id in ids {
        restart::pretend(&fx.runtime.paths(id), booted_at);
    }
    restart::forget_machine(&fx.machine);
}

fn recover(fx: &Fixture, parts: Option<&Parts>) -> MachineRecovery {
    recover_machine(
        &Machine::open(&fx.root).unwrap(),
        parts,
        &SenderSettings::default(),
    )
    .unwrap()
}

fn set_mtime(path: &Path, at: SystemTime) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

fn ctime(path: &Path) -> SystemTime {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).unwrap();
    UNIX_EPOCH + Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32)
}

/// Writes files as a crash left them, all changed before the restart: their mtime in the
/// past, and the restart placed after their last status change. Returns when it was.
fn left_by_the_crash(fx: &Fixture, id: &LayerId, files: &[(&str, &[u8])]) -> SystemTime {
    let past = SystemTime::now() - Duration::from_secs(3600);
    let mut booted = UNIX_EPOCH;
    for (path, bytes) in files {
        let at = fx.write(id, path, bytes);
        set_mtime(&at, past);
        booted = booted.max(ctime(&at));
    }
    booted
}

/// Written after the restart: modified later than it, whatever the clock's granularity.
fn after_the_restart(fx: &Fixture, id: &LayerId, path: &str, bytes: &[u8]) {
    let at = fx.write(id, path, bytes);
    set_mtime(&at, SystemTime::now() + Duration::from_secs(3600));
}

fn logged(fx: &Fixture, id: &LayerId, path: &str) -> Option<Vec<u8>> {
    let mut reader = LogReader::open(fx.runtime.paths(id).log_dir()).unwrap();
    let state = reader.state().unwrap();
    match state.paths.get(&p(path)) {
        Some(PathState::Saved { saved_at, .. }) => match reader.read_content(*saved_at).unwrap() {
            ContentRead::Bytes(bytes) => Some(bytes),
            other => panic!("{other:?}"),
        },
        _ => None,
    }
}

fn checkpoint(runtime: &Runtime, id: &LayerId) -> Position {
    match runtime.checkpoint(id, None).unwrap() {
        Checkpoint::Complete { position, .. } => position,
        other => panic!("{other:?}"),
    }
}

fn read(fx: &Fixture, id: &LayerId, path: &str) -> Option<Vec<u8>> {
    fs::read(fx.folder(id).join(path)).ok()
}

fn in_order_on_node(fx: &Fixture, id: &LayerId) {
    let local = fx
        .parts()
        .logs
        .read_frames(*id, Position::ZERO, usize::MAX)
        .unwrap();
    let remote = fx.node.frames(*id).unwrap();
    assert_eq!(remote, local);
    for (i, frame) in remote.iter().enumerate() {
        assert_eq!(frame.position, Position(i as u64 + 1));
    }
}

/// Section 10, "Unclean-start recovery", the table: every case, with each restored path
/// reported and its disk copy kept; a stale or torn disk file is never saved as a new edit.
#[test]
fn section_10_an_unclean_start_settles_every_path_by_the_table() {
    let fx = Fixture::new(&[
        text("same.txt", "same"),
        text("earlier.txt", "v0"),
        text("torn.txt", "t0"),
        text("gone.txt", "gone"),
        text("after.txt", "base"),
    ]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "earlier.txt", b"v1");
    checkpoint(&fx.runtime, &id);
    edit(&fx, &id, "earlier.txt", b"v2");
    edit(&fx, &id, "torn.txt", b"logged");
    checkpoint(&fx.runtime, &id);
    let booted = left_by_the_crash(
        &fx,
        &id,
        &[
            ("earlier.txt", b"v1"),
            ("torn.txt", b"garbage"),
            ("stray.txt", b"never logged"),
        ],
    );
    fs::remove_file(fx.folder(&id).join("gone.txt")).unwrap();
    restart_layers(&fx, &[id], Some(booted));
    after_the_restart(&fx, &id, "after.txt", b"edited after the restart");
    after_the_restart(&fx, &id, "fresh.txt", b"new after the restart");
    assert!(fx.runtime.status(&id).unwrap().recovery.unclean);
    let runtime = fx.reopened();
    checkpoint(&runtime, &id);
    let report = runtime.last_recovery(&id).unwrap().unwrap();
    let restored: BTreeSet<(String, crate::Case)> = report
        .restored
        .iter()
        .map(|r| (r.path.to_string(), r.case))
        .collect();
    use crate::Case::*;
    let expected: BTreeSet<(String, crate::Case)> = [
        ("earlier.txt", EarlierContent),
        ("gone.txt", Missing),
        ("stray.txt", BeforeRestart),
        ("torn.txt", BeforeRestart),
    ]
    .into_iter()
    .map(|(path, case)| (path.to_owned(), case))
    .collect();
    assert_eq!(restored, expected);
    let kept: BTreeSet<String> = report.kept.iter().map(ToString::to_string).collect();
    assert_eq!(
        kept,
        BTreeSet::from(["after.txt".into(), "fresh.txt".into()])
    );
    // The folder holds the log's state again, plus the edits made after the restart.
    assert_eq!(read(&fx, &id, "same.txt").unwrap(), b"same");
    assert_eq!(read(&fx, &id, "earlier.txt").unwrap(), b"v2");
    assert_eq!(read(&fx, &id, "torn.txt").unwrap(), b"logged");
    assert_eq!(read(&fx, &id, "gone.txt").unwrap(), b"gone");
    assert_eq!(read(&fx, &id, "stray.txt"), None);
    // Every disk copy it replaced is kept.
    for (path, bytes) in [
        ("earlier.txt", &b"v1"[..]),
        ("torn.txt", b"garbage"),
        ("stray.txt", b"never logged"),
    ] {
        let entry = report.restored.iter().find(|r| r.path == p(path)).unwrap();
        assert_eq!(fs::read(entry.stashed.as_ref().unwrap()).unwrap(), bytes);
    }
    // Never saved: the torn and stale copies. Saved: what changed after the restart.
    assert_eq!(logged(&fx, &id, "torn.txt").unwrap(), b"logged");
    assert_eq!(logged(&fx, &id, "earlier.txt").unwrap(), b"v2");
    assert_eq!(logged(&fx, &id, "stray.txt"), None);
    assert_eq!(
        logged(&fx, &id, "after.txt").unwrap(),
        b"edited after the restart"
    );
    assert_eq!(
        logged(&fx, &id, "fresh.txt").unwrap(),
        b"new after the restart"
    );
    let status = runtime.status(&id).unwrap();
    assert!(!status.recovery.unclean);
    assert_eq!(status.recovery.restored, 4);
    // Once is enough: the next call finds a clean Layer.
    let before = snapshot(&fx.folder(&id));
    checkpoint(&fx.reopened(), &id);
    assert_eq!(snapshot(&fx.folder(&id)), before);
    assert_eq!(runtime.last_recovery(&id).unwrap().unwrap(), report);
}

/// Section 10, "Unclean-start recovery" and section 8, "Rebuilding from what survives": a
/// torn log tail is cut before anything reads the log, and the folder is checked against what
/// the log kept.
#[test]
fn section_10_a_torn_log_tail_is_cut_and_the_folder_checked_against_the_rest() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"kept");
    let kept = checkpoint(&fx.runtime, &id);
    let log_dir = fx.runtime.paths(&id).log_dir();
    let segment = fs::read_dir(&log_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jlog"))
        .max()
        .unwrap();
    let mut bytes = fs::read(&segment).unwrap();
    bytes.extend_from_slice(b"JLGF\x07torn record that never finished");
    fs::write(&segment, bytes).unwrap();
    restart_layers(&fx, &[id], None);
    let runtime = fx.reopened();
    runtime.status(&id).unwrap();
    checkpoint(&runtime, &id);
    let report = runtime.last_recovery(&id).unwrap().unwrap();
    assert_eq!(report.cut_at, Some(kept));
    assert!(report.restored.is_empty(), "{report:?}");
    assert_eq!(read(&fx, &id, "a.txt").unwrap(), b"kept");
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    in_order_on_node(&fx, &id);
}

/// Section 10, "Node reachable": first append any tail of this device's log that the node
/// holds beyond the local log; the uploaded sidecar is set to what the node holds.
#[test]
fn section_10_with_the_node_reachable_its_tail_beyond_the_local_log_is_appended() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"one");
    checkpoint(&fx.runtime, &id);
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    let log_dir = fx.runtime.paths(&id).log_dir();
    let backup = fx.dir.path().join("log-backup");
    copy_tree(&log_dir, &backup);
    // Saved and uploaded, then lost locally (not checkpointed, so a power cut may drop it).
    edit(&fx, &id, "a.txt", b"two");
    edit(&fx, &id, "b.txt", b"also");
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    let on_node = fx.node.frames(id).unwrap();
    copy_tree(&backup, &log_dir);
    restart_layers(&fx, &[id], None);
    let parts = fx.parts();
    let runtime = fx.reopened().with_nodes(parts.nodes.clone(), parts.device);
    runtime.status(&id).unwrap();
    checkpoint(&runtime, &id);
    let report = runtime.last_recovery(&id).unwrap().unwrap();
    assert_eq!(report.appended_from_node, 2);
    assert!(!report.resend);
    assert!(
        report.restored.is_empty() && report.kept.is_empty(),
        "{report:?}"
    );
    let local = parts
        .logs
        .read_frames(id, Position::ZERO, usize::MAX)
        .unwrap();
    assert_eq!(local[..on_node.len()], on_node[..]);
    assert_eq!(logged(&fx, &id, "a.txt").unwrap(), b"two");
    assert_eq!(logged(&fx, &id, "b.txt").unwrap(), b"also");
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    in_order_on_node(&fx, &id);
}

/// Section 10, "Offline-suffix resend" and "Local log wins": unreachable at restart, the local
/// log is the truth and the Layer is "recovering" while work goes on; on reconnect the suffix
/// after the last shared checkpoint is resent as a rebase (never `layer_diverged`), and the
/// node's unshared tail is kept as data and reported, never spliced in.
#[test]
fn section_10_offline_at_restart_the_local_log_wins_and_its_suffix_is_resent() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"shared");
    checkpoint(&fx.runtime, &id);
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    let log_dir = fx.runtime.paths(&id).log_dir();
    let backup = fx.dir.path().join("log-backup");
    copy_tree(&log_dir, &backup);
    edit(&fx, &id, "a.txt", b"only the node has this");
    checkpoint(&fx.runtime, &id);
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    copy_tree(&backup, &log_dir);
    fx.write(&id, "a.txt", b"shared");
    restart_layers(&fx, &[id], None);
    fx.node
        .set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
    let report = recover(&fx, Some(&fx.parts()));
    assert_eq!(report.layers.len(), 1);
    assert!(report.layers[0].resend);
    let status = fx.runtime.status(&id).unwrap();
    assert!(status.recovery.resend);
    // Work continues while recovering.
    edit(&fx, &id, "c.txt", b"after the restart");
    checkpoint(&fx.runtime, &id);
    fx.node.set_faults(Faults::default()).unwrap();
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    let rebases = fx.node.rebases().unwrap();
    assert_eq!(rebases.len(), 1);
    assert_eq!(rebases[0].dropped, 2);
    in_order_on_node(&fx, &id);
    let status = fx.runtime.status(&id).unwrap();
    assert!(!status.recovery.resend);
    assert_eq!(status.recovery.recovered_from_node, 1);
    assert_eq!(status.uploaded, status.saved);
    let paths = fx.runtime.paths(&id);
    let kept = crate::recover::node_kept(&paths).unwrap();
    assert!(
        kept.values()
            .any(|k| k.path == Some(p("a.txt")) && k.bytes_kept)
    );
    let copy = paths
        .dir()
        .join(crate::recover::RECOVERED)
        .join("node/files/a.txt");
    assert_eq!(fs::read(copy).unwrap(), b"only the node has this");
    assert_eq!(logged(&fx, &id, "a.txt").unwrap(), b"shared");
    assert_eq!(read(&fx, &id, "a.txt").unwrap(), b"shared");
}

/// Section 10, "What works offline": save, checkpoint, hibernate, reopen and status with no
/// node; hibernation of a Layer whose saves the node doesn't hold yet is unavailable; when the
/// node is back everything uploads, in order.
#[test]
fn section_10_offline_work_uploads_in_order_when_the_node_is_back() {
    let fx = Fixture::new(&base_files());
    let idle = idle_layer(&fx);
    let busy = fx.layer(Scope::full());
    fx.node
        .set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
    edit(&fx, &busy, "src/lib.rs", b"pub fn offline() {}\n");
    checkpoint(&fx.runtime, &busy);
    edit(&fx, &busy, "notes.md", b"more");
    assert!(matches!(
        fx.runtime.hibernate(&idle, later()).unwrap(),
        Hibernation::Hibernated { .. }
    ));
    assert_eq!(fx.runtime.status(&idle).unwrap().shape, Shape::Hibernated);
    assert!(matches!(
        fx.runtime.hibernate(&busy, later()).unwrap(),
        Hibernation::Ineligible(_)
    ));
    assert!(matches!(
        fx.runtime.reopen(&idle).unwrap(),
        Reopen::Reopened { .. }
    ));
    edit(&fx, &idle, "README.md", b"# edited offline\n");
    checkpoint(&fx.runtime, &idle);
    let status = fx.runtime.status(&busy).unwrap();
    assert!(status.uploaded < status.saved);
    assert!(matches!(fx.sync(), Interactive::Offline { .. }));
    fx.node.set_faults(Faults::default()).unwrap();
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    for id in [idle, busy] {
        in_order_on_node(&fx, &id);
        let status = fx.runtime.status(&id).unwrap();
        assert_eq!(status.uploaded, status.saved);
    }
}

/// Section 10, "Queued Publish", across a restart: the snapshot survives, nothing replaces
/// it, and when the node is back exactly that request goes.
#[test]
fn section_10_a_queued_publish_survives_a_restart_and_goes_unchanged() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    fx.node
        .set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
    edit(&fx, &id, "a.txt", b"queued before the restart");
    let Publication::Queued { action, .. } = publish(&fx, &fx.runtime, &id).unwrap() else {
        panic!("offline is queued");
    };
    let frozen = fx.runtime.queue().read_publish(id).unwrap().unwrap();
    restart_layers(&fx, &[id], None);
    let report = recover(&fx, Some(&fx.parts()));
    assert_eq!(report.publishes_waiting + report.publishes_settled, 0);
    assert_eq!(
        fx.reopened().queue().read_publish(id).unwrap(),
        Some(frozen.clone())
    );
    fx.node.set_faults(Faults::default()).unwrap();
    assert!(matches!(fx.sync(), Interactive::Done { publishes: 1, .. }));
    assert_eq!(
        fx.node.received_publishes().unwrap(),
        [frozen.request.bytes]
    );
    let status = fx.reopened().publish_status(&id).unwrap();
    assert_eq!(status.last_published.unwrap().action, action);
}

/// Section 9, "The frozen request": the node answered and the client never heard it; the
/// next start resolves the request by its action ID, without sending it again.
#[test]
fn section_9_an_answer_given_after_the_client_died_is_found_by_action_id() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"published while nobody listened");
    fx.node
        .set_faults(Faults {
            lose_publish_acks: 1,
            ..Faults::default()
        })
        .unwrap();
    let first = publish(&fx, &fx.runtime, &id).unwrap();
    assert!(!matches!(first, Publication::Published { .. }), "{first:?}");
    let versions = fx.node.versions().unwrap();
    assert_eq!(versions.len(), 1, "the node applied it");
    // A new process after the client died.
    let report = recover(&fx, Some(&fx.parts()));
    assert_eq!(report.publishes_settled, 1);
    let status = fx.reopened().publish_status(&id).unwrap();
    assert_eq!(status.outstanding, None);
    let last = status.last_published.unwrap();
    assert_eq!(
        (last.action, last.version),
        (versions[0].action, versions[0].number)
    );
    assert_eq!(fx.node.received_publishes().unwrap().len(), 1);
    assert_eq!(fx.node.versions().unwrap().len(), 1);
}

/// Section 13, "Crash and recovery": with nothing to do the pass marks the boot recovered,
/// and from then on it is one small file read.
#[test]
fn section_13_recovery_with_nothing_to_do_changes_nothing_and_then_costs_one_read() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let ids: Vec<LayerId> = (0..3).map(|_| fx.layer(Scope::full())).collect();
    for id in &ids {
        edit(&fx, id, "a.txt", b"edited");
    }
    let before: Vec<_> = ids.iter().map(|id| snapshot(&fx.folder(id))).collect();
    let first = recover(&fx, Some(&fx.parts()));
    assert!(!first.already_done);
    assert!(
        first.layers.is_empty() && first.failed.is_empty(),
        "{first:?}"
    );
    let second = recover(&fx, Some(&fx.parts()));
    assert!(second.already_done);
    assert_eq!(
        ids.iter()
            .map(|id| snapshot(&fx.folder(id)))
            .collect::<Vec<_>>(),
        before
    );
    for id in &ids {
        assert_eq!(fx.runtime.last_recovery(id).unwrap(), None);
        assert!(!fx.runtime.status(id).unwrap().recovery.unclean);
    }
}

/// Section 10, "restartable", and the brief's "safe when two processes run it at once": two
/// machine passes and a command in one Layer race after the same restart; each Layer is
/// recovered once, every disk copy kept once, and all three succeed.
#[test]
fn section_10_two_recoveries_racing_recover_each_layer_once() {
    let fx = Fixture::new(&[text("torn.txt", "base")]);
    let ids: Vec<LayerId> = (0..4).map(|_| fx.layer(Scope::full())).collect();
    let mut booted = UNIX_EPOCH;
    for id in &ids {
        edit(&fx, id, "torn.txt", b"logged");
        checkpoint(&fx.runtime, id);
        booted = booted.max(left_by_the_crash(&fx, id, &[("torn.txt", b"garbage")]));
    }
    restart_layers(&fx, &ids, Some(booted));
    let root = fx.root.clone();
    let node = fx.node.clone();
    let first = ids[0];
    let results: Vec<String> = std::thread::scope(|scope| {
        let racers: Vec<_> = (0..3)
            .map(|i| {
                let root = root.clone();
                let node = node.clone();
                scope.spawn(move || {
                    let machine = Machine::open(&root).unwrap();
                    if i < 2 {
                        let parts = parts_with(&machine, node);
                        let report =
                            recover_machine(&machine, Some(&parts), &SenderSettings::default())
                                .unwrap();
                        format!("{}", report.layers.len())
                    } else {
                        let runtime = Runtime::new(&machine, &repo_name()).unwrap();
                        runtime.checkpoint(&first, None).unwrap();
                        "command".into()
                    }
                })
            })
            .collect();
        racers.into_iter().map(|r| r.join().unwrap()).collect()
    });
    assert_eq!(results.len(), 3);
    for id in &ids {
        assert_eq!(read(&fx, id, "torn.txt").unwrap(), b"logged");
        let report = fx.runtime.last_recovery(id).unwrap().unwrap();
        assert_eq!(report.restored.len(), 1, "{id}: {report:?}");
        let recovered = fx.runtime.paths(id).dir().join(crate::recover::RECOVERED);
        let copies = fs::read_dir(&recovered).unwrap().count();
        assert_eq!(copies, 1, "{id}: one recovery, one folder of copies");
        assert!(!fx.runtime.status(id).unwrap().recovery.unclean);
    }
    assert!(recover(&fx, None).already_done);
    let _ = Arc::strong_count(&fx.node);
}

/// Section 10, "Unclean-start recovery": recovery restores into the Layer's folder and nowhere
/// else. A folder replaced by a link after the restart is a new save: what the base held under
/// it is not written back through the link.
#[test]
fn section_10_recovery_never_writes_through_a_link_that_replaced_a_folder() {
    let fx = Fixture::new(&[text("dir/a.txt", "a"), text("same.txt", "same")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "same.txt", b"v1");
    checkpoint(&fx.runtime, &id);
    restart_layers(&fx, &[id], Some(SystemTime::now() - Duration::from_secs(1)));
    let folder = fx.folder(&id);
    let outside = tempfile::tempdir().unwrap();
    fs::remove_dir_all(folder.join("dir")).unwrap();
    std::os::unix::fs::symlink(outside.path(), folder.join("dir")).unwrap();
    let runtime = fx.reopened();
    runtime.hook(&id, &[folder.join("same.txt")]).unwrap();
    assert_eq!(
        fs::read_dir(outside.path()).unwrap().count(),
        0,
        "recovery wrote outside the Layer"
    );
    assert!(
        fs::symlink_metadata(folder.join("dir"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let report = runtime.last_recovery(&id).unwrap().unwrap();
    assert!(report.restored.is_empty(), "{:?}", report.restored);
    assert!(!runtime.status(&id).unwrap().recovery.unclean);
}

/// Section 10, "Unclean-start recovery" ("It is restartable"): a folder replaced by a file
/// after the restart is a new save too, and recovery finishes instead of failing on every
/// command while trying to restore the files that were under it.
#[test]
fn section_10_recovery_finishes_when_a_file_replaced_a_folder_after_the_restart() {
    let fx = Fixture::new(&[text("docs/b.txt", "b"), text("same.txt", "same")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "same.txt", b"v1");
    checkpoint(&fx.runtime, &id);
    restart_layers(&fx, &[id], Some(SystemTime::now() - Duration::from_secs(1)));
    let folder = fx.folder(&id);
    fs::remove_dir_all(folder.join("docs")).unwrap();
    fs::write(folder.join("docs"), b"now a file").unwrap();
    let runtime = fx.reopened();
    runtime.hook(&id, &[folder.join("same.txt")]).unwrap();
    assert_eq!(fs::read(folder.join("docs")).unwrap(), b"now a file");
    let report = runtime.last_recovery(&id).unwrap().unwrap();
    assert!(report.restored.is_empty(), "{:?}", report.restored);
    assert!(!runtime.status(&id).unwrap().recovery.unclean);
}
