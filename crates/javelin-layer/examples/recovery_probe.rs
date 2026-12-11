//! Unclean-start recovery's numbers (docs/architecture/vcs.md section 13, "Crash and recovery":
//! "Recovery time and disk reads after a power cut with 100 live Layers"), over the real save
//! log, machine, capture and sender against the mock node. Run by
//! `tools/vcs-probes/recovery.sh` in release mode. Prints one `name key=value ...` line per
//! measurement. A restart is stood in for by what it leaves: every Layer's open mark from an
//! earlier boot, and the machine's pass for this boot not yet run.
//!
//!     recovery_probe DIR [--layers 100] [--files 2000] [--rounds 50]

use std::{
    env, fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use javelin_capture::Checkpoint;
use javelin_layer::{
    MachineLogs, MachineRecovery, Publication, PublishOptions, Runtime, recover, recover_machine,
    sender_paths,
};
use javelin_machine::{Change, CreateOptions, Machine, MemoryContent, RepoName, Scope};
use javelin_model::{DeviceId, LayerId, Mode, RepoPath};
use javelin_sender::{ManualClock, OneNode, Parts, Settings, mock::Faults, mock::MockNode};

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1000.0)
}

fn us(d: Duration) -> String {
    format!("{:.1}", d.as_secs_f64() * 1_000_000.0)
}

fn percentile(sorted: &[Duration], p: usize) -> Duration {
    sorted[(sorted.len() * p).div_ceil(100).max(1) - 1]
}

/// Blocks this process has read from disk so far (the OS's own count; cached reads are free).
fn blocks_read() -> i64 {
    #[cfg(unix)]
    {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: getrusage fills the struct it is given.
        let usage = unsafe {
            libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr());
            usage.assume_init()
        };
        usage.ru_inblock
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// About 10 files per folder, as in real repos.
fn repo_path(i: usize) -> String {
    let leaf = i / 10;
    format!("d{}/m{}/file{i}.ts", leaf % 20, leaf / 20)
}

struct Args {
    dir: PathBuf,
    layers: usize,
    files: usize,
    rounds: usize,
}

fn args() -> Args {
    let mut raw = env::args().skip(1);
    let mut args = Args {
        dir: PathBuf::from(raw.next().expect("usage: recovery_probe DIR [options]")),
        layers: 100,
        files: 2000,
        rounds: 50,
    };
    while let Some(flag) = raw.next() {
        let value: usize = raw.next().and_then(|v| v.parse().ok()).expect("a count");
        match flag.as_str() {
            "--layers" => args.layers = value,
            "--files" => args.files = value,
            "--rounds" => args.rounds = value,
            other => panic!("unknown option {other}"),
        }
    }
    args
}

fn main() {
    let args = args();
    let root = args.dir.canonicalize().unwrap().join("javelin");
    let machine = Machine::init(&root).unwrap();
    let repo = RepoName::parse("probe").unwrap();
    let runtime = Runtime::new(&machine, &repo).unwrap();
    let node = Arc::new(MockNode::in_memory());
    node.set_head(1).unwrap();
    let parts = Parts {
        paths: sender_paths(machine.layout()),
        logs: Arc::new(MachineLogs::new(machine.layout().clone())),
        nodes: Arc::new(OneNode::new("probe", node.clone())),
        device: DeviceId::from_bytes([9; 16]),
        clock: Arc::new(ManualClock::new()),
    };
    let settings = Settings::default();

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
    // Live Layers, each with a few saved and checkpointed edits, all on the node.
    let mut ids: Vec<LayerId> = Vec::with_capacity(args.layers);
    for n in 0..args.layers {
        let id = runtime
            .create(CreateOptions {
                scope: Scope::full(),
                ..CreateOptions::default()
            })
            .unwrap()
            .id;
        runtime.materialize(&id).unwrap();
        let folder = runtime.paths(&id).folder;
        let mut touched = Vec::new();
        for k in 0..3 {
            let path = repo_path((n * 31 + k * 7) % args.files);
            let at = folder.join(&path);
            let _ = fs::remove_file(&at);
            fs::write(&at, format!("// Layer {n} edit {k}\n")).unwrap();
            touched.push(at);
        }
        runtime.hook(&id, &touched).unwrap();
        let Checkpoint::Complete { .. } = runtime.checkpoint(&id, None).unwrap() else {
            panic!("pending");
        };
        ids.push(id);
    }
    javelin_sender::sync_interactive(&parts, &settings).unwrap();
    println!(
        "setup layers={} files={} setup_ms={}",
        args.layers,
        args.files,
        ms(started.elapsed())
    );

    let pass = |label: &str, parts: Option<&Parts>| -> MachineRecovery {
        let reads = blocks_read();
        let started = Instant::now();
        let report = recover_machine(&machine, parts, &settings).unwrap();
        let took = started.elapsed();
        assert!(report.failed.is_empty(), "{label}: {:?}", report.failed);
        let restored: usize = report.layers.iter().map(|l| l.restored.len()).sum();
        let kept: usize = report.layers.iter().map(|l| l.kept.len()).sum();
        println!(
            "{label} layers={} unclean={} restored={restored} kept={kept} cut={} publishes_settled={} ms={} disk_read_blocks={}",
            args.layers,
            report.layers.len(),
            report.layers.iter().filter(|l| l.cut_at.is_some()).count(),
            report.publishes_settled,
            ms(took),
            blocks_read() - reads
        );
        report
    };
    let restart = || {
        for id in &ids {
            let control = runtime.paths(id).control_dir();
            fs::write(control.join(recover::OPEN_MARK), b"probe-earlier-boot").unwrap();
        }
        let _ = fs::remove_file(machine.layout().machine_dir().join(recover::MACHINE_MARK));
    };

    // Nothing to do: the first pass of a boot with every Layer closed cleanly or open in this
    // boot, then the check every later command makes.
    let report = pass("recovery_clean_first_pass", Some(&parts));
    assert!(report.layers.is_empty());
    let mut marked = Vec::with_capacity(args.rounds);
    for _ in 0..args.rounds {
        let started = Instant::now();
        assert!(
            recover_machine(&machine, Some(&parts), &settings)
                .unwrap()
                .already_done
        );
        marked.push(started.elapsed());
    }
    marked.sort();
    println!(
        "recovery_already_done layers={} n={} p50_us={} p95_us={} max_us={}",
        args.layers,
        marked.len(),
        us(percentile(&marked, 50)),
        us(percentile(&marked, 95)),
        us(*marked.last().unwrap())
    );

    // After a power cut, with nothing torn: every Layer open in an earlier boot.
    restart();
    let report = pass("recovery_after_restart", Some(&parts));
    assert_eq!(report.layers.len(), ids.len());
    restart();
    pass("recovery_after_restart_offline", None);
    javelin_sender::sync_interactive(&parts, &settings).unwrap();

    // One torn log among them.
    let torn = ids[0];
    let log_dir = runtime.paths(&torn).log_dir();
    let segment = fs::read_dir(&log_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jlog"))
        .max()
        .unwrap();
    let mut bytes = fs::read(&segment).unwrap();
    bytes.extend_from_slice(b"JLGF torn record that never finished");
    fs::write(&segment, bytes).unwrap();
    restart();
    let report = pass("recovery_one_torn_log", Some(&parts));
    assert_eq!(
        report.layers.iter().filter(|l| l.cut_at.is_some()).count(),
        1
    );

    // A sent, unresolved Publish the pass resolves with the node by its action ID.
    let publisher = ids[1];
    let folder = runtime.paths(&publisher).folder;
    let at = folder.join(repo_path(1));
    let _ = fs::remove_file(&at);
    fs::write(&at, "// published\n").unwrap();
    runtime.hook(&publisher, &[at]).unwrap();
    node.set_faults(Faults {
        hold_publishes: true,
        ..Faults::default()
    })
    .unwrap();
    let options = PublishOptions {
        wait: Duration::from_millis(1),
        ..PublishOptions::default()
    };
    let published = runtime
        .publish(&publisher, &parts, &settings, &options)
        .unwrap();
    assert!(
        matches!(published, Publication::InFlight { .. }),
        "{published:?}"
    );
    node.set_faults(Faults::default()).unwrap();
    restart();
    let report = pass("recovery_queued_publish", Some(&parts));
    assert_eq!(report.publishes_settled, 1);
}
