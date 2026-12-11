//! Where a command runs: the machine root, the repo and the Layer, from the flags, then the
//! environment, then the current folder (section 11: "the current folder is the Layer"), and
//! the mapping of every engine error onto the contract's error object.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
};

use std::sync::atomic::{AtomicBool, Ordering};

use javelin_layer::{Runtime, recover_machine, recovered_this_boot};
use javelin_machine::{LayerState, Machine, RepoName, VOLUME_MARKER};
use javelin_model::{ErrorCode, LayerId};
use serde_json::{Value, json};

use crate::{
    args::Args,
    contract::Failure,
    node::{self, NodeSpec},
};

/// What a command may read from the process: environment variables, the current folder,
/// the program's own path and stdin. Tests run the real binary, so this is only a seam.
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub vars: BTreeMap<String, String>,
    pub cwd: PathBuf,
    pub exe: PathBuf,
    /// stdin, read only by hooks and only when it is not a terminal.
    pub stdin: Option<String>,
}

impl Env {
    pub fn var(&self, name: &str) -> Option<&str> {
        self.vars
            .get(name)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    /// The user's home folder: `HOME`. Hooks install writes only under it.
    pub fn home(&self) -> Result<PathBuf, Failure> {
        self.var("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| Failure::invalid("HOME is not set: hooks are installed under it"))
    }
}

/// A Layer found from a path inside its folder.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Found {
    pub root: PathBuf,
    pub repo: RepoName,
    pub layer: LayerId,
}

/// The Layer whose folder holds `path` (`<root>/repos/<repo>/layers/<id>/work/...`), if any.
/// The path need not exist: its nearest existing ancestor is resolved.
pub fn layer_of(path: &Path) -> Option<Found> {
    let mut existing = path.to_path_buf();
    let mut tail = Vec::new();
    let resolved = loop {
        match existing.canonicalize() {
            Ok(resolved) => break resolved,
            Err(_) => {
                tail.push(existing.file_name()?.to_owned());
                existing = existing.parent()?.to_path_buf();
            }
        }
    };
    let full: PathBuf = tail.iter().rev().fold(resolved, |p, n| p.join(n));
    for work in full.ancestors() {
        if work.file_name() != Some(OsStr::new("work")) {
            continue;
        }
        let Some(dir) = work.parent() else { continue };
        let Some(layer) = dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| LayerId::parse(n).ok())
        else {
            continue;
        };
        let Some(layers) = dir.parent() else { continue };
        if layers.file_name() != Some(OsStr::new("layers")) {
            continue;
        }
        let Some(repo_dir) = layers.parent() else {
            continue;
        };
        let Some(repo) = repo_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| RepoName::parse(n).ok())
        else {
            continue;
        };
        let Some(repos) = repo_dir.parent() else {
            continue;
        };
        if repos.file_name() != Some(OsStr::new("repos")) {
            continue;
        }
        let Some(root) = repos.parent() else { continue };
        if root.join(VOLUME_MARKER).is_file() {
            return Some(Found {
                root: root.to_path_buf(),
                repo,
                layer,
            });
        }
    }
    None
}

/// The located parts of one command's target.
pub struct Place {
    pub root: PathBuf,
    /// The Layer the current folder (or a hook's payload) is in.
    pub found: Option<Found>,
    /// The node (`--node`, `JAVELIN_NODE`), when one the core can reach is named.
    pub node: Option<NodeSpec>,
    /// Opening the machine runs unclean-start recovery first ([`Args::recover`]).
    recover: bool,
}

impl Place {
    /// The machine root: `--root`, `JAVELIN_ROOT`, or the root of the Layer the command runs in.
    pub fn new(args: &Args, env: &Env, hint: Option<&Path>) -> Result<Self, Failure> {
        let found = hint.and_then(layer_of).or_else(|| layer_of(&env.cwd));
        let root = match args.value("root").or_else(|| env.var("JAVELIN_ROOT")) {
            Some(root) => absolute(env, root),
            None => match &found {
                Some(found) => found.root.clone(),
                None => {
                    return Err(Failure::new(
                        ErrorCode::InvalidInput,
                        "no machine root: pass --root or set JAVELIN_ROOT, or run inside a Layer",
                        "javelin core setup --root <folder>",
                    ));
                }
            },
        };
        // A Layer found under another root is not this command's.
        let found = found.filter(|found| same(&found.root, &root));
        // A node the core can't reach (any but the mock one) is the command's to refuse;
        // recovery then runs as offline.
        let node = node::spec(args, env, "").ok().flatten();
        Ok(Self {
            root,
            found,
            node,
            recover: args.recover,
        })
    }

    /// The machine, after unclean-start recovery when the command runs it.
    pub fn machine(&self) -> Result<Machine, Failure> {
        let machine = Machine::open(&self.root).map_err(|error| {
            let missing = matches!(error, javelin_machine::Error::VolumeMissing { .. });
            let mut failure = fail(Fault::from(error), None);
            if missing {
                failure.next = format!("javelin core setup --root {}", self.root.display());
            }
            failure
        })?;
        if self.recover {
            recover_first(&machine, self.node.as_ref())?;
        }
        Ok(machine)
    }

    /// The repo: `--repo`, `JAVELIN_REPO`, the current Layer's, or the only repo on the root.
    pub fn repo(&self, args: &Args, env: &Env) -> Result<RepoName, Failure> {
        if let Some(name) = args.value("repo").or_else(|| env.var("JAVELIN_REPO")) {
            return RepoName::parse(name).map_err(|e| Failure::invalid(e.to_string()));
        }
        if let Some(found) = &self.found {
            return Ok(found.repo.clone());
        }
        let mut names = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.root.join("repos")) {
            for entry in entries.flatten() {
                if let Some(name) = entry
                    .file_name()
                    .to_str()
                    .and_then(|n| RepoName::parse(n).ok())
                {
                    names.push(name);
                }
            }
        }
        match names.len() {
            1 => Ok(names.remove(0)),
            0 => Err(Failure::new(
                ErrorCode::NotFound,
                format!("no repo on the machine at {}", self.root.display()),
                "javelin core doctor",
            )),
            _ => Err(Failure::invalid(format!(
                "{} repos on this machine: pass --repo or set JAVELIN_REPO",
                names.len()
            ))),
        }
    }

    /// The Layer: `--layer`, `JAVELIN_LAYER`, or the one the command runs in.
    pub fn layer(&self, args: &Args, env: &Env) -> Result<Option<LayerId>, Failure> {
        match args.value("layer").or_else(|| env.var("JAVELIN_LAYER")) {
            Some(id) => LayerId::parse(id)
                .map(Some)
                .map_err(|e| Failure::invalid(e.to_string())),
            None => Ok(self.found.as_ref().map(|found| found.layer)),
        }
    }

    /// True when the command runs inside `layer`'s own folder (or its stub).
    pub fn inside(&self, layer: &LayerId) -> bool {
        self.found
            .as_ref()
            .is_some_and(|found| found.layer == *layer)
    }
}

/// Unclean-start recovery before the command (vcs.md section 10): the machine's whole pass,
/// with the node when one is named (a tail it holds beyond a local log, frozen Publishes
/// resolved by action ID), else with the local log as the truth. Once per process, and once
/// this boot is recovered it costs one small file read: no lock, no Layer touched. A Layer the
/// pass could not recover is left for its own commands, which recover it on entry and report
/// the error there.
pub fn recover_first(machine: &Machine, node: Option<&NodeSpec>) -> Result<(), Failure> {
    static DONE: AtomicBool = AtomicBool::new(false);
    if DONE.load(Ordering::Relaxed) || recovered_this_boot(machine) {
        DONE.store(true, Ordering::Relaxed);
        return Ok(());
    }
    let parts = node
        .map(|node| node::parts(machine.layout(), node))
        .transpose()?;
    recover_machine(
        machine,
        parts.as_ref(),
        &javelin_sender::Settings::default(),
    )
    .map_err(|e| fail(e.into(), None))?;
    DONE.store(true, Ordering::Relaxed);
    Ok(())
}

fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

pub fn absolute(env: &Env, path: &str) -> PathBuf {
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        env.cwd.join(path)
    }
}

/// An engine error, reduced to what the contract needs.
#[derive(Debug)]
pub struct Fault {
    pub code: ErrorCode,
    pub message: String,
    pub detail: Option<Value>,
}

impl From<javelin_layer::Error> for Fault {
    fn from(error: javelin_layer::Error) -> Self {
        match error {
            javelin_layer::Error::Machine(error) => error.into(),
            // A Publish the client's checks refused: the paths it names are the detail.
            javelin_layer::Error::Blocked {
                code,
                detail,
                paths,
            } => Self {
                code,
                message: detail,
                detail: Some(json!({"paths": paths})),
            },
            javelin_layer::Error::Sender(javelin_sender::Error::PublishInFlight {
                action,
                sent,
            }) => Self {
                code: ErrorCode::PublishInFlight,
                message: format!(
                    "Publish {action} from this Layer is sent and unresolved; ask again once it resolves"
                ),
                detail: Some(json!({"action": action, "sent": sent})),
            },
            other => Self {
                code: other.code(),
                message: other.to_string(),
                detail: None,
            },
        }
    }
}

impl From<javelin_machine::Error> for Fault {
    fn from(error: javelin_machine::Error) -> Self {
        let detail = match &error {
            javelin_machine::Error::BudgetExceeded {
                needed,
                available,
                close,
            } => Some(json!({"needed": needed, "available": available, "close": close})),
            javelin_machine::Error::DiskFull { free, reserve } => {
                Some(json!({"free": free, "reserve": reserve}))
            }
            _ => None,
        };
        Self {
            code: error.code(),
            message: error.to_string(),
            detail,
        }
    }
}

impl From<javelin_capture::Error> for Fault {
    fn from(error: javelin_capture::Error) -> Self {
        Self {
            code: error.code(),
            message: error.to_string(),
            detail: None,
        }
    }
}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        javelin_layer::Error::Io(error).into()
    }
}

impl From<javelin_log::Error> for Fault {
    fn from(error: javelin_log::Error) -> Self {
        javelin_layer::Error::Log(error).into()
    }
}

/// The command to run next for an error, given the Layer it was met in.
pub fn next_for(code: ErrorCode, layer: Option<&LayerId>, detail: Option<&Value>) -> String {
    let on = |command: &str| match layer {
        Some(id) => format!("javelin core {command} --layer {id}"),
        None => format!("javelin core {command}"),
    };
    match code {
        ErrorCode::Offline => "javelin core sync".into(),
        ErrorCode::BudgetExceeded => {
            match detail
                .and_then(|d| d.get("close"))
                .and_then(|c| c.get(0))
                .and_then(Value::as_str)
            {
                Some(close) => format!("javelin core layer hibernate --layer {close}"),
                None => "javelin core trash drain".into(),
            }
        }
        ErrorCode::DiskFull => "javelin core trash drain".into(),
        ErrorCode::SecretSuspected
        | ErrorCode::AmbiguousPathHeld
        | ErrorCode::BulkAddSuspected
        | ErrorCode::LargeFileHeld => on("hold list"),
        ErrorCode::PendingCapture => on("checkpoint"),
        ErrorCode::NotFound => "javelin core layer list".into(),
        ErrorCode::Corrupt if layer.is_some() => on("layer rebuild"),
        ErrorCode::Busy => on("status"),
        ErrorCode::SiblingTurnOpen => on("publish --force-open"),
        ErrorCode::Conflict => on("publish --dismiss"),
        ErrorCode::LayerDiverged | ErrorCode::PublishInFlight | ErrorCode::UpdateIncomplete => {
            on("status")
        }
        ErrorCode::Corrupt | ErrorCode::Io | ErrorCode::Unsupported => "javelin core doctor".into(),
        ErrorCode::InvalidInput
        | ErrorCode::DepsShared
        | ErrorCode::DepsMissing
        | ErrorCode::NotBuilt => "javelin core help".into(),
    }
}

/// The error object of an engine error met while working on `layer`.
pub fn fail(fault: Fault, layer: Option<&LayerId>) -> Failure {
    let next = next_for(fault.code, layer, fault.detail.as_ref());
    Failure {
        code: fault.code,
        message: fault.message,
        state: None,
        next,
        detail: fault.detail,
    }
}

/// The Layer state an error object carries: where it was met, as far as the files say.
pub fn layer_state(runtime: &Runtime, layer: &LayerId) -> Value {
    let repo = runtime.repo().layout().name().as_str().to_owned();
    match runtime.repo().layer(layer) {
        Ok(record) => json!({
            "repo": repo,
            "layer": layer,
            "state": state_name(record.state),
        }),
        Err(_) => json!({"repo": repo, "layer": layer, "state": Value::Null}),
    }
}

pub fn state_name(state: LayerState) -> &'static str {
    match state {
        LayerState::Materializing => "materializing",
        LayerState::Live => "live",
        LayerState::Lazy => "lazy",
        LayerState::Hibernated => "hibernated",
        LayerState::Recovering => "recovering",
    }
}
