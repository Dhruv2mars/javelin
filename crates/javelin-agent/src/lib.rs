//! The agent interface over the local core (docs/architecture/vcs.md section 11): the
//! `javelin core` commands, their one output contract ([`contract`]), `doctor` and hooks
//! install. Every command goes through [`run`], which renders through the contract; nothing
//! else in this crate prints.
//!
//! The command names are the spec's, one level down under `core` until the old command
//! line is removed. Commands whose engine is another area's (Update, Stack, the node's reads)
//! answer `not_built` with a stable code. Fields section 11 leaves undefined are in
//! docs/architecture/agent-cli.md.

#![deny(clippy::print_stdout, clippy::print_stderr)]

mod args;
mod context;
pub mod contract;
mod doctor;
mod hook_input;
mod hooks;
mod layer;
mod machine;
mod node;
mod publish;
mod recovery;

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io::{IsTerminal, Read},
};

pub use context::{Env, layer_of};

/// What every command but `version`, `help`, `setup`, `status` and `doctor` runs before it
/// touches the machine: unclean-start recovery, offline (no node). Public for the cost probe
/// (`examples/recovery_gate.rs`); commands reach it through opening the machine.
pub fn recovery_gate(machine: &javelin_machine::Machine) -> Result<(), Failure> {
    context::recover_first(machine, None)
}
pub use contract::{Failure, Outcome, Rendered, Reply};
use serde_json::json;

use crate::args::Args;

/// The version of the output contract. It changes only when a field changes meaning.
pub const CONTRACT: u32 = 1;

/// The commands, with whether the local core serves them yet.
const COMMANDS: &[(&str, &str, bool)] = &[
    (
        "setup",
        "make the Javelin root on this machine (no volume yet)",
        true,
    ),
    (
        "layer create",
        "create a Layer (--full, --lazy, --scope <path>, --no-wait)",
        true,
    ),
    ("layer list", "the repo's Layers", true),
    ("layer status", "one Layer's state", true),
    (
        "layer open",
        "reopen a hibernated Layer, or materialize a lazy one",
        true,
    ),
    ("layer hibernate", "put an idle Layer's folder away", true),
    (
        "layer rebuild",
        "rebuild a Layer's folder from base and log",
        true,
    ),
    (
        "layer close",
        "the clean close at session end: checkpoint, then nothing to recover after a restart",
        true,
    ),
    ("layer update", "update a Layer to a newer version", false),
    ("widen", "add paths to a sparse Layer", true),
    ("narrow", "take paths out of a Layer's folder", true),
    (
        "checkpoint",
        "make the Layer's work survive power loss",
        true,
    ),
    ("hold list", "saves held by the guards", true),
    ("release", "release a held path", true),
    ("hook paths", "the edit tools' hook: the exact paths", true),
    ("hook command", "the shell command hook", true),
    ("hook stop", "the turn-end hook: a checkpoint", true),
    (
        "hook session-start",
        "the session-start hook: reopen, context",
        true,
    ),
    ("status", "Layer and machine state", true),
    ("trash status", "the trash queue", true),
    ("trash drain", "empty the trash queue now", true),
    (
        "sync",
        "send queued logs and Publishes to the node (--node mock:<folder>)",
        true,
    ),
    (
        "recovery",
        "the last unclean-start recovery: restored, kept, recovered from the node",
        true,
    ),
    (
        "sender",
        "the machine's on-demand sender (other commands start it)",
        true,
    ),
    (
        "hooks install",
        "install the agent tools' hooks and the OS retry job",
        true,
    ),
    ("hooks uninstall", "take them out again", true),
    ("doctor", "check this machine", true),
    ("version", "this binary's version", true),
    ("help", "these commands", true),
    (
        "publish",
        "publish the Layer (--dry-run, --queue, --force-open, --dismiss, --wait <s>)",
        true,
    ),
    ("ls", "read the repo's folders", false),
    ("show", "read a file", false),
    ("search", "search the repo", false),
    ("env", "per-Layer environment", false),
    ("deps", "dependency trees", false),
    ("rebuild", "rebuild dependencies", false),
    ("changed", "build-tool inputs: changed paths", false),
    ("hash", "build-tool inputs: hashes", false),
    ("purge", "owner-only deletion of content", false),
    ("watch", "the optional foreground watcher", false),
    ("stack", "one Layer's changes into another", false),
];

/// Why each unbuilt command isn't served, for its `not_built` error.
fn not_built_why(name: &str) -> &'static str {
    match name {
        "layer update" | "stack" => "Update and Stack need the node's versions (sections 9 and 11)",
        "ls" | "show" | "search" => "reading the whole repo needs the node (section 3)",
        "env" | "changed" | "hash" => "the build-tool inputs (section 6) are not built",
        "deps" | "rebuild" => "dependency trees (section 5) are not built",
        "purge" => "purge needs the node",
        "watch" => "the foreground watcher is not built",
        _ => "not built",
    }
}

/// Runs one `javelin core` command and renders its outcome. `argv` is everything after
/// `core`.
pub fn run(argv: Vec<OsString>, env: &Env) -> Rendered {
    let json = argv.iter().any(|a| a == "--json");
    let (name, outcome) = match Args::parse(argv) {
        Ok(mut args) => dispatch(&mut args, env),
        Err(failure) => ("core".to_owned(), Err(failure)),
    };
    contract::render(&name, &outcome, json)
}

fn dispatch(args: &mut Args, env: &Env) -> (String, Outcome) {
    let first = args.next_word().unwrap_or_else(|| "help".into());
    let grouped = matches!(
        first.as_str(),
        "layer" | "hook" | "hooks" | "hold" | "trash"
    );
    let name = if grouped {
        match args.next_word() {
            Some(second) => format!("{first} {second}"),
            None => first.clone(),
        }
    } else {
        first.clone()
    };
    // Unclean-start recovery runs before anything else touches the machine (section 10),
    // except where it must not: `status` reads and never waits, `doctor` must see what
    // recovery would settle, and `version`, `help` and `setup` touch no Layer.
    args.recover = !matches!(
        name.as_str(),
        "version" | "help" | "setup" | "status" | "doctor"
    );
    let outcome = match name.as_str() {
        "setup" => machine::setup(args, env),
        "layer create" => layer::create(args, env),
        "layer list" => layer::list(args, env),
        "layer status" => layer::status(args, env),
        "layer open" => layer::open_layer(args, env),
        "layer hibernate" => layer::hibernate(args, env),
        "layer rebuild" => layer::rebuild(args, env),
        "layer close" => layer::close(args, env),
        "publish" => publish::publish(args, env),
        "recovery" => recovery::recovery(args, env),
        "sender" => machine::sender(args, env),
        "widen" => layer::widen(args, env),
        "narrow" => layer::narrow(args, env),
        "checkpoint" => layer::checkpoint(args, env),
        "hold list" => layer::holds(args, env),
        "release" => layer::release(args, env),
        "hook paths" => layer::hook_paths(args, env),
        "hook command" => layer::hook_command(args, env),
        "hook stop" => layer::hook_stop(args, env),
        "hook session-start" => layer::hook_session_start(args, env),
        "status" => machine::status(args, env),
        "trash status" => machine::trash_status(args, env),
        "trash drain" => machine::trash_drain(args, env),
        "sync" => machine::sync(args, env),
        "hooks install" => hooks::install(args, env),
        "hooks uninstall" => hooks::uninstall(args, env),
        "doctor" => doctor::doctor(args, env),
        "version" => machine::version(args),
        "help" => help(),
        other => match COMMANDS.iter().find(|(n, _, built)| *n == other && !built) {
            Some((n, _, _)) => Err(Failure::not_built(n, not_built_why(n))),
            None => Err(Failure::invalid(format!(
                "unknown command `javelin core {other}`"
            ))),
        },
    };
    (name, outcome)
}

fn help() -> Outcome {
    let commands: Vec<_> = COMMANDS
        .iter()
        .map(|(name, summary, built)| json!({"name": name, "summary": summary, "built": built}))
        .collect();
    let mut text = String::from("javelin core <command> [--json]\n");
    for (name, summary, built) in COMMANDS {
        text += &format!(
            "\n  {name:<20} {summary}{}",
            if *built { "" } else { " (not built yet)" }
        );
    }
    Ok(Reply::new(
        json!({"contract": CONTRACT, "commands": commands}),
        text,
    ))
}

impl Env {
    /// The process's own environment. stdin is read only when it is not a terminal.
    pub fn from_process() -> Self {
        let vars: BTreeMap<String, String> = std::env::vars().collect();
        let cwd = std::env::current_dir().unwrap_or_default();
        let exe = std::env::current_exe().unwrap_or_default();
        Self {
            vars,
            cwd,
            exe,
            stdin: None,
        }
    }

    fn with_stdin(mut self, wanted: bool) -> Self {
        if wanted && !std::io::stdin().is_terminal() {
            let mut text = String::new();
            if std::io::stdin().read_to_string(&mut text).is_ok() {
                self.stdin = Some(text);
            }
        }
        self
    }
}

/// The `javelin core` entry point of the command line: runs, prints through the contract and
/// returns the exit status.
pub fn main(argv: Vec<OsString>) -> u8 {
    // Only hooks read stdin: an agent tool pipes its JSON there.
    let hook = argv.first().is_some_and(|a| a == "hook");
    let env = Env::from_process().with_stdin(hook);
    let rendered = run(argv, &env);
    contract::emit(&rendered);
    rendered.exit
}
