//! Machine-wide commands: `status` (section 11, "Status"), the trash queue, `sync`, `setup`
//! (its local part) and `version`; and the OS retry job's definition, shared with hooks
//! install and doctor.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use javelin_layer::{MachineLogs, Runtime, sender_paths};
use javelin_machine::{ChargeKind, Layout, LimitKind, Machine, RepoName, Slots, trash::Trash};
use javelin_model::{DeviceId, ErrorCode};
use javelin_os::FileLock;
use javelin_sender::{
    Interactive, OneNode, Parts, Settings, SystemClock,
    mock::MockNode,
    os_job::{JobCommand, JobStatus, LaunchdAgent, SystemdJob},
    sync_interactive, sync_os_job,
};
use serde_json::{Value, json};

use crate::{
    args::Args,
    context::{Env, Fault, Place, absolute, fail, state_name},
    contract::{Failure, Outcome, Reply},
    layer::{self, status_json},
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
    for repo in repos(layout) {
        let Ok(repo) = machine.repo(&repo) else {
            continue;
        };
        for record in repo.layers().unwrap_or_default() {
            total_layers += 1;
            let slot = &mut counts[state_name(record.state)];
            *slot = json!(slot.as_u64().unwrap_or(0) + 1);
        }
    }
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
        "recovery": {"items": count_dir(&layout.recovery_dir())},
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
    Ok(Reply::new(result, text))
}

/// What section 11's status names that the local core can't answer yet, and why.
fn unavailable() -> Value {
    json!({
        "behind": "news from the node is not built: how far behind the Layer is, and its age",
        "conflicts": "Publish is not built",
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

/// The node `sync` talks to. The node protocol isn't built: the only node is the mock one, in
/// a folder (`mock:<folder>`), which any number of processes share.
fn node(args: &Args, env: &Env) -> Result<(String, MockNode), Failure> {
    let spec = args
        .value("node")
        .or_else(|| env.var("JAVELIN_NODE"))
        .ok_or_else(|| {
            Failure::not_built(
                "sync",
                "no node client exists yet; the only node is the mock one (--node mock:<folder>)",
            )
        })?;
    let Some(folder) = spec.strip_prefix("mock:") else {
        return Err(Failure::not_built(
            "sync",
            "the node protocol is not built; only --node mock:<folder> is served",
        ));
    };
    let folder = absolute(env, folder);
    let node = MockNode::in_folder(&folder).map_err(|e| fail(Fault::from(e), None))?;
    Ok((spec.to_owned(), node))
}

/// `sync`: sends every queued log to the node and waits only for what was queued when it
/// started (section 10). `--os-job` is the OS retry job's run: until the queue is empty.
pub fn sync(args: &Args, env: &Env) -> Outcome {
    args.only(&["node", "os-job"])?;
    args.no_words()?;
    let place = Place::new(args, env, None)?;
    let machine = place.machine()?;
    let layout = machine.layout().clone();
    let (_, node) = node(args, env)?;
    let repo = place
        .repo(args, env)
        .map(|r| r.as_str().to_owned())
        .unwrap_or_else(|_| "default".into());
    let parts = Parts {
        paths: sender_paths(&layout),
        logs: Arc::new(MachineLogs::new(layout.clone())),
        nodes: Arc::new(OneNode::new(&repo, Arc::new(node))),
        device: device(&layout)?,
        clock: Arc::new(SystemClock::new()),
    };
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
    match sync_interactive(&parts, &settings).map_err(|e| fail(e.into(), None))? {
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
