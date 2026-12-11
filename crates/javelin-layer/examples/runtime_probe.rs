//! The Layer runtime's numbers (docs/architecture/vcs.md section 13) on the volume holding the
//! folder given, over the real save log, machine, capture and sender, against the mock node.
//! Run by `tools/vcs-probes/runtime.sh` in release mode. Prints one `name key=value ...` line
//! per measurement.
//!
//!     runtime_probe DIR [--files 100000] [--rounds 100] [--saves 10] [--sleeps 5]

use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime},
};

use javelin_capture::Checkpoint;
use javelin_layer::{Hibernation, MachineLogs, Reopen, Runtime, Shape, sender_paths};
use javelin_machine::{Change, CreateOptions, Machine, MemoryContent, RepoName, Scope};
use javelin_model::{DeviceId, LayerId, Mode, RepoPath};
use javelin_sender::{
    LayerLogs, OneNode, Parts, RunEnd, Settings, SystemClock, mock::MockNode, run_sender,
};

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1000.0)
}

fn percentile(sorted: &[Duration], p: usize) -> Duration {
    sorted[(sorted.len() * p).div_ceil(100).max(1) - 1]
}

fn stats(values: &mut [Duration]) -> String {
    values.sort();
    format!(
        "n={} p50_ms={} p95_ms={} max_ms={}",
        values.len(),
        ms(percentile(values, 50)),
        ms(percentile(values, 95)),
        ms(*values.last().unwrap())
    )
}

/// About 10 files per folder, as in real repos.
fn repo_path(i: usize) -> String {
    let leaf = i / 10;
    format!(
        "d{}/m{}/l{}/file{i}.ts",
        leaf % 20,
        (leaf / 20) % 25,
        leaf / 500
    )
}

struct Args {
    dir: PathBuf,
    files: usize,
    rounds: usize,
    saves: usize,
    sleeps: usize,
}

fn args() -> Args {
    let mut raw = env::args().skip(1);
    let mut args = Args {
        dir: PathBuf::from(raw.next().expect("usage: runtime_probe DIR [options]")),
        files: 100_000,
        rounds: 100,
        saves: 10,
        sleeps: 5,
    };
    while let Some(flag) = raw.next() {
        let value: usize = raw.next().and_then(|v| v.parse().ok()).expect("a count");
        match flag.as_str() {
            "--files" => args.files = value,
            "--rounds" => args.rounds = value,
            "--saves" => args.saves = value,
            "--sleeps" => args.sleeps = value,
            other => panic!("unknown option {other}"),
        }
    }
    args
}

/// Replaces a file the clone may share with the base, as an editor's save does.
fn save(folder: &Path, path: &str, round: usize) -> PathBuf {
    let at = folder.join(path);
    let _ = fs::remove_file(&at);
    fs::write(&at, format!("// edited in round {round}\n")).unwrap();
    at
}

fn main() {
    let args = args();
    let root = args.dir.canonicalize().unwrap().join("javelin");
    let machine = Machine::init(&root).unwrap();
    let repo = RepoName::parse("probe").unwrap();
    let runtime = Runtime::new(&machine, &repo).unwrap();

    let started = Instant::now();
    let mut content = MemoryContent::default();
    let changes: Vec<Change> = (0..args.files)
        .map(|i| Change::Put {
            path: RepoPath::parse(&repo_path(i)).unwrap(),
            content: content.put(format!("// file {i}\n").into_bytes()),
            mode: Mode::File,
        })
        .collect();
    let mut trash = runtime.trash().clone();
    runtime
        .repo()
        .bases()
        .build(1, &changes, &content, &mut trash)
        .unwrap();
    let build = started.elapsed();

    let started = Instant::now();
    let id = runtime
        .create(CreateOptions {
            scope: Scope::full(),
            ..CreateOptions::default()
        })
        .unwrap()
        .id;
    let create = started.elapsed();
    let started = Instant::now();
    runtime.materialize(&id).unwrap();
    let clone = started.elapsed();
    let folder = runtime.paths(&id).folder;
    let started = Instant::now();
    complete(&runtime, &id);
    let first = started.elapsed();
    println!(
        "setup files={} base_build_ms={} create_ms={} clone_ms={} first_checkpoint_ms={}",
        args.files,
        ms(build),
        ms(create),
        ms(clone),
        ms(first)
    );

    let mut hooks = Vec::with_capacity(args.rounds);
    for round in 0..args.rounds {
        let at = save(&folder, &repo_path(round * 7919 % args.files), round);
        let started = Instant::now();
        runtime.hook(&id, &[at]).unwrap();
        hooks.push(started.elapsed());
    }
    println!("hook files={} {}", args.files, stats(&mut hooks));

    let mut statuses = Vec::with_capacity(args.rounds);
    for _ in 0..args.rounds {
        let started = Instant::now();
        let status = runtime.status(&id).unwrap();
        statuses.push(started.elapsed());
        assert_eq!(status.shape, Shape::Full);
    }
    println!("status files={} {}", args.files, stats(&mut statuses));

    let mut checkpoints = Vec::with_capacity(args.saves);
    for round in 0..args.saves {
        save(
            &folder,
            &repo_path((round * 104_729 + 1) % args.files),
            round,
        );
        let started = Instant::now();
        complete(&runtime, &id);
        checkpoints.push(started.elapsed());
    }
    println!(
        "checkpoint files={} {}",
        args.files,
        stats(&mut checkpoints)
    );

    // One sender with the real window, as the machine runs it.
    let node = Arc::new(MockNode::in_memory());
    let logs = Arc::new(MachineLogs::new(machine.layout().clone()));
    let parts = Parts {
        paths: sender_paths(machine.layout()),
        logs: logs.clone(),
        nodes: Arc::new(OneNode::new("probe", node.clone())),
        device: DeviceId::from_bytes([9; 16]),
        clock: Arc::new(SystemClock::new()),
    };
    let settings = Settings {
        idle_exit: Duration::from_secs(1),
        ..Settings::default()
    };
    let sender = thread::spawn(move || run_sender(parts, settings, vec![]).unwrap());
    let mut to_node = Vec::with_capacity(args.saves);
    for round in 0..args.saves {
        let at = save(&folder, &repo_path((round * 31 + 3) % args.files), round);
        let started = Instant::now();
        runtime.hook(&id, &[at]).unwrap();
        let saved = runtime.status(&id).unwrap().saved;
        assert!(
            wait_until(Duration::from_secs(30), || {
                logs.positions(id).unwrap().unwrap().acknowledged >= saved
            }),
            "round {round} never reached the node"
        );
        to_node.push(started.elapsed());
    }
    println!("save_to_node files={} {}", args.files, stats(&mut to_node));
    // Only a checkpoint fully flushes the log, and hibernation takes only flushed saves the
    // node holds (section 8 and the table in section 11).
    complete(&runtime, &id);
    let saved = runtime.status(&id).unwrap().saved;
    assert!(wait_until(Duration::from_secs(30), || {
        logs.positions(id).unwrap().unwrap().acknowledged >= saved
    }));
    assert!(matches!(sender.join().unwrap(), RunEnd::Exited));

    let later = SystemTime::now() + Duration::from_secs(3600);
    let (mut sleeps, mut wakes) = (Vec::new(), Vec::new());
    for _ in 0..args.sleeps {
        let started = Instant::now();
        let hibernated = runtime.hibernate(&id, later).unwrap();
        sleeps.push(started.elapsed());
        assert!(
            matches!(hibernated, Hibernation::Hibernated { .. }),
            "{hibernated:?}"
        );
        let started = Instant::now();
        let reopened = runtime.reopen(&id).unwrap();
        wakes.push(started.elapsed());
        assert!(matches!(reopened, Reopen::Reopened { .. }), "{reopened:?}");
    }
    println!("hibernate files={} {}", args.files, stats(&mut sleeps));
    println!("reopen files={} {}", args.files, stats(&mut wakes));
}

fn complete(runtime: &Runtime, id: &LayerId) {
    match runtime.checkpoint(id, None).unwrap() {
        Checkpoint::Complete { .. } => {}
        other => panic!("{other:?}"),
    }
}

/// Polls `condition` each millisecond: the probe measures latency, it synchronizes nothing.
fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(1));
    }
    condition()
}
