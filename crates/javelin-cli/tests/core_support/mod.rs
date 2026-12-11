//! A machine root in a temporary folder with one repo and a base, and a runner for
//! `javelin core` that checks the output contract on every call: stdout holds exactly one JSON
//! object, `ok` matches the exit status, and an error names its code, message and next command.
#![allow(dead_code)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use javelin_layer::Runtime;
use javelin_machine::{Change, Machine, MemoryContent, RepoName, Tier};
use javelin_model::{ErrorCode, Mode, RepoPath};
use serde_json::{Value, json};

pub const REPO: &str = "demo";

pub struct Root {
    /// The top-level names of the base, sorted.
    pub tops: Vec<String>,
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    /// The HOME every run gets: hooks install writes only here, never in the real home.
    pub home: PathBuf,
}

pub struct Run {
    pub json: Value,
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    pub fn result(&self) -> &Value {
        assert_eq!(self.json["ok"], true, "expected success: {}", self.json);
        &self.json["result"]
    }

    pub fn code(&self) -> &str {
        assert_eq!(self.json["ok"], false, "expected an error: {}", self.json);
        self.json["error"]["code"].as_str().unwrap()
    }
}

impl Root {
    /// A machine whose repo `demo` has base version 1 holding `files`.
    pub fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("root");
        let home = base.join("home");
        fs::create_dir_all(&home).unwrap();
        let machine = Machine::init(&root).unwrap();
        let runtime = Runtime::new(&machine, &RepoName::parse(REPO).unwrap()).unwrap();
        let mut content = MemoryContent::default();
        let changes: Vec<Change> = files
            .iter()
            .map(|(path, body)| Change::Put {
                path: RepoPath::parse(path).unwrap(),
                content: content.put(body.as_bytes().to_vec()),
                mode: Mode::File,
            })
            .collect();
        let mut trash = runtime.trash().clone();
        runtime
            .repo()
            .bases()
            .build(1, &changes, &content, &mut trash)
            .unwrap();
        let mut tops: Vec<String> = files
            .iter()
            .map(|(path, _)| path.split('/').next().unwrap_or(path).to_owned())
            .collect();
        tops.sort();
        tops.dedup();
        Self {
            tops,
            dir,
            root,
            home,
        }
    }

    /// True where the volume clones. Elsewhere (ext4, tmpfs) a full Layer is refused by
    /// design and Layers are sparse only.
    pub fn clones(&self) -> bool {
        self.machine().volume().tier() == Tier::Clone
    }

    /// `layer create` for the whole base in the shape this volume allows: a full Layer where
    /// it clones, the sparse scope naming every top-level entry of the base elsewhere.
    pub fn create(&self, extra: &[&str]) -> Run {
        let mut args = vec!["layer", "create"];
        args.extend_from_slice(extra);
        if !self.clones() {
            for top in &self.tops {
                args.extend_from_slice(&["--scope", top]);
            }
        }
        self.run(&args)
    }

    /// The `scope` [`Root::create`] reports.
    pub fn whole_scope(&self) -> Value {
        if self.clones() {
            json!("full")
        } else {
            json!({"sparse": self.tops})
        }
    }

    /// The `shape` status reports for a Layer [`Root::create`] made.
    pub fn whole_shape(&self) -> &'static str {
        if self.clones() { "full" } else { "sparse" }
    }

    pub fn machine(&self) -> Machine {
        Machine::open(&self.root).unwrap()
    }

    pub fn runtime(&self) -> Runtime {
        Runtime::new(&self.machine(), &RepoName::parse(REPO).unwrap()).unwrap()
    }

    pub fn node_dir(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join("node")
    }

    fn command(&self, args: &[&str], cwd: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_javelin"));
        command.arg("core").args(args).current_dir(cwd);
        for var in [
            "JAVELIN_ROOT",
            "JAVELIN_REPO",
            "JAVELIN_LAYER",
            "JAVELIN_NODE",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "XDG_CONFIG_HOME",
        ] {
            command.env_remove(var);
        }
        command
            .env("HOME", &self.home)
            .env("JAVELIN_ROOT", &self.root);
        command
    }

    /// Runs `javelin core <args> --json` from the root's parent folder (inside no Layer).
    pub fn run(&self, args: &[&str]) -> Run {
        self.run_in(args, self.dir.path(), None)
    }

    /// Runs from `cwd`, with `stdin` piped in if given.
    pub fn run_in(&self, args: &[&str], cwd: &Path, stdin: Option<&str>) -> Run {
        let mut command = self.command(args, cwd);
        command.arg("--json");
        let output = match stdin {
            Some(text) => {
                command
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let mut child = command.spawn().unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(text.as_bytes())
                    .unwrap();
                child.wait_with_output().unwrap()
            }
            None => command.output().unwrap(),
        };
        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        let json = one_object(&stdout);
        let exit = output.status.code().unwrap();
        check_contract(&json, exit);
        Run {
            json,
            exit,
            stdout,
            stderr,
        }
    }

    /// Runs without `--json`: human text.
    pub fn human(&self, args: &[&str], cwd: &Path) -> Run {
        let output = self.command(args, cwd).output().unwrap();
        Run {
            json: Value::Null,
            exit: output.status.code().unwrap(),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }

    /// Creates a materialized Layer holding the whole base; returns its ID and folder.
    pub fn layer(&self) -> (String, PathBuf) {
        let run = self.create(&[]);
        let result = run.result();
        (
            result["layer"].as_str().unwrap().to_owned(),
            PathBuf::from(result["folder"].as_str().unwrap()),
        )
    }
}

/// stdout parses as exactly one JSON object, followed by one newline and nothing else.
pub fn one_object(stdout: &str) -> Value {
    let mut values = serde_json::Deserializer::from_str(stdout).into_iter::<Value>();
    let value = values
        .next()
        .unwrap_or_else(|| panic!("no JSON on stdout: {stdout:?}"))
        .unwrap_or_else(|e| panic!("stdout is not JSON ({e}): {stdout:?}"));
    assert!(
        values.next().is_none(),
        "more than one value on stdout: {stdout:?}"
    );
    assert!(value.is_object(), "stdout is not an object: {stdout:?}");
    assert!(
        stdout.ends_with('\n') && stdout.trim_end().len() + 1 == stdout.len(),
        "stray text on stdout: {stdout:?}"
    );
    value
}

/// The envelope every command answers with.
pub fn check_contract(json: &Value, exit: i32) {
    let ok = json["ok"].as_bool().expect("ok is a bool");
    assert!(
        json["command"].is_string(),
        "command names the command: {json}"
    );
    assert_eq!(
        exit,
        i32::from(!ok),
        "exit status 0 on success, 1 on failure: {json}"
    );
    if ok {
        assert!(json["result"].is_object(), "a result is an object: {json}");
        assert!(json.get("error").is_none());
    } else {
        let error = &json["error"];
        let code = error["code"].as_str().expect("an error has a code");
        assert!(
            ErrorCode::ALL.iter().any(|c| c.as_str() == code),
            "{code} is one of the stable wire names"
        );
        assert!(
            error["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{json}"
        );
        assert!(
            error["next"]
                .as_str()
                .is_some_and(|n| n.starts_with("javelin ")),
            "every error names the next command: {json}"
        );
        assert!(
            error.get("state").is_some() && error.get("detail").is_some(),
            "{json}"
        );
        assert!(json.get("result").is_none());
    }
}

/// Replaces a file the clone shares with the base, never writing through it.
pub fn write(folder: &Path, path: &str, body: &[u8]) -> PathBuf {
    let at = folder.join(path);
    fs::create_dir_all(at.parent().unwrap()).unwrap();
    let _ = fs::remove_file(&at);
    fs::write(&at, body).unwrap();
    at
}

/// Keys of a JSON object, sorted.
pub fn keys(value: &Value) -> Vec<String> {
    let mut out: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
    out.sort();
    out
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}
