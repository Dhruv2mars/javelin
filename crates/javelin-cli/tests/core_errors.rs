//! Every error code a `javelin core` command can return today, produced through the binary.
//! Codes no command can reach yet are listed in docs/architecture/agent-cli.md with the
//! reason; `every_code_is_reached_here_or_listed_unreachable` keeps the two lists whole.
#![cfg(unix)]

mod core_support;

use std::{collections::BTreeSet, fs};

use core_support::*;
use javelin_machine::Volume;
use javelin_model::{DeviceId, ErrorCode, LayerId};
use javelin_sender::mock::{Faults, MockNode};
use serde_json::json;

const BASE: &[(&str, &str)] = &[("README.md", "hello\n")];

/// Codes no command reaches today, each with why. Kept in step with agent-cli.md.
const UNREACHABLE: [(&str, &str); 6] = [
    ("deps_shared", "dependency trees (section 5) are not built"),
    ("deps_missing", "dependency trees (section 5) are not built"),
    ("update_incomplete", "Update and Stack are not built"),
    (
        "pending_capture",
        "the runtime finishes a pending checkpoint in the same call; no journal source is wired",
    ),
    (
        "busy",
        "only a base build returns it, and no command builds a base",
    ),
    (
        "layer_diverged",
        "reached as data, not as an error: the sender parks the item and status names the code",
    ),
];

/// `sibling_turn_open`, `publish_in_flight` and `conflict` are reached in core_publish.rs.
const REACHED: [&str; 16] = [
    "invalid_input",
    "not_found",
    "not_built",
    "budget_exceeded",
    "disk_full",
    "corrupt",
    "unsupported",
    "io_error",
    "offline",
    "ambiguous_path_held",
    "secret_suspected",
    "bulk_add_suspected",
    "large_file_held",
    "sibling_turn_open",
    "publish_in_flight",
    "conflict",
];

#[test]
fn every_code_is_reached_here_or_listed_unreachable() {
    let mut all: BTreeSet<&str> = REACHED.into_iter().collect();
    all.extend(UNREACHABLE.iter().map(|(code, _)| *code));
    let codes: BTreeSet<&str> = ErrorCode::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(all, codes);
    let doc = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/architecture/agent-cli.md"
    ))
    .unwrap();
    for (code, _) in UNREACHABLE {
        assert!(
            doc.contains(&format!("`{code}`")),
            "{code} is listed in agent-cli.md"
        );
    }
}

#[test]
fn bad_input_is_invalid_input() {
    let root = Root::new(BASE);
    for args in [
        &["layer", "list", "--bogus"][..],
        &["frobnicate"],
        &["layer", "status", "--layer", "not-an-id"],
        &["layer", "list", "--limit", "many"],
        &["layer", "create", "--full", "--scope", "src"],
        &["hooks", "install", "--agent", "vim"],
    ] {
        let run = root.run(args);
        assert_eq!(run.code(), "invalid_input", "{args:?}: {}", run.json);
        assert_eq!(run.json["error"]["next"], "javelin core help");
    }
}

/// vcs.md section 4, the filesystem support matrix: a volume that cannot clone holds sparse
/// Layers only, and says how to get a full one.
#[test]
fn a_full_layer_needs_a_volume_that_clones() {
    let root = Root::new(BASE);
    for args in [&["layer", "create"][..], &["layer", "create", "--full"]] {
        let run = root.run(args);
        if root.clones() {
            assert_eq!(run.result()["scope"], "full", "{args:?}");
        } else {
            assert_eq!(run.code(), "unsupported", "{args:?}: {}", run.json);
            let error = &run.json["error"];
            assert!(
                error["message"].as_str().unwrap().contains("sparse"),
                "{error}"
            );
            assert!(!error["next"].as_str().unwrap().is_empty(), "{error}");
        }
    }
}

#[test]
fn an_unknown_layer_is_not_found() {
    let root = Root::new(BASE);
    let missing = LayerId::generate().unwrap().to_string();
    let run = root.run(&["layer", "status", "--layer", &missing]);
    assert_eq!(run.code(), "not_found");
    assert_eq!(run.json["error"]["next"], "javelin core layer list");
}

#[test]
fn the_specs_commands_from_other_areas_are_not_built() {
    let root = Root::new(BASE);
    for args in [
        &["publish", "--update"][..],
        &["layer", "update"],
        &["ls"],
        &["show"],
        &["search"],
        &["env"],
        &["deps"],
        &["rebuild"],
        &["changed"],
        &["hash"],
        &["purge"],
        &["watch"],
        &["stack"],
        &["status", "--ignored"],
        &["sync"],
        &["sync", "--node", "https://node.example"],
    ] {
        let run = root.run(args);
        assert_eq!(run.code(), "not_built", "{args:?}");
    }
}

#[test]
fn a_create_that_cannot_fit_is_budget_exceeded_and_names_what_to_close() {
    let root = Root::new(BASE);
    let (first, _) = root.layer();
    let machine = root.machine();
    let used = machine.budget().record().unwrap().used();
    machine.budget().set_total(used + 1).unwrap();
    let run = root.create(&[]);
    assert_eq!(run.code(), "budget_exceeded", "{}", run.json);
    let detail = &run.json["error"]["detail"];
    assert!(detail["needed"].as_u64().unwrap() > detail["available"].as_u64().unwrap());
    assert!(
        detail["close"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l == first.as_str()),
        "{detail}"
    );
    assert!(run.json["error"]["next"].as_str().unwrap().contains(&first));
}

#[test]
fn a_volume_at_its_reserve_is_disk_full() {
    let root = Root::new(BASE);
    Volume::set_reserve(root.machine().layout(), Some(u64::MAX)).unwrap();
    let run = root.create(&[]);
    assert_eq!(run.code(), "disk_full");
    assert_eq!(run.json["error"]["next"], "javelin core trash drain");
}

#[test]
fn a_damaged_layer_record_is_corrupt_and_a_newer_one_unsupported() {
    let root = Root::new(BASE);
    let (layer, _) = root.layer();
    let id = LayerId::parse(&layer).unwrap();
    let record = root.runtime().paths(&id).record();
    let good = fs::read_to_string(&record).unwrap();
    fs::write(&record, "{\"format\": 1,").unwrap();
    let run = root.run(&["layer", "status", "--layer", &layer]);
    assert_eq!(run.code(), "corrupt");
    let newer = good.replacen("\"format\": 1", "\"format\": 99", 1);
    assert_ne!(newer, good);
    fs::write(&record, newer).unwrap();
    assert_eq!(
        root.run(&["layer", "status", "--layer", &layer]).code(),
        "unsupported"
    );
}

#[test]
fn a_root_whose_volume_is_gone_is_io_error_and_names_setup() {
    let root = Root::new(BASE);
    fs::remove_file(root.root.join(javelin_machine::VOLUME_MARKER)).unwrap();
    let run = root.run(&["status"]);
    assert_eq!(run.code(), "io_error");
    assert!(
        run.json["error"]["next"]
            .as_str()
            .unwrap()
            .starts_with("javelin core setup --root")
    );
}

#[test]
fn sync_with_the_node_unreachable_is_offline_and_counts_what_remains() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"edit\n");
    root.run_in(&["hook", "paths", "README.md"], &folder, None)
        .result();
    MockNode::in_folder(root.node_dir())
        .unwrap()
        .set_faults(Faults {
            unreachable: true,
            ..Faults::default()
        })
        .unwrap();
    let node = format!("mock:{}", root.node_dir().display());
    let run = root.run(&["sync", "--node", &node]);
    assert_eq!(run.code(), "offline");
    assert_eq!(run.json["error"]["detail"], json!({"remaining": 1}));
    assert_eq!(run.json["error"]["next"], "javelin core sync");
    assert_eq!(
        root.run(&["layer", "status", "--layer", &layer]).result()["uploaded"],
        0
    );
}

#[test]
fn a_second_device_appending_to_a_layer_shows_layer_diverged_in_status() {
    let root = Root::new(BASE);
    let (layer, folder) = root.layer();
    write(&folder, "README.md", b"one\n");
    root.run_in(&["hook", "paths", "README.md"], &folder, None)
        .result();
    let node = format!("mock:{}", root.node_dir().display());
    root.run(&["sync", "--node", &node]).result();
    // The same Layer's log, sent as another device: the node keeps one writer per Layer.
    let device = root.root.join("machine/device.id");
    fs::write(&device, DeviceId::generate().unwrap().to_string()).unwrap();
    write(&folder, "README.md", b"two\n");
    root.run_in(&["hook", "paths", "README.md"], &folder, None)
        .result();
    root.run(&["sync", "--node", &node]).result();
    let status = root.run(&["layer", "status", "--layer", &layer]);
    let parked = status.result()["queue"]["parked"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(parked.starts_with("layer_diverged"), "{}", status.json);
}
