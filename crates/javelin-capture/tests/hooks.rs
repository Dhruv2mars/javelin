//! Hooks, the save lock and its pending file, and checkpoint capture, including the parts that
//! need more than one process: many appenders and a kill, and a killed checkpoint finisher.

mod support;

use std::{
    env,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};

use javelin_capture::{
    Checkpoint, Layer, LayerDirs, MemoryBase, SaveSink, Settings,
    checkpoint::{finish_pending, needs_finisher, pending_since},
    hook,
    journal::Coverage,
    lock::{SaveLock, append_pending, dirty_since},
    sink::{Change, MemorySink},
};
use javelin_model::{Mode, Position, RepoPath};
use support::*;

const ROLE: &str = "JAVELIN_CAPTURE_TEST_CHILD";

/// Child processes re-run this test binary with only this test selected; the role says what
/// to do. Without a role it does nothing.
#[test]
fn child_entry() {
    let Ok(role) = env::var(ROLE) else { return };
    let var = |name: &str| env::var(name).unwrap();
    let control = PathBuf::from(var("CONTROL"));
    match role.as_str() {
        "append" => {
            let id = var("ID");
            let count: usize = var("COUNT").parse().unwrap();
            let dirs = LayerDirs {
                folder: PathBuf::from(var("FOLDER")),
                stash: control.join("unused"),
                control,
            };
            let mut out = std::io::stdout();
            for n in 0..count {
                let path = RepoPath::parse(&format!("c{id}/{n}")).unwrap();
                assert!(append_pending(&dirs, &[path], Duration::from_secs(10)).unwrap());
                writeln!(out, "@@{n}").unwrap();
                out.flush().unwrap();
            }
        }
        "finish_blocking" => {
            let dirs = LayerDirs {
                folder: PathBuf::from(var("FOLDER")),
                control,
                stash: PathBuf::from(var("STASH")),
            };
            let base = MemoryBase::default();
            let settings = Settings::default();
            let layer = Layer::new(&dirs, &base, &settings);
            let mut sink = BlockingSink;
            let _ = finish_pending(layer, &mut sink);
            unreachable!("the parent kills this process mid-finish");
        }
        other => panic!("unknown role {other}"),
    }
}

/// A save log whose first append announces itself and then never returns.
struct BlockingSink;

impl SaveSink for BlockingSink {
    fn append(
        &mut self,
        _lock: &SaveLock,
        _path: &RepoPath,
        _change: Change<'_>,
    ) -> std::io::Result<Position> {
        println!("@@ready");
        std::io::stdout().flush()?;
        let mut line = String::new();
        loop {
            line.clear();
            std::io::stdin().read_line(&mut line)?;
        }
    }
    fn checkpoint(&mut self, _lock: &SaveLock) -> std::io::Result<Position> {
        unreachable!()
    }
    fn tail(&self, _lock: &SaveLock) -> Position {
        Position::ZERO
    }
}

fn child(role: &str, envs: &[(&str, String)]) -> std::process::Child {
    let mut command = Command::new(env::current_exe().unwrap());
    command
        .args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
        .env(ROLE, role)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.spawn().unwrap()
}

/// Lines the child printed with our marker, as they come.
fn marked(child: &mut std::process::Child) -> impl Iterator<Item = String> {
    BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        // libtest may print the test name on the same line first.
        .filter_map(|line| line.split_once("@@").map(|(_, mark)| mark.to_owned()))
}

#[test]
fn a_hook_that_cant_get_the_lock_queues_and_the_next_lock_taker_saves() {
    let mut fx = Fixture::new(&[("a.txt", b"a"), ("b.txt", b"b")]);
    fx.write("a.txt", b"edited by a subagent");
    let busy = SaveLock::acquire(&fx.dirs.control).unwrap();
    // The lock is held for the whole call, so a hook that waited for it would never return.
    let queued = fx.hook(&["a.txt"]);
    assert_eq!((queued.queued, queued.saved.is_none()), (1, true));
    assert_eq!(fx.logged("a.txt"), None);
    drop(busy);
    fx.write("b.txt", b"edited by another");
    let next = fx.hook(&["b.txt"]);
    let saved = next.saved.unwrap();
    assert_eq!(saved.saved.len(), 2);
    assert_eq!(
        fx.logged_bytes("a.txt"),
        Some(b"edited by a subagent".to_vec())
    );
    assert_eq!(
        fx.logged_bytes("b.txt"),
        Some(b"edited by another".to_vec())
    );
}

#[test]
fn exact_path_hooks_cost_only_their_files_and_ignore_paths_outside_the_layer() {
    let mut fx = Fixture::new(&[("a.txt", b"a"), ("b.txt", b"b")]);
    fx.write("a.txt", b"A");
    fx.write("b.txt", b"B (not reported)");
    let outside = fx._root.path().join("elsewhere.txt");
    std::fs::write(&outside, b"not in the layer").unwrap();
    let paths = vec![fx.path("a.txt"), outside, fx.dirs.control.join("index")];
    let hook = fx.with(|layer, sink| hook::on_paths(layer, sink, &paths).unwrap());
    let report = hook.saved.unwrap();
    assert_eq!(report.stats, 1);
    assert_eq!(report.saved.len(), 1);
    assert_eq!(fx.logged("b.txt"), None);
    assert_eq!(hook.dirty_since, None);
}

#[test]
fn a_hook_never_walks_a_folder_it_leaves_it_to_the_checkpoint() {
    let mut fx = Fixture::new(&[]);
    fx.write("gen/a.rs", b"a");
    fx.write("gen/b.rs", b"b");
    let hook = fx.hook(&["gen"]);
    assert!(hook.dirty_since.is_some());
    assert_eq!(hook.saved.unwrap().stats, 0);
    // The checkpoint can't trust a journal now: it goes pending and a full scan finishes it.
    let mut source = FakeSource::clean();
    assert!(matches!(
        fx.checkpoint(Some(&mut source)),
        Checkpoint::PendingCapture { .. }
    ));
    assert!(needs_finisher(&fx.dirs.control).unwrap());
    let done = fx.with(|layer, sink| finish_pending(layer, sink).unwrap());
    assert!(matches!(done, Some(Checkpoint::Complete { .. })));
    assert!(fx.logged("gen/a.rs").is_some() && fx.logged("gen/b.rs").is_some());
    assert_eq!(dirty_since(&fx.dirs.control).unwrap(), None);
    assert_eq!(pending_since(&fx.dirs.control).unwrap(), None);
    assert!(!needs_finisher(&fx.dirs.control).unwrap());
}

#[test]
fn shell_hooks_save_what_a_clean_journal_names_and_mark_dirty_otherwise() {
    let mut fx = Fixture::new(&[("a.txt", b"a")]);
    fx.write("a.txt", b"by the shell");
    let mut source = FakeSource::clean();
    source.paths.push(fx.path("a.txt"));
    let hook = fx.with(|layer, sink| hook::on_command(layer, sink, Some(&mut source)).unwrap());
    assert_eq!(hook.saved.unwrap().saved.len(), 1);
    assert_eq!((hook.dirty_since, source.commits), (None, 1));
    let mut unbounded = FakeSource::unbounded();
    let hook = fx.with(|layer, sink| hook::on_command(layer, sink, Some(&mut unbounded)).unwrap());
    assert!(hook.dirty_since.is_some());
    assert_eq!(
        unbounded.commits, 1,
        "durably marked dirty, so the cursor may move"
    );
    let none = fx.with(|layer, sink| hook::on_command(layer, sink, None).unwrap());
    assert_eq!(
        none.dirty_since, hook.dirty_since,
        "an existing mark keeps its first time"
    );
}

#[test]
fn a_bounded_journal_completes_after_a_targeted_reconcile_of_its_folders() {
    let mut fx = Fixture::new(&[("flagged/old.txt", b"o"), ("elsewhere.txt", b"e")]);
    fx.write("flagged/new.txt", b"n");
    fx.write("flagged/sub/deep.txt", b"d");
    std::fs::remove_file(fx.path("flagged/old.txt")).unwrap();
    fx.write("named.txt", b"named");
    fx.write("elsewhere.txt", b"not named, not flagged");
    let mut source = FakeSource {
        coverage: Some(Coverage::Bounded),
        ..FakeSource::default()
    };
    source.paths.push(fx.path("named.txt"));
    source.rescan.push(fx.path("flagged"));
    let done = fx.checkpoint(Some(&mut source));
    let Checkpoint::Complete { position, report } = done else {
        panic!("{done:?}")
    };
    assert_eq!(report.saved.len(), 4);
    assert_eq!(position, fx.sink.tail());
    assert_eq!(fx.sink.checkpoints, [position]);
    assert_eq!(fx.logged("elsewhere.txt"), None);
    assert_eq!(
        fx.logged("flagged/old.txt"),
        Some(javelin_capture::sink::Recorded::Delete)
    );
}

#[test]
fn write_then_checkpoint_ten_thousand_times_misses_nothing() {
    // 10,000 cycles in all, over four independent Layers at once: each still compacts its
    // index many times.
    std::thread::scope(|scope| {
        for layer in 0..4 {
            scope.spawn(move || {
                let mut fx = Fixture::new(&[]);
                fx.settings.threads = 1;
                let mut source = FakeSource::clean();
                for n in 0..2_500 {
                    let name = format!("f{}", n % 64);
                    let content = format!("version {n}");
                    fx.write(&name, content.as_bytes());
                    source.paths.push(fx.path(&name));
                    let done = fx.checkpoint(Some(&mut source));
                    assert!(
                        matches!(done, Checkpoint::Complete { .. }),
                        "{layer}/{n}: {done:?}"
                    );
                    assert_eq!(
                        fx.logged_bytes(&name),
                        Some(content.into_bytes()),
                        "{layer}/{n}"
                    );
                }
                assert_eq!(fx.sink.checkpoints.len(), 2_500);
                // And the scan Publish runs agrees: nothing left unsaved.
                assert_eq!(fx.scan().saved, []);
            });
        }
    });
}

#[test]
fn many_processes_appending_to_the_pending_file_lose_no_path_across_a_kill() {
    let fx = Fixture::new(&[]);
    std::fs::create_dir_all(&fx.dirs.control).unwrap();
    let control = fx.dirs.control.display().to_string();
    let folder = fx.dirs.folder.display().to_string();
    let count = 150;
    let mut writers: Vec<_> = (0..4)
        .map(|id| {
            child(
                "append",
                &[
                    ("CONTROL", control.clone()),
                    ("FOLDER", folder.clone()),
                    ("ID", id.to_string()),
                    ("COUNT", count.to_string()),
                ],
            )
        })
        .collect();
    // One more appender is killed at an arbitrary point after its 40th append.
    let mut victim = child(
        "append",
        &[
            ("CONTROL", control.clone()),
            ("FOLDER", folder.clone()),
            ("ID", "k".into()),
            ("COUNT", "1000000".into()),
        ],
    );
    let mut acknowledged = 0;
    for line in marked(&mut victim) {
        acknowledged = line.parse::<usize>().unwrap() + 1;
        if acknowledged >= 40 {
            break;
        }
    }
    victim.kill().unwrap();
    victim.wait().unwrap();
    for writer in &mut writers {
        assert!(writer.wait().unwrap().success());
    }
    let lock = SaveLock::acquire(&fx.dirs.control).unwrap();
    let drained = lock.take_pending(&fx.dirs).unwrap();
    let got: std::collections::BTreeSet<String> =
        drained.paths.iter().map(|p| p.to_string()).collect();
    for id in 0..4 {
        for n in 0..count {
            assert!(got.contains(&format!("c{id}/{n}")), "lost c{id}/{n}");
        }
    }
    for n in 0..acknowledged {
        assert!(got.contains(&format!("ck/{n}")), "lost acknowledged ck/{n}");
    }
    // Nothing but whole records: every path is one some appender wrote.
    for path in &got {
        let (id, n) = path.split_once('/').unwrap();
        assert!(["c0", "c1", "c2", "c3", "ck"].contains(&id), "{path}");
        n.parse::<usize>().unwrap();
    }
}

#[test]
fn a_hook_saves_what_its_budget_allows_and_queues_the_rest() {
    let mut fx = Fixture::new(&[]);
    let names: Vec<String> = (0..400).map(|n| format!("many/f{n}.txt")).collect();
    for name in &names {
        fx.write(name, name.as_bytes());
    }
    let paths: Vec<&str> = names.iter().map(String::as_str).collect();
    let hook = fx.hook(&paths);
    // However the time splits, every path is saved now or queued for the next lock taker.
    assert_eq!(hook.saved.unwrap().saved.len() + hook.queued, names.len());
    fx.checkpoint(Some(&mut FakeSource::clean()));
    for name in &names {
        assert_eq!(
            fx.logged_bytes(name),
            Some(name.clone().into_bytes()),
            "{name}"
        );
    }
}

#[test]
fn a_killed_pending_checkpoint_is_finished_by_the_next_invocation() {
    let mut fx = Fixture::new(&[]);
    fx.base = MemoryBase::default();
    fx.write("work/a.txt", b"a");
    fx.write("work/b.txt", b"b");
    // No usable journal: the checkpoint returns pending_capture at once.
    let pending = fx.checkpoint(None);
    assert!(matches!(pending, Checkpoint::PendingCapture { .. }));
    // Its finisher starts, and is killed in the middle of saving.
    let mut finisher = child(
        "finish_blocking",
        &[
            ("FOLDER", fx.dirs.folder.display().to_string()),
            ("CONTROL", fx.dirs.control.display().to_string()),
            ("STASH", fx.dirs.stash.display().to_string()),
        ],
    );
    assert_eq!(marked(&mut finisher).next().as_deref(), Some("ready"));
    assert!(
        !needs_finisher(&fx.dirs.control).unwrap(),
        "a live finisher is running"
    );
    finisher.kill().unwrap();
    finisher.wait().unwrap();
    // The mark survived the kill; the next invocation sees it and finishes the checkpoint.
    assert!(pending_since(&fx.dirs.control).unwrap().is_some());
    assert!(needs_finisher(&fx.dirs.control).unwrap());
    let hook = fx.hook(&[]);
    assert!(hook.finish_checkpoint);
    let done = fx.with(|layer, sink| finish_pending(layer, sink).unwrap());
    let Some(Checkpoint::Complete { position, .. }) = done else {
        panic!("{done:?}")
    };
    assert_eq!(fx.sink.checkpoints, [position]);
    assert_eq!(fx.logged("work/a.txt"), Some(written(b"a", Mode::File)));
    assert_eq!(fx.logged("work/b.txt"), Some(written(b"b", Mode::File)));
    assert_eq!(pending_since(&fx.dirs.control).unwrap(), None);
    // A later checkpoint with a clean journal completes at once.
    let next = fx.checkpoint(Some(&mut FakeSource::clean()));
    assert!(matches!(next, Checkpoint::Complete { .. }));
}

#[test]
fn a_checkpoint_completes_only_after_the_logs_flush() {
    struct FailingFlush(MemorySink);
    impl SaveSink for FailingFlush {
        fn append(
            &mut self,
            lock: &SaveLock,
            path: &RepoPath,
            change: Change<'_>,
        ) -> std::io::Result<Position> {
            self.0.append(lock, path, change)
        }
        fn checkpoint(&mut self, _lock: &SaveLock) -> std::io::Result<Position> {
            Err(std::io::Error::other("flush failed"))
        }
        fn tail(&self, _lock: &SaveLock) -> Position {
            self.0.tail()
        }
    }
    let fx = Fixture::new(&[]);
    fx.write("a.txt", b"a");
    let mut sink = FailingFlush(MemorySink::new());
    let mut source = FakeSource::clean();
    source.paths.push(fx.path("a.txt"));
    let result = javelin_capture::checkpoint(fx.layer(), &mut sink, Some(&mut source));
    assert!(result.is_err());
    assert_eq!(
        source.commits, 0,
        "the journal cursor stays until the checkpoint completes"
    );
}

#[cfg(unix)]
#[test]
fn a_detached_finisher_leaves_the_hooks_session_and_process_group() {
    let mut command = Command::new("sleep");
    command.arg("30");
    let mut detached = javelin_capture::detach(&mut command).unwrap();
    let pid = detached.id() as libc::pid_t;
    // SAFETY: getsid and getpgid only read process attributes.
    let (mine, theirs) = unsafe { (libc::getsid(0), libc::getsid(pid)) };
    // SAFETY: as above.
    let (my_group, their_group) = unsafe { (libc::getpgid(0), libc::getpgid(pid)) };
    detached.kill().unwrap();
    detached.wait().unwrap();
    assert_eq!(theirs, pid, "the child leads its own session");
    assert_ne!(mine, theirs);
    assert_ne!(my_group, their_group);
}
