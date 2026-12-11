//! A machine root in a temporary folder with one repo and a base, and a runner for
//! `javelin core` that checks the output contract on every call: stdout holds exactly one JSON
//! object, `ok` matches the exit status, and an error names its code, message and next command.
#![allow(dead_code)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use javelin_layer::Runtime;
use javelin_machine::{Change, Layout, Machine, MemoryContent, RepoName, Tier};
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

    /// `mock:<node folder>`, for `--node` and `JAVELIN_NODE`.
    pub fn node_arg(&self) -> String {
        format!("mock:{}", self.node_dir().display())
    }

    /// The mock node, whose World already holds the base as version 1: a Publish becomes
    /// version 2 and later.
    pub fn node(&self) -> javelin_sender::mock::MockNode {
        let node = javelin_sender::mock::MockNode::in_folder(self.node_dir()).unwrap();
        node.set_head(1).unwrap();
        node
    }

    /// Starts `javelin core <args> --json` without waiting for it.
    pub fn spawn(&self, args: &[&str]) -> Child {
        let mut command = self.command(args, self.dir.path());
        command
            .arg("--json")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.spawn().unwrap()
    }

    /// Runs from `cwd` with extra environment variables (`JAVELIN_NODE` for a hook).
    pub fn run_env(
        &self,
        args: &[&str],
        cwd: &Path,
        stdin: Option<&str>,
        vars: &[(&str, &str)],
    ) -> Run {
        let mut command = self.command(args, cwd);
        command.arg("--json");
        for (name, value) in vars {
            command.env(name, value);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        if let Some(text) = stdin {
            input.write_all(text.as_bytes()).unwrap();
        }
        drop(input);
        finish(child.wait_with_output().unwrap())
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
        finish(output)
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

/// The machine's sender, if one holds the sender lock: its process ID.
pub fn sender_pid(root: &Path) -> Option<u32> {
    holder(&Machine::open(root).ok()?.layout().sender_lock())
}

/// The process holding a sender lock, as the sender marks itself in it.
fn holder(lock: &Path) -> Option<u32> {
    if !javelin_os::FileLock::is_held(lock).unwrap_or(false) {
        return None;
    }
    let text = fs::read_to_string(lock).ok()?;
    let mut fields = text.split_whitespace().map(str::parse::<u64>);
    let (Some(Ok(pid)), Some(Ok(start))) = (fields.next(), fields.next()) else {
        return None;
    };
    let process = javelin_os::ProcessRef {
        pid: pid as u32,
        start,
    };
    process.is_alive().then_some(process.pid)
}

impl Drop for Root {
    /// A sender a test's command started outlives the command by design; it must not outlive
    /// the test's folder. The root moves aside first, in one rename, so a sender starting now
    /// can't open the machine and exits; then whatever sender holds the lock there is killed,
    /// and this process keeps the lock until it exits.
    fn drop(&mut self) {
        let aside = self.root.with_extension("gone");
        if fs::rename(&self.root, &aside).is_err() {
            return;
        }
        let lock = Layout::new(&aside).sender_lock();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match javelin_os::FileLock::try_acquire(&lock) {
                Ok(Some(held)) => {
                    std::mem::forget(held);
                    return;
                }
                Ok(None) => {
                    if let Some(pid) = holder(&lock) {
                        // SAFETY: kill(2) with a process ID just checked against its start time.
                        unsafe {
                            libc::kill(pid as libc::pid_t, libc::SIGKILL);
                        }
                    }
                }
                Err(_) => return,
            }
            if Instant::now() > deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Waits for a condition another process makes true. The deadline is a hang guard, not a
/// timing assumption: the condition is checked, never slept on.
pub fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A finished run, checked against the output contract.
pub fn finish(output: std::process::Output) -> Run {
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
