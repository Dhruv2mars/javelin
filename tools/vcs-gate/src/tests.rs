use std::collections::BTreeMap;

use super::*;

fn line(raw: &str) -> Line {
    parse_line(raw).unwrap()
}

#[test]
fn a_line_is_a_name_then_key_value_pairs() {
    let l = line("ready_full entries=110526 n=20 p50_ms=1210.40 p95_ms=1532.10");
    assert_eq!(l.name, "ready_full");
    assert_eq!(l.get("entries"), Some("110526"));
    assert_eq!(l.get("p95_ms"), Some("1532.10"));
    assert_eq!(l.get("p99_ms"), None);
    assert_eq!(line("cleanup").fields, vec![]);
}

#[test]
fn quoted_values_keep_spaces_and_escapes() {
    let l = line(r#"mapped_pass supported=0 reason="no \"proc\" access\\here""#);
    assert_eq!(l.get("supported"), Some("0"));
    assert_eq!(l.get("reason"), Some(r#"no "proc" access\here"#));
    let l = line("host os=Darwin kernel= cpus=12");
    assert_eq!(l.get("kernel"), Some(""));
    assert_eq!(l.get("cpus"), Some("12"));
}

#[test]
fn lines_the_table_cannot_read_are_errors() {
    for bad in [
        "sender start trials=20",
        "built 100000 files in 3.2 s",
        "x a=1 a=2",
        r#"x reason="open"#,
        r#"x reason="a"b"#,
        "=1",
    ] {
        assert!(parse_line(bad).is_err(), "{bad} parsed");
    }
    let (lines, unreadable) = parse_output("a k=1\n\nnot a line\nb k=2\n");
    assert_eq!(lines.len(), 2);
    assert_eq!(unreadable.len(), 1);
}

#[test]
fn a_number_carries_no_unit() {
    assert_eq!(parse_number("31.25"), Some(31.25));
    assert_eq!(parse_number("-2"), Some(-2.0));
    assert_eq!(parse_number("12ms"), None);
    assert_eq!(parse_number("NaN"), None);
    assert_eq!(parse_number("inf"), None);
    assert_eq!(parse_number(""), None);
}

#[test]
fn selectors_pick_by_name_and_conditions() {
    let s = Selector::parse("hook_exact files=10").unwrap();
    assert!(s.matches(&line("hook_exact files=10 p95_ms=1")));
    assert!(!s.matches(&line("hook_exact files=100 p95_ms=1")));
    assert!(!s.matches(&line("hook_other files=10")));
    let s = Selector::parse("scan_warm files>=100000").unwrap();
    assert!(s.matches(&line("scan_warm files=100000")));
    assert!(s.matches(&line("scan_warm files=200000")));
    assert!(!s.matches(&line("scan_warm files=20000")));
    assert!(!s.matches(&line("scan_warm")));
    let s = Selector::parse("x n<=5").unwrap();
    assert!(s.matches(&line("x n=5")));
    assert!(!s.matches(&line("x n=six")));
    assert!(Selector::parse("").is_err());
    assert!(Selector::parse("x files>=many").is_err());
    assert!(Selector::parse("x files").is_err());
}

static BELOW: Gate = Gate {
    id: "t_below",
    section: "test",
    clause: "under 100 ms",
    platforms: Platforms::All,
    measure: Measure::Read {
        probe: "p",
        line: "ready entries>=10000",
        key: "p95_ms",
        rule: Rule::Below(100.0),
        unit: "ms",
    },
};

static AT_MOST: Gate = Gate {
    id: "t_at_most",
    section: "test",
    clause: "zero misses",
    platforms: Platforms::Linux,
    measure: Measure::Read {
        probe: "p",
        line: "pairs",
        key: "misses",
        rule: Rule::AtMost(0.0),
        unit: "",
    },
};

static REPORTED: Gate = Gate {
    id: "t_report",
    section: "test",
    clause: "reported",
    platforms: Platforms::All,
    measure: Measure::Read {
        probe: "p",
        line: "volume",
        key: "tier",
        rule: Rule::Report,
        unit: "",
    },
};

static UNMEASURED: Gate = Gate {
    id: "t_none",
    section: "test",
    clause: "no probe",
    platforms: Platforms::All,
    measure: Measure::NotMeasured {
        target: "< 1 s",
        reason: "no probe yet",
    },
};

fn runs(stdout: &str, exit: Result<(), String>) -> BTreeMap<String, ProbeRun> {
    BTreeMap::from([("p".to_string(), ProbeRun::from_output("p", exit, stdout))])
}

fn judge(gate: &'static Gate, stdout: &str) -> Status {
    evaluate(gate, Platform::Linux, &runs(stdout, Ok(()))).status
}

#[test]
fn below_is_strict_and_at_most_is_not() {
    assert_eq!(
        judge(&BELOW, "ready entries=11000 p95_ms=99.99"),
        Status::Pass
    );
    assert_eq!(
        judge(&BELOW, "ready entries=11000 p95_ms=100"),
        Status::Miss
    );
    assert_eq!(
        judge(&BELOW, "ready entries=11000 p95_ms=215.3"),
        Status::Miss
    );
    assert_eq!(judge(&AT_MOST, "pairs misses=0"), Status::Pass);
    assert_eq!(judge(&AT_MOST, "pairs misses=1"), Status::Miss);
}

#[test]
fn reported_gates_carry_any_value() {
    let o = evaluate(
        &REPORTED,
        Platform::Macos,
        &runs("volume tier=Clone", Ok(())),
    );
    assert_eq!(o.status, Status::Reported);
    assert_eq!(o.measured.as_deref(), Some("Clone"));
}

#[test]
fn a_missing_number_is_not_measured_never_a_pass() {
    // A run at a smaller size prints no line the selector accepts.
    assert_eq!(
        judge(&BELOW, "ready entries=2000 p95_ms=5"),
        Status::NotMeasured
    );
    // A line without the key (e.g. "supported=0").
    assert_eq!(
        judge(&BELOW, "ready entries=11000 supported=0"),
        Status::NotMeasured
    );
    assert_eq!(judge(&UNMEASURED, ""), Status::NotMeasured);
}

#[test]
fn a_value_that_is_not_a_number_is_an_error() {
    assert_eq!(
        judge(&BELOW, "ready entries=11000 p95_ms=215ms"),
        Status::Error
    );
    assert_eq!(
        judge(&BELOW, "ready entries=11000 p95_ms=NaN"),
        Status::Error
    );
}

#[test]
fn two_matching_lines_are_an_error() {
    assert_eq!(
        judge(
            &BELOW,
            "ready entries=11000 p95_ms=1\nready entries=12000 p95_ms=2"
        ),
        Status::Error
    );
}

#[test]
fn a_failed_probe_keeps_what_it_printed() {
    let failed = runs(
        "ready entries=11000 p95_ms=50",
        Err("exited with 101".into()),
    );
    assert_eq!(
        evaluate(&BELOW, Platform::Linux, &failed).status,
        Status::Pass
    );
    let failed = runs("", Err("exited with 101".into()));
    assert_eq!(
        evaluate(&BELOW, Platform::Linux, &failed).status,
        Status::Error
    );
}

#[test]
fn other_platforms_and_probes_not_run_are_skipped() {
    let r = runs("pairs misses=0", Ok(()));
    assert_eq!(
        evaluate(&AT_MOST, Platform::Macos, &r).status,
        Status::Skipped
    );
    assert_eq!(
        evaluate(&BELOW, Platform::Linux, &BTreeMap::new()).status,
        Status::Skipped
    );
}

fn probe_run(name: &str, stdout: &str, exit: Result<(), String>) -> ProbeRun {
    ProbeRun::from_output(name, exit, stdout)
}

#[test]
fn exit_codes() {
    // Nothing run: every measured gate skipped, nothing missed.
    let report = Report::new(Platform::Macos, None, vec![], false);
    assert_eq!(report.exit_code(), 0);
    assert!(report.count(Status::NotMeasured) > 0);
    // Not measured fails the run only when asked.
    assert_eq!(
        Report::new(Platform::Macos, None, vec![], true).exit_code(),
        1
    );
    // A miss.
    let layers = probe_run(
        "layers",
        "ready_scope entries=11000 n=20 p95_ms=215.00",
        Ok(()),
    );
    assert_eq!(
        Report::new(Platform::Macos, None, vec![layers.clone()], false).exit_code(),
        1
    );
    // A probe that failed outranks a miss.
    let failed = probe_run("trash", "", Err("trash.sh exited with 1".into()));
    assert_eq!(
        Report::new(Platform::Macos, None, vec![layers, failed], false).exit_code(),
        2
    );
    // Unreadable output fails the probe.
    let unreadable = probe_run("sender", "sender load cpu_s=1", Ok(()));
    assert_eq!(
        unreadable.status,
        ProbeStatus::Failed(
            "1 unreadable line(s), first: \"load\" is not key=value in \"sender load cpu_s=1\""
                .into()
        )
    );
    assert_eq!(
        Report::new(Platform::Macos, None, vec![unreadable], false).exit_code(),
        2
    );
}

#[test]
fn targets_read_as_written() {
    assert_eq!(BELOW.target(), "< 100 ms");
    assert_eq!(AT_MOST.target(), "<= 0");
    assert_eq!(REPORTED.target(), "reported");
    assert_eq!(UNMEASURED.target(), "< 1 s");
}
