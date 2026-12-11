//! The numbers vcs.md section 13 names for Layers on the machine, measured on the volume
//! holding the folder given. Run by `tools/vcs-probes/layers.sh` in release mode. Prints one
//! `name key=value ...` line per measurement.
//!
//! layers_probe DIR [--files 100000] [--creates 100] [--ready 20] [--burst CREATES]
//! layers_probe --lookup INDEX COUNT   (internal: measures lookups in a fresh process)

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use javelin_machine::{
    BaseIndex, Change, CreateOptions, IndexEntry, Machine, MemoryContent, Pressure, RepoName,
    Result, Scope, Tier, Trash, write_index,
};
use javelin_model::{ContentId, LayerId, Mode, RepoPath};

/// Trash that only renames items aside; the probe deletes everything at the end.
#[derive(Clone)]
struct Aside(PathBuf);

impl Trash for Aside {
    fn trash(&mut self, path: &Path, _: Option<&str>) -> Result<()> {
        let to = self.0.join(LayerId::generate()?.to_string());
        fs::rename(path, to)?;
        Ok(())
    }
}

impl Pressure for Aside {
    fn evict_unlinked_trees(&mut self, _: u64) -> Result<()> {
        Ok(())
    }
    fn drop_warm_folders(&mut self, _: u64) -> Result<()> {
        Ok(())
    }
    fn hibernate_least_recent(&mut self, _: u64) -> Result<()> {
        Ok(())
    }
    fn wait_for_trash(&mut self, _: u64) -> Result<()> {
        Ok(())
    }
}

fn ms(d: Duration) -> String {
    format!("{:.2}", d.as_secs_f64() * 1000.0)
}

fn percentile(values: &mut [Duration], p: usize) -> Duration {
    values.sort();
    let rank = (values.len() * p).div_ceil(100).max(1);
    values[rank - 1]
}

fn stats(values: &mut [Duration]) -> String {
    format!(
        "n={} p50_ms={} p95_ms={} p99_ms={} max_ms={}",
        values.len(),
        ms(percentile(values, 50)),
        ms(percentile(values, 95)),
        ms(percentile(values, 99)),
        ms(*values.iter().max().unwrap())
    )
}

/// Resident memory of this process in bytes.
fn resident() -> u64 {
    #[cfg(target_os = "macos")]
    {
        // SAFETY: zeroed proc_taskinfo is a valid out-buffer of the size passed.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        // SAFETY: as above; the call writes at most `size` bytes.
        let read = unsafe {
            libc::proc_pidinfo(
                std::process::id() as libc::c_int,
                libc::PROC_PIDTASKINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if read == size {
            info.pti_resident_size
        } else {
            0
        }
    }
    #[cfg(target_os = "linux")]
    {
        let statm = fs::read_to_string("/proc/self/statm").unwrap_or_default();
        let pages: u64 = statm
            .split_whitespace()
            .nth(1)
            .and_then(|p| p.parse().ok())
            .unwrap_or(0);
        pages * 4096
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        0
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// About 10 files per folder, as in real repos: 100k files make about 110k entries.
fn repo_path(i: usize) -> String {
    let leaf = i / 10;
    format!(
        "d{}/m{}/l{}/file{i}.ts",
        leaf % 20,
        (leaf / 20) % 25,
        leaf / 500
    )
}

fn lookup_child(index: &Path, count: usize) {
    let before = resident();
    let started = Instant::now();
    let opened = BaseIndex::open(index).unwrap();
    let open_time = started.elapsed();
    let files = opened.files();
    let after_open = resident();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut times = Vec::with_capacity(count);
    for _ in 0..count {
        let i = rng.next() as usize % files;
        let path = repo_path(i);
        let t = Instant::now();
        let hit = opened.get(&path).unwrap();
        times.push(t.elapsed());
        assert!(hit.is_some(), "{path}");
    }
    let after = resident();
    println!(
        "base_index_lookup files={files} open_ms={} {} resident_open_kb={} resident_after_kb={}",
        ms(open_time),
        stats(&mut times),
        after_open.saturating_sub(before) / 1024,
        after.saturating_sub(before) / 1024
    );
}

fn index_probe(dir: &Path, files: usize) {
    let entries: Vec<IndexEntry> = (0..files)
        .map(|i| IndexEntry {
            path: RepoPath::parse(&repo_path(i)).unwrap(),
            content: ContentId::of(&i.to_le_bytes()),
            size: 1000 + i as u64 % 5000,
            mode: Mode::File,
            mtime_ns: 1_700_000_000_000_000_000,
        })
        .collect();
    let path = dir.join(format!("probe-{files}.index"));
    let started = Instant::now();
    write_index(&path, 1, entries).unwrap();
    let build = started.elapsed();
    let bytes = fs::metadata(&path).unwrap().len();
    let started = Instant::now();
    BaseIndex::open(&path).unwrap().verify().unwrap();
    let verify = started.elapsed();
    println!(
        "base_index_build files={files} build_ms={} verify_ms={} file_kb={}",
        ms(build),
        ms(verify),
        bytes / 1024
    );
    // Lookups in fresh processes, so resident memory shows what lookups map, not the build.
    for count in [1_000, 100_000] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--lookup")
            .arg(&path)
            .arg(count.to_string())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        print!("{}", String::from_utf8_lossy(&out.stdout));
    }
    fs::remove_file(path).unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--lookup") {
        lookup_child(Path::new(&args[1]), args[2].parse().unwrap());
        return;
    }
    let dir = PathBuf::from(
        args.first()
            .expect("usage: layers_probe DIR [--files N] [--creates N] [--ready N]"),
    );
    let flag = |name: &str, default: usize| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .map_or(default, |v| v.parse().unwrap())
    };
    let files = flag("--files", 100_000);
    let creates = flag("--creates", 100);
    let burst = flag("--burst", creates);
    let ready_runs = flag("--ready", 20);
    let scratch = tempfile::tempdir_in(&dir).unwrap();
    let root = scratch.path().join("javelin");
    let machine = Machine::init(&root).unwrap();
    let report = machine.volume().report().clone();
    println!(
        "volume filesystem={} tier={:?} primitive={:?} cores={} ram_gb={}",
        report.filesystem,
        report.tier,
        report.primitive,
        javelin_machine::cores(),
        javelin_machine::ram_bytes().unwrap() >> 30
    );
    let layout = machine.layout().clone();
    let aside = Aside(layout.trash_items_dir());

    // Idle probe baseline: the stat, small write and flush, with nothing else running.
    let mut idle: Vec<Duration> = (0..50)
        .map(|_| javelin_machine::probe(&layout).unwrap().latency)
        .collect();
    println!("probe_idle {}", stats(&mut idle));

    for count in [100_000, 1_000_000] {
        index_probe(scratch.path(), count);
    }

    // The base: `files` files, about 70 MB per 10k files like the layer bench's fixture.
    let repo = machine.repo(&RepoName::parse("probe").unwrap()).unwrap();
    let mut content = MemoryContent::default();
    let mut rng = Rng(42);
    let changes: Vec<Change> = (0..files)
        .map(|i| {
            let size = 200 + (rng.next() % 6000) as usize;
            let mut bytes = repo_path(i).into_bytes();
            bytes.resize(size, b'x');
            Change::Put {
                path: RepoPath::parse(&repo_path(i)).unwrap(),
                content: content.put(bytes),
                mode: Mode::File,
            }
        })
        .collect();
    let started = Instant::now();
    let built = repo
        .bases()
        .build(1, &changes, &content, &mut aside.clone())
        .unwrap();
    println!(
        "base_build files={} entries={} build_ms={}",
        built.files,
        built.entries,
        ms(started.elapsed())
    );
    drop(content);
    machine.budget().set_total(u64::MAX / 4).unwrap();
    // A scope of about 10k entries: 2 of the 20 top folders of a 100k-file base.
    let scope = Scope::sparse((0..2).map(|p| RepoPath::parse(&format!("d{p}")).unwrap()));
    let full = if report.tier == Tier::Clone {
        Scope::full()
    } else {
        scope.clone()
    };
    let mut closed = Vec::new();

    // Create return time, record durable, nothing materialized yet.
    let mut returns = Vec::new();
    for _ in 0..creates {
        let t = Instant::now();
        let created = repo
            .create(
                CreateOptions {
                    scope: full.clone(),
                    ..CreateOptions::default()
                },
                &mut aside.clone(),
            )
            .unwrap();
        returns.push(t.elapsed());
        closed.push(created.id);
    }
    println!("create_return {}", stats(&mut returns));
    close_all(&machine, &repo, &mut closed);

    // Time until ready, one at a time: a full Layer, and the 10k-entry scope.
    for (name, chosen, runs) in [
        ("ready_full", full.clone(), ready_runs),
        ("ready_scope", scope.clone(), ready_runs),
    ] {
        let mut times = Vec::new();
        let mut entries = 0;
        for _ in 0..runs {
            let t = Instant::now();
            let created = repo
                .create(
                    CreateOptions {
                        scope: chosen.clone(),
                        ..CreateOptions::default()
                    },
                    &mut aside.clone(),
                )
                .unwrap();
            repo.materialize(&created.id, &mut aside.clone()).unwrap();
            times.push(t.elapsed());
            entries = created.record.entries;
            closed.push(created.id);
        }
        println!("{name} entries={entries} {}", stats(&mut times));
        close_all(&machine, &repo, &mut closed);
    }

    // Spare claim: a create that renames a ready spare clone into place.
    if report.tier == Tier::Clone {
        let mut claims = Vec::new();
        for _ in 0..10 {
            repo.refill_spares(&mut aside.clone()).unwrap();
            let t = Instant::now();
            let created = repo
                .create(CreateOptions::default(), &mut aside.clone())
                .unwrap();
            claims.push(t.elapsed());
            assert!(created.spare);
            closed.push(created.id);
        }
        println!("spare_claim {}", stats(&mut claims));
        close_all(&machine, &repo, &mut closed);
        // Leftover spares would make the burst below look faster than a cold one.
        machine
            .budget()
            .drop_spares(u64::MAX, &mut aside.clone())
            .unwrap();
    }

    if burst > 0 {
        // Creates at once: every create and materialize on its own thread; the probe runs
        // throughout, every 50 ms.
        let stop = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(Vec::new()));
        let prober = std::thread::spawn({
            let (stop, samples, layout) = (stop.clone(), samples.clone(), layout.clone());
            move || {
                while !stop.load(Ordering::Relaxed) {
                    let sample = javelin_machine::probe(&layout).unwrap();
                    samples.lock().unwrap().push(sample.latency);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
        let started = Instant::now();
        let workers: Vec<_> = (0..burst)
            .map(|_| {
                let (repo, mut aside, full) = (repo.clone(), aside.clone(), full.clone());
                std::thread::spawn(move || {
                    let t = Instant::now();
                    let created = repo
                        .create(
                            CreateOptions {
                                scope: full,
                                ..CreateOptions::default()
                            },
                            &mut aside,
                        )
                        .unwrap();
                    let returned = t.elapsed();
                    let done = repo.materialize(&created.id, &mut aside).unwrap();
                    (created.id, returned, t.elapsed(), done.waited)
                })
            })
            .collect();
        let mut returned = Vec::new();
        let mut ready = Vec::new();
        for worker in workers {
            let (id, r, done, _) = worker.join().unwrap();
            returned.push(r);
            ready.push(done);
            closed.push(id);
        }
        let all_ready = started.elapsed();
        stop.store(true, Ordering::Relaxed);
        prober.join().unwrap();
        let mut probe = samples.lock().unwrap().clone();
        let limits = javelin_machine::LimitsFile::load(&layout).unwrap().limits;
        println!(
            "creates_at_once n={burst} clone_limit={} all_ready_ms={} return_p95_ms={} ready_p50_ms={} ready_p95_ms={}",
            limits.clones,
            ms(all_ready),
            ms(percentile(&mut returned, 95)),
            ms(percentile(&mut ready, 50)),
            ms(percentile(&mut ready, 95))
        );
        println!("probe_during_creates {}", stats(&mut probe));
    }
    let t = Instant::now();
    // A base copy's root is read-only (0555), which would leave the base behind on removal.
    #[cfg(unix)]
    for base in fs::read_dir(repo.layout().bases_dir())
        .into_iter()
        .flatten()
        .flatten()
    {
        use std::os::unix::fs::PermissionsExt;
        if base.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = fs::set_permissions(base.path(), fs::Permissions::from_mode(0o755));
        }
    }
    drop(scratch);
    println!("cleanup ms={}", ms(t.elapsed()));
}

/// Moves the probe's Layers aside and uncharges them, so each measurement starts clean.
fn close_all(machine: &Machine, repo: &javelin_machine::Repo, ids: &mut Vec<LayerId>) {
    let aside = machine.layout().trash_items_dir();
    for id in ids.drain(..) {
        let _ = fs::rename(repo.layout().layer(&id).dir(), aside.join(id.to_string()));
        machine
            .budget()
            .uncharge(&javelin_machine::layer_key(&id))
            .unwrap();
    }
}
