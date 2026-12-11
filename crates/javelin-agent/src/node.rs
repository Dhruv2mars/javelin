//! The node a command talks to, the sender's parts over it, and starting the sender (vcs.md
//! section 3, "The sender"; section 10, "Draining"). The node protocol isn't built: the only
//! node is the mock one, in a folder (`mock:<folder>`) that any number of processes share,
//! named by `--node` or `JAVELIN_NODE`.

use std::{path::PathBuf, sync::Arc};

use javelin_layer::{MachineLogs, sender_paths};
use javelin_machine::Layout;
use javelin_sender::{
    Ensured, Launch, OneNode, Parts, StartReason, SystemClock, ensure_running, mock::MockNode,
};

use crate::{
    args::Args,
    context::{Env, Fault, absolute, fail},
    contract::Failure,
    machine::device,
};

/// Why a command that needs the node can't reach one.
pub const NO_NODE: &str =
    "no node client exists yet; the only node is the mock one (--node mock:<folder>)";

/// The route every Layer takes: one node serves the machine until node clients exist.
const ROUTE: &str = "node";

/// A node named on the command line or in the environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NodeSpec {
    /// As given (`mock:<folder>`), passed on to a sender this command starts.
    pub spec: String,
    pub folder: PathBuf,
}

/// `--node`, then `JAVELIN_NODE`; none when neither is set. Any node but the mock one is
/// `not_built`, named after `command`.
pub fn spec(args: &Args, env: &Env, command: &str) -> Result<Option<NodeSpec>, Failure> {
    let Some(spec) = args.value("node").or_else(|| env.var("JAVELIN_NODE")) else {
        return Ok(None);
    };
    let Some(folder) = spec.strip_prefix("mock:") else {
        return Err(Failure::not_built(
            command,
            "the node protocol is not built; only --node mock:<folder> is served",
        ));
    };
    Ok(Some(NodeSpec {
        spec: spec.to_owned(),
        folder: absolute(env, folder),
    }))
}

/// The node, which `command` can't do without.
pub fn required(args: &Args, env: &Env, command: &str) -> Result<NodeSpec, Failure> {
    spec(args, env, command)?.ok_or_else(|| Failure::not_built(command, NO_NODE))
}

/// The sender's parts over this machine and node, as the sender, `sync`, a foreground
/// Publish and recovery use them.
pub fn parts(layout: &Layout, node: &NodeSpec) -> Result<Parts, Failure> {
    let mock = MockNode::in_folder(&node.folder).map_err(|e| fail(Fault::from(e), None))?;
    Ok(Parts {
        paths: sender_paths(layout),
        logs: Arc::new(MachineLogs::new(layout.clone())),
        nodes: Arc::new(OneNode::new(ROUTE, Arc::new(mock))),
        device: device(layout)?,
        clock: Arc::new(SystemClock::new()),
    })
}

/// Starts the sender when the send queue has items and a node is known, and never waits for
/// it (section 10: "any Javelin invocation ... wakes the sender if queues have items"). A
/// save, a create or a queued Publish leaves an item, so this one check covers the start
/// reasons a command meets (first save, Layer create, non-empty send queue). It costs one
/// directory read and, with a sender alive, one lock probe. Without a node there is nothing to
/// send to, so no sender starts. A failure to start is not the command's failure: the queue
/// keeps the work, and the next invocation or the OS retry job tries again.
pub fn start_sender(env: &Env, layout: &Layout, node: Option<&NodeSpec>) -> Option<Ensured> {
    let node = node?;
    let paths = sender_paths(layout);
    if paths.queue_folder().is_empty().unwrap_or(true) {
        return None;
    }
    let launch = Launch {
        program: env.exe.clone(),
        args: vec![
            "core".into(),
            "sender".into(),
            "--root".into(),
            layout.root().as_os_str().to_owned(),
            "--node".into(),
            node.spec.clone().into(),
        ],
    };
    ensure_running(&paths, &launch, StartReason::QueueNotEmpty).ok()
}
