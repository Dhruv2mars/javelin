//! The runner against recorded probe output: the table finds its lines, the exit codes hold.
//! No probe runs here.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use javelin_vcs_gate::{
    GATES, Measure, PROBES, Platform, ProbeRun, ProbeStatus, Report, Selector, Status,
};
use serde_json::Value;

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn fixtures(platform: &str) -> PathBuf {
    manifest_dir().join("tests/fixtures").join(platform)
}

fn recorded(dir: &Path) -> Vec<ProbeRun> {
    PROBES
        .iter()
        .map(|p| {
            let out = fs::read_to_string(dir.join(format!("{}.out", p.name)))
                .unwrap_or_else(|e| panic!("{}.out in {}: {e}", p.name, dir.display()));
            ProbeRun::from_output(p.name, Ok(()), &out)
        })
        .collect()
}

#[test]
fn every_probe_script_is_known_to_the_runner() {
    let dir = manifest_dir().join("../vcs-probes");
    let scripts: BTreeSet<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".sh") && name != "gate.sh")
        .collect();
    let known: BTreeSet<String> = PROBES.iter().map(|p| p.script()).collect();
    assert_eq!(
        scripts, known,
        "tools/vcs-probes and PROBES in tools/vcs-gate/src/table.rs must list the same scripts"
    );
}

#[test]
fn the_table_is_well_formed() {
    let mut ids = BTreeSet::new();
    for gate in GATES {
        assert!(ids.insert(gate.id), "{} appears twice", gate.id);
        assert!(
            !gate.clause.is_empty() && !gate.section.is_empty(),
            "{}",
            gate.id
        );
        match gate.measure {
            Measure::Read {
                probe, line, key, ..
            } => {
                assert!(
                    PROBES.iter().any(|p| p.name == probe),
                    "{}: unknown probe {probe}",
                    gate.id
                );
                Selector::parse(line).unwrap_or_else(|e| panic!("{}: {e}", gate.id));
                assert!(!key.is_empty(), "{}", gate.id);
            }
            Measure::NotMeasured { target, reason } => {
                assert!(!target.is_empty() && !reason.is_empty(), "{}", gate.id);
            }
        }
    }
}

/// Every gate a probe measures finds exactly one line, with its key, in a whole run.
fn every_read_gate_finds_its_line(platform: Platform, dir: &str) {
    let report = Report::new(platform, None, recorded(&fixtures(dir)), false);
    for p in &report.probes {
        assert_eq!(p.status, ProbeStatus::Ok, "{}: {:?}", p.name, p.unreadable);
    }
    for o in &report.outcomes {
        let reads = matches!(o.gate.measure, Measure::Read { .. });
        if !o.gate.platforms.includes(platform) {
            assert_eq!(o.status, Status::Skipped, "{}", o.gate.id);
        } else if reads {
            assert!(
                matches!(o.status, Status::Pass | Status::Miss | Status::Reported),
                "{} on {dir}: {} ({:?})",
                o.gate.id,
                o.status,
                o.note
            );
        } else {
            assert_eq!(o.status, Status::NotMeasured, "{}", o.gate.id);
        }
    }
}

#[test]
fn every_macos_gate_finds_its_line_in_the_recorded_run() {
    every_read_gate_finds_its_line(Platform::Macos, "macos");
}

#[test]
fn every_linux_gate_finds_its_line() {
    every_read_gate_finds_its_line(Platform::Linux, "linux");
}

fn gate_binary(args: &[&str]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_vcs-gate"))
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code().expect("exited"),
        String::from_utf8(out.stdout).unwrap(),
    )
}

fn json_run(args: &[&str]) -> (i32, Value) {
    let mut all = args.to_vec();
    all.push("--json");
    let (code, out) = gate_binary(&all);
    (code, serde_json::from_str(&out).unwrap())
}

fn statuses(report: &Value) -> BTreeMap<String, String> {
    report["gates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            let id = g["id"].as_str().unwrap().to_string();
            (id, g["status"].as_str().unwrap().to_string())
        })
        .collect()
}

#[test]
fn the_recorded_mac_run_misses_the_scoped_ready_target() {
    let dir = fixtures("macos");
    let (code, report) = json_run(&["--from", dir.to_str().unwrap(), "--platform", "macos"]);
    assert_eq!(code, 1);
    assert_eq!(report["summary"]["exit_code"], 1);
    let s = statuses(&report);
    // The real misses of this Mac stay misses: the 11k-entry scope at 165 ms, the 100k-path
    // index load at 30.34 ms and the runtime's hibernate at 11.2 s. The full Layer (1308 ms)
    // passes, the journal read is reported.
    assert_eq!(s["ready_scope_p95"], "miss");
    assert_eq!(s["hook_index_100k_p95"], "miss");
    assert_eq!(s["hibernate_p95"], "miss");
    assert_eq!(s["hibernate_to_stub_p95"], "reported");
    assert_eq!(s["hook_runtime_p95"], "pass");
    assert_eq!(s["status_p95"], "pass");
    assert_eq!(s["reopen_p95"], "pass");
    assert_eq!(s["reopen_p95_linux"], "skipped");
    assert_eq!(s["save_to_node_runtime_p95"], "pass");
    assert_eq!(s["runtime_checkpoint_p95"], "reported");
    assert_eq!(s["ready_full_p95"], "pass");
    assert_eq!(s["journal_read_p95"], "reported");
    assert_eq!(s["hook_shell_p95"], "not_measured");
    assert_eq!(report["summary"]["miss"], 3);
    assert_eq!(report["summary"]["error"], 0);
    let not_measured = report["summary"]["not_measured"].as_u64().unwrap();
    assert!(not_measured > 0);
    // Not measured fails the run only when asked; the miss keeps it at 1 either way.
    let (code, _) = gate_binary(&[
        "--from",
        dir.to_str().unwrap(),
        "--platform",
        "macos",
        "--fail-not-measured",
    ]);
    assert_eq!(code, 1);
}

#[test]
fn the_json_report_has_stable_fields() {
    let dir = fixtures("macos");
    let (_, report) = json_run(&["--from", dir.to_str().unwrap(), "--platform", "macos"]);
    for key in ["schema", "platform", "folder", "summary", "probes", "gates"] {
        assert!(report.get(key).is_some(), "{key}");
    }
    for key in [
        "pass",
        "miss",
        "reported",
        "not_measured",
        "skipped",
        "error",
        "exit_code",
        "fail_not_measured",
    ] {
        assert!(report["summary"].get(key).is_some(), "summary.{key}");
    }
    for gate in report["gates"].as_array().unwrap() {
        for key in [
            "id",
            "section",
            "clause",
            "platforms",
            "probe",
            "line",
            "key",
            "rule",
            "target",
            "target_text",
            "unit",
            "status",
            "measured",
            "note",
        ] {
            assert!(gate.get(key).is_some(), "gates[].{key}");
        }
    }
    for probe in report["probes"].as_array().unwrap() {
        for key in ["name", "status", "error", "lines", "unreadable", "seconds"] {
            assert!(probe.get(key).is_some(), "probes[].{key}");
        }
    }
    assert_eq!(report["gates"].as_array().unwrap().len(), GATES.len());
}

fn scratch(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, text) in files {
        fs::write(dir.path().join(name), text).unwrap();
    }
    dir
}

const PASSING_LAYERS: &str =
    "volume filesystem=apfs tier=Clone primitive=Clonefile cores=12 ram_gb=32
create_return n=100 p50_ms=3.00 p95_ms=5.00 p99_ms=8.00 max_ms=9.00
ready_full entries=110526 n=20 p50_ms=1100.00 p95_ms=1400.00 p99_ms=1450.00 max_ms=1450.00
ready_scope entries=11052 n=20 p50_ms=60.00 p95_ms=80.00 p99_ms=85.00 max_ms=85.00
";

#[test]
fn exit_0_when_nothing_missed_and_not_measured_counts_only_on_request() {
    let dir = scratch(&[("layers.out", PASSING_LAYERS)]);
    let path = dir.path().to_str().unwrap();
    let (code, report) = json_run(&["--from", path, "--platform", "macos"]);
    assert_eq!(code, 0, "{report:#}");
    let s = statuses(&report);
    assert_eq!(s["ready_full_p95"], "pass");
    assert_eq!(s["ready_scope_p95"], "pass");
    assert_eq!(s["create_return"], "pass");
    // Gates of probes not run, and of the other platform, are skipped.
    assert_eq!(s["scan_warm_p95"], "skipped");
    assert_eq!(s["ready_full_p95_linux"], "skipped");
    // The 100-create burst was not in this output: not measured, not passed.
    assert_eq!(s["creates_at_once_all_ready"], "not_measured");
    let (code, _) = gate_binary(&["--from", path, "--platform", "macos", "--fail-not-measured"]);
    assert_eq!(code, 1);
}

#[test]
fn exit_2_when_a_probe_failed() {
    let dir = scratch(&[
        ("layers.out", PASSING_LAYERS),
        (
            "trash.out",
            "procs processes=600 uninspectable=0 pass_p50_ms=7.0 pass_p95_ms=9.0\n",
        ),
        ("trash.err", "trash.sh exited with exit status: 101\n"),
    ]);
    let (code, report) = json_run(&[
        "--from",
        dir.path().to_str().unwrap(),
        "--platform",
        "macos",
    ]);
    assert_eq!(code, 2);
    assert_eq!(statuses(&report)["hibernate_to_stub_p95"], "error");
    let trash = &report["probes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "trash")
        .unwrap()
        .clone();
    assert_eq!(trash["status"], "failed");
}

#[test]
fn exit_2_when_a_probe_prints_a_line_the_table_cannot_read() {
    let dir = scratch(&[("sender.out", "sender load layers=100 cpu_pct_of_core=1.0\n")]);
    let (code, report) = json_run(&[
        "--from",
        dir.path().to_str().unwrap(),
        "--platform",
        "macos",
    ]);
    assert_eq!(code, 2);
    assert_eq!(report["probes"][0]["status"], "failed");
    assert_eq!(
        report["probes"][0]["unreadable"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn exit_2_for_a_chosen_probe_without_output_or_an_unknown_probe() {
    let dir = scratch(&[]);
    let path = dir.path().to_str().unwrap();
    assert_eq!(gate_binary(&["--from", path, "--probe", "layers"]).0, 2);
    assert_eq!(gate_binary(&["--from", path, "--probe", "nope"]).0, 2);
    // A folder with no recordings at all is not a clean run.
    assert_eq!(gate_binary(&["--from", path]).0, 2);
}

#[test]
fn the_human_table_lists_misses_and_not_measured_with_reasons() {
    let dir = fixtures("macos");
    let (code, table) = gate_binary(&["--from", dir.to_str().unwrap(), "--platform", "macos"]);
    assert_eq!(code, 1);
    let row = table
        .lines()
        .find(|l| l.starts_with("ready_scope_p95 "))
        .unwrap();
    assert!(row.ends_with("MISS"), "{row}");
    assert!(row.contains("< 100 ms"), "{row}");
    assert!(table.contains("publish_p95 [not measured]: "), "{table}");
    assert!(table.contains("Exit 1."), "{table}");
}
