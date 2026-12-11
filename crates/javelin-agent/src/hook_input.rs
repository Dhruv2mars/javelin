//! What an agent tool hands a hook on stdin (Claude Code, Codex, Cursor and Gemini CLI all
//! send one JSON object): the working folder, the session, and for an edit tool the paths it
//! touched. Only the fields named here are read; anything else is ignored, and stdin that is
//! not JSON names no paths.

use std::path::PathBuf;

use serde_json::Value;

use crate::{
    context::{Env, absolute},
    contract::Failure,
};

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Payload {
    pub cwd: Option<PathBuf>,
    pub session: Option<String>,
    /// The agent tool's event name (`hook_event_name`), such as `Stop` or `SubagentStop`.
    pub event: Option<String>,
    /// Absolute paths the tool touched.
    pub paths: Vec<PathBuf>,
}

impl Payload {
    /// Paths named on the command line win; otherwise the agent tool's stdin is read.
    pub fn read(env: &Env, words: &[String]) -> Result<Self, Failure> {
        let mut payload = env
            .stdin
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .map(|value| Self::of(&value))
            .unwrap_or_default();
        let base = payload.cwd.clone().unwrap_or_else(|| env.cwd.clone());
        if !words.is_empty() {
            payload.paths = words.iter().map(|w| absolute(env, w)).collect();
        } else {
            payload.paths = payload.paths.iter().map(|p| base.join(p)).collect();
        }
        Ok(payload)
    }

    pub fn of(value: &Value) -> Self {
        let text = |v: &Value| v.as_str().map(str::to_owned);
        let cwd = value
            .get("cwd")
            .and_then(text)
            .or_else(|| {
                value
                    .get("workspace_roots")
                    .and_then(|r| r.get(0))
                    .and_then(text)
            })
            .map(PathBuf::from);
        let session = value
            .get("session_id")
            .or_else(|| value.get("conversation_id"))
            .and_then(text);
        let mut paths = Vec::new();
        let mut add = |p: Option<String>| {
            if let Some(p) = p.filter(|p| !p.is_empty()) {
                let p = PathBuf::from(p);
                if !paths.contains(&p) {
                    paths.push(p);
                }
            }
        };
        // Cursor's afterFileEdit names the file at the top level.
        add(value.get("file_path").and_then(text));
        let input = value.get("tool_input").or_else(|| value.get("input"));
        if let Some(input) = input {
            for key in ["file_path", "path", "notebook_path", "absolute_path"] {
                add(input.get(key).and_then(text));
            }
            if let Some(list) = input.get("paths").and_then(Value::as_array) {
                for p in list {
                    add(text(p));
                }
            }
            if let Some(edits) = input.get("edits").and_then(Value::as_array) {
                for edit in edits {
                    add(edit.get("file_path").and_then(text));
                }
            }
            // Codex's apply_patch carries a patch whose headers name every file.
            let patch = input
                .as_str()
                .map(str::to_owned)
                .or_else(|| input.get("input").and_then(text))
                .or_else(|| input.get("patch").and_then(text))
                .or_else(|| {
                    input
                        .get("command")
                        .and_then(Value::as_array)
                        .and_then(|c| c.last())
                        .and_then(text)
                });
            if let Some(patch) = patch {
                for path in patch_paths(&patch) {
                    add(Some(path));
                }
            }
        }
        Self {
            cwd,
            session,
            event: value.get("hook_event_name").and_then(text),
            paths,
        }
    }
}

/// The files an apply_patch body adds, updates, deletes or moves to.
pub fn patch_paths(patch: &str) -> Vec<String> {
    const HEADERS: [&str; 4] = [
        "*** Add File: ",
        "*** Update File: ",
        "*** Delete File: ",
        "*** Move to: ",
    ];
    patch
        .lines()
        .filter_map(|line| HEADERS.iter().find_map(|h| line.strip_prefix(h)))
        .map(|path| path.trim().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn each_agent_tools_payload_names_its_folder_and_paths() {
        let claude = Payload::of(&json!({
            "session_id": "s1", "cwd": "/w", "hook_event_name": "PostToolUse",
            "tool_name": "Edit", "tool_input": {"file_path": "/w/a.rs", "old_string": "x"}
        }));
        assert_eq!(claude.cwd, Some(PathBuf::from("/w")));
        assert_eq!(claude.session.as_deref(), Some("s1"));
        assert_eq!(claude.paths, [PathBuf::from("/w/a.rs")]);

        let cursor = Payload::of(&json!({
            "conversation_id": "c", "workspace_roots": ["/w"], "file_path": "/w/b.ts", "edits": []
        }));
        assert_eq!(cursor.cwd, Some(PathBuf::from("/w")));
        assert_eq!(cursor.paths, [PathBuf::from("/w/b.ts")]);

        let gemini = Payload::of(&json!({
            "cwd": "/w", "tool_name": "write_file", "tool_input": {"file_path": "c.md", "content": ""}
        }));
        assert_eq!(gemini.paths, [PathBuf::from("c.md")]);

        let codex = Payload::of(&json!({
            "cwd": "/w", "tool_name": "apply_patch",
            "tool_input": {"input": "*** Begin Patch\n*** Update File: src/x.rs\n@@\n*** Add File: y.rs\n+1\n*** End Patch\n"}
        }));
        assert_eq!(
            codex.paths,
            [PathBuf::from("src/x.rs"), PathBuf::from("y.rs")]
        );

        let shell = Payload::of(
            &json!({"cwd": "/w", "tool_name": "Bash", "tool_input": {"command": "make"}}),
        );
        assert!(shell.paths.is_empty());
    }
}
