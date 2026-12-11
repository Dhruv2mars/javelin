//! Test helpers: fixture trees, and child processes that hold a file open, map it, or run a
//! scenario until a kill point SIGKILLs them. Children are this test binary run again with a
//! filter for one of the helper tests below, so no other program is needed.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
};

use javelin_model::{LayerId, Mode, RepoPath};

use crate::{
    LayerPaths,
    hibernate::{self, Reconciler, Scan},
    procs::Uninspectable,
    trash::{DrainOptions, Expected, NoLoad, Trash},
};

pub const LAYER: &str = "0123456789abcdef0123456789abcdef";

/// Every path a scenario needs, all under one temporary folder.
pub struct Layout {
    pub paths: LayerPaths,
    pub trash: Trash,
}

impl Layout {
    pub fn at(root: &Path) -> Self {
        for sub in ["layers", "stash", "locks", "intents", "staging"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        let paths = LayerPaths {
            layer: LayerId::parse(LAYER).unwrap(),
            dir: root.join("layers"),
            folder: root.join("layers/L"),
            aside: root.join("layers/L.aside"),
            stash: root.join("stash/L"),
            save_lock: root.join("locks/L.lock"),
            intent: root.join("intents/L.json"),
        };
        let trash = Trash::open(&root.join("trash"), &root.join("records")).unwrap();
        Self { paths, trash }
    }

    pub fn drain(&self) -> crate::trash::DrainReport {
        let mut options = DrainOptions::new(Uninspectable::OtherUsersIgnored);
        options.batch = 3;
        self.trash.drain(&options, &NoLoad, &mut |_| {}).unwrap()
    }
}

/// Writes `files` (relative path, content) under `root`.
pub fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (path, content) in files {
        let path = root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

/// Every file below `root`, relative path to content. Missing root reads as empty.
pub fn tree(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else {
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                files.insert(rel, fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
    }
    files
}

/// The index a scan would write for these tracked files.
pub fn index(files: &BTreeMap<String, String>) -> BTreeMap<RepoPath, Expected> {
    files
        .iter()
        .map(|(path, content)| {
            (
                RepoPath::parse(path).unwrap(),
                Expected::of_bytes(content.as_bytes(), Mode::File),
            )
        })
        .collect()
}

/// A scan that saves `saved` changes and reports `tracked` as held by the log or base. It can
/// also run a side effect first (a tool writing during the scan).
pub struct FakeReconciler {
    pub tracked: BTreeMap<String, String>,
    pub saved: usize,
    pub during: Option<Box<dyn FnMut()>>,
}

impl Reconciler for FakeReconciler {
    fn scan(&mut self, _folder: &Path) -> std::io::Result<Scan> {
        if let Some(during) = &mut self.during {
            during();
        }
        Ok(Scan {
            saved: self.saved,
            index: index(&self.tracked),
        })
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A rebuild that writes the tracked files, as clone-the-base-and-apply-the-log would.
pub fn rebuild_from(
    tracked: &BTreeMap<String, String>,
) -> impl FnMut(&Path) -> std::io::Result<()> + '_ {
    move |into: &Path| {
        fs::create_dir_all(into)?;
        for (path, content) in tracked {
            let path = into.join(path);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, content)?;
        }
        Ok(())
    }
}

/// The repository the scope scenarios widen and narrow.
pub const SCOPE_REPO: [(&str, &str); 4] = [
    ("web/a.ts", "a"),
    ("api/x/m.rs", "m"),
    ("api/x/n.rs", "n"),
    ("api/y.rs", "y"),
];

/// Writes the tracked files under `prefix` into `into`, as widen's content step does.
pub fn scope_content(prefix: &RepoPath, into: &Path) -> std::io::Result<()> {
    for (path, text) in SCOPE_REPO {
        if prefix.contains(&RepoPath::parse(path).unwrap()) {
            write_tree(into, &[(path, text)]);
        }
    }
    Ok(())
}

/// The staging folder and scope intent of the layout under `root`.
pub fn scope_paths(root: &Path) -> (PathBuf, PathBuf) {
    (root.join("staging/L"), root.join("intents/L.scope.json"))
}

pub fn scope_target<'a>(
    layout: &'a Layout,
    staging: &'a Path,
    intent: &'a Path,
) -> crate::scope::ScopeTarget<'a> {
    crate::scope::ScopeTarget {
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        staging,
        intent,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    }
}

/// The Layer record's scope, as the scope scenarios' commit step writes it.
pub fn record_scope(root: &Path, scope: &crate::scope::Scope) -> std::io::Result<()> {
    javelin_os::write_atomic(
        &root.join("scope.json"),
        &serde_json::to_vec(scope).unwrap(),
        true,
    )
}

/// The scope the scope scenarios recorded, or `otherwise` if none was.
#[cfg(unix)]
pub fn recorded_scope(root: &Path, otherwise: crate::scope::Scope) -> crate::scope::Scope {
    match fs::read(root.join("scope.json")) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Err(_) => otherwise,
    }
}

/// A narrow check that blocks nothing and reports every tracked file of SCOPE_REPO.
pub struct ScopeCheck;

impl crate::scope::NarrowCheck for ScopeCheck {
    fn blocked(&mut self, _prefixes: &[RepoPath]) -> std::io::Result<Vec<RepoPath>> {
        Ok(Vec::new())
    }
    fn expected(&mut self, prefixes: &[RepoPath]) -> std::io::Result<BTreeMap<RepoPath, Expected>> {
        Ok(SCOPE_REPO
            .iter()
            .map(|(path, text)| (RepoPath::parse(path).unwrap(), text))
            .filter(|(path, _)| prefixes.iter().any(|prefix| prefix.contains(path)))
            .map(|(path, text)| (path, Expected::of_bytes(text.as_bytes(), Mode::File)))
            .collect())
    }
}

/// The "update" scenario's changes: a, b and c from "old x" to "new x", and d added.
pub fn update_changes() -> Vec<crate::trash::update::Change> {
    use crate::trash::update::Change;
    let e = |text: &str| Expected::of_bytes(text.as_bytes(), Mode::File);
    let mut changes: Vec<Change> = ["a", "b", "c"]
        .iter()
        .map(|name| Change::Write {
            path: RepoPath::parse(name).unwrap(),
            old: Some(e(&format!("old {name}"))),
            new: e(&format!("new {name}")),
        })
        .collect();
    changes.push(Change::Write {
        path: RepoPath::parse("d").unwrap(),
        old: None,
        new: e("new d"),
    });
    changes
}

/// Stages "new <path>" for a path, as the Update scenarios expect.
pub fn stage_new(path: &RepoPath, to: &Path) -> std::io::Result<()> {
    fs::write(to, format!("new {path}"))
}

/// The fixture the hibernation scenarios share: tracked files, ignored and local files, a cache
/// folder, a Rust target, a dependency tree and a Python environment.
pub fn layer_fixture() -> (Vec<(&'static str, &'static str)>, BTreeMap<String, String>) {
    let all = vec![
        ("src/main.rs", "fn main() {}"),
        ("src/lib/a.rs", "pub fn a() {}"),
        ("Cargo.toml", "[package]"),
        ("README.md", "# readme"),
        (".env", "SECRET=1"),
        ("notes/todo.txt", "local notes"),
        ("src/scratch.rs", "untracked"),
        (".next/cache/x.json", "{}"),
        ("target/debug/out", "binary"),
        ("node_modules/pkg/index.js", "module.exports = 1"),
        (".venv/pyvenv.cfg", "home = /usr"),
        (".venv/lib/site.py", "patched"),
    ];
    let tracked = ["src/main.rs", "src/lib/a.rs", "Cargo.toml", "README.md"]
        .iter()
        .map(|path| {
            let content = all.iter().find(|(p, _)| p == path).unwrap().1;
            (path.to_string(), content.to_string())
        })
        .collect();
    (all, tracked)
}

/// What must survive a hibernation: everything except reproducible cache output.
pub fn kept(all: &[(&str, &str)]) -> BTreeMap<String, String> {
    all.iter()
        .filter(|(path, _)| !path.starts_with(".next/") && !path.starts_with("target/"))
        .map(|(path, content)| (path.to_string(), content.to_string()))
        .collect()
}

#[cfg(unix)]
fn me() -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["--nocapture", "--test-threads", "1", "--exact"]);
    command
}

/// A child process that holds a file: open for writing ("write"), mapped writable and shared
/// with its descriptor closed ("map"), or open read-only ("read"). It holds until dropped.
#[cfg(unix)]
pub struct Holder {
    child: Child,
}

#[cfg(unix)]
impl Holder {
    pub fn spawn(role: &str, path: &Path) -> Self {
        let mut child = me()
            .arg("testkit::holder")
            .env("JAVELIN_MACHINE_HOLD", role)
            .env("JAVELIN_MACHINE_HOLD_PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        for line in BufReader::new(stdout).lines() {
            if line.unwrap().contains("JAVELIN-HOLDING") {
                return Self { child };
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("the holder exited before holding {}", path.display());
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

#[cfg(unix)]
impl Drop for Holder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn holder() {
    let Ok(role) = std::env::var("JAVELIN_MACHINE_HOLD") else {
        return;
    };
    let path = PathBuf::from(std::env::var("JAVELIN_MACHINE_HOLD_PATH").unwrap());
    let mut opened = fs::OpenOptions::new();
    match role.as_str() {
        "read" => opened.read(true),
        _ => opened.read(true).write(true),
    };
    let file = opened.open(&path).unwrap();
    #[cfg(unix)]
    if role == "map" {
        use std::os::fd::AsRawFd;
        let len = file.metadata().unwrap().len().max(1) as usize;
        // SAFETY: maps the open file shared and writable; the mapping is never touched and
        // lives until the process is killed. The descriptor is closed right after.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        assert_ne!(mapped, libc::MAP_FAILED);
        drop(file);
        println!("JAVELIN-HOLDING");
        let _ = std::io::stdin().read_line(&mut String::new());
        return;
    }
    println!("JAVELIN-HOLDING");
    let _ = std::io::stdin().read_line(&mut String::new());
    drop(file);
}

/// Runs `scenario` in a child process against the layout under `root`, killed with SIGKILL at
/// `kill_at`. True if the kill point was reached; false if the scenario finished first.
#[cfg(unix)]
pub fn run_killed(scenario: &str, root: &Path, kill_at: &str) -> bool {
    use std::os::unix::process::ExitStatusExt;
    let status = me()
        .arg("testkit::scenario")
        .env("JAVELIN_MACHINE_SCENARIO", scenario)
        .env("JAVELIN_MACHINE_ROOT", root)
        .env("JAVELIN_MACHINE_KILL_AT", kill_at)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    if status.signal() == Some(libc::SIGKILL) {
        return true;
    }
    assert!(status.success(), "{scenario} at {kill_at}: {status}");
    false
}

/// A scenario child stopped at a pause point; it goes on when resumed.
#[cfg(unix)]
pub struct Paused {
    child: Child,
    stdout: BufReader<std::process::ChildStdout>,
}

#[cfg(unix)]
impl Paused {
    /// Runs `scenario` against the layout under `root` until it reaches `pause_at`.
    pub fn start(scenario: &str, root: &Path, pause_at: &str) -> Self {
        let mut child = me()
            .arg("testkit::scenario")
            .env("JAVELIN_MACHINE_SCENARIO", scenario)
            .env("JAVELIN_MACHINE_ROOT", root)
            .env("JAVELIN_MACHINE_PAUSE_AT", pause_at)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while stdout.read_line(&mut line).unwrap() > 0 {
            if line.contains("JAVELIN-PAUSED") {
                return Self { child, stdout };
            }
            line.clear();
        }
        let status = child.wait().unwrap();
        panic!("{scenario} ended ({status}) before {pause_at}");
    }

    /// Lets the child go on, and waits for it to finish successfully.
    pub fn resume(mut self) {
        use std::io::Write;
        let mut stdin = self.child.stdin.take().unwrap();
        stdin.write_all(b"\n").unwrap();
        drop(stdin);
        // The child's harness still prints; read it all so it never writes to a closed pipe.
        std::io::copy(&mut self.stdout, &mut std::io::sink()).unwrap();
        let mut stderr = String::new();
        std::io::Read::read_to_string(&mut self.child.stderr.take().unwrap(), &mut stderr).unwrap();
        let status = self.child.wait().unwrap();
        assert!(status.success(), "{status}: {stderr}");
    }
}

#[cfg(unix)]
impl Drop for Paused {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn scenario() {
    let Ok(scenario) = std::env::var("JAVELIN_MACHINE_SCENARIO") else {
        return;
    };
    let root = PathBuf::from(std::env::var("JAVELIN_MACHINE_ROOT").unwrap());
    let layout = Layout::at(&root);
    let (_, tracked) = layer_fixture();
    match scenario.as_str() {
        "drain" => {
            layout.drain();
        }
        "hibernate" => {
            let mut reconciler = FakeReconciler {
                tracked,
                saved: 0,
                during: None,
            };
            hibernate::hibernate(
                &layout.paths,
                &layout.trash,
                &hibernate::Rules::default(),
                &mut reconciler,
                Uninspectable::OtherUsersIgnored,
            )
            .unwrap();
        }
        "reopen" => {
            hibernate::reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap();
        }
        "trash-folder" => {
            layout
                .trash
                .trash_folder(crate::trash::FolderItem {
                    id: None,
                    kind: crate::trash::ItemKind::Close,
                    layer: Some(layout.paths.layer),
                    entries: 0,
                    source: layout.paths.folder.clone(),
                    key: None,
                    check: Some(crate::trash::ByteCheck {
                        files: index(&tracked),
                        disposable: [RepoPath::parse(".next").unwrap()].into(),
                        stash: layout.paths.stash.clone(),
                        save_lock: layout.paths.save_lock.clone(),
                        live_folder: None,
                    }),
                })
                .unwrap();
        }
        "trash-recover" => {
            layout.trash.recover().unwrap();
        }
        "hibernate-saves" => {
            let folder = layout.paths.folder.clone();
            let mut reconciler = FakeReconciler {
                tracked,
                saved: 1,
                during: Some(Box::new(move || {
                    fs::write(folder.join("during.txt"), "written during the scan").unwrap()
                })),
            };
            hibernate::hibernate(
                &layout.paths,
                &layout.trash,
                &hibernate::Rules::default(),
                &mut reconciler,
                Uninspectable::OtherUsersIgnored,
            )
            .unwrap();
        }
        "widen" => {
            let (staging, intent) = scope_paths(&root);
            let target = scope_target(&layout, &staging, &intent);
            crate::scope::widen(
                &target,
                &crate::scope::Scope::sparse([RepoPath::parse("web").unwrap()]),
                &[RepoPath::parse("api").unwrap()],
                &mut scope_content,
                &mut |scope| record_scope(&root, scope),
            )
            .unwrap();
        }
        "narrow" => {
            let (staging, intent) = scope_paths(&root);
            let target = scope_target(&layout, &staging, &intent);
            let current =
                crate::scope::Scope::sparse(["web", "api"].map(|p| RepoPath::parse(p).unwrap()));
            crate::scope::narrow(
                &target,
                &layout.trash,
                &current,
                &["api/x", "api", "web/a.ts"].map(|p| RepoPath::parse(p).unwrap()),
                &|_| Vec::new(),
                &mut ScopeCheck,
                &mut |scope| record_scope(&root, scope),
            )
            .unwrap();
        }
        "update" => {
            let target = crate::trash::update::Target {
                trash: &layout.trash,
                layer: layout.paths.layer,
                folder: &layout.paths.folder,
                stash: &layout.paths.stash,
                save_lock: &layout.paths.save_lock,
            };
            let snapshot = crate::procs::Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
            crate::trash::update::apply(
                &target,
                crate::trash::ItemKind::Update,
                &update_changes(),
                &mut stage_new,
                &snapshot,
                &mut |skipped| {
                    let paths: Vec<String> = skipped.iter().map(|s| s.path.to_string()).collect();
                    fs::write(root.join("skips.txt"), paths.join("\n"))
                },
            )
            .unwrap();
        }
        other => panic!("unknown scenario {other}"),
    }
}
