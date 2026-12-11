//! `publish` (vcs.md section 9; section 10, "Queued Publish"; section 11): the Layer becomes the
//! next version, or comes back with a conflict as data. Every outcome of the engine's
//! [`Publication`] has one shape here:
//!
//! - `published`: `{"publish": "published", "action", "version", "changes"}`;
//! - `queued` (never sent: the node unreachable, or `--queue`): success, sent unchanged when
//!   the node is back (the sender, `javelin core sync` or the OS retry job);
//! - in flight (sent, unresolved when the wait ends): the `publish_in_flight` error, naming the
//!   action, as is a second Publish while one is sent and unresolved;
//! - `conflict`: success with the full list as data; the Layer stays unpublished and
//!   unchanged, and its next Publish refuses with `conflict` until `--dismiss`;
//! - refused by the node: an error with the node's code where it is one of the stable codes
//!   (`invalid_input` with the node's own code in `detail` otherwise), naming `--dismiss`.

use std::time::Duration;

use javelin_capture::{Checkpoint, turn};
use javelin_layer::{Outstanding, Publication, PublishOptions};
use javelin_model::ErrorCode;
use javelin_sender::{Change, ParkReason, Settings};
use serde_json::{Value, json};

use crate::{
    args::Args,
    context::{Env, Fault},
    contract::{Failure, Outcome, Reply},
    layer::{self, Target},
    node,
};

/// How long a foreground Publish waits for its log and its answer, unless `--wait` says.
const WAIT: Duration = Duration::from_secs(30);

pub fn publish(args: &Args, env: &Env) -> Outcome {
    args.only(&[
        "force-open",
        "dry-run",
        "queue",
        "update",
        "dismiss",
        "node",
        "wait",
        "session",
        "limit",
    ])?;
    args.no_words()?;
    if args.switch("update") {
        return Err(Failure::not_built(
            "publish --update",
            "Update is not built: a Layer can't merge in newer versions yet (sections 9 and 11)",
        ));
    }
    let modes = ["dry-run", "queue", "dismiss"]
        .iter()
        .filter(|m| args.switch(m))
        .count();
    if modes > 1 {
        return Err(Failure::invalid(
            "--dry-run, --queue and --dismiss don't go together",
        ));
    }
    let target = layer::target(args, env, None)?;
    if args.switch("dismiss") {
        return dismiss(&target);
    }
    let readied = layer::ready(&target)?;
    let options = PublishOptions {
        session: args
            .value("session")
            .or_else(|| env.var("JAVELIN_SESSION"))
            .map(str::to_owned),
        force_open: args.switch("force-open"),
        wait: args.number("wait")?.map_or(WAIT, Duration::from_secs),
    };
    let limit = args.number("limit")?.unwrap_or(100) as usize;
    if args.switch("dry-run") {
        return dry_run(&target, &options, limit);
    }
    let runtime = target.runtime();
    let id = target.layer;
    if args.switch("queue") {
        let snapshot = runtime
            .queue_publish(&id, &options)
            .map_err(|e| target.fail(e))?;
        target.opened.start_sender(env);
        return Ok(Reply::new(
            json!({
                "layer": id,
                "publish": "queued",
                "action": snapshot.action,
                "replaced": snapshot.replaced,
                "observed_base": snapshot.observed_base,
                "checkpoint": snapshot.checkpoint,
                "changes": snapshot.changes,
                "readied": readied,
            }),
            format!(
                "publish queued ({} changes): it goes when the node is reached (javelin core sync)",
                snapshot.changes
            ),
        ));
    }
    // Checked before any snapshot is taken: without a node, a foreground Publish can't run.
    let node = node::spec(args, env, "publish")?.ok_or_else(|| {
        let mut failure = Failure::not_built("publish", node::NO_NODE);
        failure.next = format!("javelin core publish --queue --layer {id}");
        failure
    })?;
    let parts = node::parts(runtime.machine().layout(), &node)?;
    let publication = runtime
        .publish(&id, &parts, &Settings::default(), &options)
        .map_err(|e| target.fail(e));
    target.opened.start_sender(env);
    match publication? {
        Publication::Published {
            action,
            version,
            changes,
        } => Ok(Reply::new(
            json!({"layer": id, "publish": "published", "action": action, "version": version, "changes": changes, "readied": readied}),
            format!("published version {version} ({changes} changes)"),
        )),
        Publication::Queued {
            action,
            replaced,
            changes,
        } => Ok(Reply::new(
            json!({"layer": id, "publish": "queued", "action": action, "replaced": replaced, "changes": changes, "offline": true, "readied": readied}),
            format!(
                "publish queued, offline ({changes} changes): it goes unchanged when the node is back"
            ),
        )),
        Publication::InFlight { action } => Err(target.fail(Fault {
            code: ErrorCode::PublishInFlight,
            message: format!(
                "Publish {action} is sent and unresolved; the sender asks the node again by its action ID"
            ),
            detail: Some(json!({"action": action, "sent": true})),
        })),
        Publication::Conflict { action, paths } => {
            let shown: Vec<_> = paths.iter().take(limit).collect();
            Ok(Reply::new(
                json!({
                    "layer": id,
                    "publish": "conflict",
                    "action": action,
                    "conflicts": {"count": paths.len(), "shown": shown.len(), "more": paths.len() > shown.len(), "paths": shown},
                    "next": format!("javelin core publish --dismiss --layer {id}"),
                    "readied": readied,
                }),
                format!(
                    "not published: {} paths conflict with newer versions; the Layer is unchanged",
                    paths.len()
                ),
            ))
        }
        Publication::Refused {
            action,
            code,
            detail,
        } => {
            let known = ErrorCode::ALL.into_iter().find(|c| c.as_str() == code);
            let mut failure = target.fail(Fault {
                code: known.unwrap_or(ErrorCode::InvalidInput),
                message: format!("the node refused Publish {action}: {detail}"),
                detail: Some(json!({"action": action, "node_code": code, "detail": detail})),
            });
            failure.next = format!("javelin core publish --dismiss --layer {id}");
            Err(failure)
        }
    }
}

/// `--dismiss`: the agent or owner acts on a conflicted or refused Publish; its parked request
/// is dropped so the Layer can publish again. A queued or sent one is never dropped.
fn dismiss(target: &Target) -> Outcome {
    let dismissed = target
        .runtime()
        .dismiss_publish(&target.layer)
        .map_err(|e| target.fail(e))?;
    Ok(Reply::new(
        json!({"layer": target.layer, "dismissed": dismissed}),
        if dismissed {
            "the conflicted or refused Publish was dismissed"
        } else {
            "no conflicted or refused Publish to dismiss"
        },
    ))
}

fn change_json(change: &Change) -> Value {
    match &change.new {
        Some(entry) => {
            json!({"path": change.path, "op": "put", "content": entry.content, "mode": entry.mode})
        }
        None => json!({"path": change.path, "op": "delete", "content": null, "mode": null}),
    }
}

/// `--dry-run`: the change list a Publish would send now, and what would refuse it. It
/// checkpoints (capture, never a Publish) and queues and sends nothing.
fn dry_run(target: &Target, options: &PublishOptions, limit: usize) -> Outcome {
    let runtime = target.runtime();
    let id = target.layer;
    let position = match runtime.checkpoint(&id, None).map_err(|e| target.fail(e))? {
        Checkpoint::Complete { position, .. } => position,
        Checkpoint::PendingCapture { since } => {
            return Err(target.fail(Fault {
                code: ErrorCode::PendingCapture,
                message: "the checkpoint's capture is still finishing".into(),
                detail: Some(json!({"since_ns": since})),
            }));
        }
    };
    let changes = runtime
        .change_list(&id, position)
        .map_err(|e| target.fail(e))?;
    let record = target.record()?;
    let layer_status = runtime.status(&id).map_err(|e| target.fail(e))?;
    let status = &layer_status.publish;
    let control = runtime.paths(&id).control_dir();
    let mut refusal: Option<Value> = None;
    let mut refuse = |code: ErrorCode, message: String, paths: Vec<String>| {
        refusal.get_or_insert(json!({"code": code, "message": message, "paths": paths}));
    };
    let mut replaces = None;
    match &status.outstanding {
        Some(Outstanding::Sent { action, .. }) => refuse(
            ErrorCode::PublishInFlight,
            format!("Publish {action} is sent and unresolved"),
            Vec::new(),
        ),
        Some(Outstanding::Parked {
            reason, conflicts, ..
        }) if !matches!(reason, ParkReason::Unauthorized | ParkReason::NoRoute) => refuse(
            if *reason == ParkReason::Conflict {
                ErrorCode::Conflict
            } else {
                ErrorCode::PublishInFlight
            },
            "the Layer's last Publish is parked; dismiss it first".into(),
            conflicts.iter().map(|p| p.as_str().to_owned()).collect(),
        ),
        Some(Outstanding::Queued { action, .. }) => replaces = Some(*action),
        _ => {}
    }
    let siblings: Vec<String> = turn::open_turns(&control)
        .map_err(|e| target.fail(e))?
        .into_iter()
        .map(|t| t.session)
        .filter(|s| options.session.as_ref() != Some(s))
        .collect();
    if !siblings.is_empty() && !options.force_open {
        refuse(
            ErrorCode::SiblingTurnOpen,
            format!("sessions {} have an open turn", siblings.join(", ")),
            Vec::new(),
        );
    }
    let held = &layer_status.holds;
    if let Some(first) = held.first() {
        refuse(
            first
                .codes
                .first()
                .copied()
                .unwrap_or(ErrorCode::AmbiguousPathHeld),
            "the folder holds work the log doesn't".into(),
            held.iter().map(|h| h.path.as_str().to_owned()).collect(),
        );
    }
    if changes.is_empty() {
        refuse(
            ErrorCode::InvalidInput,
            "nothing to publish: the Layer matches its reference state at every path".into(),
            Vec::new(),
        );
    }
    let shown: Vec<Value> = changes.iter().take(limit).map(change_json).collect();
    let mut text = format!(
        "a Publish now would send {} changes against base {}",
        changes.len(),
        record.base
    );
    for change in changes.iter().take(limit) {
        text += &format!(
            "\n  {} {}",
            if change.new.is_some() {
                "put"
            } else {
                "delete"
            },
            change.path
        );
    }
    if let Some(refusal) = &refusal {
        text += &format!(
            "\nit would refuse: {}",
            refusal["code"].as_str().unwrap_or("")
        );
    }
    Ok(Reply::new(
        json!({
            "layer": id,
            "dry_run": true,
            "observed_base": record.base,
            "checkpoint": position,
            "count": changes.len(),
            "shown": shown.len(),
            "more": changes.len() > shown.len(),
            "changes": shown,
            "replaces": replaces,
            "would_refuse": refusal,
        }),
        text,
    ))
}
