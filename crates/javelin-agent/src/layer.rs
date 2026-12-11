//! The Layer commands: create, list, status, open, hibernate, rebuild, checkpoint, holds and
//! release, widen and narrow, and the hook entry points.

use std::{
    path::PathBuf,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use javelin_capture::{Checkpoint, Report, checkpoint::detach, hook::Hook, turn};
use javelin_layer::{Hibernation, Narrowed, Outstanding, Reopen, Runtime, Shape, Status};
use javelin_machine::{
    CreateOptions, LayerRecord, LayerState, Scope,
    hibernate::{Abort, Ineligible},
};
use javelin_model::{ErrorCode, LayerId, RepoPath};
use javelin_sender::ParkReason;
use serde_json::{Value, json};

use crate::{
    args::Args,
    context::{Env, Fault, Place, fail, layer_state, state_name},
    contract::{Failure, Outcome, Reply},
    hook_input::Payload,
    node,
};

/// One repo's runtime, opened for a command.
pub struct Opened {
    pub place: Place,
    pub runtime: Runtime,
}

pub fn open(args: &Args, env: &Env, hint: Option<&std::path::Path>) -> Result<Opened, Failure> {
    let place = Place::new(args, env, hint)?;
    let machine = place.machine()?;
    let repo = place.repo(args, env)?;
    if !machine.layout().repo(&repo).dir().is_dir() {
        return Err(Failure::new(
            ErrorCode::NotFound,
            format!("no repo {} on this machine", repo.as_str()),
            "javelin core status",
        ));
    }
    let mut runtime = Runtime::new(&machine, &repo).map_err(|e| fail(e.into(), None))?;
    // With a node named, a Layer that recovers on entry asks it for its log's tail.
    if let Some(node) = &place.node {
        let parts = node::parts(machine.layout(), node)?;
        runtime = runtime.with_nodes(parts.nodes, parts.device);
    }
    Ok(Opened { place, runtime })
}

impl Opened {
    /// Starts the sender if the queue has items and a node is known (see
    /// [`node::start_sender`]).
    pub fn start_sender(&self, env: &Env) {
        node::start_sender(
            env,
            self.runtime.machine().layout(),
            self.place.node.as_ref(),
        );
    }
}

/// A Layer command's target.
pub struct Target {
    pub opened: Opened,
    pub layer: LayerId,
}

impl Target {
    pub fn runtime(&self) -> &Runtime {
        &self.opened.runtime
    }

    /// An engine error met on this Layer, as the contract's error object.
    pub fn fail(&self, fault: impl Into<Fault>) -> Failure {
        fail(fault.into(), Some(&self.layer)).with_state(layer_state(self.runtime(), &self.layer))
    }

    pub fn record(&self) -> Result<LayerRecord, Failure> {
        self.runtime()
            .repo()
            .layer(&self.layer)
            .map_err(|e| self.fail(e))
    }

    pub fn folder(&self) -> PathBuf {
        self.runtime().paths(&self.layer).folder
    }
}

pub fn target(args: &Args, env: &Env, hint: Option<&std::path::Path>) -> Result<Target, Failure> {
    let opened = open(args, env, hint)?;
    let layer = opened.place.layer(args, env)?.ok_or_else(|| {
        Failure::new(
            ErrorCode::InvalidInput,
            "no Layer: run inside a Layer's folder, or pass --layer or set JAVELIN_LAYER",
            "javelin core layer list",
        )
    })?;
    let target = Target { opened, layer };
    target.record()?;
    Ok(target)
}

/// Brings a Layer to live before a command that needs its folder: a lazy or half-made Layer
/// is materialized (its first use), and a hibernated one is reopened when the command runs
/// inside its stub (section 4, "Reopen"). Returns what it did.
pub(crate) fn ready(target: &Target) -> Result<Option<&'static str>, Failure> {
    let record = target.record()?;
    match record.state {
        LayerState::Lazy | LayerState::Materializing => {
            target
                .runtime()
                .materialize(&target.layer)
                .map_err(|e| target.fail(e))?;
            Ok(Some("materialized"))
        }
        LayerState::Hibernated if target.opened.place.inside(&target.layer) => {
            target
                .runtime()
                .reopen(&target.layer)
                .map_err(|e| target.fail(e))?;
            Ok(Some("reopened"))
        }
        _ => Ok(None),
    }
}

fn scope_json(scope: &Scope) -> Value {
    match scope.prefixes() {
        None => json!("full"),
        Some(prefixes) => json!({"sparse": prefixes}),
    }
}

/// A Layer's status as the contract's object (section 11, "Status"; section 8, "States").
pub fn status_json(status: &Status, runtime: &Runtime) -> Value {
    let (shape, not_on_disk) = match status.shape {
        Shape::Full => ("full", None),
        Shape::Sparse { not_on_disk } => ("sparse", Some(not_on_disk)),
        Shape::Lazy => ("lazy", None),
        Shape::Materializing => ("materializing", None),
        Shape::Hibernated => ("hibernated", None),
        Shape::Recovering => ("recovering", None),
    };
    json!({
        "layer": status.layer,
        "repo": runtime.repo().layout().name().as_str(),
        "folder": runtime.paths(&status.layer).folder,
        "base": status.base,
        "shape": shape,
        "not_on_disk": not_on_disk,
        "unsaved": status.unsaved,
        "dirty_since_ns": status.dirty_since,
        "saved": status.saved,
        "checkpointed": status.checkpointed,
        "uploaded": status.uploaded,
        "pending_checkpoint_since_ns": status.pending_checkpoint,
        "holds": {
            "count": status.holds.len(),
            "paths": status.holds.iter().map(|h| json!({"path": h.path, "codes": h.codes})).collect::<Vec<_>>(),
        },
        "queue": {
            "item": status.queue.item,
            "send_now": status.queue.send_now,
            "parked": status.queue.parked,
        },
        "trash": {
            "items": status.trash.items,
            "entries": status.trash.entries,
            "layer_items": status.trash.layer_items,
        },
        "budget": {
            "total": status.budget.total,
            "used": status.budget.used,
            "available": status.budget.available,
            "layer": status.budget.layer,
        },
        "publish": serde_json::to_value(&status.publish).unwrap_or(Value::Null),
        "recovery": {
            "unclean": status.recovery.unclean,
            "resend": status.recovery.resend,
            "restored": status.recovery.restored,
            "recovered_from_node": status.recovery.recovered_from_node,
            "next": (status.recovery.restored > 0 || status.recovery.recovered_from_node > 0)
                .then(|| format!("javelin core recovery --layer {}", status.layer)),
        },
    })
}

/// One line on the Layer's outstanding Publish, for status text and session context.
pub fn outstanding_text(status: &Status) -> Option<String> {
    Some(match status.publish.outstanding.as_ref()? {
        Outstanding::Queued { offline: true, .. } => "publish queued, offline".to_owned(),
        Outstanding::Queued { .. } => "publish queued".to_owned(),
        Outstanding::Sent { .. } => "publish sent, unresolved".to_owned(),
        Outstanding::Parked {
            reason: ParkReason::Conflict,
            conflicts,
            ..
        } => format!(
            "the last Publish conflicted on {} paths: nothing else from this Layer is published until it is dismissed (javelin core publish --dismiss)",
            conflicts.len()
        ),
        Outstanding::Parked { code, detail, .. } => {
            format!("the last Publish was not accepted ({code}: {detail})")
        }
    })
}

fn status_text(status: &Status) -> String {
    let shape = match status.shape {
        Shape::Sparse { not_on_disk } => format!("sparse: {not_on_disk} paths not on disk"),
        other => format!("{other:?}").to_lowercase(),
    };
    let mut text = format!(
        "Layer {} on base {} ({shape})\nsaved {}, checkpointed {}, uploaded {}{}",
        status.layer,
        status.base,
        status.saved.0,
        status.checkpointed.0,
        status.uploaded.0,
        if status.unsaved { ", unsaved work" } else { "" },
    );
    if let Some(line) = outstanding_text(status) {
        text += &format!("\n{line}");
    }
    if status.recovery.restored > 0 {
        text += &format!(
            "\nrecovery restored {} paths: javelin core recovery",
            status.recovery.restored
        );
    }
    if !status.holds.is_empty() {
        text += &format!("\n{} held:", status.holds.len());
        for hold in &status.holds {
            let codes: Vec<&str> = hold.codes.iter().map(|c| c.as_str()).collect();
            text += &format!("\n  {} ({})", hold.path, codes.join(", "));
        }
    }
    text
}

pub fn paths(words: &[String]) -> Result<Vec<RepoPath>, Failure> {
    if words.is_empty() {
        return Err(Failure::invalid("name at least one path"));
    }
    words
        .iter()
        .map(|w| {
            RepoPath::parse(w.trim_end_matches('/'))
                .map_err(|e| Failure::invalid(format!("{w:?}: {e}")))
        })
        .collect()
}

pub fn create(args: &Args, env: &Env) -> Outcome {
    args.only(&["full", "lazy", "scope", "no-wait"])?;
    args.no_words()?;
    let opened = open(args, env, None)?;
    let prefixes = paths_or_empty(args.values("scope"))?;
    if args.switch("full") && !prefixes.is_empty() {
        return Err(Failure::invalid("--full and --scope don't go together"));
    }
    let scope = if prefixes.is_empty() {
        Scope::full()
    } else {
        Scope::sparse(prefixes)
    };
    let lazy = args.switch("lazy");
    let runtime = &opened.runtime;
    let created = runtime
        .create(CreateOptions {
            scope,
            dependency_key: None,
            lazy,
        })
        .map_err(|e| fail(e.into(), None))?;
    let id = created.id;
    let materialized = if lazy || created.spare || args.switch("no-wait") {
        created.spare
    } else {
        runtime
            .materialize(&id)
            .map_err(|e| fail(e.into(), Some(&id)))?;
        true
    };
    opened.start_sender(env);
    let record = runtime
        .repo()
        .layer(&id)
        .map_err(|e| fail(e.into(), Some(&id)))?;
    let volume = runtime.machine().volume().report().clone();
    let folder = runtime.paths(&id).folder;
    Ok(Reply::new(
        json!({
            "layer": id,
            "repo": runtime.repo().layout().name().as_str(),
            "folder": folder,
            "base": record.base,
            "state": state_name(record.state),
            "scope": scope_json(&record.scope),
            "entries": record.entries,
            "materialized": materialized,
            "spare": created.spare,
            "tier": volume.tier,
            "filesystem": volume.filesystem,
        }),
        format!(
            "created Layer {id} ({})\n{}",
            state_name(record.state),
            folder.display()
        ),
    ))
}

fn paths_or_empty(words: &[String]) -> Result<Vec<RepoPath>, Failure> {
    if words.is_empty() {
        Ok(Vec::new())
    } else {
        paths(words)
    }
}

pub fn list(args: &Args, env: &Env) -> Outcome {
    args.only(&["limit"])?;
    args.no_words()?;
    let opened = open(args, env, None)?;
    let runtime = &opened.runtime;
    // A half-made Layer is finished or removed on the next command (section 11).
    runtime.recover().map_err(|e| fail(e.into(), None))?;
    let records = runtime.repo().layers().map_err(|e| fail(e.into(), None))?;
    let limit = args.number("limit")?.unwrap_or(100) as usize;
    let shown: Vec<Value> = records
        .iter()
        .take(limit)
        .map(|r| {
            json!({
                "layer": r.id,
                "state": state_name(r.state),
                "base": r.base,
                "scope": scope_json(&r.scope),
                "entries": r.entries,
                "created_ms": r.created_ms,
                "folder": runtime.paths(&r.id).folder,
            })
        })
        .collect();
    let mut text = format!("{} Layers", records.len());
    for r in records.iter().take(limit) {
        text += &format!("\n{} {} base {}", r.id, state_name(r.state), r.base);
    }
    Ok(Reply::new(
        json!({"count": records.len(), "shown": shown.len(), "more": records.len() > shown.len(), "layers": shown}),
        text,
    ))
}

pub fn status(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    let status = target
        .runtime()
        .status(&target.layer)
        .map_err(|e| target.fail(e))?;
    Ok(Reply::new(
        status_json(&status, target.runtime()),
        status_text(&status),
    ))
}

pub fn open_layer(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    let runtime = target.runtime();
    let record = target.record()?;
    let (action, handed_back, copies) = match record.state {
        LayerState::Lazy | LayerState::Materializing => {
            runtime
                .materialize(&target.layer)
                .map_err(|e| target.fail(e))?;
            ("materialized", Vec::new(), Vec::new())
        }
        _ => match runtime.reopen(&target.layer).map_err(|e| target.fail(e))? {
            Reopen::Reopened {
                handed_back,
                recovery_copies,
            } => ("reopened", handed_back, recovery_copies),
            Reopen::NotHibernated => ("already_open", Vec::new(), Vec::new()),
        },
    };
    let status = runtime.status(&target.layer).map_err(|e| target.fail(e))?;
    Ok(Reply::new(
        json!({
            "layer": target.layer,
            "action": action,
            "folder": target.folder(),
            "handed_back": handed_back,
            "recovery_copies": copies,
            "status": status_json(&status, runtime),
        }),
        format!(
            "Layer {} {}\n{}",
            target.layer,
            action.replace('_', " "),
            target.folder().display()
        ),
    ))
}

fn ineligible_json(reason: &Ineligible) -> Value {
    match reason {
        Ineligible::OpenTurn => json!({"reason": "open_turn"}),
        Ineligible::UnsavedWork => {
            json!({"reason": "unsaved_work", "next": "javelin core checkpoint"})
        }
        Ineligible::SavesNotFlushed => {
            json!({"reason": "saves_not_flushed", "next": "javelin core checkpoint"})
        }
        Ineligible::NodeMissingSaves => {
            json!({"reason": "node_missing_saves", "next": "javelin core sync"})
        }
        Ineligible::InUse(using) => json!({
            "reason": "in_use",
            "cwd": using.cwd,
            "writing": using.writing.iter().map(|(pid, path)| json!({"pid": pid, "path": path})).collect::<Vec<_>>(),
            "mapped": using.mapped.iter().map(|(pid, path)| json!({"pid": pid, "path": path})).collect::<Vec<_>>(),
            "reading": using.reading.len(),
            "unknown": using.unknown,
        }),
        Ineligible::RecentWrite(path) => json!({"reason": "recent_write", "path": path}),
        Ineligible::Dependencies(deps) => {
            json!({"reason": "dependencies", "detail": format!("{deps:?}")})
        }
    }
}

pub fn hibernate(args: &Args, env: &Env) -> Outcome {
    args.only(&["now"])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    // The clock the quiet window is measured on (the runtime's `now`): for tests and probes.
    let now = match args.number("now")? {
        Some(secs) => UNIX_EPOCH + Duration::from_secs(secs),
        None => SystemTime::now(),
    };
    let outcome = target
        .runtime()
        .hibernate(&target.layer, now)
        .map_err(|e| target.fail(e))?;
    let (value, text) = match outcome {
        Hibernation::Hibernated {
            item,
            stashed,
            trashed,
        } => (
            json!({"hibernated": true, "outcome": "hibernated", "trash_item": item.to_string(), "stashed": stashed, "trashed": trashed, "reasons": []}),
            format!(
                "Layer {} hibernated: {trashed} entries to the trash, {} stashed",
                target.layer,
                stashed.len()
            ),
        ),
        Hibernation::Ineligible(reasons) => {
            let list: Vec<Value> = reasons.iter().map(ineligible_json).collect();
            let names: Vec<String> = list
                .iter()
                .filter_map(|r| r["reason"].as_str().map(str::to_owned))
                .collect();
            (
                json!({"hibernated": false, "outcome": "ineligible", "reasons": list}),
                format!(
                    "Layer {} not hibernated: {}",
                    target.layer,
                    names.join(", ")
                ),
            )
        }
        Hibernation::Aborted(abort) => {
            let reason = match abort {
                Abort::ScanSaved(n) => json!({"reason": "scan_saved", "saved": n}),
                Abort::InUse(_) => json!({"reason": "in_use"}),
            };
            (
                json!({"hibernated": false, "outcome": "aborted", "reasons": [reason]}),
                format!(
                    "Layer {} not hibernated: it changed while hibernating",
                    target.layer
                ),
            )
        }
        Hibernation::AlreadyHibernated => (
            json!({"hibernated": true, "outcome": "already_hibernated", "reasons": []}),
            format!("Layer {} is already hibernated", target.layer),
        ),
    };
    let mut value = value;
    value["layer"] = json!(target.layer);
    Ok(Reply::new(value, text))
}

pub fn rebuild(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    target
        .runtime()
        .rebuild(&target.layer)
        .map_err(|e| target.fail(e))?;
    Ok(Reply::new(
        json!({"layer": target.layer, "rebuilt": true, "folder": target.folder()}),
        format!("Layer {} rebuilt from base and log", target.layer),
    ))
}

fn report_json(report: &Report) -> Value {
    json!({
        "saved": report.saved.iter().map(|s| json!({"path": s.path, "position": s.position})).collect::<Vec<_>>(),
        "held": report.held.iter().map(|h| json!({"path": h.path, "codes": h.codes})).collect::<Vec<_>>(),
        "settled": report.settled,
        "ignored": report.ignored.len(),
        "uncertain": report.uncertain,
        "unsupported": report.unsupported,
    })
}

pub fn checkpoint(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    let readied = ready(&target)?;
    let reply = checkpoint_of(&target, readied);
    target.opened.start_sender(env);
    reply
}

fn checkpoint_of(target: &Target, readied: Option<&str>) -> Outcome {
    let checkpoint = target
        .runtime()
        .checkpoint(&target.layer, None)
        .map_err(|e| target.fail(e))?;
    checkpoint_reply(target, readied, checkpoint)
}

fn checkpoint_reply(target: &Target, readied: Option<&str>, checkpoint: Checkpoint) -> Outcome {
    match checkpoint {
        Checkpoint::Complete { position, report } => {
            let mut value = report_json(&report);
            value["layer"] = json!(target.layer);
            value["checkpointed"] = json!(position);
            value["readied"] = json!(readied);
            let text = format!(
                "checkpoint at {} ({} saved, {} held)",
                position.0,
                report.saved.len(),
                report.held.len()
            );
            Ok(Reply::new(value, text))
        }
        Checkpoint::PendingCapture { since } => Err(target.fail(Fault {
            code: ErrorCode::PendingCapture,
            message: "the checkpoint's capture is still finishing".into(),
            detail: Some(json!({"since_ns": since})),
        })),
    }
}

pub fn holds(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    let status = target
        .runtime()
        .status(&target.layer)
        .map_err(|e| target.fail(e))?;
    let list: Vec<Value> = status
        .holds
        .iter()
        .map(|h| json!({"path": h.path, "codes": h.codes, "next": format!("javelin core release {} --layer {}", h.path, target.layer)}))
        .collect();
    let mut text = format!("{} held", list.len());
    for hold in &status.holds {
        let codes: Vec<&str> = hold.codes.iter().map(|c| c.as_str()).collect();
        text += &format!("\n{} ({})", hold.path, codes.join(", "));
    }
    Ok(Reply::new(
        json!({"layer": target.layer, "count": list.len(), "holds": list}),
        text,
    ))
}

pub fn release(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    let target = target(args, env, None)?;
    let wanted = paths(&args.words)?;
    ready(&target)?;
    let mut reports = Vec::new();
    for path in &wanted {
        reports.push(
            target
                .runtime()
                .release(&target.layer, path)
                .map_err(|e| target.fail(e))?,
        );
    }
    let mut merged = Report::default();
    for report in reports {
        merged.saved.extend(report.saved);
        merged.held.extend(report.held);
        merged.settled.extend(report.settled);
    }
    let mut value = report_json(&merged);
    value["layer"] = json!(target.layer);
    let text = format!(
        "released {} paths",
        merged.saved.len() + merged.settled.len()
    );
    Ok(Reply::new(value, text))
}

pub fn widen(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    let target = target(args, env, None)?;
    let add = paths(&args.words)?;
    ready(&target)?;
    let scope = target
        .runtime()
        .widen(&target.layer, &add)
        .map_err(|e| target.fail(e))?;
    let status = target
        .runtime()
        .status(&target.layer)
        .map_err(|e| target.fail(e))?;
    Ok(Reply::new(
        json!({"layer": target.layer, "scope": scope_json(&scope), "status": status_json(&status, target.runtime())}),
        format!("Layer {} widened", target.layer),
    ))
}

pub fn narrow(args: &Args, env: &Env) -> Outcome {
    args.only(&[])?;
    let target = target(args, env, None)?;
    let remove = paths(&args.words)?;
    ready(&target)?;
    match target
        .runtime()
        .narrow(&target.layer, &remove)
        .map_err(|e| target.fail(e))?
    {
        Narrowed::Narrowed { scope, item } => Ok(Reply::new(
            json!({"layer": target.layer, "narrowed": true, "scope": scope_json(&scope), "trash_item": item.to_string(), "blocked": []}),
            format!("Layer {} narrowed", target.layer),
        )),
        Narrowed::Refused(blocked) => Ok(Reply::new(
            json!({"layer": target.layer, "narrowed": false, "scope": scope_json(&target.record()?.scope), "trash_item": null, "blocked": blocked}),
            format!(
                "Layer {} not narrowed: {} paths have unsaved, held or changed content",
                target.layer,
                blocked.len()
            ),
        )),
    }
}

/// What a hook returns when it fires outside any Layer: agent tools install hooks for every
/// folder, and a hook must never fail an agent's tool call for that.
fn skipped(kind: &str) -> Outcome {
    Ok(Reply::new(
        json!({"hook": kind, "layer": null, "skipped": "not_in_layer"}),
        "",
    ))
}

fn hook_target(args: &Args, env: &Env, payload: &Payload) -> Result<Option<Target>, Failure> {
    let explicit = args.value("layer").is_some() || env.var("JAVELIN_LAYER").is_some();
    let hint = payload
        .cwd
        .clone()
        .or_else(|| payload.paths.first().cloned());
    let place = Place::new(args, env, hint.as_deref());
    if !explicit && place.as_ref().map_or(true, |p| p.found.is_none()) {
        return Ok(None);
    }
    target(args, env, hint.as_deref()).map(Some)
}

fn hook_json(kind: &str, target: &Target, hook: &Hook, readied: Option<&str>) -> Value {
    let report = hook
        .saved
        .as_ref()
        .map(report_json)
        .unwrap_or_else(|| report_json(&Report::default()));
    json!({
        "hook": kind,
        "layer": target.layer,
        "readied": readied,
        "saved": report["saved"],
        "held": report["held"],
        "ignored": report["ignored"],
        "queued": hook.queued,
        "dirty_since_ns": hook.dirty_since,
        "finish_checkpoint": hook.finish_checkpoint,
        "skipped": null,
    })
}

/// A pending checkpoint nobody is finishing: a hook never scans, so it starts the finisher
/// detached (section 7, "Who finishes it").
fn start_finisher(env: &Env, target: &Target) {
    let root = target.runtime().machine().layout().root().to_path_buf();
    let mut command = Command::new(&env.exe);
    command
        .args(["core", "checkpoint", "--json", "--layer"])
        .arg(target.layer.to_string())
        .arg("--repo")
        .arg(target.runtime().repo().layout().name().as_str())
        .arg("--root")
        .arg(root);
    let _ = detach(&mut command);
}

/// The exact-path hook: the paths an edit or write tool touched, from the arguments or the
/// agent tool's JSON on stdin. A payload that names no path is a command hook.
pub fn hook_paths(args: &Args, env: &Env) -> Outcome {
    args.only(&["agent"])?;
    let payload = Payload::read(env, &args.words)?;
    let Some(target) = hook_target(args, env, &payload)? else {
        return skipped("paths");
    };
    let readied = ready(&target)?;
    if payload.paths.is_empty() {
        return command_of(env, &target, readied);
    }
    let hook = target
        .runtime()
        .hook(&target.layer, &payload.paths)
        .map_err(|e| target.fail(e))?;
    if hook.finish_checkpoint {
        start_finisher(env, &target);
    }
    target.opened.start_sender(env);
    let saved = hook.saved.as_ref().map_or(0, |r| r.saved.len());
    Ok(Reply::new(
        hook_json("paths", &target, &hook, readied),
        format!("saved {saved}"),
    ))
}

/// The shell command hook: asks the change journal (none is wired yet, so the Layer is
/// marked dirty since now and the next checkpoint scans).
pub fn hook_command(args: &Args, env: &Env) -> Outcome {
    args.only(&["agent"])?;
    args.no_words()?;
    let payload = Payload::read(env, &[])?;
    let Some(target) = hook_target(args, env, &payload)? else {
        return skipped("command");
    };
    let readied = ready(&target)?;
    command_of(env, &target, readied)
}

fn command_of(env: &Env, target: &Target, readied: Option<&str>) -> Outcome {
    let hook = target
        .runtime()
        .hook_command(&target.layer, None)
        .map_err(|e| target.fail(e))?;
    if hook.finish_checkpoint {
        start_finisher(env, target);
    }
    target.opened.start_sender(env);
    Ok(Reply::new(
        hook_json("command", target, &hook, readied),
        "marked dirty",
    ))
}

/// The turn-end hook: a checkpoint, then the clean close (vcs.md section 10) when no session
/// has an open turn left in the Layer, so a machine restart while the Layer sits idle between
/// turns finds nothing to recover. The session's own turn ends first. A subagent's stop
/// (`SubagentStop`) ends only the subagent's turn: its parent is still at work in the Layer,
/// so it checkpoints and leaves the Layer open.
pub fn hook_stop(args: &Args, env: &Env) -> Outcome {
    args.only(&["agent"])?;
    args.no_words()?;
    let payload = Payload::read(env, &[])?;
    let Some(target) = hook_target(args, env, &payload)? else {
        return skipped("stop");
    };
    let readied = ready(&target)?;
    if let Some(session) = &payload.session {
        let control = target.runtime().paths(&target.layer).control_dir();
        turn::close_turn(&control, session).map_err(|e| target.fail(e))?;
    }
    let mut reply = if payload.event.as_deref() == Some("SubagentStop") {
        let mut reply = checkpoint_of(&target, readied)?;
        reply.result["closed"] = json!(false);
        reply
    } else {
        let closing = target
            .runtime()
            .checkpoint_and_close(&target.layer)
            .map_err(|e| target.fail(e))?;
        let mut reply = match closing.checkpoint {
            Some(checkpoint) => checkpoint_reply(&target, readied, checkpoint)?,
            None => {
                let mut value = report_json(&Report::default());
                value["layer"] = json!(target.layer);
                value["checkpointed"] = Value::Null;
                value["readied"] = json!(readied);
                Reply::new(value, "nothing to checkpoint: the Layer is not live")
            }
        };
        reply.result["closed"] = json!(closing.closed);
        reply
    };
    reply.result["hook"] = json!("stop");
    target.opened.start_sender(env);
    Ok(reply)
}

/// `layer close`: the clean close at the end of a session (vcs.md section 10, "Unclean-start
/// recovery"): a complete checkpoint, then the Layer's open mark goes, so a restart finds
/// nothing to recover in it. `--session` (or `JAVELIN_SESSION`) ends that session's turn
/// first. A Layer another session still has an open turn in, or whose checkpoint is pending,
/// stays open: that is data (`closed: false` with the reason), not an error. A Layer that is
/// not live is closed already. The Layer stays: removing it (section 4's close, with its trash
/// wait and recovery destination) is not built.
pub fn close(args: &Args, env: &Env) -> Outcome {
    args.only(&["session"])?;
    args.no_words()?;
    let target = target(args, env, None)?;
    if let Some(session) = args.value("session").or_else(|| env.var("JAVELIN_SESSION")) {
        let control = target.runtime().paths(&target.layer).control_dir();
        turn::close_turn(&control, session).map_err(|e| target.fail(e))?;
    }
    let closing = target
        .runtime()
        .checkpoint_and_close(&target.layer)
        .map_err(|e| target.fail(e))?;
    let checkpointed = match &closing.checkpoint {
        Some(Checkpoint::Complete { position, .. }) => Some(*position),
        _ => None,
    };
    let reason = if closing.closed {
        None
    } else if !closing.open_turns.is_empty() {
        Some("open_turn")
    } else {
        Some("pending_capture")
    };
    target.opened.start_sender(env);
    let text = match reason {
        None => format!("Layer {} closed cleanly", target.layer),
        Some(why) => format!(
            "Layer {} left open: {}",
            target.layer,
            why.replace('_', " ")
        ),
    };
    Ok(Reply::new(
        json!({
            "layer": target.layer,
            "closed": closing.closed,
            "reason": reason,
            "open_turns": closing.open_turns,
            "checkpointed": checkpointed,
            "next": match reason {
                Some("pending_capture") => Some(format!("javelin core checkpoint --layer {}", target.layer)),
                _ => None,
            },
        }),
        text,
    ))
}

/// The session-start hook: the one hook that waits, and only for its own Layer. A lazy Layer
/// is materialized, a hibernated one reopened; the context an agent sees says so.
pub fn hook_session_start(args: &Args, env: &Env) -> Outcome {
    args.only(&["agent"])?;
    args.no_words()?;
    let payload = Payload::read(env, &[])?;
    let Some(target) = hook_target(args, env, &payload)? else {
        return skipped("session_start");
    };
    let record = target.record()?;
    let runtime = target.runtime();
    let readied = match record.state {
        LayerState::Lazy | LayerState::Materializing => {
            runtime
                .materialize(&target.layer)
                .map_err(|e| target.fail(e))?;
            Some("materialized")
        }
        LayerState::Hibernated => {
            runtime.reopen(&target.layer).map_err(|e| target.fail(e))?;
            Some("reopened")
        }
        _ => None,
    };
    let status = runtime.status(&target.layer).map_err(|e| target.fail(e))?;
    let mut context = vec![format!(
        "Javelin Layer {} on base {}.",
        target.layer, status.base
    )];
    if let Some(done) = readied {
        context.push(format!("This Layer was {done} for this session."));
    }
    if let Shape::Sparse { not_on_disk } = status.shape {
        context.push(format!(
            "sparse: {not_on_disk} paths not on disk; `javelin core widen <path>` adds them."
        ));
    }
    if !status.holds.is_empty() {
        context.push(format!(
            "{} paths are held: `javelin core hold list`.",
            status.holds.len()
        ));
    }
    if let Some(line) = outstanding_text(&status) {
        context.push(format!("Javelin: {line}."));
    }
    if status.recovery.restored > 0 || status.recovery.recovered_from_node > 0 {
        context.push(
            "After a restart, recovery restored or kept files in this Layer: `javelin core recovery`."
                .to_owned(),
        );
    }
    let context = context.join(" ");
    target.opened.start_sender(env);
    Ok(Reply::new(
        json!({
            "hook": "session_start",
            "layer": target.layer,
            "readied": readied,
            "context": context,
            "status": status_json(&status, runtime),
            "skipped": null,
        }),
        context,
    ))
}
