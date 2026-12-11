//! Capture timings that are too heavy for the test suite. Run by tools/vcs-probes/capture.sh
//! in release mode. Each result is one line: `name key=value ...`.
//!
//! Flags: --files N (default 100000), --runs N (20), --cold-files N (default: a little more
//! than the vnode cache on macOS, 300000 elsewhere; 0 skips the cold-ish runs), --dir PATH
//! (default: a temp folder).

use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use javelin_capture::{
    LayerDirs, LayerIndex, MemoryBase, MemorySink, READ_WINDOW_NS, Settings, Stat,
    hook::on_paths,
    index::{IndexEntry, Known},
    scan_layer,
    secret::check,
    stat::now_ns,
};
use javelin_model::{ContentId, Mode, Position, RepoPath};

struct Args {
    files: usize,
    runs: usize,
    cold_files: usize,
    dir: Option<PathBuf>,
}

fn args() -> Args {
    let mut parsed = Args {
        files: 100_000,
        runs: 20,
        cold_files: default_cold_files(),
        dir: None,
    };
    let mut it = env::args().skip(1);
    while let Some(flag) = it.next() {
        let value = it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--files" => parsed.files = value.parse().expect("--files"),
            "--runs" => parsed.runs = value.parse().expect("--runs"),
            "--cold-files" => parsed.cold_files = value.parse().expect("--cold-files"),
            "--dir" => parsed.dir = Some(value.into()),
            other => panic!("unknown flag {other}"),
        }
    }
    parsed
}

/// Enough files that stating them all pushes the Layer's out of the kernel's vnode cache.
fn default_cold_files() -> usize {
    let vnodes = std::process::Command::new("sysctl")
        .args(["-n", "kern.maxvnodes"])
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| text.trim().parse::<usize>().ok());
    vnodes.map_or(300_000, |n| n + n / 10)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// p50 and p95 in milliseconds.
fn pct(mut samples: Vec<Duration>) -> (f64, f64) {
    samples.sort();
    let at = |q: f64| ms(samples[((samples.len() - 1) as f64 * q).round() as usize]);
    (at(0.5), at(0.95))
}

fn rel(i: usize) -> String {
    format!("d{:04}/f{i}.txt", i / 100)
}

fn tree(root: &Path, files: usize) {
    for i in 0..files {
        let path = root.join(rel(i));
        if i % 100 == 0 {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
        }
        fs::write(&path, format!("file {i}\n")).unwrap();
    }
}

/// Stats every file under `root` so the next scan finds the vnode cache full of others.
fn evict(root: &Path) -> usize {
    let mut seen = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            seen += 1;
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    seen
}

fn main() {
    let args = args();
    let temp = tempfile::Builder::new()
        .prefix("capture-probe")
        .tempdir_in(args.dir.clone().unwrap_or_else(env::temp_dir))
        .unwrap();
    let root = temp.path();
    let dirs = LayerDirs {
        folder: root.join("layer"),
        control: root.join("control"),
        stash: root.join("stash"),
    };
    let started = Instant::now();
    tree(&dirs.folder, args.files);
    println!(
        "setup files={} create_ms={:.0}",
        args.files,
        ms(started.elapsed())
    );
    // Let the new files age past the 2 s racy window, so the base vouches for their stats.
    std::thread::sleep(Duration::from_millis(2_500));
    let (mut base, _) = MemoryBase::adopt(&dirs.folder).unwrap();
    base.set_recorded_at(now_ns());
    let settings = Settings::default();
    let layer = || javelin_capture::Layer::new(&dirs, &base, &settings);
    let mut sink = MemorySink::new();

    // Warm stat scan of an untouched tree.
    let mut warm = Vec::new();
    for _ in 0..args.runs {
        let at = Instant::now();
        let report = scan_layer(layer(), &mut sink).unwrap();
        warm.push(at.elapsed());
        assert!(
            report.saved.is_empty(),
            "an untouched tree saved {}",
            report.saved.len()
        );
    }
    let (p50, p95) = pct(warm);
    println!(
        "scan_warm files={} runs={} p50_ms={p50:.1} p95_ms={p95:.1}",
        args.files, args.runs
    );

    // Cold-ish: another tree bigger than the vnode cache is stated between runs.
    if args.cold_files > 0 {
        let other = root.join("evict");
        let at = Instant::now();
        tree(&other, args.cold_files);
        println!(
            "setup evict_files={} create_ms={:.0}",
            args.cold_files,
            ms(at.elapsed())
        );
        let mut cold = Vec::new();
        for _ in 0..args.runs {
            evict(&other);
            let at = Instant::now();
            let report = scan_layer(layer(), &mut sink).unwrap();
            cold.push(at.elapsed());
            assert!(report.saved.is_empty());
        }
        let (p50, p95) = pct(cold);
        println!(
            "scan_cold files={} evict_files={} runs={} p50_ms={p50:.1} p95_ms={p95:.1}",
            args.files, args.cold_files, args.runs
        );
        fs::remove_dir_all(&other).unwrap();
    }

    // 1% of the files changed before each scan, a different 1% each time.
    let step = args.files / 100;
    let mut changed = Vec::new();
    let mut saved = 0;
    let mut hashed = 0;
    for run in 0..args.runs {
        for k in 0..step {
            let i = (run * step + k) % args.files;
            fs::write(
                dirs.folder.join(rel(i)),
                format!("file {i} changed in run {run}\n"),
            )
            .unwrap();
        }
        let at = Instant::now();
        let report = scan_layer(layer(), &mut sink).unwrap();
        changed.push(at.elapsed());
        saved += report.saved.len();
        hashed += report.hashed;
    }
    let (p50, p95) = pct(changed);
    println!(
        "scan_changed_1pct files={} changed={step} runs={} p50_ms={p50:.1} p95_ms={p95:.1} saved_per_run={} hashed_per_run={}",
        args.files,
        args.runs,
        saved / args.runs,
        hashed / args.runs
    );

    // Exact-path hook: the agent wrote n files and names them.
    let entries = LayerIndex::read(&dirs.control, Position(u64::MAX))
        .unwrap()
        .len();
    for n in [1usize, 10, 100] {
        let mut costs = Vec::new();
        let mut queued = 0;
        for run in 0..50 {
            let paths: Vec<PathBuf> = (0..n)
                .map(|k| {
                    let path = dirs.folder.join(rel((run * 100 + k) % args.files));
                    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                    writeln!(file, "hook edit {run}").unwrap();
                    path
                })
                .collect();
            let at = Instant::now();
            let hook = on_paths(layer(), &mut sink, &paths).unwrap();
            costs.push(at.elapsed());
            // A hook also saves what an earlier one queued, so this can exceed n.
            assert!(hook.saved.map_or(0, |report| report.saved.len()) + hook.queued >= n);
            queued += hook.queued;
        }
        let (p50, p95) = pct(costs);
        println!(
            "hook_exact files={n} index_entries={entries} runs=50 p50_ms={p50:.2} p95_ms={p95:.2} queued_per_run={}",
            queued / 50
        );
    }

    // Exact-path hooks on files last written more than the read window ago: what the next
    // call costs when a volume without clones or exclusive opens queued the fresh edit.
    for n in [1usize, 10, 100] {
        let runs = 20;
        let batches: Vec<Vec<PathBuf>> = (0..runs)
            .map(|run| {
                (0..n)
                    .map(|k| {
                        let path = dirs
                            .folder
                            .join(rel((50_000 + (n * runs + run) * 100 + k) % args.files));
                        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
                        writeln!(file, "aged edit {run}").unwrap();
                        path
                    })
                    .collect()
            })
            .collect();
        std::thread::sleep(Duration::from_nanos(READ_WINDOW_NS as u64 + 200_000_000));
        let mut costs = Vec::new();
        let mut saved = 0;
        for paths in &batches {
            let at = Instant::now();
            let hook = on_paths(layer(), &mut sink, paths).unwrap();
            costs.push(at.elapsed());
            saved += hook.saved.map_or(0, |report| report.saved.len());
        }
        let (p50, p95) = pct(costs);
        println!(
            "hook_aged files={n} index_entries={entries} runs={runs} p50_ms={p50:.2} p95_ms={p95:.2} saved_per_run={}",
            saved / runs
        );
    }

    // The per-Layer index with 1k and 100k changed paths.
    for count in [1_000usize, 100_000] {
        let control = root.join(format!("index-{count}"));
        fs::create_dir_all(&control).unwrap();
        let mut index = LayerIndex::open(&control, Position(u64::MAX)).unwrap();
        for i in 0..count {
            let bytes = format!("content {i}");
            index.record(
                RepoPath::parse(&format!("src/module{:03}/file{i}.rs", i % 500)).unwrap(),
                IndexEntry {
                    known: Known::Present {
                        content: ContentId::of(bytes.as_bytes()),
                        mode: Mode::File,
                        size: bytes.len() as u64,
                    },
                    stat: Some(Stat {
                        size: bytes.len() as u64,
                        mtime: 1_700_000_000_000_000_000 + i as i64,
                        ctime: 1_700_000_000_000_000_000 + i as i64,
                        ino: 1_000_000 + i as u64,
                        mode: 0o100644,
                    }),
                    trusted: true,
                    position: Some(Position(i as u64 + 1)),
                },
            );
        }
        index.write().unwrap();
        let log_bytes = index.disk_bytes();
        let mut log_loads = Vec::new();
        for _ in 0..args.runs {
            let at = Instant::now();
            let loaded = LayerIndex::read(&control, Position(u64::MAX)).unwrap();
            log_loads.push(at.elapsed());
            assert_eq!(loaded.len(), count);
        }
        index.compact().unwrap();
        let snapshot_bytes = index.disk_bytes();
        let mut loads = Vec::new();
        for _ in 0..args.runs {
            let at = Instant::now();
            let loaded = LayerIndex::read(&control, Position(u64::MAX)).unwrap();
            loads.push(at.elapsed());
            assert_eq!(loaded.len(), count);
        }
        let (lp50, lp95) = pct(log_loads);
        let (p50, p95) = pct(loads);
        println!(
            "index paths={count} snapshot_bytes={snapshot_bytes} load_p50_ms={p50:.2} load_p95_ms={p95:.2} log_bytes={log_bytes} log_load_p50_ms={lp50:.2} log_load_p95_ms={lp95:.2}"
        );
    }

    // Secret check throughput on source-like text and on dense high-entropy text.
    let source = source_text(32 << 20);
    let dense = dense_text(32 << 20);
    for (name, bytes) in [("source", &source), ("dense", &dense)] {
        let mut best = Duration::MAX;
        let mut findings = 0;
        for _ in 0..5 {
            let at = Instant::now();
            findings = check(bytes).len();
            best = best.min(at.elapsed());
        }
        let mb = bytes.len() as f64 / 1e6;
        println!(
            "secret_check text={name} mb={mb:.0} mb_per_s={:.0} findings={findings}",
            mb / best.as_secs_f64()
        );
    }
}

/// A deterministic pseudo-random sequence, so runs compare.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Code-shaped lines: identifiers, assignments, string literals, comments.
fn source_text(len: usize) -> Vec<u8> {
    const WORDS: [&str; 16] = [
        "let",
        "value",
        "config",
        "return",
        "self",
        "token_count",
        "fn",
        "match",
        "Some",
        "None",
        "path",
        "index",
        "key",
        "result",
        "parse",
        "write",
    ];
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::with_capacity(len + 128);
    while out.len() < len {
        let words = 3 + rng.next() % 8;
        out.extend_from_slice(b"    ");
        for w in 0..words {
            if w > 0 {
                out.push(if rng.next().is_multiple_of(5) {
                    b'='
                } else {
                    b' '
                });
            }
            out.extend_from_slice(WORDS[(rng.next() % 16) as usize].as_bytes());
        }
        if rng.next().is_multiple_of(4) {
            out.extend_from_slice(b" = \"hello world\";");
        }
        out.push(b'\n');
    }
    out
}

/// Base64-like lines, as in lockfiles and embedded blobs: the entropy rule's worst case.
fn dense_text(len: usize) -> Vec<u8> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let mut out = Vec::with_capacity(len + 128);
    while out.len() < len {
        out.extend_from_slice(b"integrity: sha512-");
        for _ in 0..88 {
            out.push(ALPHABET[(rng.next() % 64) as usize]);
        }
        out.push(b'\n');
    }
    out
}
