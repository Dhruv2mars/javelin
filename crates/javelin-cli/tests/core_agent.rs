//! `javelin core`, the agent interface over the new engine (vcs.md section 11), end to end
//! through the binary against a temporary machine root and the folder-backed mock node.
#![cfg(unix)]

mod core_support;

use std::fs;

use core_support::*;
use javelin_model::LayerId;
use javelin_sender::mock::MockNode;
use serde_json::{Value, json};

const BASE: &[(&str, &str)] = &[("README.md", "hello\n"), ("src/main.rs", "fn main() {}\n")];

const LAYER_STATUS_FIELDS: [&str; 18] = [
    "base",
    "budget",
    "checkpointed",
    "dirty_since_ns",
    "folder",
    "holds",
    "layer",
    "not_on_disk",
    "pending_checkpoint_since_ns",
    "publish",
    "queue",
    "recovery",
    "repo",
    "saved",
    "shape",
    "trash",
    "unsaved",
    "uploaded",
];

#[test]
fn a_layer_is_created_hooked_checkpointed_synced_hibernated_and_reopened() {
    let root = Root::new(BASE);
    let created = root.create(&[]);
    let result = created.result();
    assert_eq!(
        keys(result),
        [
            "base",
            "entries",
            "filesystem",
            "folder",
            "layer",
            "materialized",
            "repo",
            "scope",
            "spare",
            "state",
            "tier"
        ]
    );
    assert_eq!(result["state"], "live");
    assert_eq!(result["scope"], root.whole_scope());
    assert_eq!(result["materialized"], true);
    assert_eq!(result["base"], 1);
    let layer = result["layer"].as_str().unwrap().to_owned();
    LayerId::parse(&layer).unwrap();
    let folder = std::path::PathBuf::from(result["folder"].as_str().unwrap());
    assert_eq!(
        fs::read_to_string(folder.join("README.md")).unwrap(),
        "hello\n"
    );

    // An edit tool's hook, with Claude Code's payload on stdin, run inside the Layer.
    write(&folder, "README.md", b"hello, edited\n");
    let payload = json!({
        "session_id": "s1", "cwd": folder, "hook_event_name": "PostToolUse", "tool_name": "Edit",
        "tool_input": {"file_path": folder.join("README.md")},
    });
    let hooked = root.run_in(
        &["hook", "paths", "--agent", "claude-code"],
        &folder,
        Some(&payload.to_string()),
    );
    let hook = hooked.result();
    assert_eq!(
        keys(hook),
        [
            "dirty_since_ns",
            "finish_checkpoint",
            "held",
            "hook",
            "ignored",
            "layer",
            "queued",
            "readied",
            "saved",
            "skipped"
        ]
    );
    assert_eq!(hook["layer"], layer.as_str());
    assert_eq!(hook["saved"], json!([{"path": "README.md", "position": 1}]));

    // A shell command's hook marks the Layer dirty; the checkpoint scans and finds the rest.
    write(&folder, "notes.txt", b"from a shell\n");
    let command = root.run_in(&["hook", "command"], &folder, None);
    assert!(command.result()["dirty_since_ns"].is_i64());
    let checkpoint = root.run_in(&["checkpoint"], &folder, None);
    let checkpoint = checkpoint.result();
    assert_eq!(
        checkpoint["saved"],
        json!([{"path": "notes.txt", "position": 2}])
    );
    assert_eq!(checkpoint["checkpointed"], 3);

    // status, from inside the Layer: the Layer and the machine.
    let status = root.run_in(&["status"], &folder, None);
    let status = status.result();
    assert_eq!(
        keys(status),
        [
            "budget",
            "layer",
            "layers",
            "pressure",
            "publishes",
            "queue",
            "recovery",
            "retry_job",
            "root",
            "scans",
            "sender",
            "trash",
            "unavailable",
            "volume"
        ]
    );
    assert_eq!(keys(&status["layer"]), LAYER_STATUS_FIELDS);
    assert_eq!(status["layer"]["shape"], root.whole_shape());
    assert_eq!(status["layer"]["saved"], 3);
    assert_eq!(status["layer"]["checkpointed"], 3);
    assert_eq!(status["layer"]["uploaded"], 0);
    assert_eq!(status["layer"]["unsaved"], false);
    assert_eq!(status["layer"]["queue"]["item"], true);
    assert_eq!(status["layers"]["count"], 1);
    assert_eq!(status["layers"]["by_state"]["live"], 1);
    assert_eq!(status["queue"]["layers"], 1);
    assert_eq!(
        keys(&status["budget"]),
        ["available", "by_kind", "reserved", "total", "used"]
    );
    assert_eq!(
        keys(&status["trash"]),
        ["charged", "entries", "items", "unrecorded"]
    );
    assert_eq!(status["trash"]["unrecorded"], 0);
    for field in ["behind", "dependency_trees", "ignored_new_paths"] {
        assert!(
            status["unavailable"][field].is_string(),
            "{field} is listed as unavailable"
        );
    }

    // Not hibernated while the node lacks its saves; sync sends them to the mock node.
    let later = (now_secs() + 3600).to_string();
    let early = root.run(&["layer", "hibernate", "--layer", &layer, "--now", &later]);
    assert_eq!(early.result()["hibernated"], false);
    let reasons: Vec<&str> = early.result()["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"node_missing_saves"), "{reasons:?}");
    let node = format!("mock:{}", root.node_dir().display());
    let synced = root.run(&["sync", "--node", &node]);
    assert_eq!(synced.result()["layers"], 1);
    let id = LayerId::parse(&layer).unwrap();
    assert_eq!(
        MockNode::in_folder(root.node_dir())
            .unwrap()
            .frames(id)
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        root.run(&["layer", "status", "--layer", &layer]).result()["uploaded"],
        3
    );

    // Hibernate (from outside the Layer: a process inside it would keep it in use).
    let hibernated = root.run(&["layer", "hibernate", "--layer", &layer, "--now", &later]);
    let hibernated = hibernated.result();
    assert_eq!(hibernated["outcome"], "hibernated", "{hibernated}");
    assert_eq!(hibernated["hibernated"], true);
    assert!(!folder.join("README.md").exists());
    assert_eq!(
        root.run(&["layer", "status", "--layer", &layer]).result()["shape"],
        "hibernated"
    );
    // A checkpoint named from outside refuses with the next command, and the state.
    let refused = root.run(&["checkpoint", "--layer", &layer]);
    assert_eq!(refused.code(), "invalid_input");
    assert_eq!(refused.json["error"]["state"]["state"], "hibernated");

    let opened = root.run(&["layer", "open", "--layer", &layer]);
    assert_eq!(opened.result()["action"], "reopened");
    assert_eq!(
        fs::read_to_string(folder.join("README.md")).unwrap(),
        "hello, edited\n"
    );
    assert_eq!(
        fs::read_to_string(folder.join("notes.txt")).unwrap(),
        "from a shell\n"
    );
    assert_eq!(
        root.run(&["layer", "open", "--layer", &layer]).result()["action"],
        "already_open"
    );

    let listed = root.run(&["layer", "list"]);
    assert_eq!(listed.result()["count"], 1);
    assert_eq!(listed.result()["layers"][0]["layer"], layer.as_str());
    assert_eq!(listed.result()["layers"][0]["state"], "live");
}

#[test]
fn the_session_start_hook_reopens_a_hibernated_layer_it_runs_in() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    root.run(&["checkpoint", "--layer", &layer]).result();
    let node = format!("mock:{}", root.node_dir().display());
    root.run(&["sync", "--node", &node]).result();
    let later = (now_secs() + 3600).to_string();
    assert_eq!(
        root.run(&["layer", "hibernate", "--layer", &layer, "--now", &later])
            .result()["hibernated"],
        true
    );
    let payload = json!({"session_id": "s", "cwd": folder, "hook_event_name": "SessionStart", "source": "startup"});
    let started = root.run_in(
        &["hook", "session-start", "--agent", "claude-code"],
        &folder,
        Some(&payload.to_string()),
    );
    let started = started.result();
    assert_eq!(started["readied"], "reopened");
    assert!(started["context"].as_str().unwrap().contains(&layer));
    assert_eq!(
        fs::read_to_string(folder.join("README.md")).unwrap(),
        "hello\n"
    );
}

#[test]
fn a_hook_outside_any_layer_does_nothing_and_succeeds() {
    let root = Root::new(BASE);
    let outside = root.dir.path().join("elsewhere");
    fs::create_dir_all(&outside).unwrap();
    for kind in ["paths", "command", "stop", "session-start"] {
        let payload = json!({"cwd": outside, "tool_input": {"file_path": outside.join("a.txt")}});
        let run = root.run_in(
            &["hook", kind, "--agent", "codex"],
            &outside,
            Some(&payload.to_string()),
        );
        assert_eq!(run.result()["layer"], Value::Null);
        assert_eq!(run.result()["skipped"], "not_in_layer");
    }
}

#[test]
fn guards_hold_new_build_output_secrets_bulk_adds_and_large_files() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    let dist = write(&folder, "dist/app.js", b"bundle\n");
    let secret = write(
        &folder,
        "config.txt",
        b"aws_access_key_id = AKIAQWERTYUIOPASDFGH\n",
    );
    let hooked = root.run_in(
        &[
            "hook",
            "paths",
            dist.to_str().unwrap(),
            secret.to_str().unwrap(),
        ],
        &folder,
        None,
    );
    let held = &hooked.result()["held"];
    assert_eq!(
        held,
        &json!([
            {"path": "config.txt", "codes": ["secret_suspected"]},
            {"path": "dist/app.js", "codes": ["ambiguous_path_held"]},
        ])
    );

    // A huge new folder, found by the checkpoint's scan.
    let bulk = folder.join("vendor/bulk");
    fs::create_dir_all(&bulk).unwrap();
    for i in 0..5_001 {
        fs::write(bulk.join(format!("{i}.txt")), b"x").unwrap();
    }
    // A file over the 100 MB size cap (sparse: no bytes written).
    let big = fs::File::create(folder.join("big.bin")).unwrap();
    big.set_len(100 * 1024 * 1024 + 1).unwrap();
    drop(big);
    root.run_in(&["hook", "command"], &folder, None).result();
    root.run_in(&["checkpoint"], &folder, None).result();

    let holds = root.run(&["hold", "list", "--layer", &layer]);
    let holds = holds.result();
    let codes: std::collections::BTreeSet<String> = holds["holds"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|h| {
            h["codes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c.as_str().unwrap().to_owned())
        })
        .collect();
    for code in [
        "ambiguous_path_held",
        "bulk_add_suspected",
        "large_file_held",
        "secret_suspected",
    ] {
        assert!(codes.contains(code), "{code} in {codes:?}");
    }
    assert_eq!(holds["count"], holds["holds"].as_array().unwrap().len());
    let next = holds["holds"][0]["next"].as_str().unwrap();
    assert!(next.starts_with("javelin core release "), "{next}");

    // Releasing saves it at a new position; status no longer lists it.
    let released = root.run(&["release", "dist/app.js", "--layer", &layer]);
    assert_eq!(released.result()["saved"][0]["path"], "dist/app.js");
    let status = root.run(&["layer", "status", "--layer", &layer]);
    let paths: Vec<&str> = status.result()["holds"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["path"].as_str().unwrap())
        .collect();
    assert!(!paths.contains(&"dist/app.js"));
    // Nothing is held there any more: release answers not_found.
    assert_eq!(
        root.run(&["release", "dist/app.js", "--layer", &layer])
            .code(),
        "not_found"
    );
}

#[test]
fn widen_and_narrow_change_a_sparse_layers_scope() {
    let root = Root::new(&[
        ("README.md", "r\n"),
        ("src/a.rs", "a\n"),
        ("docs/b.md", "b\n"),
    ]);
    let created = root.run(&["layer", "create", "--scope", "src"]);
    let layer = created.result()["layer"].as_str().unwrap().to_owned();
    let folder = std::path::PathBuf::from(created.result()["folder"].as_str().unwrap());
    assert_eq!(created.result()["scope"], json!({"sparse": ["src"]}));
    assert!(!folder.join("docs/b.md").exists());
    let status = root.run(&["layer", "status", "--layer", &layer]);
    assert_eq!(status.result()["shape"], "sparse");
    assert!(status.result()["not_on_disk"].as_u64().unwrap() > 0);

    let widened = root.run(&["widen", "docs", "--layer", &layer]);
    assert_eq!(
        widened.result()["scope"],
        json!({"sparse": ["docs", "src"]})
    );
    assert_eq!(fs::read_to_string(folder.join("docs/b.md")).unwrap(), "b\n");

    // Held content refuses the narrow, as data; nothing changes. (Unsaved edits don't: the
    // narrow's own reconcile saves them first.)
    write(&folder, "docs/b.md", b"edited\n");
    write(&folder, "docs/server.pem", b"key\n");
    let refused = root.run(&["narrow", "docs", "--layer", &layer]);
    let refused = refused.result();
    assert_eq!(refused["narrowed"], false, "{refused}");
    assert_eq!(refused["blocked"], json!(["docs/server.pem"]));
    assert!(folder.join("docs/b.md").exists());
    root.run(&["release", "docs/server.pem", "--layer", &layer])
        .result();
    let narrowed = root.run(&["narrow", "docs", "--layer", &layer]);
    assert_eq!(narrowed.result()["narrowed"], true, "{}", narrowed.json);
    assert_eq!(narrowed.result()["scope"], json!({"sparse": ["src"]}));
    assert!(!folder.join("docs/b.md").exists());
}

#[test]
fn the_trash_queue_is_listed_and_drained() {
    let root = Root::new(BASE);
    let (layer, _) = root.layer();
    root.run(&["checkpoint", "--layer", &layer]).result();
    root.run(&[
        "sync",
        "--node",
        &format!("mock:{}", root.node_dir().display()),
    ])
    .result();
    let later = (now_secs() + 3600).to_string();
    root.run(&["layer", "hibernate", "--layer", &layer, "--now", &later])
        .result();
    let listed = root.run(&["trash", "status"]);
    let listed = listed.result();
    assert_eq!(listed["items"], 1);
    assert_eq!(listed["records"][0]["kind"], "hibernation");
    assert_eq!(listed["records"][0]["layer"], layer.as_str());
    assert!(listed["entries"].as_u64().unwrap() > 0);
    let drained = root.run(&["trash", "drain"]);
    assert_eq!(drained.result()["retired"], 1);
    assert_eq!(drained.result()["remaining"], 0);
    assert_eq!(root.run(&["trash", "status"]).result()["items"], 0);
}

#[test]
fn a_deleted_folder_is_rebuilt_from_base_and_log() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"mine\n");
    root.run_in(&["checkpoint"], &folder, None).result();
    fs::remove_dir_all(&folder).unwrap();
    let rebuilt = root.run(&["layer", "rebuild", "--layer", &layer]);
    assert_eq!(rebuilt.result()["rebuilt"], true);
    assert_eq!(
        fs::read_to_string(folder.join("README.md")).unwrap(),
        "mine\n"
    );
}

#[test]
fn a_lazy_layer_is_materialized_on_first_use() {
    let root = Root::new(BASE);
    let created = root.create(&["--lazy"]);
    assert_eq!(created.result()["state"], "lazy");
    assert_eq!(created.result()["materialized"], false);
    let layer = created.result()["layer"].as_str().unwrap().to_owned();
    let opened = root.run(&["layer", "open", "--layer", &layer]);
    assert_eq!(opened.result()["action"], "materialized");
    assert_eq!(opened.result()["status"]["shape"], root.whole_shape());
}

#[test]
fn without_json_success_is_text_on_stdout_and_an_error_is_text_on_stderr() {
    let root = Root::new(BASE);
    let ok = root.human(&["layer", "list"], root.dir.path());
    assert_eq!(ok.exit, 0);
    assert!(ok.stdout.starts_with("0 Layers"), "{}", ok.stdout);
    assert!(serde_json::from_str::<Value>(&ok.stdout).is_err());
    let failed = root.human(&["publish", "--update"], root.dir.path());
    assert_eq!(failed.exit, 1);
    assert!(failed.stdout.is_empty());
    assert!(
        failed.stderr.contains("not_built") && failed.stderr.contains("next: "),
        "{}",
        failed.stderr
    );
}

#[test]
fn help_and_version_answer_in_the_contract() {
    let root = Root::new(BASE);
    let help = root.run(&["help"]);
    let commands = help.result()["commands"].as_array().unwrap();
    for name in [
        "layer create",
        "status",
        "doctor",
        "hooks install",
        "hook paths",
        "publish",
    ] {
        assert!(commands.iter().any(|c| c["name"] == name), "{name}");
    }
    assert_eq!(
        commands.iter().find(|c| c["name"] == "publish").unwrap()["built"],
        true
    );
    assert_eq!(
        commands
            .iter()
            .find(|c| c["name"] == "layer update")
            .unwrap()["built"],
        false
    );
    let version = root.run(&["version"]);
    assert_eq!(version.result()["contract"], 1);
}
