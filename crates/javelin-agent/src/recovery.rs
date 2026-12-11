//! `recovery`: what unclean-start recovery did (vcs.md section 10). For a Layer, its last
//! report: every path it restored with the case (the section's table) and where the disk copy
//! was kept, the paths kept as new saves, the paths left alone because their bytes are not held
//! here, a torn tail cut from the log, records appended from the node, and what the node held
//! that the local log won over ("recovered from node: N paths"), kept as data beside the
//! Layer. Without a Layer, every Layer of the repo with something to report.
//!
//! Like every command but `status`, it recovers first: what it shows includes this boot's pass.

use javelin_layer::{KeptRecord, LayerRecovery, RestoredPath, recover};
use javelin_model::RepoPath;
use serde_json::{Value, json};

use crate::{
    args::Args,
    context::{Env, fail},
    contract::{Outcome, Reply},
    layer::{self, Target},
};

fn list<T>(items: &[T], limit: usize, each: impl Fn(&T) -> Value) -> Value {
    let shown: Vec<Value> = items.iter().take(limit).map(each).collect();
    json!({"count": items.len(), "shown": shown.len(), "more": items.len() > shown.len(), "paths": shown})
}

fn restored_json(path: &RestoredPath) -> Value {
    json!({"path": path.path, "case": path.case, "stashed": path.stashed})
}

fn paths_json(paths: &[RepoPath], limit: usize) -> Value {
    list(paths, limit, |p| json!(p))
}

pub fn recovery(args: &Args, env: &Env) -> Outcome {
    args.only(&["limit"])?;
    args.no_words()?;
    let limit = args.number("limit")?.unwrap_or(100) as usize;
    let opened = layer::open(args, env, None)?;
    if opened.place.layer(args, env)?.is_some() {
        let target = layer::target(args, env, None)?;
        return one(&target, limit);
    }
    let runtime = &opened.runtime;
    let records = runtime.repo().layers().map_err(|e| fail(e.into(), None))?;
    let mut layers = Vec::new();
    for record in &records {
        let status = runtime
            .recovery_status(&record.id)
            .map_err(|e| fail(e.into(), Some(&record.id)))?;
        let report = runtime
            .last_recovery(&record.id)
            .map_err(|e| fail(e.into(), Some(&record.id)))?;
        if report.is_none() && !status.unclean && !status.resend && status.recovered_from_node == 0
        {
            continue;
        }
        let report = report.unwrap_or_default();
        layers.push(json!({
            "layer": record.id,
            "unclean": status.unclean,
            "resend": status.resend,
            "restored": report.restored.len(),
            "kept": report.kept.len(),
            "not_local": report.not_local.len(),
            "recovered_from_node": status.recovered_from_node,
            "next": format!("javelin core recovery --layer {}", record.id),
        }));
    }
    let shown: Vec<&Value> = layers.iter().take(limit).collect();
    Ok(Reply::new(
        json!({
            "repo": runtime.repo().layout().name().as_str(),
            "count": layers.len(),
            "shown": shown.len(),
            "more": layers.len() > shown.len(),
            "layers": shown,
        }),
        format!("{} Layers with a recovery to report", layers.len()),
    ))
}

fn one(target: &Target, limit: usize) -> Outcome {
    let runtime = target.runtime();
    let id = target.layer;
    let paths = runtime.paths(&id);
    let status = runtime.recovery_status(&id).map_err(|e| target.fail(e))?;
    let report = runtime.last_recovery(&id).map_err(|e| target.fail(e))?;
    let kept = recover::node_kept(&paths).map_err(|e| target.fail(e))?;
    let from_node: Vec<(u64, KeptRecord)> = kept.into_iter().collect();
    let recovered = report.is_some();
    let report: LayerRecovery = report.unwrap_or_default();
    let result = json!({
        "layer": id,
        "recovered": recovered,
        "unclean": status.unclean,
        "resend": status.resend,
        "cut_at": report.cut_at,
        "appended_from_node": report.appended_from_node,
        "restored": list(&report.restored, limit, restored_json),
        "kept": paths_json(&report.kept, limit),
        "not_local": paths_json(&report.not_local, limit),
        "from_node": {
            "paths": status.recovered_from_node,
            "folder": (!from_node.is_empty()).then(|| recover::node_kept_dir(&paths)),
            "records": list(&from_node, limit, |(position, kept)| json!({
                "position": position,
                "path": kept.path,
                "kind": kept.kind,
                "content": kept.content,
                "bytes_kept": kept.bytes_kept,
            })),
        },
    });
    let mut text = if recovered {
        format!(
            "Layer {id}: recovery restored {} paths, kept {} as new saves",
            report.restored.len(),
            report.kept.len()
        )
    } else {
        format!("Layer {id}: no unclean-start recovery recorded")
    };
    for path in report.restored.iter().take(limit) {
        text += &format!("\n  restored {} ({:?})", path.path, path.case);
        if let Some(stashed) = &path.stashed {
            text += &format!(", disk copy at {}", stashed.display());
        }
    }
    if status.recovered_from_node > 0 {
        text += &format!(
            "\nrecovered from node: {} paths, kept in {}",
            status.recovered_from_node,
            recover::node_kept_dir(&paths).display()
        );
    }
    if status.resend {
        text += "\nrecovering: the local log is resent to the node when it is back";
    }
    Ok(Reply::new(result, text))
}
