//! `javelin core publish`, `layer close`, `recovery` and the sender's start, end to end
//! through the binary against a temporary machine root, a temporary HOME and the folder-backed
//! mock node (vcs.md sections 9, 10 and 11).
#![cfg(unix)]

mod core_support;

use std::{fs, path::Path};

use core_support::*;
use javelin_layer::recover::{MACHINE_MARK, OPEN_MARK};
use javelin_model::LayerId;
use javelin_sender::mock::{CallKind, Faults, Hold, HoldPoint, MockNode};
use serde_json::{Value, json};

const BASE: &[(&str, &str)] = &[("README.md", "hello\n"), ("src/main.rs", "fn main() {}\n")];

fn id(layer: &str) -> LayerId {
    LayerId::parse(layer).unwrap()
}

fn faults(root: &Root, faults: Faults) {
    MockNode::in_folder(root.node_dir())
        .unwrap()
        .set_faults(faults)
        .unwrap();
}

fn offline() -> Faults {
    Faults {
        unreachable: true,
        ..Faults::default()
    }
}

/// Versions the node made from this Layer.
fn versions_of(node: &MockNode, layer: &str) -> Vec<u64> {
    node.versions()
        .unwrap()
        .into_iter()
        .filter(|v| v.layer == id(layer))
        .map(|v| v.number)
        .collect()
}

/// The node never saw two different requests for one action, and saw only `action`.
fn one_request(node: &MockNode, action: &str) {
    let received = node.received_publishes().unwrap();
    assert!(!received.is_empty(), "the node received no Publish");
    for bytes in &received {
        assert_eq!(
            bytes, &received[0],
            "two different requests reached the node"
        );
        let request: Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(request["action"], action);
    }
}

fn layer_status(root: &Root, layer: &str) -> Value {
    root.run(&["layer", "status", "--layer", layer])
        .result()
        .clone()
}

#[test]
fn publish_online_sends_the_change_list_and_records_the_version() {
    let root = Root::new(BASE);
    let node = root.node();
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"hello, published\n");
    write(&folder, "notes.txt", b"new\n");
    fs::remove_file(folder.join("src/main.rs")).unwrap();

    // A dry run checkpoints and lists the changes, and sends and queues nothing.
    let dry = root.run_in(&["publish", "--dry-run"], &folder, None);
    let dry = dry.result();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["count"], 3);
    assert_eq!(dry["would_refuse"], Value::Null);
    let ops: Vec<(&str, &str)> = dry["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["path"].as_str().unwrap(), c["op"].as_str().unwrap()))
        .collect();
    assert_eq!(
        ops,
        [
            ("README.md", "put"),
            ("notes.txt", "put"),
            ("src/main.rs", "delete")
        ]
    );
    assert!(node.received_publishes().unwrap().is_empty());
    assert_eq!(
        layer_status(&root, &layer)["publish"]["outstanding"],
        Value::Null
    );

    let published = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    let result = published.result();
    assert_eq!(
        keys(result),
        [
            "action", "changes", "layer", "publish", "readied", "version"
        ]
    );
    assert_eq!(result["publish"], "published");
    assert_eq!(result["version"], 2);
    assert_eq!(result["changes"], 3);
    assert_eq!(versions_of(&node, &layer), [2]);
    one_request(&node, result["action"].as_str().unwrap());
    let status = layer_status(&root, &layer);
    assert_eq!(status["publish"]["outstanding"], Value::Null);
    assert_eq!(status["publish"]["last_published"]["version"], 2);
    assert_eq!(status["uploaded"], status["saved"]);

    // Nothing differs from the reference state now.
    let again = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    assert_eq!(again.code(), "invalid_input", "{}", again.json);
}

#[test]
fn publish_offline_is_queued_and_sync_sends_the_same_request() {
    let root = Root::new(BASE);
    let node = root.node();
    let (layer, folder) = root.layer();
    faults(&root, offline());
    write(&folder, "README.md", b"offline one\n");
    let queued = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    let queued = queued.result();
    assert_eq!(queued["publish"], "queued");
    assert_eq!(queued["offline"], true);
    assert_eq!(queued["replaced"], false);
    let action = queued["action"].as_str().unwrap().to_owned();

    // "publish queued, offline", in the Layer and machine-wide.
    let status = root.run(&["status", "--layer", &layer]);
    let status = status.result();
    let outstanding = &status["layer"]["publish"]["outstanding"];
    assert_eq!(outstanding["state"], "queued", "{status}");
    assert_eq!(outstanding["offline"], true);
    assert_eq!(status["publishes"]["count"], 1);
    assert_eq!(status["publishes"]["queued"], 1);
    assert_eq!(status["publishes"]["list"][0]["layer"], layer.as_str());

    // Asking again offline moves the same request to the newest checkpoint.
    write(&folder, "second.txt", b"offline two\n");
    let again = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    assert_eq!(again.result()["action"], action.as_str());
    assert_eq!(again.result()["replaced"], true);
    assert!(node.received_publishes().unwrap().is_empty());

    faults(&root, Faults::default());
    root.run(&["sync", "--node", &root.node_arg()]).result();
    assert_eq!(versions_of(&node, &layer), [2]);
    one_request(&node, &action);
    let status = layer_status(&root, &layer);
    assert_eq!(status["publish"]["outstanding"], Value::Null);
    assert_eq!(
        status["publish"]["last_published"]["action"],
        action.as_str()
    );
}

#[test]
fn a_publish_while_one_is_sent_and_unresolved_is_publish_in_flight() {
    let root = Root::new(BASE);
    let node = root.node();
    let (layer, folder) = root.layer();
    faults(
        &root,
        Faults {
            hold_publishes: true,
            ..Faults::default()
        },
    );
    write(&folder, "README.md", b"first\n");
    let first = root.run_in(
        &["publish", "--node", &root.node_arg(), "--wait", "0"],
        &folder,
        None,
    );
    assert_eq!(first.code(), "publish_in_flight", "{}", first.json);
    let action = first.json["error"]["detail"]["action"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(first.json["error"]["state"]["layer"], layer.as_str());
    let outstanding = layer_status(&root, &layer)["publish"]["outstanding"].clone();
    assert_eq!(outstanding["state"], "sent");
    assert_eq!(outstanding["action"], action.as_str());

    // A second Publish records nothing and names the outstanding one; the Layer keeps saving.
    write(&folder, "README.md", b"second\n");
    let second = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    assert_eq!(second.code(), "publish_in_flight");
    assert_eq!(second.json["error"]["detail"]["action"], action.as_str());
    assert!(
        second.json["error"]["next"]
            .as_str()
            .unwrap()
            .starts_with("javelin core status")
    );
    let dry = root.run_in(&["publish", "--dry-run"], &folder, None);
    assert_eq!(dry.result()["would_refuse"]["code"], "publish_in_flight");

    faults(&root, Faults::default());
    root.run(&["sync", "--node", &root.node_arg()]).result();
    assert_eq!(versions_of(&node, &layer), [2]);
    one_request(&node, &action);
    assert_eq!(
        layer_status(&root, &layer)["publish"]["last_published"]["action"],
        action.as_str()
    );
}

#[test]
fn a_conflict_comes_back_as_data_and_blocks_the_layer_until_dismissed() {
    let root = Root::new(BASE);
    let node = root.node();
    let (first, first_folder) = root.layer();
    let (second, second_folder) = root.layer();
    write(&first_folder, "README.md", b"from the first\n");
    write(&second_folder, "README.md", b"from the second\n");
    let published = root.run_in(
        &["publish", "--node", &root.node_arg()],
        &first_folder,
        None,
    );
    assert_eq!(published.result()["publish"], "published");

    let conflict = root.run_in(
        &["publish", "--node", &root.node_arg()],
        &second_folder,
        None,
    );
    let result = conflict.result();
    assert_eq!(result["publish"], "conflict", "{result}");
    assert_eq!(
        result["conflicts"],
        json!({"count": 1, "shown": 1, "more": false, "paths": ["README.md"]})
    );
    assert_eq!(
        result["next"],
        format!("javelin core publish --dismiss --layer {second}")
    );
    // The Layer is unchanged, and the conflict shows in status, there and machine-wide.
    assert_eq!(
        fs::read_to_string(second_folder.join("README.md")).unwrap(),
        "from the second\n"
    );
    assert!(versions_of(&node, &second).is_empty());
    let status = root.run(&["status", "--layer", &second]);
    let status = status.result();
    assert_eq!(status["layer"]["publish"]["outstanding"]["state"], "parked");
    assert_eq!(
        status["layer"]["publish"]["outstanding"]["conflicts"],
        json!(["README.md"])
    );
    assert_eq!(status["publishes"]["failed"], 1);

    // Nothing else from that Layer is published until the agent acts.
    let blocked = root.run_in(
        &["publish", "--node", &root.node_arg()],
        &second_folder,
        None,
    );
    assert_eq!(blocked.code(), "conflict", "{}", blocked.json);
    assert_eq!(
        blocked.json["error"]["detail"]["paths"],
        json!(["README.md"])
    );
    assert_eq!(
        blocked.json["error"]["next"],
        format!("javelin core publish --dismiss --layer {second}")
    );
    let dismissed = root.run_in(&["publish", "--dismiss"], &second_folder, None);
    assert_eq!(dismissed.result()["dismissed"], true);
    assert_eq!(
        layer_status(&root, &second)["publish"]["outstanding"],
        Value::Null
    );
    let _ = first;
}

#[test]
fn an_open_turn_of_another_session_is_sibling_turn_open_unless_forced() {
    let root = Root::new(BASE);
    let node = root.node();
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"half done\n");
    // Another session's hook opened its turn in this Layer; its process (this test) is alive.
    let control = root.runtime().paths(&id(&layer)).control_dir();
    javelin_capture::turn::open_turn(
        &control,
        "sibling",
        javelin_os::ProcessRef::current().unwrap(),
    )
    .unwrap();
    let refused = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    assert_eq!(refused.code(), "sibling_turn_open", "{}", refused.json);
    assert_eq!(
        refused.json["error"]["next"],
        format!("javelin core publish --force-open --layer {layer}")
    );
    assert!(node.received_publishes().unwrap().is_empty());
    // The session's own turn is not a sibling's.
    let own = root.run_in(
        &["publish", "--dry-run", "--session", "sibling"],
        &folder,
        None,
    );
    assert_eq!(own.result()["would_refuse"], Value::Null);
    let forced = root.run_in(
        &["publish", "--node", &root.node_arg(), "--force-open"],
        &folder,
        None,
    );
    assert_eq!(forced.result()["publish"], "published");
    // A clean close waits for the sibling's turn to end.
    let close = root.run_in(&["layer", "close"], &folder, None);
    assert_eq!(close.result()["closed"], false);
    assert_eq!(close.result()["reason"], "open_turn");
    assert_eq!(close.result()["open_turns"], json!(["sibling"]));
}

#[test]
fn a_kill_between_the_frozen_request_and_the_answer_is_settled_by_the_next_commands() {
    let root = Root::new(BASE);
    let node = root.node();
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"published once\n");
    let gate = root.dir.path().join("gate");
    let reached = root.dir.path().join("reached");
    let held = javelin_os::FileLock::acquire(&gate).unwrap();
    faults(
        &root,
        Faults {
            hold: Some(Hold {
                call: CallKind::Publish,
                at: HoldPoint::AfterApply,
                gate: gate.clone(),
                reached: reached.clone(),
            }),
            ..Faults::default()
        },
    );
    // The node decided and stored it; the Publish is killed before it hears the answer.
    let mut child = root.spawn(&["publish", "--node", &root.node_arg(), "--layer", &layer]);
    wait_for("the Publish to reach the node", || reached.exists());
    child.kill().unwrap();
    child.wait().unwrap();
    drop(held);
    let frozen = root
        .runtime()
        .queue()
        .read_publish(id(&layer))
        .unwrap()
        .unwrap();
    assert!(frozen.sent, "frozen and marked sent before it went out");
    let action = frozen.request.request().unwrap().action.to_string();

    // The next Publish takes no new snapshot: the frozen one is sent and unresolved.
    let next = root.run_in(&["publish", "--node", &root.node_arg()], &folder, None);
    assert_eq!(next.code(), "publish_in_flight", "{}", next.json);
    assert_eq!(next.json["error"]["detail"]["action"], action.as_str());
    // sync asks the node by action ID: the stored answer, not a second version.
    root.run(&["sync", "--node", &root.node_arg()]).result();
    assert_eq!(versions_of(&node, &layer), [2]);
    one_request(&node, &action);
    let status = layer_status(&root, &layer);
    assert_eq!(status["publish"]["outstanding"], Value::Null);
    assert_eq!(
        status["publish"]["last_published"]["action"],
        action.as_str()
    );
}

/// What a restart leaves behind, written through the engine's public names: the Layer's open
/// mark from another boot, and the machine's pass not run in this one. (The engine's own
/// restart hook is test-only and not in the binary.)
fn pretend_restart(root: &Root, layer: &str) {
    let control = root.runtime().paths(&id(layer)).control_dir();
    fs::write(control.join(OPEN_MARK), "an-earlier-boot").unwrap();
    let mark = root.machine().layout().machine_dir().join(MACHINE_MARK);
    fs::remove_file(mark).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn an_unclean_start_is_recovered_by_the_next_command_and_reported() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"one\n");
    root.run_in(&["hook", "paths", "README.md"], &folder, None)
        .result();
    write(&folder, "README.md", b"two\n");
    root.run_in(&["checkpoint"], &folder, None).result();
    pretend_restart(&root, &layer);
    // The disk holds an earlier logged content, and a file written after the restart.
    write(&folder, "README.md", b"one\n");
    write(&folder, "fresh.txt", b"after the restart\n");

    // status never recovers: it reports the Layer recovering.
    let status = root.run(&["status", "--layer", &layer]);
    let status = status.result();
    assert_eq!(status["layer"]["shape"], "recovering");
    assert_eq!(status["layer"]["recovery"]["unclean"], true);
    assert_eq!(status["recovery"]["recovered_this_boot"], false);
    assert_eq!(status["recovery"]["layers"]["count"], 1);
    // doctor doesn't either: it names the Layer and the command that recovers it.
    let doctor = root.run(&["doctor"]);
    let check = doctor.result()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "recovery.layers")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn", "{check}");
    assert_eq!(check["detail"]["unclean"][0]["layer"], layer.as_str());
    assert_eq!(read(&folder.join("README.md")), "one\n");

    // The next command recovers first: the latest logged content is back, the disk copy kept.
    let report = root.run(&["recovery", "--layer", &layer]);
    let report = report.result();
    assert_eq!(report["recovered"], true, "{report}");
    assert_eq!(report["unclean"], false);
    // No node was named: the local log won, and it is resent when the node is reached.
    assert_eq!(report["resend"], true);
    assert_eq!(report["restored"]["count"], 1);
    let restored = &report["restored"]["paths"][0];
    assert_eq!(restored["path"], "README.md");
    assert_eq!(restored["case"], "earlier_content");
    assert_eq!(
        read(Path::new(restored["stashed"].as_str().unwrap())),
        "one\n"
    );
    assert_eq!(report["kept"]["paths"], json!(["fresh.txt"]));
    assert_eq!(read(&folder.join("README.md")), "two\n");
    assert_eq!(read(&folder.join("fresh.txt")), "after the restart\n");

    let status = root.run(&["status", "--layer", &layer]);
    let status = status.result();
    assert_eq!(status["layer"]["shape"], root.whole_shape());
    assert_eq!(status["layer"]["recovery"]["restored"], 1);
    assert_eq!(
        status["layer"]["recovery"]["next"],
        format!("javelin core recovery --layer {layer}")
    );
    assert_eq!(status["recovery"]["recovered_this_boot"], true);
    let listed = root.run(&["recovery"]);
    assert_eq!(listed.result()["count"], 1);
    assert_eq!(listed.result()["layers"][0]["restored"], 1);
    let doctor = root.run(&["doctor"]);
    let check = doctor.result()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "recovery.layers")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn", "{check}");
    assert_eq!(check["fix"], "javelin core sync");
    assert_eq!(check["detail"]["resend"][0]["layer"], layer.as_str());
    // The node reached, the local suffix goes as a rebase and the Layer is recovered.
    let node = root.node();
    root.run(&["sync", "--node", &root.node_arg()]).result();
    assert_eq!(
        root.run(&["recovery", "--layer", &layer]).result()["resend"],
        false
    );
    assert!(!node.frames(id(&layer)).unwrap().is_empty());
    let doctor = root.run(&["doctor"]);
    let check = doctor.result()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "recovery.layers")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "ok", "{check}");
}

#[test]
fn the_stop_hook_closes_the_layer_cleanly_and_a_subagent_stop_leaves_it_open() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    let open = root
        .runtime()
        .paths(&id(&layer))
        .control_dir()
        .join(OPEN_MARK);
    write(&folder, "README.md", b"edited\n");
    root.run_in(&["hook", "paths", "README.md"], &folder, None)
        .result();
    assert!(open.exists(), "a Layer in use is open");
    let subagent = json!({"session_id": "s1", "cwd": folder, "hook_event_name": "SubagentStop"});
    let stopped = root.run_in(&["hook", "stop"], &folder, Some(&subagent.to_string()));
    assert_eq!(stopped.result()["closed"], false);
    assert!(open.exists());
    let stop = json!({"session_id": "s1", "cwd": folder, "hook_event_name": "Stop"});
    let stopped = root.run_in(&["hook", "stop"], &folder, Some(&stop.to_string()));
    let stopped = stopped.result();
    assert_eq!(stopped["hook"], "stop");
    assert_eq!(stopped["closed"], true);
    assert!(stopped["checkpointed"].is_u64());
    assert!(
        !open.exists(),
        "closed cleanly: a restart finds nothing to recover"
    );
    // The next use opens it again; layer close closes it at session end.
    write(&folder, "README.md", b"edited again\n");
    root.run_in(&["hook", "paths", "README.md"], &folder, None)
        .result();
    assert!(open.exists());
    let closed = root.run_in(&["layer", "close"], &folder, None);
    let closed = closed.result();
    assert_eq!(
        keys(closed),
        [
            "checkpointed",
            "closed",
            "layer",
            "next",
            "open_turns",
            "reason"
        ]
    );
    assert_eq!(closed["closed"], true);
    assert_eq!(closed["reason"], Value::Null);
    assert!(!open.exists());
    // Closed cleanly, a restart leaves nothing to recover in it.
    let mark = root.machine().layout().machine_dir().join(MACHINE_MARK);
    fs::remove_file(mark).unwrap();
    root.run(&["layer", "list"]).result();
    let report = root.run(&["recovery", "--layer", &layer]);
    assert_eq!(report.result()["recovered"], false);
}

#[test]
fn a_hook_with_a_node_starts_the_sender_which_uploads_the_save() {
    let root = Root::new(BASE);
    let node = root.node();
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"sent by the sender\n");
    let node_arg = root.node_arg();
    root.run_env(
        &["hook", "paths", "README.md"],
        &folder,
        None,
        &[("JAVELIN_NODE", &node_arg)],
    )
    .result();
    // Nobody runs sync: the sender the hook started sends the save.
    wait_for("the sender to upload the save", || {
        !node.frames(id(&layer)).unwrap().is_empty()
    });
    assert!(
        sender_pid(&root.root).is_some(),
        "the sender holds its lock"
    );
}

#[test]
fn publish_without_a_node_is_not_built_and_names_queue() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"edit\n");
    let run = root.run_in(&["publish"], &folder, None);
    assert_eq!(run.code(), "not_built");
    assert_eq!(
        run.json["error"]["next"],
        format!("javelin core publish --queue --layer {layer}")
    );
    // --queue needs no network: the snapshot is durable and queued.
    let queued = root.run_in(&["publish", "--queue"], &folder, None);
    assert_eq!(queued.result()["publish"], "queued");
    assert_eq!(
        layer_status(&root, &layer)["publish"]["outstanding"]["state"],
        "queued"
    );
    assert_eq!(
        root.run_in(&["publish", "--update"], &folder, None).code(),
        "not_built"
    );
}
