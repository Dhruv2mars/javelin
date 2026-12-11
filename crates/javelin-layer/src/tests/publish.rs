//! Publish from a Layer, the client's side (docs/architecture/vcs.md section 9; section 10,
//! "Queued Publish"), against the real runtime, sender and the mock node.

use std::{fs, path::PathBuf, time::Duration};

use javelin_capture::Checkpoint;
use javelin_machine::Scope;
use javelin_model::{ErrorCode, LayerId, Position};
use javelin_os::ProcessRef;
use javelin_sender::{Interactive, ParkReason, Settings as SenderSettings, mock::Faults};

use super::support::*;
use crate::{Error, Outstanding, Publication, PublishOptions, Runtime};

pub fn quick() -> PublishOptions {
    PublishOptions {
        wait: Duration::from_secs(5),
        ..PublishOptions::default()
    }
}

pub fn publish(fx: &Fixture, runtime: &Runtime, id: &LayerId) -> crate::Result<Publication> {
    runtime.publish(id, &fx.parts(), &SenderSettings::default(), &quick())
}

/// Writes a file and hands it to the hook, as an agent's edit tool does.
pub fn edit(fx: &Fixture, id: &LayerId, path: &str, bytes: &[u8]) -> PathBuf {
    let at = fx.write(id, path, bytes);
    fx.runtime.hook(id, std::slice::from_ref(&at)).unwrap();
    at
}

fn delete(fx: &Fixture, id: &LayerId, path: &str) {
    let at = fx.folder(id).join(path);
    fs::remove_file(&at).unwrap();
    fx.runtime.hook(id, &[at]).unwrap();
}

fn faults(fx: &Fixture, faults: Faults) {
    fx.node.set_faults(faults).unwrap();
}

fn offline() -> Faults {
    Faults {
        unreachable: true,
        ..Faults::default()
    }
}

fn blocked_code(result: crate::Result<Publication>) -> (ErrorCode, Vec<javelin_model::RepoPath>) {
    match result {
        Err(Error::Blocked { code, paths, .. }) => (code, paths),
        Err(error) => (error.code(), Vec::new()),
        Ok(other) => panic!("not refused: {other:?}"),
    }
}

/// Section 9, "Before sending", "The change list", "The frozen request": the request carries
/// the action ID, the observed base and every changed path with its state at the checkpoint;
/// the answer is recorded and the Layer goes on from it.
#[test]
fn section_9_a_publish_sends_the_change_list_to_its_checkpoint_and_records_the_version() {
    let fx = Fixture::new(&[text("a.txt", "a"), text("b.txt", "b")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"a2");
    delete(&fx, &id, "b.txt");
    edit(&fx, &id, "c.txt", b"c");
    let Publication::Published {
        action,
        version,
        changes,
    } = publish(&fx, &fx.runtime, &id).unwrap()
    else {
        panic!("not published");
    };
    assert_eq!(changes, 3);
    let sent = received(&fx.node);
    assert_eq!(sent.len(), 1);
    let request = &sent[0];
    assert_eq!(request.action, action);
    assert_eq!(request.observed_base, 1);
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(request.checkpoint, status.checkpointed);
    let paths: Vec<(&str, bool)> = request
        .changes
        .iter()
        .map(|change| (change.path.as_str(), change.new.is_some()))
        .collect();
    assert_eq!(paths, [("a.txt", true), ("b.txt", false), ("c.txt", true)]);
    assert_eq!(status.publish.outstanding, None);
    assert_eq!(status.publish.last_published.unwrap().version, version);
    assert_eq!(fx.node.versions().unwrap().last().unwrap().number, version);
    // Nothing differs from the reference state now: nothing to publish.
    assert_eq!(
        blocked_code(publish(&fx, &fx.runtime, &id)).0,
        ErrorCode::InvalidInput
    );
    // The reference state is the Layer's own last published version where it is newer than
    // the base: a file it added and then deleted goes as a delete, one it restored to the
    // base's content goes with that content, and b.txt (deleted in both) not at all.
    delete(&fx, &id, "c.txt");
    edit(&fx, &id, "a.txt", b"a");
    let Checkpoint::Complete { position, .. } = fx.runtime.checkpoint(&id, None).unwrap() else {
        panic!("pending");
    };
    let list = fx.runtime.change_list(&id, position).unwrap();
    let paths: Vec<(&str, bool)> = list
        .iter()
        .map(|change| (change.path.as_str(), change.new.is_some()))
        .collect();
    assert_eq!(paths, [("a.txt", true), ("c.txt", false)]);
    // A Layer never conflicts with its own earlier Publish.
    let Publication::Published { .. } = publish(&fx, &fx.runtime, &id).unwrap() else {
        panic!("its own earlier Publish counted against it");
    };
    one_request_per_action(&fx.node);
}

/// Section 9, "One outstanding Publish per Layer": a request made while one is sent and
/// unresolved records nothing and returns `publish_in_flight`; the Layer keeps saving.
#[test]
fn section_9_one_outstanding_publish_per_layer() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"first");
    faults(
        &fx,
        Faults {
            hold_publishes: true,
            ..Faults::default()
        },
    );
    let Publication::InFlight { action } = publish(&fx, &fx.runtime, &id).unwrap() else {
        panic!("an undecided answer is in flight");
    };
    let frozen = fx.runtime.queue().read_publish(id).unwrap().unwrap();
    assert!(frozen.sent);
    assert!(matches!(
        fx.runtime.publish_status(&id).unwrap().outstanding,
        Some(Outstanding::Sent { action: a, .. }) if a == action
    ));
    edit(&fx, &id, "a.txt", b"second");
    let saved = fx.runtime.status(&id).unwrap().saved;
    assert_eq!(
        blocked_code(publish(&fx, &fx.runtime, &id)).0,
        ErrorCode::PublishInFlight
    );
    // Nothing recorded, nothing replaced; the save went in.
    assert_eq!(fx.runtime.queue().read_publish(id).unwrap(), Some(frozen));
    assert!(fx.runtime.status(&id).unwrap().saved >= saved);
    faults(&fx, Faults::default());
    assert!(matches!(fx.sync(), Interactive::Done { .. }));
    let status = fx.runtime.publish_status(&id).unwrap();
    assert_eq!(status.outstanding, None);
    assert_eq!(status.last_published.unwrap().action, action);
    one_request_per_action(&fx.node);
    assert!(received(&fx.node).iter().all(|r| r.action == action));
}

/// Section 10, "Queued Publish" and section 9, "Unsent": offline the Publish is queued, its
/// snapshot durable; asking again moves the same request (same action ID) to the newest
/// checkpoint; status shows "publish queued, offline"; when the node is back exactly that
/// frozen request goes.
#[test]
fn section_10_an_offline_publish_is_queued_and_sent_unchanged_when_the_node_is_back() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    faults(&fx, offline());
    edit(&fx, &id, "a.txt", b"offline one");
    let Publication::Queued {
        action,
        replaced: false,
        ..
    } = publish(&fx, &fx.runtime, &id).unwrap()
    else {
        panic!("offline is queued");
    };
    assert!(matches!(
        fx.runtime.status(&id).unwrap().publish.outstanding,
        Some(Outstanding::Queued { offline: true, .. })
    ));
    let everywhere = fx.reopened().machine_publishes().unwrap();
    assert_eq!(everywhere.len(), 1);
    assert_eq!(everywhere[0].layer, id);
    edit(&fx, &id, "b.txt", b"offline two");
    let Publication::Queued {
        action: again,
        replaced: true,
        ..
    } = publish(&fx, &fx.runtime, &id).unwrap()
    else {
        panic!("offline is queued");
    };
    assert_eq!(again, action);
    let frozen = fx.runtime.queue().read_publish(id).unwrap().unwrap();
    assert!(!frozen.sent, "an unsent request is never frozen offline");
    let checkpoint = frozen.request.request().unwrap().checkpoint;
    assert_eq!(checkpoint, fx.runtime.status(&id).unwrap().checkpointed);
    faults(&fx, Faults::default());
    assert_eq!(
        fx.sync(),
        Interactive::Done {
            layers: 1,
            publishes: 1
        }
    );
    assert_eq!(
        fx.node.received_publishes().unwrap(),
        [frozen.request.bytes]
    );
    let status = fx.runtime.status(&id).unwrap();
    assert_eq!(status.publish.outstanding, None);
    assert_eq!(status.publish.last_published.unwrap().action, action);
    assert_eq!(status.uploaded, status.saved);
}

/// Section 9, "Before sending", "Holds": a queued Publish's snapshot is not blocked by holds
/// created after it.
#[test]
fn section_9_a_queued_publish_is_not_blocked_by_holds_created_after_it() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    faults(&fx, offline());
    edit(&fx, &id, "a.txt", b"queued");
    let Publication::Queued { action, .. } = publish(&fx, &fx.runtime, &id).unwrap() else {
        panic!("offline is queued");
    };
    edit(&fx, &id, "key.pem", PRIVATE_KEY);
    assert_eq!(fx.runtime.status(&id).unwrap().holds.len(), 1);
    faults(&fx, Faults::default());
    assert!(matches!(fx.sync(), Interactive::Done { publishes: 1, .. }));
    assert_eq!(
        fx.runtime
            .publish_status(&id)
            .unwrap()
            .last_published
            .unwrap()
            .action,
        action
    );
}

const PRIVATE_KEY: &[u8] =
    b"-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n";

/// Section 9, "Before sending": an immediate Publish refuses while the Layer has held paths,
/// naming them, and warns on open sibling turns unless forced. Neither records a snapshot.
#[test]
fn section_9_holds_and_open_sibling_turns_refuse_before_anything_is_queued() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let held = fx.layer(Scope::full());
    edit(&fx, &held, "a.txt", b"edited");
    edit(&fx, &held, "key.pem", PRIVATE_KEY);
    let (code, paths) = blocked_code(publish(&fx, &fx.runtime, &held));
    // A key file is held by its path and its contents; the hold's own code is returned.
    assert!(
        matches!(
            code,
            ErrorCode::SecretSuspected | ErrorCode::AmbiguousPathHeld
        ),
        "{code:?}"
    );
    assert_eq!(paths, [p("key.pem")]);
    assert_eq!(fx.runtime.queue().read_publish(held).unwrap(), None);

    let busy = fx.layer(Scope::full());
    edit(&fx, &busy, "a.txt", b"edited");
    let control = fx.runtime.paths(&busy).control_dir();
    javelin_capture::turn::open_turn(&control, "other-session", ProcessRef::current().unwrap())
        .unwrap();
    let mine = PublishOptions {
        session: Some("my-session".into()),
        ..quick()
    };
    let settings = SenderSettings::default();
    let result = fx.runtime.publish(&busy, &fx.parts(), &settings, &mine);
    assert_eq!(blocked_code(result).0, ErrorCode::SiblingTurnOpen);
    assert_eq!(fx.runtime.queue().read_publish(busy).unwrap(), None);
    let forced = PublishOptions {
        force_open: true,
        ..mine
    };
    let result = fx.runtime.publish(&busy, &fx.parts(), &settings, &forced);
    assert!(
        matches!(result, Ok(Publication::Published { .. })),
        "{result:?}"
    );
}

/// Section 9, "Path index and conflict checks", "Result", and section 10, "Status
/// everywhere": the world moving on is no conflict unless a path overlaps; a conflict comes
/// back as data, parks the request and blocks the Layer until the agent or owner acts.
#[test]
fn section_9_when_the_world_moved_disjoint_publishes_apply_and_overlapping_ones_conflict() {
    let fx = Fixture::new(&[text("a.txt", "a"), text("b.txt", "b")]);
    let first = fx.layer(Scope::full());
    let disjoint = fx.layer(Scope::full());
    let overlapping = fx.layer(Scope::full());
    edit(&fx, &first, "a.txt", b"first");
    edit(&fx, &disjoint, "b.txt", b"disjoint");
    edit(&fx, &overlapping, "a.txt", b"overlapping");
    assert!(matches!(
        publish(&fx, &fx.runtime, &first).unwrap(),
        Publication::Published { .. }
    ));
    // A stale base alone is not a conflict.
    assert!(matches!(
        publish(&fx, &fx.runtime, &disjoint).unwrap(),
        Publication::Published { .. }
    ));
    let Publication::Conflict { paths, .. } = publish(&fx, &fx.runtime, &overlapping).unwrap()
    else {
        panic!("an overlapping path conflicts");
    };
    assert_eq!(paths, [p("a.txt")]);
    let status = fx.runtime.status(&overlapping).unwrap();
    assert!(matches!(
        status.publish.outstanding,
        Some(Outstanding::Parked { reason: ParkReason::Conflict, ref conflicts, .. })
            if conflicts == &[p("a.txt")]
    ));
    assert_eq!(fx.runtime.machine_publishes().unwrap().len(), 1);
    // Nothing else from that Layer is published until the agent or owner acts.
    assert_eq!(
        blocked_code(publish(&fx, &fx.runtime, &overlapping)).0,
        ErrorCode::Conflict
    );
    assert!(fx.runtime.dismiss_publish(&overlapping).unwrap());
    assert!(fx.runtime.machine_publishes().unwrap().is_empty());
    // The Layer stayed unchanged.
    assert_eq!(
        fs::read(fx.folder(&overlapping).join("a.txt")).unwrap(),
        b"overlapping"
    );
    one_request_per_action(&fx.node);
}

/// Section 9 and the error codes of section 11: a refusal comes back with the node's code,
/// parks the request (`layer_diverged` as a diverged Layer), and publishes nothing.
#[test]
fn section_9_a_refused_publish_parks_with_the_nodes_code() {
    for (code, reason) in [
        ("path_collision", ParkReason::Refused),
        ("layer_diverged", ParkReason::LayerDiverged),
    ] {
        let fx = Fixture::new(&[text("a.txt", "a")]);
        let id = fx.layer(Scope::full());
        edit(&fx, &id, "Foo.txt", b"collides");
        faults(
            &fx,
            Faults {
                refuse_publishes: Some(code.into()),
                ..Faults::default()
            },
        );
        let Publication::Refused { code: got, .. } = publish(&fx, &fx.runtime, &id).unwrap() else {
            panic!("{code}: not refused");
        };
        assert_eq!(got, code);
        assert!(
            matches!(
                fx.runtime.publish_status(&id).unwrap().outstanding,
                Some(Outstanding::Parked { reason: r, .. }) if r == reason
            ),
            "{code}"
        );
        assert!(fx.node.versions().unwrap().is_empty(), "{code}");
        assert_eq!(fx.runtime.publish_status(&id).unwrap().last_published, None);
    }
}

/// Section 10, "Queued Publish": the queue holds the snapshot's state; its checkpoint is
/// durable when publish returns.
#[test]
fn section_10_a_queued_snapshot_is_durable_before_publish_returns() {
    let fx = Fixture::new(&[text("a.txt", "a")]);
    let id = fx.layer(Scope::full());
    edit(&fx, &id, "a.txt", b"queued");
    let snapshot = fx.runtime.queue_publish(&id, &quick()).unwrap();
    let positions = javelin_log::positions(fx.runtime.paths(&id).log_dir()).unwrap();
    assert!(positions.checkpointed >= snapshot.checkpoint);
    assert!(snapshot.checkpoint > Position::ZERO);
    assert_eq!(snapshot.observed_base, 1);
    let queued = fx.runtime.queue().read_publish(id).unwrap().unwrap();
    assert_eq!(queued.request.request().unwrap().action, snapshot.action);
}
