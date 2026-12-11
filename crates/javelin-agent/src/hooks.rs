//! Hooks install (section 11, "Hooks install"): the agent tools' own hook files under the
//! user's home, plus the OS retry job's files. Idempotent (a second install changes nothing),
//! reversible (`hooks uninstall` takes out exactly what install put in) and never clobbering:
//! Javelin's entries are added beside the user's, a file that isn't a JSON object is refused
//! untouched, and the first change to an existing file keeps a copy of it beside it.
//!
//! Javelin's entries are recognized by their command: `<javelin> core hook <kind> --agent
//! <tool>`. Only those are ever changed or removed.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use javelin_model::ErrorCode;
use serde_json::{Map, Value, json};

use crate::{
    args::Args,
    context::{Env, Place},
    contract::{Failure, Outcome, Reply},
    machine::{RetryJob, job_status_name},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tool {
    ClaudeCode,
    Codex,
    Cursor,
    GeminiCli,
}

pub const TOOLS: [Tool; 4] = [Tool::ClaudeCode, Tool::Codex, Tool::Cursor, Tool::GeminiCli];

/// One hook Javelin installs: the tool's event, its matcher, and the `javelin core hook` kind.
struct Spec {
    event: &'static str,
    matcher: Option<&'static str>,
    kind: &'static str,
}

const fn spec(event: &'static str, matcher: Option<&'static str>, kind: &'static str) -> Spec {
    Spec {
        event,
        matcher,
        kind,
    }
}

impl Tool {
    pub fn id(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::Cursor => "cursor",
            Self::GeminiCli => "gemini-cli",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        TOOLS.into_iter().find(|tool| tool.id() == name)
    }

    /// The file the tool reads its user-level hooks from.
    pub fn file(self, env: &Env) -> Result<PathBuf, Failure> {
        let home = env.home()?;
        Ok(match self {
            Self::ClaudeCode => env
                .var("CLAUDE_CONFIG_DIR")
                .map_or_else(|| home.join(".claude"), PathBuf::from)
                .join("settings.json"),
            Self::Codex => env
                .var("CODEX_HOME")
                .map_or_else(|| home.join(".codex"), PathBuf::from)
                .join("hooks.json"),
            Self::Cursor => home.join(".cursor/hooks.json"),
            Self::GeminiCli => home.join(".gemini/settings.json"),
        })
    }

    fn specs(self) -> &'static [Spec] {
        const CLAUDE: [Spec; 5] = [
            spec(
                "PostToolUse",
                Some("Edit|MultiEdit|Write|NotebookEdit"),
                "paths",
            ),
            spec("PostToolUse", Some("Bash"), "command"),
            spec("Stop", None, "stop"),
            spec("SubagentStop", None, "stop"),
            spec("SessionStart", None, "session-start"),
        ];
        const CODEX: [Spec; 4] = [
            spec("PostToolUse", Some("apply_patch|Edit|Write"), "paths"),
            spec("PostToolUse", Some("Bash"), "command"),
            spec("Stop", None, "stop"),
            spec("SessionStart", Some("startup|resume"), "session-start"),
        ];
        const CURSOR: [Spec; 3] = [
            spec("afterFileEdit", None, "paths"),
            spec("afterShellExecution", None, "command"),
            spec("stop", None, "stop"),
        ];
        const GEMINI: [Spec; 4] = [
            spec("AfterTool", Some("write_file|replace"), "paths"),
            spec("AfterTool", Some("run_shell_command"), "command"),
            spec("AfterAgent", Some("*"), "stop"),
            spec(
                "SessionStart",
                Some("startup|resume|clear"),
                "session-start",
            ),
        ];
        match self {
            Self::ClaudeCode => &CLAUDE,
            Self::Codex => &CODEX,
            Self::Cursor => &CURSOR,
            Self::GeminiCli => &GEMINI,
        }
    }

    /// Claude Code and Codex add a session-start hook's plain stdout to the agent's context;
    /// Cursor and Gemini CLI read a hook's stdout as JSON, so theirs run with `--json`.
    fn json(self) -> bool {
        matches!(self, Self::Cursor | Self::GeminiCli)
    }

    fn command(self, exe: &Path, kind: &str) -> String {
        format!(
            "{} core hook {kind} --agent {}{}",
            shell_quote(&exe.to_string_lossy()),
            self.id(),
            if self.json() { " --json" } else { "" }
        )
    }

    fn empty(self) -> Value {
        match self {
            Self::Cursor => json!({"version": 1}),
            _ => json!({}),
        }
    }

    fn handler(self, exe: &Path, spec: &Spec) -> Value {
        let command = self.command(exe, spec.kind);
        match self {
            Self::Cursor => json!({"command": command}),
            Self::GeminiCli => {
                json!({"name": format!("javelin-{}", spec.kind), "type": "command", "command": command})
            }
            Self::ClaudeCode | Self::Codex => json!({"type": "command", "command": command}),
        }
    }
}

fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Javelin's own handler for `tool`, by its command.
fn ours(tool: Tool, handler: &Value) -> bool {
    handler
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(" core hook ") && c.contains(&format!("--agent {}", tool.id())))
}

fn refuse(path: &Path, why: &str) -> Failure {
    Failure::new(
        ErrorCode::InvalidInput,
        format!("{}: {why}; nothing was changed", path.display()),
        "javelin core doctor",
    )
    .with_detail(json!({"file": path}))
}

/// The tool's file as a JSON object; a missing file is the tool's empty one.
fn load(tool: Tool, path: &Path) -> Result<(Value, bool), Failure> {
    match fs::read(path) {
        Ok(bytes) => {
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| refuse(path, "not valid JSON"))?;
            if !value.is_object() {
                return Err(refuse(path, "not a JSON object"));
            }
            Ok((value, true))
        }
        // A link whose file is gone is the user's to mend: writing there would replace the link.
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && fs::symlink_metadata(path).is_ok() =>
        {
            Err(refuse(path, "a link to a file that is missing"))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((tool.empty(), false)),
        Err(error) => Err(refuse(path, &error.to_string())),
    }
}

/// Takes Javelin's handlers out of `doc`, leaving every other entry where it was. A matcher
/// group is dropped only when Javelin's handlers were all it held.
fn strip(tool: Tool, path: &Path, doc: &mut Value) -> Result<usize, Failure> {
    let Some(hooks) = doc.get_mut("hooks") else {
        return Ok(0);
    };
    let Some(events) = hooks.as_object_mut() else {
        return Err(refuse(path, "\"hooks\" is not an object"));
    };
    let mut removed = 0;
    for list in events.values_mut() {
        let Some(groups) = list.as_array_mut() else {
            continue;
        };
        let before = groups.len();
        if tool == Tool::Cursor {
            groups.retain(|handler| !ours(tool, handler));
            removed += before - groups.len();
            continue;
        }
        let mut kept = Vec::new();
        for mut group in groups.drain(..) {
            let Some(inner) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                kept.push(group);
                continue;
            };
            let had = inner.len();
            inner.retain(|handler| !ours(tool, handler));
            removed += had - inner.len();
            if !(inner.is_empty() && had > 0) {
                kept.push(group);
            }
        }
        *groups = kept;
    }
    events.retain(|_, list| !list.as_array().is_some_and(Vec::is_empty));
    Ok(removed)
}

fn add(tool: Tool, path: &Path, doc: &mut Value, exe: &Path) -> Result<usize, Failure> {
    let object = doc
        .as_object_mut()
        .ok_or_else(|| refuse(path, "not a JSON object"))?;
    let hooks = object
        .entry("hooks")
        .or_insert_with(|| Value::Object(Map::new()));
    let events = hooks
        .as_object_mut()
        .ok_or_else(|| refuse(path, "\"hooks\" is not an object"))?;
    for spec in tool.specs() {
        let list = events.entry(spec.event).or_insert_with(|| json!([]));
        let groups = list
            .as_array_mut()
            .ok_or_else(|| refuse(path, &format!("hooks.{} is not a list", spec.event)))?;
        let handler = tool.handler(exe, spec);
        if tool == Tool::Cursor {
            groups.push(handler);
        } else {
            let mut group = Map::new();
            if let Some(matcher) = spec.matcher {
                group.insert("matcher".into(), json!(matcher));
            }
            group.insert("hooks".into(), json!([handler]));
            groups.push(Value::Object(group));
        }
    }
    Ok(tool.specs().len())
}

/// Whether the tool's empty file (and nothing else) is what's left.
fn is_empty(tool: Tool, doc: &Value) -> bool {
    let mut doc = doc.clone();
    if let Some(object) = doc.as_object_mut()
        && object
            .get("hooks")
            .is_some_and(|h| h.as_object().is_some_and(Map::is_empty))
    {
        object.remove("hooks");
    }
    doc == tool.empty()
}

fn backup_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".javelin-backup");
    path.with_file_name(name)
}

/// Writes the tool's file where the old one is: through a link to the file it names (a
/// dotfiles folder keeps its link) and with the old file's permissions (a settings file its
/// owner keeps private stays private).
fn save(path: &Path, doc: &Value) -> Result<(), Failure> {
    let mut text = serde_json::to_string_pretty(doc).map_err(|e| refuse(path, &e.to_string()))?;
    text.push('\n');
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| refuse(path, &e.to_string()))?;
    }
    let written = match fs::canonicalize(path) {
        Ok(target) => fs::metadata(&target)
            .and_then(|old| replace(&target, text.as_bytes(), old.permissions())),
        Err(_) => javelin_os::write_atomic(path, text.as_bytes(), true),
    };
    written.map_err(|e| refuse(path, &e.to_string()))
}

/// Replaces an existing file atomically and durably. The new file is private from its first
/// byte and takes the old one's permissions before any content is in it, so the content is
/// never readable by more people than the old file was.
fn replace(target: &Path, bytes: &[u8], permissions: fs::Permissions) -> io::Result<()> {
    let dir = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut next = 0_u32;
    let (temp, mut file) = loop {
        let mut temp_name = name.to_os_string();
        temp_name.push(format!(".tmp.{}.{next}", std::process::id()));
        let temp = dir.join(temp_name);
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            // A killed process that had this ID left the name behind: take the next one.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => next += 1,
            Err(error) => return Err(error),
        }
    };
    let written = file
        .set_permissions(permissions)
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| javelin_os::full_flush(&file))
        .and_then(|()| {
            drop(file);
            fs::rename(&temp, target)
        });
    if let Err(error) = written {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    javelin_os::flush_dir(dir)
}

/// How a tool's file stands against what this binary would install.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Inspection {
    pub file: PathBuf,
    /// "installed", "outdated" (some entries missing, or another javelin's), "missing" or
    /// "unreadable".
    pub status: &'static str,
    pub found: usize,
    pub expected: usize,
}

pub fn inspect(tool: Tool, env: &Env) -> Result<Inspection, Failure> {
    let file = tool.file(env)?;
    let expected = tool.specs().len();
    let Ok((doc, _)) = load(tool, &file) else {
        return Ok(Inspection {
            file,
            status: "unreadable",
            found: 0,
            expected,
        });
    };
    let mut fresh = doc.clone();
    let found = strip(tool, &file, &mut fresh).unwrap_or(0);
    let _ = add(tool, &file, &mut fresh, &env.exe);
    // Installed exactly when a fresh install would change nothing.
    let status = if found == 0 {
        "missing"
    } else if same_hooks(tool, &doc, &fresh) {
        "installed"
    } else {
        "outdated"
    };
    Ok(Inspection {
        file,
        status,
        found,
        expected,
    })
}

/// Same handlers in the same places, ignoring where Javelin's groups sit in each list.
fn same_hooks(tool: Tool, a: &Value, b: &Value) -> bool {
    let key = |doc: &Value| -> Vec<String> {
        let mut out = Vec::new();
        if let Some(events) = doc.get("hooks").and_then(Value::as_object) {
            for (event, list) in events {
                for group in list.as_array().into_iter().flatten() {
                    let handlers: Vec<&Value> = if tool == Tool::Cursor {
                        vec![group]
                    } else {
                        group
                            .get("hooks")
                            .and_then(Value::as_array)
                            .map(|h| h.iter().collect())
                            .unwrap_or_default()
                    };
                    for handler in handlers {
                        out.push(format!(
                            "{event}|{}|{handler}",
                            group.get("matcher").unwrap_or(&Value::Null)
                        ));
                    }
                }
            }
        }
        out.sort();
        out
    };
    let rest = |doc: &Value| {
        let mut doc = doc.clone();
        if let Some(object) = doc.as_object_mut() {
            object.remove("hooks");
        }
        doc
    };
    key(a) == key(b) && rest(a) == rest(b)
}

fn tools_of(args: &Args) -> Result<Vec<Tool>, Failure> {
    if args.values("agent").is_empty() {
        return Ok(TOOLS.to_vec());
    }
    args.values("agent")
        .iter()
        .map(|name| {
            Tool::parse(name).ok_or_else(|| {
                Failure::invalid(format!(
                    "unknown agent tool {name:?}: one of claude-code, codex, cursor, gemini-cli"
                ))
            })
        })
        .collect()
}

pub fn install(args: &Args, env: &Env) -> Outcome {
    args.only(&["agent", "node"])?;
    args.no_words()?;
    let mut results = Vec::new();
    let mut refused = None;
    for tool in tools_of(args)? {
        let file = tool.file(env)?;
        let outcome = (|| -> Result<Value, Failure> {
            let (before, existed) = load(tool, &file)?;
            let mut doc = before.clone();
            strip(tool, &file, &mut doc)?;
            let entries = add(tool, &file, &mut doc, &env.exe)?;
            if same_hooks(tool, &before, &doc) {
                return Ok(
                    json!({"tool": tool.id(), "file": file, "status": "unchanged", "entries": entries, "backup": null}),
                );
            }
            let backup = backup_of(&file);
            let mut kept = Value::Null;
            if existed && !backup.exists() {
                fs::copy(&file, &backup).map_err(|e| refuse(&file, &e.to_string()))?;
                kept = json!(backup);
            } else if backup.exists() {
                kept = json!(backup);
            }
            save(&file, &doc)?;
            Ok(
                json!({"tool": tool.id(), "file": file, "status": "installed", "entries": entries, "backup": kept}),
            )
        })();
        match outcome {
            Ok(value) => results.push(value),
            Err(failure) => {
                results.push(json!({"tool": tool.id(), "file": file, "status": "refused", "entries": 0, "backup": null, "why": failure.message}));
                refused.get_or_insert(failure);
            }
        }
    }
    let job = retry_job(args, env, true);
    let detail = json!({"tools": results, "retry_job": job});
    if let Some(failure) = refused {
        return Err(failure.with_detail(detail));
    }
    let text = results
        .iter()
        .map(|r| {
            format!(
                "{}: {} ({})",
                r["tool"].as_str().unwrap_or(""),
                r["status"].as_str().unwrap_or(""),
                r["file"].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!(
        "{text}\nretry job: {}",
        job["status"].as_str().unwrap_or("")
    );
    Ok(Reply::new(detail, text))
}

/// The OS retry job's files for the machine root, when the command knows one.
fn retry_job(args: &Args, env: &Env, install: bool) -> Value {
    let Ok(place) = Place::new(args, env, None) else {
        return json!({"status": "skipped", "why": "no machine root: pass --root or set JAVELIN_ROOT", "files": [], "loaded": false});
    };
    let layout = javelin_machine::Layout::new(&place.root);
    let node = args.value("node").or_else(|| env.var("JAVELIN_NODE"));
    let job = match RetryJob::for_root(env, &layout, node) {
        Ok(job) => job,
        Err(failure) => {
            return json!({"status": "skipped", "why": failure.message, "files": [], "loaded": false});
        }
    };
    let before = job.status().map(job_status_name).unwrap_or("missing");
    let result = if install {
        if before == "current" {
            Ok("unchanged")
        } else {
            job.install().map(|_| "installed")
        }
    } else if before == "missing" {
        Ok("absent")
    } else {
        job.uninstall().map(|_| "removed")
    };
    match result {
        Ok(status) => json!({
            "status": status,
            "files": job.files(),
            // Writing the files is all this does; the OS loads them at the next login.
            "loaded": false,
            "load": job.load_hint(),
        }),
        Err(error) => {
            json!({"status": "refused", "why": error.to_string(), "files": job.files(), "loaded": false})
        }
    }
}

pub fn uninstall(args: &Args, env: &Env) -> Outcome {
    args.only(&["agent"])?;
    args.no_words()?;
    let mut results = Vec::new();
    for tool in tools_of(args)? {
        let file = tool.file(env)?;
        if !file.exists() {
            results
                .push(json!({"tool": tool.id(), "file": file, "status": "absent", "removed": 0}));
            continue;
        }
        let (before, _) = load(tool, &file)?;
        let mut doc = before.clone();
        let removed = strip(tool, &file, &mut doc)?;
        // Install made the "hooks" object when the file had none: an empty one goes with it.
        if removed > 0
            && let Some(object) = doc.as_object_mut()
            && object
                .get("hooks")
                .is_some_and(|h| h.as_object().is_some_and(Map::is_empty))
        {
            object.remove("hooks");
        }
        let status = if removed == 0 {
            "absent"
        } else if is_empty(tool, &doc) && !backup_of(&file).exists() {
            // Javelin made this file; nothing else is in it.
            fs::remove_file(&file).map_err(|e| refuse(&file, &e.to_string()))?;
            "removed_file"
        } else {
            save(&file, &doc)?;
            "removed"
        };
        results
            .push(json!({"tool": tool.id(), "file": file, "status": status, "removed": removed}));
    }
    let job = retry_job(args, env, false);
    let text = results
        .iter()
        .map(|r| {
            format!(
                "{}: {}",
                r["tool"].as_str().unwrap_or(""),
                r["status"].as_str().unwrap_or("")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Reply::new(
        json!({"tools": results, "retry_job": job}),
        text,
    ))
}
