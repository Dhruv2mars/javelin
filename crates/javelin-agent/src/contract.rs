//! The output contract (vcs.md section 11, "Output contract"), in one place. Every command
//! returns an [`Outcome`]; only [`emit`] writes to stdout or stderr, and the crate denies
//! printing anywhere else (`clippy::print_stdout`, `clippy::print_stderr`).
//!
//! With `--json`, stdout holds exactly one JSON object and nothing else:
//!
//! - success: `{"ok": true, "command": "<name>", "result": {...}}`
//! - failure: `{"ok": false, "command": "<name>", "error": {"code", "message", "state",
//!   "next", "detail"}}`
//!
//! `code` is the stable wire name of an [`ErrorCode`]; `next` is always a command to run
//! next. Without `--json` the same outcome is short human text: on stdout for success, on
//! stderr for a failure. The exit status is 0 for success and 1 for any failure, never 2:
//! agent tools read 2 from a hook as "block the tool call" (docs/architecture/agent-cli.md).

use javelin_model::ErrorCode;
use serde_json::{Map, Value, json};

/// A command's successful answer: the JSON result (always an object) and its human text.
#[derive(Clone, Debug)]
pub struct Reply {
    pub result: Value,
    pub text: String,
}

impl Reply {
    pub fn new(result: Value, text: impl Into<String>) -> Self {
        debug_assert!(result.is_object(), "a result is always an object");
        Self {
            result,
            text: text.into(),
        }
    }
}

/// A command's failure: the error object of section 11.
#[derive(Clone, Debug)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
    /// The Layer the error was met in (`{"repo", "layer", "shape"}`), or none.
    pub state: Option<Value>,
    /// The command to run next. Every error names one.
    pub next: String,
    /// Machine-readable facts behind the error (the Layers to close, the paths held).
    pub detail: Option<Value>,
}

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>, next: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            state: None,
            next: next.into(),
            detail: None,
        }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidInput, message, "javelin core help")
    }

    /// A command the spec names whose engine is not built yet.
    pub fn not_built(command: &str, why: &str) -> Self {
        Self::new(
            ErrorCode::NotBuilt,
            format!("`javelin core {command}` is not built yet: {why}"),
            "javelin core help",
        )
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn with_state(mut self, state: Value) -> Self {
        if self.state.is_none() {
            self.state = Some(state);
        }
        self
    }
}

pub type Outcome = Result<Reply, Failure>;

/// What a run prints and how it exits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rendered {
    pub stdout: String,
    pub stderr: String,
    pub exit: u8,
}

/// The JSON object of an outcome.
pub fn object(command: &str, outcome: &Outcome) -> Value {
    match outcome {
        Ok(reply) => json!({"ok": true, "command": command, "result": reply.result}),
        Err(failure) => {
            let mut error = Map::new();
            error.insert("code".into(), json!(failure.code.as_str()));
            error.insert("message".into(), json!(failure.message));
            error.insert("state".into(), failure.state.clone().unwrap_or(Value::Null));
            error.insert("next".into(), json!(failure.next));
            error.insert(
                "detail".into(),
                failure.detail.clone().unwrap_or(Value::Null),
            );
            json!({"ok": false, "command": command, "error": error})
        }
    }
}

pub fn render(command: &str, outcome: &Outcome, json: bool) -> Rendered {
    let exit = u8::from(outcome.is_err());
    if json {
        return Rendered {
            stdout: format!("{}\n", object(command, outcome)),
            stderr: String::new(),
            exit,
        };
    }
    match outcome {
        Ok(reply) => Rendered {
            stdout: with_newline(&reply.text),
            stderr: String::new(),
            exit,
        },
        Err(failure) => Rendered {
            stdout: String::new(),
            stderr: format!(
                "javelin: {}: {}\nnext: {}\n",
                failure.code, failure.message, failure.next
            ),
            exit,
        },
    }
}

fn with_newline(text: &str) -> String {
    if text.is_empty() || text.ends_with('\n') {
        text.to_owned()
    } else {
        format!("{text}\n")
    }
}

/// Writes a rendered outcome: the only place this crate prints.
#[allow(clippy::print_stdout, clippy::print_stderr)]
pub fn emit(rendered: &Rendered) {
    use std::io::Write;
    // A closed stdout (an agent that stopped reading) must not turn into a panic.
    let _ = std::io::stdout().write_all(rendered.stdout.as_bytes());
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().write_all(rendered.stderr.as_bytes());
}
