//! `javelin core hooks install` and `doctor`, against temporary home folders only: the runner
//! sets HOME (and clears the tools' own folder variables) for every run.
#![cfg(unix)]

mod core_support;

use std::fs;

use core_support::*;
use serde_json::{Value, json};

const BASE: &[(&str, &str)] = &[("README.md", "hello\n")];

fn read(path: &std::path::Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn hooks_install_is_idempotent_reversible_and_keeps_the_users_hooks() {
    let root = Root::new(BASE);
    let claude = root.home.join(".claude/settings.json");
    fs::create_dir_all(claude.parent().unwrap()).unwrap();
    let mine = json!({
        "model": "opus",
        "hooks": {
            "PostToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "my-linter"}]}],
            "Notification": [{"hooks": [{"type": "command", "command": "say done"}]}],
        },
    });
    fs::write(&claude, serde_json::to_vec_pretty(&mine).unwrap()).unwrap();
    // Another tool's file that isn't JSON is refused and left byte for byte.
    let gemini = root.home.join(".gemini/settings.json");
    fs::create_dir_all(gemini.parent().unwrap()).unwrap();
    fs::write(&gemini, "{ not json").unwrap();

    let refused = root.run(&["hooks", "install"]);
    assert_eq!(refused.code(), "invalid_input");
    assert_eq!(fs::read_to_string(&gemini).unwrap(), "{ not json");
    let tools = refused.json["error"]["detail"]["tools"].as_array().unwrap();
    let status = |tool: &str| {
        tools.iter().find(|t| t["tool"] == tool).unwrap()["status"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(status("gemini-cli"), "refused");
    assert_eq!(status("claude-code"), "installed");
    // The OS retry job is written on the same run.
    assert_eq!(
        refused.json["error"]["detail"]["retry_job"]["status"],
        "installed"
    );
    fs::remove_file(&gemini).unwrap();

    let installed = root.run(&["hooks", "install"]);
    let result = installed.result();
    for tool in result["tools"].as_array().unwrap() {
        assert!(
            ["installed", "unchanged"].contains(&tool["status"].as_str().unwrap()),
            "{tool}"
        );
    }
    assert_eq!(result["retry_job"]["status"], "unchanged");
    assert_eq!(result["retry_job"]["loaded"], false);
    for file in result["retry_job"]["files"].as_array().unwrap() {
        let file = std::path::Path::new(file.as_str().unwrap());
        assert!(
            file.starts_with(&root.home) && file.is_file(),
            "{}",
            file.display()
        );
    }
    // The user's entries and keys stay; Javelin's are added beside them.
    let doc = read(&claude);
    assert_eq!(doc["model"], "opus");
    assert_eq!(doc["hooks"]["Notification"], mine["hooks"]["Notification"]);
    let post = doc["hooks"]["PostToolUse"].as_array().unwrap();
    assert_eq!(post[0], mine["hooks"]["PostToolUse"][0]);
    let commands: Vec<&str> = post
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap())
        .map(|h| h["command"].as_str().unwrap())
        .collect();
    assert!(
        commands
            .iter()
            .any(|c| c.contains("core hook paths --agent claude-code"))
    );
    assert!(
        commands
            .iter()
            .any(|c| c.contains("core hook command --agent claude-code"))
    );
    for event in ["Stop", "SessionStart"] {
        assert!(doc["hooks"][event].is_array(), "{event}");
    }
    let backup = root.home.join(".claude/settings.json.javelin-backup");
    assert_eq!(read(&backup), mine);
    for file in [
        ".codex/hooks.json",
        ".cursor/hooks.json",
        ".gemini/settings.json",
    ] {
        assert!(root.home.join(file).is_file(), "{file}");
    }
    assert_eq!(read(&root.home.join(".cursor/hooks.json"))["version"], 1);

    // A second install changes nothing, byte for byte.
    let before: Vec<Vec<u8>> = [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".cursor/hooks.json",
        ".gemini/settings.json",
    ]
    .iter()
    .map(|f| fs::read(root.home.join(f)).unwrap())
    .collect();
    let again = root.run(&["hooks", "install"]);
    for tool in again.result()["tools"].as_array().unwrap() {
        assert_eq!(tool["status"], "unchanged", "{tool}");
    }
    assert_eq!(again.result()["retry_job"]["status"], "unchanged");
    let after: Vec<Vec<u8>> = [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".cursor/hooks.json",
        ".gemini/settings.json",
    ]
    .iter()
    .map(|f| fs::read(root.home.join(f)).unwrap())
    .collect();
    assert_eq!(before, after);

    // doctor sees every tool's hooks and the retry job.
    let doctor = root.run(&["doctor"]);
    let checks = doctor.result()["checks"].as_array().unwrap();
    for id in [
        "hooks.claude_code",
        "hooks.codex",
        "hooks.cursor",
        "hooks.gemini_cli",
        "retry_job.installed",
    ] {
        let check = checks.iter().find(|c| c["id"] == id).unwrap();
        assert_eq!(check["status"], "ok", "{check}");
    }

    // Uninstall takes out only Javelin's entries; files Javelin made are removed.
    let removed = root.run(&["hooks", "uninstall"]);
    let tools = removed.result()["tools"].as_array().unwrap();
    assert_eq!(
        tools.iter().find(|t| t["tool"] == "claude-code").unwrap()["status"],
        "removed"
    );
    assert_eq!(read(&claude), mine);
    for file in [
        ".codex/hooks.json",
        ".cursor/hooks.json",
        ".gemini/settings.json",
    ] {
        assert!(!root.home.join(file).exists(), "{file}");
    }
    assert_eq!(removed.result()["retry_job"]["status"], "removed");
    let doctor = root.run(&["doctor"]);
    let check = doctor.result()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "hooks.claude_code")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn");
    assert_eq!(
        check["fix"],
        "javelin core hooks install --agent claude-code"
    );
}

#[test]
fn hooks_install_writes_through_a_link_and_keeps_the_files_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = Root::new(BASE);
    // The user's settings live in a dotfiles folder, private, behind a link.
    let real = root.home.join("dotfiles/settings.json");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    let mine = json!({"env": {"TOKEN": "private"}});
    fs::write(&real, serde_json::to_vec_pretty(&mine).unwrap()).unwrap();
    fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
    let link = root.home.join(".claude/settings.json");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(&real, &link).unwrap();
    let stands = |what: &str| {
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{what}: the link was replaced"
        );
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600,
            "{what}: the file's permissions changed"
        );
    };

    root.run(&["hooks", "install", "--agent", "claude-code"])
        .result();
    stands("install");
    assert_eq!(read(&real)["env"], mine["env"]);
    assert!(read(&real)["hooks"]["Stop"].is_array());
    let backup = root.home.join(".claude/settings.json.javelin-backup");
    assert_eq!(
        fs::metadata(&backup).unwrap().permissions().mode() & 0o777,
        0o600
    );

    root.run(&["hooks", "uninstall", "--agent", "claude-code"])
        .result();
    stands("uninstall");
    assert_eq!(read(&real), mine);

    // A link to a missing file is refused and left as it is.
    let dangling = root.home.join(".gemini/settings.json");
    fs::create_dir_all(dangling.parent().unwrap()).unwrap();
    symlink(root.home.join("dotfiles/gone.json"), &dangling).unwrap();
    let refused = root.run(&["hooks", "install", "--agent", "gemini-cli"]);
    assert_eq!(refused.code(), "invalid_input");
    assert!(
        fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(!root.home.join("dotfiles/gone.json").exists());
}

#[test]
fn installed_hook_commands_run_this_binary_and_save_into_the_layer() {
    let root = Root::new(BASE);
    root.run(&["hooks", "install", "--agent", "claude-code"])
        .result();
    let doc = read(&root.home.join(".claude/settings.json"));
    let command = doc["hooks"]["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        command.starts_with(&format!("'{}'", env!("CARGO_BIN_EXE_javelin"))),
        "{command}"
    );
    let (_, folder) = root.layer();
    write(&folder, "README.md", b"through the installed hook\n");
    let payload = json!({"cwd": folder, "tool_name": "Write", "tool_input": {"file_path": folder.join("README.md")}});
    // The tool runs the command through a shell, with the payload on stdin.
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("{command} --json"))
        .current_dir(&folder)
        .env("HOME", &root.home)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let json = one_object(&String::from_utf8(output.stdout).unwrap());
    assert_eq!(json["result"]["saved"][0]["path"], "README.md");
}

const DOCTOR_IDS: [&str; 26] = [
    "budget",
    "hooks.claude_code",
    "hooks.codex",
    "hooks.cursor",
    "hooks.gemini_cli",
    "indexing.exclusions",
    "intents.leftover",
    "journal.available",
    "limits",
    "locks.stale",
    "native_modules",
    "procs.uninspectable",
    "recovery.layers",
    "retry_job.installed",
    "retry_job.lingering",
    "store.base_indexes",
    "store.dependencies",
    "store.frozen_trees",
    "store.local",
    "trash.backlog",
    "volume.direct_io",
    "volume.marker",
    "volume.mount",
    "volume.tier",
    "volume.watcher_helper",
    "watcher.coverage",
];

#[test]
fn doctor_lists_every_check_with_a_stable_id_status_and_fix() {
    let root = Root::new(BASE);
    let doctor = root.run(&["doctor"]);
    let result = doctor.result();
    let checks = result["checks"].as_array().unwrap();
    let mut ids: Vec<&str> = checks.iter().map(|c| c["id"].as_str().unwrap()).collect();
    ids.sort();
    assert_eq!(ids, DOCTOR_IDS);
    let mut total = 0;
    for check in checks {
        assert_eq!(keys(check), ["detail", "fix", "id", "status", "summary"]);
        let status = check["status"].as_str().unwrap();
        assert!(
            ["ok", "warn", "fail", "not_available", "not_applicable"].contains(&status),
            "{check}"
        );
        assert!(
            check["summary"].as_str().is_some_and(|s| !s.is_empty()),
            "{check}"
        );
        if status == "warn" || status == "fail" {
            assert!(
                check["fix"]
                    .as_str()
                    .is_some_and(|f| f.starts_with("javelin") || f.starts_with("loginctl")),
                "{check}"
            );
        }
        total += 1;
    }
    let counts = &result["counts"];
    let sum: u64 = ["ok", "warn", "fail", "not_available", "not_applicable"]
        .iter()
        .map(|k| counts[k].as_u64().unwrap())
        .sum();
    assert_eq!(sum, total);
    let tier = checks.iter().find(|c| c["id"] == "volume.tier").unwrap();
    assert!(["clone", "sparse_only"].contains(&tier["detail"]["tier"].as_str().unwrap()));
    let budget = checks.iter().find(|c| c["id"] == "budget").unwrap();
    assert!(budget["detail"]["total"].as_u64().unwrap() > 0);
    let indexes = checks
        .iter()
        .find(|c| c["id"] == "store.base_indexes")
        .unwrap();
    assert_eq!(indexes["status"], "ok");
    assert_eq!(indexes["detail"]["verified"], 1);
    // An idle doctor run records the probe baseline.
    let limits = checks.iter().find(|c| c["id"] == "limits").unwrap();
    assert!(limits["detail"]["baseline_us"].is_u64(), "{limits}");
}

#[test]
fn doctor_finds_a_leftover_intent_and_names_its_fix() {
    let root = Root::new(BASE);
    let (layer, _) = root.layer();
    let id = javelin_model::LayerId::parse(&layer).unwrap();
    let paths = root.runtime().paths(&id);
    fs::write(paths.scope_intent(), b"{}").unwrap();
    let doctor = root.run(&["doctor"]);
    let check = doctor.result()["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == "intents.leftover")
        .unwrap()
        .clone();
    assert_eq!(check["status"], "warn", "{check}");
    assert_eq!(check["detail"]["intents"][0]["kind"], "scope");
    assert!(check["fix"].as_str().unwrap().contains(&layer));
}

#[test]
fn setup_makes_a_root_and_reports_its_tier() {
    let dir = tempfile::tempdir().unwrap();
    let root = Root::new(BASE);
    let fresh = dir.path().canonicalize().unwrap().join("fresh");
    let run = root.run(&["setup", "--root", fresh.to_str().unwrap()]);
    assert_eq!(run.result()["created"], true);
    assert!(["clone", "sparse_only"].contains(&run.result()["tier"].as_str().unwrap()));
    let again = root.run(&["setup", "--root", fresh.to_str().unwrap()]);
    assert_eq!(again.result()["created"], false);
}
