//! Proof-gate numbers for the change journals (vcs.md section 13, "Capture"). Run by
//! tools/vcs-probes/journal.sh in release mode; prints `name key=value ...` lines.
//!
//! macOS: write-then-read latency, 10,000 write-then-checkpoint pairs and their misses,
//! history replay cost, the mapped-write pass over every process.
//! Linux (as root, on the volume named by JAVELIN_WATCH_TEST_DIR): watcher events per
//! second, reader CPU and memory, overflows, sentinel wait p50/p99 and misses over 10,000
//! write-then-sentinel pairs, and the mapped-write pass.

use std::time::Duration;

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[index].as_secs_f64() * 1000.0
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn arg(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn mapped_pass() {
    let dir = tempfile::tempdir().unwrap();
    let mut cpu = Vec::new();
    let mut wall = Vec::new();
    let mut last = None;
    for _ in 0..20 {
        let pass = match javelin_capture::mapped::pass(&[dir.path().to_path_buf()]) {
            Ok(pass) => pass,
            Err(error) => {
                println!("mapped_pass supported=0 reason={:?}", error.to_string());
                return;
            }
        };
        cpu.push(pass.cpu);
        wall.push(pass.wall);
        last = Some(pass.counts);
    }
    cpu.sort();
    wall.sort();
    let counts = last.unwrap();
    let interval = javelin_capture::mapped::PassInterval::default().after(cpu[cpu.len() / 2]);
    println!(
        "mapped_pass processes={} unreadable={} regions={} cpu_p50_ms={:.2} wall_p50_ms={:.2} wall_max_ms={:.2} interval_s={:.1}",
        counts.processes,
        counts.unreadable,
        counts.regions,
        percentile(&cpu, 0.5),
        percentile(&wall, 0.5),
        percentile(&wall, 1.0),
        interval.as_secs_f64()
    );
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use javelin_capture::{
        cursor::LayerEntry,
        fsevents::{CHECKPOINT_BUDGET, Reader, Start, ffi},
        journal::{ChangeSource, Coverage},
        pending::{self, Record},
    };
    use javelin_model::LayerId;
    use std::{fs, path::Path, time::Instant};

    fn layer(root: &Path, reader: &Reader, name: &str, start: Start) -> LayerEntry {
        let folder = root.join(name);
        let control = folder.join(".javelin");
        fs::create_dir_all(&control).unwrap();
        let entry = LayerEntry {
            layer: LayerId::generate().unwrap(),
            pending: control.join("pending"),
            folder,
            control,
        };
        reader.register(&entry, start).unwrap();
        entry
    }

    pub fn run() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let reader = Reader::open(&root.join("state")).unwrap();

        // Write, then read with a checkpoint's budget, one Layer, sequentially.
        let entry = layer(root, &reader, "latency", Start::Now);
        let mut source = reader.source(entry.layer);
        let n = arg("LATENCY_PAIRS", 1000);
        let mut times = Vec::with_capacity(n);
        let mut misses = 0;
        for i in 0..n {
            let path = entry.folder.join(format!("w{}", i % 50));
            fs::write(&path, i.to_string()).unwrap();
            let t = Instant::now();
            let read = source.read(Duration::from_secs(5)).unwrap();
            times.push(t.elapsed());
            misses += usize::from(!read.paths.contains(&path));
            source.commit().unwrap();
        }
        times.sort();
        println!(
            "fsevents_read pairs={n} misses={misses} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} max_ms={:.2}",
            percentile(&times, 0.5),
            percentile(&times, 0.95),
            percentile(&times, 0.99),
            percentile(&times, 1.0)
        );

        // Where a read's time goes: history replay, the marker's round trip, the flush.
        let phases_dir = root.join("phases");
        fs::create_dir_all(&phases_dir).unwrap();
        let watch = phases_dir.canonicalize().unwrap();
        let mut phases: [Vec<Duration>; 3] = Default::default();
        for i in 0..arg("PHASE_READS", 100) {
            fs::write(watch.join(format!("w{i}")), b"x").unwrap();
            let since = ffi::current_event_id();
            let marker = watch.join(format!("marker{i}"));
            let deadline = Instant::now() + Duration::from_secs(10);
            if let ffi::Outcome::Done { phases: p, .. } =
                ffi::read_events(std::slice::from_ref(&watch), since, &marker, deadline).unwrap()
            {
                for (all, one) in phases.iter_mut().zip(p) {
                    all.push(one);
                }
            }
        }
        for p in &mut phases {
            p.sort();
        }
        println!(
            "fsevents_phases reads={} history_p50_ms={:.2} history_p95_ms={:.2} marker_p50_ms={:.2} marker_p95_ms={:.2} flush_p50_ms={:.3}",
            phases[0].len(),
            percentile(&phases[0], 0.5),
            percentile(&phases[0], 0.95),
            percentile(&phases[1], 0.5),
            percentile(&phases[1], 0.95),
            percentile(&phases[2], 0.5)
        );

        // 10,000 write-then-checkpoint pairs, spread over Layers in parallel. A pair misses
        // when its write is neither in the read nor routed to the pending file; a read that
        // didn't finish within the checkpoint budget counts as unbounded (a full scan).
        let total = arg("CHECKPOINT_PAIRS", 10_000);
        let layers = arg("CHECKPOINT_LAYERS", 8);
        let started = Instant::now();
        let threads: Vec<_> = (0..layers)
            .map(|l| {
                let entry = layer(root, &reader, &format!("cp{l}"), Start::Now);
                let mut source = reader.source(entry.layer);
                let count = total / layers + usize::from(l < total % layers);
                std::thread::spawn(move || {
                    let (mut misses, mut unbounded, mut offset) = (0, 0, 0);
                    let mut times = Vec::with_capacity(count);
                    for i in 0..count {
                        let path = entry.folder.join(format!("w{}", i % 50));
                        fs::write(&path, i.to_string()).unwrap();
                        let t = Instant::now();
                        let read = source.read(CHECKPOINT_BUDGET).unwrap();
                        times.push(t.elapsed());
                        let (routed, next) = pending::read_from(&entry.pending, offset).unwrap();
                        offset = next;
                        if matches!(read.coverage, Coverage::Unbounded { .. }) {
                            unbounded += 1;
                        } else if !read.paths.contains(&path)
                            && !routed.contains(&Record::Path(path))
                        {
                            misses += 1;
                        }
                        source.commit().unwrap();
                    }
                    (misses, unbounded, times)
                })
            })
            .collect();
        let (mut misses, mut unbounded, mut times) = (0, 0, Vec::new());
        for thread in threads {
            let (m, u, t) = thread.join().unwrap();
            misses += m;
            unbounded += u;
            times.extend(t);
        }
        times.sort();
        println!(
            "fsevents_checkpoints pairs={total} layers={layers} misses={misses} unbounded={unbounded} p50_ms={:.2} p99_ms={:.2} wall_s={:.1}",
            percentile(&times, 0.5),
            percentile(&times, 0.99),
            started.elapsed().as_secs_f64()
        );

        // History replay: changes made while no reader ran, replayed from a saved event ID.
        let files = arg("REPLAY_FILES", 100_000);
        let quiet = root.join("replay");
        fs::create_dir_all(quiet.join(".javelin")).unwrap();
        let saved = ffi::current_event_id();
        for i in 0..files {
            let sub = quiet.join(format!("d{}", i / 1000));
            if i % 1000 == 0 {
                fs::create_dir_all(&sub).unwrap();
            }
            fs::write(sub.join(format!("f{i}")), b"x").unwrap();
        }
        let fresh = Reader::open(&root.join("replay-state")).unwrap();
        let entry = LayerEntry {
            layer: LayerId::generate().unwrap(),
            pending: quiet.join(".javelin/pending"),
            control: quiet.join(".javelin"),
            folder: quiet.clone(),
        };
        fresh.register(&entry, Start::At(saved)).unwrap();
        let t = Instant::now();
        let read = fresh
            .source(entry.layer)
            .read(Duration::from_secs(120))
            .unwrap();
        let replay = t.elapsed();
        let found = read
            .paths
            .iter()
            .filter(|p| {
                p.extension().is_none()
                    && p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with('f'))
            })
            .count();
        println!(
            "fsevents_replay files={files} events={} found={found} coverage={} ms={:.0}",
            read.paths.len() + read.rescan.len(),
            match read.coverage {
                Coverage::Clean => "clean",
                Coverage::Bounded => "bounded",
                Coverage::Unbounded { .. } => "unbounded",
            },
            replay.as_secs_f64() * 1000.0
        );
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use javelin_capture::{
        fanotify::{OpenByHandle, Support, Watcher, WatcherConfig, open_mark, probe},
        journal::{ChangeSource, Coverage as Read},
        watcher::{WatchedLayer, WatcherSource},
    };
    use javelin_model::LayerId;
    use std::{fs, path::PathBuf, time::Instant};

    fn rusage() -> (Duration, u64) {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a writable rusage.
        unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
        let cpu = Duration::new(
            usage.ru_utime.tv_sec as u64,
            usage.ru_utime.tv_usec as u32 * 1000,
        ) + Duration::new(
            usage.ru_stime.tv_sec as u64,
            usage.ru_stime.tv_usec as u32 * 1000,
        );
        (cpu, usage.ru_maxrss as u64)
    }

    pub fn run() {
        let base = std::env::var_os("JAVELIN_WATCH_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::tempdir_in(base).unwrap();
        let root = dir.path();
        if let Support::NoWatcher { reason } = probe(root) {
            println!("watcher available=0 reason={:?}", reason);
            return;
        }
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        let folder = root.join("layer");
        let control = root.join("control");
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(&control).unwrap();
        let layer = WatchedLayer {
            layer: LayerId::generate().unwrap(),
            pending: control.join("pending"),
            folder: folder.clone(),
            control: control.clone(),
        };
        let watcher = Watcher::start(
            open_mark(root).unwrap(),
            Box::new(OpenByHandle::new(root).unwrap()),
            WatcherConfig::new(&state),
        )
        .unwrap();
        watcher.set_layers(vec![layer.clone()]);
        let mut source = WatcherSource::new(&control, &layer.pending);
        source.open(Duration::from_secs(5)).unwrap();
        assert!(source.close(Duration::from_secs(5)).unwrap().0.is_covered());

        // Load: a tree written into the covered Layer from a child process, so this
        // process's CPU is the reader's (plus its sentinel waits).
        let files = arg("WATCH_FILES", 200_000);
        let (cpu0, _) = rusage();
        let t = Instant::now();
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "cd {} && for d in $(seq 0 $(({files} / 1000 - 1))); do mkdir d$d && (cd d$d && seq 1 1000 | xargs touch); done",
                folder.display()
            ))
            .status()
            .unwrap();
        assert!(status.success());
        let read = source.read(Duration::from_secs(120)).unwrap();
        let wall = t.elapsed();
        source.commit().unwrap();
        let (cpu1, rss) = rusage();
        let stats = watcher.status();
        println!(
            "watcher_load files={files} events={} routed={} paths={} wall_s={:.2} events_per_s={:.0} reader_cpu_s={:.2} maxrss_kb={rss} overflows={} generation={}",
            stats.router.events,
            stats.router.routed,
            read.paths.len(),
            wall.as_secs_f64(),
            stats.router.events as f64 / wall.as_secs_f64(),
            (cpu1 - cpu0).as_secs_f64(),
            stats.router.overflows,
            stats.generation
        );

        // Write, then a covered checkpoint's sentinel, 10,000 times.
        let pairs = arg("SENTINEL_PAIRS", 10_000);
        let mut times = Vec::with_capacity(pairs);
        let (mut misses, mut timeouts) = (0, 0);
        for i in 0..pairs {
            let path = folder.join(format!("s{}", i % 100));
            fs::write(&path, i.to_string()).unwrap();
            let t = Instant::now();
            let read = source.read(Duration::from_millis(200)).unwrap();
            times.push(t.elapsed());
            match read.coverage {
                Read::Unbounded { .. } => {
                    timeouts += 1;
                    source.open(Duration::from_secs(5)).unwrap();
                    source.close(Duration::from_secs(5)).unwrap();
                }
                _ => misses += usize::from(!read.paths.contains(&path)),
            }
            source.commit().unwrap();
        }
        times.sort();
        let stats = watcher.stop();
        println!(
            "watcher_sentinels pairs={pairs} misses={misses} timeouts={timeouts} p50_ms={:.3} p99_ms={:.3} max_ms={:.3} overflows={} parse_errors={} append_errors={}",
            percentile(&times, 0.5),
            percentile(&times, 0.99),
            percentile(&times, 1.0),
            stats.router.overflows,
            stats.parse_errors,
            stats.append_errors
        );
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    mac::run();
    #[cfg(target_os = "linux")]
    linux::run();
    mapped_pass();
}
