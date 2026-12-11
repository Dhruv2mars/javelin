//! Machine-wide commands: `status` (section 11, "Status"), the trash queue, `sync`, `setup`
//! (its local part) and `version`; and the OS retry job's definition, shared with hooks
//! install and doctor.

use std::{
    fs,
    path::{Path, PathBuf},
};

use javelin_layer::{MachinePublish, Outstanding, Runtime, recovered_this_boot, sender_paths};
use javelin_machine::{ChargeKind, Layout, LimitKind, Machine, RepoName, Slots, trash::Trash};
use javelin_model::{DeviceId, ErrorCode};
use javelin_os::FileLock;
use javelin_sender::{
    Interactive, RunEnd, Settings,
    os_job::{JobCommand, JobStatus, LaunchdAgent, SystemdJob},
    run_sender, sync_interactive, sync_os_job,
};
use serde_json::{Value, json};

use crate::{
    args::Args,
    context::{Env, Fault, Place, absolute, fail, state_name},
    contract::{Failure, Outcome, Reply},
    layer::{self, status_json},
    node,
};

/// The OS retry job this binary installs for a machine root (section 10, "The OS retry job").
pub enum RetryJob {
    Launchd {
        agent: LaunchdAgent,
        folder: PathBuf,
    },
    Systemd {
        job: SystemdJob,
        folder: PathBuf,
    },
}

impl RetryJob {
    pub fn for_root(env: &Env, layout: &Layout, node: Option<&str>) -> Result<Self, Failure> {
        let home = env.home()?;
        let mut args = vec![
            "core".to_owned(),
            "sync".into(),
            "--os-job".into(),
            "--root".into(),
            layout.root().to_string_lossy().into_owned(),
        ];
        if let Some(node) = node {
            args.extend(["--node".into(), node.to_owned()]);
        }
        let command = JobCommand {
            program: env.exe.clone(),
            args,
        };
        if cfg!(target_os = "macos") {
            Ok(Self::Launchd {
                agent: LaunchdAgent {
                    label: "codes.javelin.core.sync".into(),
                    command,
                    queue: layout.queue_dir(),
                    log: Some(layout.machine_dir().join("sync.log")),
                },
                folder: home.join("Library/LaunchAgents"),
            })
        } else {
            let config = env
                .var("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from);
            Ok(Self::Systemd {
                job: SystemdJob {
                    name: "javelin-core-sync".into(),
                    command,
                    queue: layout.queue_dir(),
                },
                folder: config.join("systemd/user"),
            })
        }
    }

    pub fn status(&self) -> std::io::Result<JobStatus> {
        match self {
            Self::Launchd { agent, folder } => agent.status(folder),
            Self::Systemd { job, folder } => job.status(folder),
        }
    }

    /// Writes the job's files; loading them into launchd or systemd is left to the next login
    /// or the command `load_hint` names.
    pub fn install(&self) -> std::io::Result<Vec<PathBuf>> {
        match self {
            Self::Launchd { agent, folder } => agent.install(folder).map(|p| vec![p]),
            Self::Systemd { job, folder } => job.install(folder),
        }
    }

    pub fn uninstall(&self) -> std::io::Result<()> {
        match self {
            Self::Launchd { agent, folder } => agent.uninstall(folder),
            Self::Systemd { job, folder } => job.uninstall(folder),
        }
    }

    pub fn files(&self) -> Vec<PathBuf> {
        match self {
            Self::Launchd { agent, folder } => vec![folder.join(agent.file_name())],
            Self::Systemd { job, folder } => vec![
                folder.join(format!("{}.path", job.name)),
                folder.join(format!("{}.service", job.name)),
            ],
        }
    }

    pub fn load_hint(&self) -> String {
        match self {
            Self::Launchd { agent, folder } => format!(
                "launchctl bootstrap gui/$(id -u) {}",
                folder.join(agent.file_name()).display()
            ),
            Self::Systemd { job, .. } => format!(
                "systemctl --user daemon-reload && systemctl --user enable --now {}.path",
                job.name
            ),
        }
    }
}

pub fn job_status_name(status: JobStatus) -> &'static str {
    match status {
        JobStatus::Missing => "missing",
        JobStatus::Current => "current",
        JobStatus::Outdated => "outdated",
    }
}

/// Every repo on the machine.
pub fn repos(layout: &Layout) -> Vec<RepoName> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(layout.repos_dir()) {
        for entry in entries.flatten() {
            if let Some(name) = entry
                .file_name()
                .to_str()
                .and_then(|n| RepoName::parse(n).ok())
            {
                out.push(name);
            }
        }
    }
    out.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    out
}

/// Folders in the trash no record names, without the machine layout's own `items` and
/// `records` folders: the runtime opens the trash on the trash folder itself, so the
/// listing names those two as well.
pub fn unrecorded(layout: &Layout, listing: &javelin_machine::trash::Listing) -> Vec<PathBuf> {
    let own = [layout.trash_items_dir(), layout.trash_records_dir()];
    listing
        .unrecorded
        .iter()
        .filter(|p| !own.contains(p))
        .cloned()
        .collect()
}

fn count_dir(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| entries.flatten().count())
}

/// `status`: the Layer (when the command runs in one, or names one) and the machine. Reads
/// local files only: no lock waited on, no scan, no network (section 11, "Status").
pub fn status(args: &Args, env: &Env) -> Outcome {
    args.only(&["ignored"])?;
    args.no_words()?;
    if args.switch("ignored") {
        return Err(Failure::not_built(
            "status --ignored",
            "capture does not keep the list of new paths the default rules ignored yet",
        ));
    }
    let place = Place::new(args, env, None)?;
    let machine = place.machine()?;
    let layout = machine.layout();
    let layer = match place.layer(args, env)? {
        Some(id) => {
            let repo = place.repo(args, env)?;
            let runtime = Runtime::new(&machine, &repo).map_err(|e| fail(e.into(), None))?;
            let status = runtime.status(&id).map_err(|e| fail(e.into(), Some(&id)))?;
            Some(status_json(&status, &runtime))
        }
        None => None,
    };
    let budget = machine
        .budget()
        .record()
        .map_err(|e| fail(e.into(), None))?;
    let mut by_kind = serde_json::Map::new();
    for charge in budget.charges.values() {
        let key = serde_json::to_value(charge.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default();
        let slot = by_kind.entry(key).or_insert(json!(0));
        *slot = json!(slot.as_u64().unwrap_or(0) + charge.entries);
    }
    let mut counts = serde_json::Map::new();
    for state in ["live", "hibernated", "lazy", "materializing", "recovering"] {
        counts.insert(state.into(), json!(0));
    }
    let mut total_layers = 0;
    let mut publishes: Option<Vec<MachinePublish>> = None;
    let mut recovering = Vec::new();
    for name in repos(layout) {
        let Ok(runtime) = Runtime::new(&machine, &name) else {
            continue;
        };
        // The queue is the machine's: any repo's runtime lists every Layer's Publishes.
        if publishes.is_none() {
            publishes = runtime.machine_publishes().ok();
        }
        for record in runtime.repo().layers().unwrap_or_default() {
            total_layers += 1;
            let slot = &mut counts[state_name(record.state)];
            *slot = json!(slot.as_u64().unwrap_or(0) + 1);
            if let Ok(recovery) = runtime.recovery_status(&record.id)
                && (recovery.unclean
                    || recovery.resend
                    || recovery.restored > 0
                    || recovery.recovered_from_node > 0)
            {
                recovering.push(json!({
                    "repo": name.as_str(),
                    "layer": record.id,
                    "unclean": recovery.unclean,
                    "resend": recovery.resend,
                    "restored": recovery.restored,
                    "recovered_from_node": recovery.recovered_from_node,
                }));
            }
        }
    }
    let publishes = publishes.unwrap_or_default();
    let publish_counts = publish_counts(&publishes);
    let live_layers = counts["live"].as_u64().unwrap_or(0);
    let space = machine.volume().space().ok();
    let paths = sender_paths(layout);
    let queue = paths.queue_folder();
    let items = queue.list().map_err(|e| fail(e.into(), None))?;
    let unsendable = count_dir(&layout.unsendable_dir());
    let trash = Trash::open(&layout.trash_dir(), &layout.trash_records_dir())
        .map_err(|e| fail(e.into(), None))?;
    let listing = trash.list().map_err(|e| fail(e.into(), None))?;
    let trash_charged: u64 = budget
        .charges
        .values()
        .filter(|c| c.kind == ChargeKind::Trash)
        .map(|c| c.entries)
        .sum();
    let sender_running = FileLock::is_held(&paths.lock).unwrap_or(false);
    let job = RetryJob::for_root(env, layout, None).ok();
    let job_status = job
        .as_ref()
        .and_then(|j| j.status().ok())
        .map(job_status_name);
    let scans = Slots::new(layout, LimitKind::Scans).held().unwrap_or(0);
    let volume = machine.volume().report();
    let result = json!({
        "root": layout.root(),
        "layer": layer,
        "layers": {"count": total_layers, "by_state": counts},
        "budget": {
            "total": budget.total,
            "used": budget.used(),
            "available": budget.available(),
            "reserved": budget.reservations.values().map(|r| r.entries).sum::<u64>(),
            "by_kind": by_kind,
        },
        "volume": {
            "tier": volume.tier,
            "filesystem": volume.filesystem,
            "free_bytes": space.map(|s| s.available),
            "reserve_bytes": space.map(|s| s.reserve),
        },
        "pressure": {
            "entries_used": budget.used(),
            "entries_total": budget.total,
            "live_layers": live_layers,
            "free_bytes": space.map(|s| s.usable()),
        },
        "queue": {
            "layers": items.layers.len(),
            "publishes": items.publishes.len(),
            "unsendable": unsendable,
        },
        "sender": {"running": sender_running},
        "retry_job": {"status": job_status},
        "scans": {"running": scans},
        "trash": {
            "items": listing.records.len(),
            "entries": listing.records.iter().map(|r| r.entries).sum::<u64>(),
            "charged": trash_charged,
            "unrecorded": unrecorded(layout, &listing).len(),
        },
        "publishes": {
            "count": publishes.len(),
            "queued": publish_counts.0,
            "sent": publish_counts.1,
            "failed": publish_counts.2,
            "shown": publishes.len().min(LIST),
            "more": publishes.len() > LIST,
            "list": publishes.iter().take(LIST).map(publish_json).collect::<Vec<_>>(),
        },
        "recovery": {
            "items": count_dir(&layout.recovery_dir()),
            "recovered_this_boot": recovered_this_boot(&machine),
            "layers": {
                "count": recovering.len(),
                "shown": recovering.len().min(LIST),
                "more": recovering.len() > LIST,
                "list": recovering.iter().take(LIST).collect::<Vec<_>>(),
            },
        },
        "unavailable": unavailable(),
    });
    let mut text = String::new();
    if let Some(layer) = &result["layer"].as_object() {
        text += &format!(
            "Layer {} ({}): saved {}, checkpointed {}, uploaded {}\n",
            layer["layer"].as_str().unwrap_or(""),
            layer["shape"].as_str().unwrap_or(""),
            layer["saved"],
            layer["checkpointed"],
            layer["uploaded"],
        );
    }
    text += &format!(
        "{total_layers} Layers ({live_layers} live); entries {} of {} used\nqueue: {} Layers, {} Publishes, {} unsendable; sender {}\ntrash: {} items, {} entries",
        budget.used(),
        budget.total,
        items.layers.len(),
        items.publishes.len(),
        unsendable,
        if sender_running {
            "running"
        } else {
            "not running"
        },
        listing.records.len(),
        listing.records.iter().map(|r| r.entries).sum::<u64>(),
    );
    text += &format!(
        "\npublishes: {} queued, {} sent and unresolved, {} failed",
        publish_counts.0, publish_counts.1, publish_counts.2
    );
    if !recovering.is_empty() {
        text += &format!(
            "\nrecovery: {} Layers recovering or recovered (javelin core recovery)",
            recovering.len()
        );
    }
    Ok(Reply::new(result, text))
}

/// Lists in status show at most this many entries; `count` is always the whole.
const LIST: usize = 100;

/// Queued (never sent), sent and unresolved, and failed (conflicted, refused or waiting on a
/// sign-in: parked) Publishes.
fn publish_counts(publishes: &[MachinePublish]) -> (usize, usize, usize) {
    let mut counts = (0, 0, 0);
    for publish in publishes {
        match publish.state {
            Outstanding::Queued { .. } => counts.0 += 1,
            Outstanding::Sent { .. } => counts.1 += 1,
            Outstanding::Parked { .. } => counts.2 += 1,
        }
    }
    counts
}

fn publish_json(publish: &MachinePublish) -> Value {
    let mut value = serde_json::to_value(&publish.state).unwrap_or(Value::Null);
    value["layer"] = json!(publish.layer);
    value
}

/// What section 11's status names that the local core can't answer yet, and why.
fn unavailable() -> Value {
    json!({
        "behind": "news from the node is not built: how far behind the Layer is, and its age",
        "watcher_coverage": "the Linux watcher is not wired into the command line",
        "dependency_trees": "dependency trees (section 5) are not built",
        "ignored_new_paths": "capture does not count the new paths the default rules ignored yet",
        "memory_pressure": "not measured yet",
    })
}

pub fn trash_status(args: &Args, env: &Env) -> Outcome {
    args.only(&["limit"])?;
    args.no_words()?;
    let place = Place::new(args, env, None)?;
    let machine = place.machine()?;
    let layout = machine.layout();
    let trash = Trash::open(&layout.trash_dir(), &layout.trash_records_dir())
        .map_err(|e| fail(e.into(), None))?;
    let listing = trash.list().map_err(|e| fail(e.into(), None))?;
    let limit = args.number("limit")?.unwrap_or(100) as usize;
    let entries: u64 = listing.records.iter().map(|r| r.entries).sum();
    let records: Vec<Value> = listing
        .records
        .iter()
        .take(limit)
        .map(|r| json!({"item": r.id.to_string(), "kind": format!("{:?}", r.kind).to_lowercase(), "layer": r.layer, "entries": r.entries}))
        .collect();
    Ok(Reply::new(
        json!({
            "items": listing.records.len(),
            "entries": entries,
            "shown": records.len(),
            "more": listing.records.len() > records.len(),
            "records": records,
            "unrecorded": unrecorded(layout, &listing),
            "damaged": listing.damaged,
            "refused": listing.refused.iter().map(|(p, why)| json!({"path": p, "why": why})).collect::<Vec<_>>(),
        }),
        format!("trash: {} items, {entries} entries", listing.records.len()),
    ))
}

pub fn trash_drain(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let opened = layer::open(args, env, None)?;
    let report = opened
        .runtime
        .drain_trash()
        .map_err(|e| fail(e.into(), None))?;
    let listing = opened
        .runtime
        .trash()
        .list()
        .map_err(|e| fail(e.into(), None))?;
    Ok(Reply::new(
        json!({
            "ran": report.ran,
            "retired": report.retired.len(),
            "unlinked": report.unlinked,
            "stashed": report.stashed.len(),
            "busy": report.busy.len(),
            "waiting": report.waiting.len(),
            "remaining": listing.records.len(),
        }),
        format!(
            "trash: {} items retired, {} entries unlinked, {} left",
            report.retired.len(),
            report.unlinked,
            listing.records.len()
        ),
    ))
}

/// This machine's identity towards nodes, made on first use.
pub fn device(layout: &Layout) -> Result<DeviceId, Failure> {
    let path = layout.machine_dir().join("device.id");
    match fs::read_to_string(&path) {
        Ok(text) => DeviceId::parse(text.trim()).map_err(|e| {
            Failure::new(
                ErrorCode::Corrupt,
                format!("{}: {e}", path.display()),
                "javelin core doctor",
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let id = DeviceId::generate()
                .map_err(|e| Failure::new(ErrorCode::Io, e.to_string(), "javelin core doctor"))?;
            javelin_os::write_atomic(&path, id.to_string().as_bytes(), true)
                .map_err(|e| fail(Fault::from(e), None))?;
            // Two first runs racing: the file that won is the device.
            device_written(&path)
        }
        Err(error) => Err(fail(Fault::from(error), None)),
    }
}

fn device_written(path: &Path) -> Result<DeviceId, Failure> {
    let text = fs::read_to_string(path).map_err(|e| fail(Fault::from(e), None))?;
    DeviceId::parse(text.trim())
        .map_err(|e| Failure::new(ErrorCode::Corrupt, e.to_string(), "javelin core doctor"))
}

/// `sync`: sends every queued log and Publish to the node and waits only for what was queued
/// when it started (section 10). `--os-job` is the OS retry job's run: until the queue is
/// empty. Interactive, it starts the sender for whatever is still queued when it returns
/// (offline, or queued meanwhile): the OS-job run is the drainer itself and starts nothing.
pub fn sync(args: &Args, env: &Env) -> Outcome {
    args.only(&["node", "os-job"])?;
    args.no_words()?;
    let place = Place::new(args, env, None)?;
    let node = node::required(args, env, "sync")?;
    let machine = place.machine()?;
    let layout = machine.layout().clone();
    let parts = node::parts(&layout, &node)?;
    let settings = Settings::default();
    if args.switch("os-job") {
        let code = sync_os_job(&parts, &settings, None).map_err(|e| fail(e.into(), None))?;
        return if code == 0 {
            Ok(Reply::new(json!({"drained": true}), "queue empty"))
        } else {
            Err(Failure::new(
                ErrorCode::Offline,
                "the queue is not empty",
                "javelin core sync",
            ))
        };
    }
    let synced = sync_interactive(&parts, &settings).map_err(|e| fail(e.into(), None));
    node::start_sender(env, &layout, Some(&node));
    match synced? {
        Interactive::Done { layers, publishes } => Ok(Reply::new(
            json!({"layers": layers, "publishes": publishes, "remaining": 0}),
            format!("sent: {layers} Layers, {publishes} Publishes"),
        )),
        Interactive::Offline { remaining } => Err(Failure::new(
            ErrorCode::Offline,
            format!("the node could not be reached; {remaining} items remain queued"),
            "javelin core sync",
        )
        .with_detail(json!({"remaining": remaining}))),
    }
}

/// `sender`: the machine's one on-demand worker (section 3), as the process other commands
/// start. Unclean-start recovery runs first (opening the machine does it); then it holds the
/// sender lock and drains the queues until it has nothing to do, and exits. A second one finds
/// the lock held and exits at once. It hosts the network work only: the trash drain, spare
/// clones and the Linux watcher are not wired into it yet.
pub fn sender(args: &Args, env: &Env) -> Outcome {
    args.only(&["node"])?;
    args.no_words()?;
    let place = Place::new(args, env, None)?;
    let node = node::required(args, env, "sender")?;
    let machine = place.machine()?;
    let layout = machine.layout().clone();
    let parts = node::parts(&layout, &node)?;
    // With the OS retry job installed, an unreachable node is no reason to stay alive.
    let installed = [Some(node.spec.as_str()), None].into_iter().any(|spec| {
        RetryJob::for_root(env, &layout, spec)
            .ok()
            .and_then(|job| job.status().ok())
            == Some(JobStatus::Current)
    });
    let settings = Settings {
        retry_job_installed: installed,
        ..Settings::default()
    };
    let end = run_sender(parts, settings, Vec::new()).map_err(|e| fail(e.into(), None))?;
    let ran = end == RunEnd::Exited;
    Ok(Reply::new(
        json!({"ran": ran, "retry_job_installed": installed}),
        if ran {
            "sender done: nothing left to do"
        } else {
            "another sender is running"
        },
    ))
}

/// `setup`, the part that needs no sudo: makes the Javelin root, detects the volume's tier
/// and writes the marker. Making a cloning volume on Linux (section 4) is not built.
pub fn setup(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let root = args
        .value("root")
        .or_else(|| env.var("JAVELIN_ROOT"))
        .map(|r| absolute(env, r))
        .ok_or_else(|| Failure::invalid("setup needs --root or JAVELIN_ROOT"))?;
    let existed = root.join(javelin_machine::VOLUME_MARKER).is_file();
    let machine = Machine::init(&root).map_err(|e| fail(e.into(), None))?;
    let volume = machine.volume().report();
    Ok(Reply::new(
        json!({
            "root": machine.layout().root(),
            "created": !existed,
            "tier": volume.tier,
            "primitive": volume.primitive,
            "filesystem": volume.filesystem,
            "reason": volume.reason,
            "volume_created": false,
        }),
        format!(
            "Javelin root at {} ({:?} tier, {})",
            root.display(),
            volume.tier,
            volume.filesystem
        ),
    ))
}

pub fn version(args: &Args) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    Ok(Reply::new(
        json!({"version": env!("CARGO_PKG_VERSION"), "contract": crate::CONTRACT}),
        format!("javelin {}", env!("CARGO_PKG_VERSION")),
    ))
}
