//! `doctor` (section 11, "Doctor"): every check the spec lists, each with a stable ID, a
//! status, what it found and the command that fixes it. A check the local core can't answer
//! yet is listed as `not_available` with the reason, never left out.
//!
//! Statuses: `ok`, `warn` (works, but worse than it could), `fail` (broken), `not_available`
//! (not answerable yet) and `not_applicable` (not on this platform).

use std::fs;

use javelin_capture::turn;
use javelin_machine::{
    BaseIndex, BudgetRecord, CreateIntent, LayerState, LimitsFile, Machine, Tier, machine_is_idle,
    probe,
    procs::{Snapshot, Uninspectable},
    trash::Trash,
};
use javelin_os::FileLock;
use serde_json::{Value, json};

use crate::{
    args::Args,
    context::{Env, Place},
    contract::{Outcome, Reply},
    hooks::{self, TOOLS},
    machine::{RetryJob, job_status_name, repos, unrecorded},
};

struct Check {
    id: &'static str,
    status: &'static str,
    summary: String,
    detail: Value,
    fix: Option<String>,
}

fn check(id: &'static str, status: &'static str, summary: impl Into<String>) -> Check {
    Check {
        id,
        status,
        summary: summary.into(),
        detail: Value::Null,
        fix: None,
    }
}

impl Check {
    fn detail(mut self, detail: Value) -> Self {
        self.detail = detail;
        self
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

fn not_available(id: &'static str, why: &str) -> Check {
    check(id, "not_available", why)
}

const LINUX: bool = cfg!(target_os = "linux");
const MACOS: bool = cfg!(target_os = "macos");

pub fn doctor(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let place = Place::new(args, env, None)?;
    let machine = place.machine()?;
    let mut checks = Vec::new();
    hooks_checks(env, &mut checks);
    retry_job_checks(env, &machine, &mut checks);
    capture_checks(&mut checks);
    volume_checks(&machine, &mut checks);
    budget_checks(&machine, &mut checks);
    lock_checks(&machine, &mut checks);
    recovery_checks(&machine, &mut checks);
    trash_checks(&machine, &mut checks);
    process_checks(&mut checks);
    store_checks(&machine, &mut checks);
    let mut counts = serde_json::Map::new();
    for status in ["ok", "warn", "fail", "not_available", "not_applicable"] {
        counts.insert(
            status.into(),
            json!(checks.iter().filter(|c| c.status == status).count()),
        );
    }
    let list: Vec<Value> = checks
        .iter()
        .map(|c| json!({"id": c.id, "status": c.status, "summary": c.summary, "detail": c.detail, "fix": c.fix}))
        .collect();
    let mut text = format!(
        "{} checks: {} ok, {} warn, {} fail, {} not available",
        checks.len(),
        counts["ok"],
        counts["warn"],
        counts["fail"],
        counts["not_available"]
    );
    for c in checks
        .iter()
        .filter(|c| c.status == "warn" || c.status == "fail")
    {
        text += &format!("\n{} {}: {}", c.status, c.id, c.summary);
        if let Some(fix) = &c.fix {
            text += &format!(" (fix: {fix})");
        }
    }
    Ok(Reply::new(
        json!({"root": machine.layout().root(), "counts": counts, "checks": list}),
        text,
    ))
}

fn hooks_checks(env: &Env, checks: &mut Vec<Check>) {
    for tool in TOOLS {
        let id = match tool {
            hooks::Tool::ClaudeCode => "hooks.claude_code",
            hooks::Tool::Codex => "hooks.codex",
            hooks::Tool::Cursor => "hooks.cursor",
            hooks::Tool::GeminiCli => "hooks.gemini_cli",
        };
        let fix = format!("javelin core hooks install --agent {}", tool.id());
        match hooks::inspect(tool, env) {
            Ok(found) => {
                let status = if found.status == "installed" {
                    "ok"
                } else {
                    "warn"
                };
                let mut c = check(id, status, format!("{} hooks {}", tool.id(), found.status)).detail(json!({
                    "file": found.file, "state": found.status, "found": found.found, "expected": found.expected,
                }));
                if status != "ok" {
                    c = c.fix(fix);
                }
                checks.push(c);
            }
            Err(failure) => checks.push(not_available(id, &failure.message)),
        }
    }
}

fn retry_job_checks(env: &Env, machine: &Machine, checks: &mut Vec<Check>) {
    match RetryJob::for_root(env, machine.layout(), None) {
        Ok(job) => {
            let status = job.status().map(job_status_name).unwrap_or("missing");
            let mut c = check(
                "retry_job.installed",
                if status == "current" { "ok" } else { "warn" },
                format!("the OS retry job is {status}"),
            )
            .detail(json!({"state": status, "files": job.files(), "load": job.load_hint()}));
            if status != "current" {
                c = c.fix(format!(
                    "javelin core hooks install --root {}",
                    machine.layout().root().display()
                ));
            }
            checks.push(c);
        }
        Err(failure) => checks.push(not_available("retry_job.installed", &failure.message)),
    }
    if LINUX {
        let user = env.var("USER").unwrap_or("");
        let lingering = javelin_sender::os_job::lingering(
            std::path::Path::new("/var/lib/systemd/linger"),
            user,
        );
        let systemd = javelin_sender::os_job::systemd_booted(std::path::Path::new("/run"));
        let mut c = check(
            "retry_job.lingering",
            if lingering || !systemd { "ok" } else { "warn" },
            if !systemd {
                "no systemd: queued work is sent while the sender runs".to_owned()
            } else if lingering {
                "lingering is on: the retry job runs after logout".to_owned()
            } else {
                "lingering is off: after logout the queue waits for the next login".to_owned()
            },
        )
        .detail(json!({"systemd": systemd, "lingering": lingering, "user": user}));
        if systemd && !lingering {
            c = c.fix("loginctl enable-linger");
        }
        checks.push(c);
    } else {
        checks.push(check(
            "retry_job.lingering",
            "not_applicable",
            "lingering is a systemd setting (Linux)",
        ));
    }
}

fn capture_checks(checks: &mut Vec<Check>) {
    checks.push(not_available(
        "journal.available",
        if MACOS {
            "the FSEvents reader exists but is not wired into the command line: hooks mark the Layer dirty and checkpoints scan"
        } else {
            "the change journal is not wired into the command line: hooks mark the Layer dirty and checkpoints scan"
        },
    ));
    if LINUX {
        checks.push(not_available(
            "watcher.coverage",
            "the Linux watcher runs in the sender, which the command line does not start yet",
        ));
    } else {
        checks.push(check(
            "watcher.coverage",
            "not_applicable",
            "the watcher is Linux's change source",
        ));
    }
}

fn volume_checks(machine: &Machine, checks: &mut Vec<Check>) {
    let report = machine.volume().report();
    let mut c = match report.tier {
        Tier::Clone => check("volume.tier", "ok", format!("{} clones ({:?}): full and sparse Layers, no data copied", report.filesystem, report.primitive)),
        Tier::SparseOnly => check(
            "volume.tier",
            "warn",
            format!(
                "{} can't clone: sparse Layers only, made by a real copy, with a tenth of the budget{}",
                report.filesystem,
                report.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default()
            ),
        )
        .detail(json!({"missing": "a volume that clones: APFS on macOS; btrfs, or XFS with reflink, on Linux (javelin setup makes one)"})),
    };
    c.detail = json!({
        "tier": report.tier, "filesystem": report.filesystem, "primitive": report.primitive, "reason": report.reason,
        "missing": c.detail.get("missing").cloned().unwrap_or(Value::Null),
    });
    if report.tier == Tier::SparseOnly && LINUX {
        c = c.fix("javelin setup");
    }
    checks.push(c);
    // Opening the machine already proved the marker names this device.
    checks.push(
        check(
            "volume.marker",
            "ok",
            "the Javelin volume is mounted where its marker says",
        )
        .detail(json!({"id": machine.volume().id()})),
    );
    if LINUX {
        for (id, what) in [
            ("volume.mount", "the cloning volume's mount unit"),
            ("volume.direct_io", "direct I/O on the loop device"),
            ("volume.watcher_helper", "the watcher helper"),
        ] {
            checks.push(not_available(
                id,
                &format!("{what}: `javelin setup` (section 4) is not built"),
            ));
        }
    } else {
        for id in ["volume.mount", "volume.direct_io", "volume.watcher_helper"] {
            checks.push(check(
                id,
                "not_applicable",
                "made by `javelin setup` on Linux only",
            ));
        }
    }
    let layout = machine.layout();
    let never = layout.never_index().is_file();
    checks.push(
        if never {
            check(
                "indexing.exclusions",
                "ok",
                "the root carries .metadata_never_index and the backup exclusion",
            )
        } else {
            check(
                "indexing.exclusions",
                "warn",
                "the root lacks .metadata_never_index: Spotlight indexes every Layer",
            )
            .fix(format!(
                "javelin core setup --root {}",
                layout.root().display()
            ))
        }
        .detail(json!({"never_index": never})),
    );
}

fn budget_checks(machine: &Machine, checks: &mut Vec<Check>) {
    match machine.budget().record() {
        Ok(record) => {
            let status = if record.available() == 0 {
                "fail"
            } else if record.available() < record.total / 10 {
                "warn"
            } else {
                "ok"
            };
            let mut c = check(
                "budget",
                status,
                format!("{} of {} entries used", record.used(), record.total),
            )
            .detail(json!({"total": record.total, "used": record.used(), "available": record.available(), "reservations": record.reservations.len()}));
            if status != "ok" {
                c = c.fix("javelin core trash drain");
            }
            checks.push(c);
        }
        Err(error) => {
            checks.push(check("budget", "fail", error.to_string()).fix("javelin core doctor"))
        }
    }
    let layout = machine.layout();
    match LimitsFile::load(layout) {
        Ok(file) => {
            // An idle run records the probe's baseline (section 4, "Adaptive limits").
            let idle = machine_is_idle(layout, machine.budget()).unwrap_or(false)
                && no_open_turns(machine);
            let baseline = probe(layout)
                .ok()
                .and_then(|sample| LimitsFile::record_baseline(layout, sample.latency, idle).ok());
            let recorded = matches!(baseline, Some(javelin_machine::Baseline::Recorded(_)));
            let stored = LimitsFile::load(layout)
                .ok()
                .and_then(|f| f.baseline())
                .or(file.baseline());
            checks.push(
                check(
                    "limits",
                    "ok",
                    format!(
                        "clones {}, scans {}, builds {}; probe baseline {}",
                        file.limits.clones,
                        file.limits.scans,
                        file.limits.builds,
                        stored.map_or("none".to_owned(), |b| format!("{} us", b.as_micros()))
                    ),
                )
                .detail(json!({
                    "clones": file.limits.clones, "scans": file.limits.scans, "builds": file.limits.builds,
                    "baseline_us": stored.map(|b| b.as_micros() as u64),
                    "baseline_recorded_now": recorded,
                    "idle": idle,
                })),
            );
        }
        Err(error) => checks.push(check("limits", "fail", error.to_string())),
    }
}

fn no_open_turns(machine: &Machine) -> bool {
    for name in repos(machine.layout()) {
        let Ok(repo) = machine.repo(&name) else {
            continue;
        };
        for record in repo.layers().unwrap_or_default() {
            let control = repo.layout().layer(&record.id).control_dir();
            if turn::open_turns(&control).is_ok_and(|turns| !turns.is_empty()) {
                return false;
            }
        }
    }
    true
}

fn lock_checks(machine: &Machine, checks: &mut Vec<Check>) {
    let layout = machine.layout();
    // Read without the budget lock, so a stale reservation is seen before anything settles it.
    let stale: Vec<Value> = fs::read(layout.budget_record())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<BudgetRecord>(&bytes).ok())
        .map(|record| {
            record
                .reservations
                .iter()
                .filter(|(_, r)| !r.owner.is_alive() && r.leader.as_ref().is_none_or(|l| !l.is_alive()))
                .map(|(id, r)| json!({"reservation": id, "key": r.key, "entries": r.entries, "pid": r.owner.pid}))
                .collect()
        })
        .unwrap_or_default();
    let mut dead_materializers = Vec::new();
    let mut intents = Vec::new();
    for name in repos(layout) {
        let Ok(repo) = machine.repo(&name) else {
            continue;
        };
        let repo_layout = repo.layout();
        for record in repo.layers().unwrap_or_default() {
            let paths = repo_layout.layer(&record.id);
            if record.state == LayerState::Materializing
                && !FileLock::is_held(&paths.materialize_lock()).unwrap_or(true)
                && !record.creator.is_alive()
            {
                dead_materializers.push(json!({"repo": name.as_str(), "layer": record.id}));
            }
            let held = FileLock::is_held(&paths.save_lock).unwrap_or(true);
            for (kind, path) in [
                ("hibernate", paths.intent.clone()),
                ("scope", paths.scope_intent()),
            ] {
                if path.exists() && !held {
                    intents.push(json!({"repo": name.as_str(), "layer": record.id, "kind": kind, "fix": format!("javelin core layer open --repo {} --layer {}", name.as_str(), record.id)}));
                }
            }
        }
        if let Ok(entries) = fs::read_dir(repo_layout.intents_dir()) {
            for entry in entries.flatten() {
                if let Ok(Some(intent)) = CreateIntent::read(&entry.path())
                    && !intent.owner.is_alive()
                {
                    intents.push(json!({"repo": name.as_str(), "layer": intent.layer, "kind": "create", "fix": format!("javelin core layer list --repo {}", name.as_str())}));
                }
            }
        }
        if repo_layout.base_intent().exists()
            && !FileLock::is_held(&repo_layout.base_build_lock()).unwrap_or(true)
        {
            intents.push(json!({"repo": name.as_str(), "layer": null, "kind": "base_swap", "fix": format!("javelin core layer list --repo {}", name.as_str())}));
        }
    }
    let locks = stale.len() + dead_materializers.len();
    let mut c = check(
        "locks.stale",
        if locks == 0 { "ok" } else { "warn" },
        if locks == 0 {
            "no reservation or materializer outlived its process".to_owned()
        } else {
            format!(
                "{} stale reservations, {} Layers whose materializer died",
                stale.len(),
                dead_materializers.len()
            )
        },
    )
    .detail(json!({"reservations": stale, "materializing": dead_materializers}));
    if locks > 0 {
        // The next taker of the budget lock settles a stale reservation; recovery finishes a
        // Layer whose creator is gone.
        c = c.fix("javelin core layer list");
    }
    checks.push(c);
    let mut c = check(
        "intents.leftover",
        if intents.is_empty() { "ok" } else { "warn" },
        format!("{} intents left by an interrupted operation", intents.len()),
    );
    if let Some(fix) = intents.first().and_then(|i| i["fix"].as_str()) {
        c = c.fix(fix);
    }
    checks.push(c.detail(json!({"intents": intents})));
}

/// Layers needing unclean-start recovery (vcs.md section 10). Doctor itself never recovers, so
/// it sees them before any other command settles them: a Layer open in an earlier boot (or
/// whose recovery was interrupted) needs the pass, which any other command runs first; a
/// Layer whose local log won at a restart with the node unreachable waits for its
/// offline-suffix resend, which the next drain with the node sends.
fn recovery_checks(machine: &Machine, checks: &mut Vec<Check>) {
    let mut unclean = Vec::new();
    let mut resend = Vec::new();
    for name in repos(machine.layout()) {
        let Ok(runtime) = javelin_layer::Runtime::new(machine, &name) else {
            continue;
        };
        for record in runtime.repo().layers().unwrap_or_default() {
            let Ok(status) = runtime.recovery_status(&record.id) else {
                continue;
            };
            let entry = json!({"repo": name.as_str(), "layer": record.id});
            if status.unclean {
                unclean.push(entry);
            } else if status.resend {
                resend.push(entry);
            }
        }
    }
    let this_boot = javelin_layer::recovered_this_boot(machine);
    let detail = json!({"recovered_this_boot": this_boot, "unclean": unclean, "resend": resend});
    let c = if !unclean.is_empty() {
        check(
            "recovery.layers",
            "warn",
            format!(
                "{} Layers were open when the machine last stopped and need recovery",
                unclean.len()
            ),
        )
        .fix("javelin core layer list")
    } else if !resend.is_empty() {
        check(
            "recovery.layers",
            "warn",
            format!(
                "{} Layers recovered offline wait to resend their log to the node",
                resend.len()
            ),
        )
        .fix("javelin core sync")
    } else {
        check("recovery.layers", "ok", "no Layer needs recovery")
    };
    checks.push(c.detail(detail));
}

fn trash_checks(machine: &Machine, checks: &mut Vec<Check>) {
    let layout = machine.layout();
    let listing =
        Trash::open(&layout.trash_dir(), &layout.trash_records_dir()).and_then(|t| t.list());
    match listing {
        Ok(listing) => {
            let entries: u64 = listing.records.iter().map(|r| r.entries).sum();
            let sender = FileLock::is_held(&layout.sender_lock()).unwrap_or(false);
            let backlog = !listing.records.is_empty() && !sender;
            let unrecorded = unrecorded(layout, &listing);
            let mut c = check(
                "trash.backlog",
                if backlog || !unrecorded.is_empty() { "warn" } else { "ok" },
                format!("{} items, {entries} entries in the trash; sender {}", listing.records.len(), if sender { "draining" } else { "not running" }),
            )
            .detail(json!({"items": listing.records.len(), "entries": entries, "unrecorded": unrecorded, "damaged": listing.damaged.len()}));
            if backlog {
                c = c.fix("javelin core trash drain");
            }
            checks.push(c);
        }
        Err(error) => checks
            .push(check("trash.backlog", "fail", error.to_string()).fix("javelin core doctor")),
    }
}

fn process_checks(checks: &mut Vec<Check>) {
    match Snapshot::take(Uninspectable::OtherUsersIgnored) {
        Ok(snapshot) => {
            let unknown = snapshot.unknown().len();
            checks.push(
                check(
                    "procs.uninspectable",
                    if unknown == 0 { "ok" } else { "warn" },
                    if unknown == 0 {
                        format!("{} processes inspected", snapshot.processes())
                    } else {
                        format!("{unknown} of this user's processes can't be inspected: they block hibernation, the byte check and Update")
                    },
                )
                .detail(json!({
                    "processes": snapshot.processes(),
                    "unknown": snapshot.unknown(),
                    "other_users": snapshot.others().len(),
                    "system": snapshot.system().len(),
                    "took_ms": snapshot.took().as_millis() as u64,
                })),
            );
        }
        Err(error) => checks.push(check("procs.uninspectable", "fail", error.to_string())),
    }
}

fn store_checks(machine: &Machine, checks: &mut Vec<Check>) {
    let mut bad = Vec::new();
    let mut good = 0;
    for name in repos(machine.layout()) {
        let bases = machine.layout().repo(&name).bases_dir();
        let Ok(entries) = fs::read_dir(&bases) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("index") {
                continue;
            }
            match BaseIndex::open(&path).and_then(|index| index.verify()) {
                Ok(()) => good += 1,
                Err(error) => bad.push(
                    json!({"repo": name.as_str(), "index": path, "error": error.to_string()}),
                ),
            }
        }
    }
    checks.push(
        check(
            "store.base_indexes",
            if bad.is_empty() { "ok" } else { "fail" },
            format!("{good} base indexes verified, {} failed", bad.len()),
        )
        .detail(json!({"verified": good, "failed": bad})),
    );
    checks.push(not_available(
        "store.local",
        "the local store (fetched content) is not built: content comes from the node round",
    ));
    checks.push(not_available(
        "store.dependencies",
        "the dependency store (section 5) is not built",
    ));
    checks.push(not_available(
        "store.frozen_trees",
        "frozen dependency trees (section 5) are not built",
    ));
    checks.push(not_available(
        "native_modules",
        "native module checks (section 5) are not built",
    ));
}
