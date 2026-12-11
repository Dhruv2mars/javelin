//! Proof-gate numbers for the trash queue and hibernation (vcs.md section 13, "Layers and the
//! machine"). Run by tools/vcs-probes/trash.sh in release mode; prints `name key=value ...`.
//!
//! Environment: JAVELIN_PROBE_DIR (a folder on the volume to measure; default the temp dir),
//! JAVELIN_PROBE_FILES (files per Layer, default 100000), JAVELIN_PROBE_LAYERS (default 10),
//! JAVELIN_PROBE_RUNS (hibernate-to-stub runs, default 20).

fn main() {
    #[cfg(unix)]
    probe::run();
    #[cfg(not(unix))]
    println!("trash_probe unsupported=windows");
}

#[cfg(unix)]
mod probe {
    use std::{
        collections::BTreeMap,
        fs, io,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use javelin_machine::{
        LayerPaths,
        hibernate::{self, Outcome, Reconciler, Rules, Scan},
        procs::{Snapshot, Uninspectable},
        trash::{DrainOptions, Expected, NoLoad, Trash},
    };
    use javelin_model::{LayerId, Mode, RepoPath};

    const POLICY: Uninspectable = Uninspectable::OtherUsersIgnored;

    fn env(name: &str, default: usize) -> usize {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    }

    fn ms(d: Duration) -> f64 {
        d.as_secs_f64() * 1000.0
    }

    fn percentile(samples: &mut [f64], p: f64) -> f64 {
        samples.sort_by(|a, b| a.total_cmp(b));
        let rank = ((p / 100.0) * samples.len() as f64).ceil() as usize;
        samples[rank.clamp(1, samples.len()) - 1]
    }

    /// The full scan, stubbed by a plain stat walk of every entry.
    struct StatWalk {
        index: BTreeMap<RepoPath, Expected>,
        saved: usize,
        scanned_at: Option<Instant>,
    }

    impl Reconciler for StatWalk {
        fn scan(&mut self, folder: &Path) -> io::Result<Scan> {
            let mut stack = vec![folder.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in fs::read_dir(&dir)? {
                    let entry = entry?;
                    let meta = fs::symlink_metadata(entry.path())?;
                    if meta.is_dir() {
                        stack.push(entry.path());
                    }
                }
            }
            self.scanned_at = Some(Instant::now());
            Ok(Scan {
                saved: self.saved,
                index: self.index.clone(),
            })
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A 100k-file Layer: 1,000 folders of 100 files, 0.5-8 KB each.
    fn make_layer(root: &Path, files: usize) -> (BTreeMap<RepoPath, Expected>, u64) {
        let mut index = BTreeMap::new();
        let mut bytes = 0;
        for i in 0..files {
            let rel = format!(
                "pkg{:03}/sub{:02}/file{i:06}.txt",
                i / 10_000,
                (i / 100) % 100
            );
            let size = 512 + (i * 7919) % 7680;
            let content: Vec<u8> = (0..size).map(|j| ((i * 31 + j) % 251) as u8).collect();
            let path = root.join(&rel);
            if i % 100 == 0 {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
            }
            fs::write(&path, &content).unwrap();
            bytes += size as u64;
            index.insert(
                RepoPath::parse(&rel).unwrap(),
                Expected::of_bytes(&content, Mode::File),
            );
        }
        (index, bytes)
    }

    /// A copy-on-write clone of a whole folder: clonefile on APFS, cp --reflink elsewhere.
    fn clone_tree(from: &Path, to: &Path) {
        #[cfg(target_vendor = "apple")]
        {
            use std::os::unix::ffi::OsStrExt;
            let (f, t) = (
                std::ffi::CString::new(from.as_os_str().as_bytes()).unwrap(),
                std::ffi::CString::new(to.as_os_str().as_bytes()).unwrap(),
            );
            // SAFETY: two NUL-terminated paths that outlive the call.
            assert_eq!(
                unsafe { libc::clonefile(f.as_ptr(), t.as_ptr(), 0) },
                0,
                "clonefile: {}",
                io::Error::last_os_error()
            );
        }
        #[cfg(not(target_vendor = "apple"))]
        assert!(
            std::process::Command::new("cp")
                .args(["-a", "--reflink=auto"])
                .arg(from)
                .arg(to)
                .status()
                .unwrap()
                .success()
        );
    }

    fn paths(root: &Path, name: &str) -> LayerPaths {
        for sub in ["layers", "stash", "locks", "intents"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        LayerPaths {
            layer: LayerId::generate().unwrap(),
            dir: root.join("layers"),
            folder: root.join("layers").join(name),
            aside: root.join("layers").join(format!("{name}.aside")),
            stash: root.join("stash").join(name),
            save_lock: root.join("locks").join(format!("{name}.lock")),
            intent: root.join("intents").join(format!("{name}.json")),
        }
    }

    /// The adaptive limits' load probe: a stat, a small write and a full flush in the root, timed,
    /// every 20 ms while `running` holds.
    fn load_probe(root: PathBuf, running: Arc<AtomicBool>) -> thread::JoinHandle<Vec<f64>> {
        thread::spawn(move || {
            use std::io::Write;
            let path = root.join("probe.dat");
            fs::write(&path, b"probe").unwrap();
            let mut samples = Vec::new();
            while running.load(Ordering::Relaxed) {
                let started = Instant::now();
                fs::symlink_metadata(&path).unwrap();
                let mut file = fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.write_all(b"probe sample").unwrap();
                javelin_os::full_flush(&file).unwrap();
                samples.push(ms(started.elapsed()));
                thread::sleep(Duration::from_millis(20));
            }
            samples
        })
    }

    fn with_probe<T>(root: &Path, work: impl FnOnce() -> T) -> (T, f64, usize) {
        let running = Arc::new(AtomicBool::new(true));
        let probe = load_probe(root.to_path_buf(), running.clone());
        let result = work();
        running.store(false, Ordering::Relaxed);
        let mut samples = probe.join().unwrap();
        let count = samples.len();
        (result, percentile(&mut samples, 99.0), count)
    }

    fn drain_all(trash: &Trash) -> (u64, usize) {
        let mut unlinked = 0;
        let mut stashed = 0;
        loop {
            let report = trash
                .drain(&DrainOptions::new(POLICY), &NoLoad, &mut |_| {})
                .unwrap();
            unlinked += report.unlinked;
            stashed += report.stashed.len();
            if report.busy.is_empty() {
                return (unlinked, stashed);
            }
        }
    }

    pub fn run() {
        let files = env("JAVELIN_PROBE_FILES", 100_000);
        let layers = env("JAVELIN_PROBE_LAYERS", 10);
        let runs = env("JAVELIN_PROBE_RUNS", 20);
        let base = std::env::var_os("JAVELIN_PROBE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let root = base.join(format!("javelin-trash-probe-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let root = fs::canonicalize(&root).unwrap();
        // Javelin's root is kept out of Spotlight; the probe's should be too.
        fs::write(root.join(".metadata_never_index"), b"").unwrap();

        // The procs pass over every process.
        let mut passes = Vec::new();
        let mut processes = 0;
        for _ in 0..20 {
            let snapshot = Snapshot::take(POLICY).unwrap();
            processes = snapshot.processes();
            passes.push(ms(snapshot.took()));
        }
        let strict = Snapshot::take(Uninspectable::InUse).unwrap();
        println!(
            "procs processes={processes} uninspectable={} pass_p50_ms={:.1} pass_p95_ms={:.1}",
            strict.unknown().len(),
            percentile(&mut passes.clone(), 50.0),
            percentile(&mut passes, 95.0)
        );

        // One Layer of `files` files.
        let master = root.join("master");
        let started = Instant::now();
        let (index, bytes) = make_layer(&master, files);
        eprintln!(
            "built {files} files in {:.1} s",
            started.elapsed().as_secs_f64()
        );
        let trash = Trash::open(&root.join("trash"), &root.join("records")).unwrap();

        // Hibernate up to the stub being in place: lock, rename aside, scan (a stat walk). The
        // scan reports a save, so each run rolls back and the next starts from the same folder.
        let layer = paths(&root, "one");
        clone_tree(&master, &layer.folder);
        let mut samples = Vec::new();
        for _ in 0..runs {
            let mut walk = StatWalk {
                index: BTreeMap::new(),
                saved: 1,
                scanned_at: None,
            };
            let started = Instant::now();
            let outcome =
                hibernate::hibernate(&layer, &trash, &Rules::default(), &mut walk, POLICY).unwrap();
            assert!(matches!(outcome, Outcome::Aborted { .. }));
            samples.push(ms(walk.scanned_at.unwrap() - started));
        }
        println!(
            "hibernate_to_stub files={files} runs={runs} p50_ms={:.0} p95_ms={:.0} max_ms={:.0}",
            percentile(&mut samples.clone(), 50.0),
            percentile(&mut samples.clone(), 95.0),
            percentile(&mut samples, 100.0)
        );

        // The whole hibernation, then the drain with the byte check.
        let mut walk = StatWalk {
            index: index.clone(),
            saved: 0,
            scanned_at: None,
        };
        let started = Instant::now();
        let outcome =
            hibernate::hibernate(&layer, &trash, &Rules::default(), &mut walk, POLICY).unwrap();
        assert!(matches!(outcome, Outcome::Hibernated { .. }), "{outcome:?}");
        let whole = started.elapsed();
        println!("hibernate_whole files={files} ms={:.0}", ms(whole));
        let started = Instant::now();
        let (unlinked, stashed) = drain_all(&trash);
        let took = started.elapsed().as_secs_f64();
        assert_eq!(stashed, 0);
        println!(
            "drain_checked files={files} entries={unlinked} mb={:.0} s={took:.1} files_per_s={:.0} uncached_read_mb_per_s={:.0}",
            bytes as f64 / 1e6,
            files as f64 / took,
            bytes as f64 / 1e6 / took
        );

        // Ten Layers at once: hibernated and drained, against deleted in place.
        let idle = with_probe(&root, || thread::sleep(Duration::from_secs(2)));
        let many: Vec<LayerPaths> = (0..layers)
            .map(|i| paths(&root, &format!("many{i}")))
            .collect();
        for layer in &many {
            clone_tree(&master, &layer.folder);
        }
        let ((stub_wall, drain_wall), drain_p99, drain_samples) = with_probe(&root, || {
            let started = Instant::now();
            thread::scope(|scope| {
                for layer in &many {
                    let (trash, index) = (&trash, &index);
                    scope.spawn(move || {
                        let mut walk = StatWalk {
                            index: index.clone(),
                            saved: 0,
                            scanned_at: None,
                        };
                        let outcome = hibernate::hibernate(
                            layer,
                            trash,
                            &Rules::default(),
                            &mut walk,
                            POLICY,
                        )
                        .unwrap();
                        assert!(matches!(outcome, Outcome::Hibernated { .. }));
                    });
                }
            });
            let stub_wall = started.elapsed().as_secs_f64();
            let started = Instant::now();
            drain_all(&trash);
            (stub_wall, started.elapsed().as_secs_f64())
        });
        println!(
            "hibernate_many layers={layers} files_each={files} all_stubbed_s={stub_wall:.1} drain_s={drain_wall:.1} probe_p99_ms={drain_p99:.1} probe_samples={drain_samples} idle_probe_p99_ms={:.1}",
            idle.1
        );

        let doomed: Vec<PathBuf> = (0..layers)
            .map(|i| root.join(format!("doomed{i}")))
            .collect();
        for path in &doomed {
            clone_tree(&master, path);
        }
        let (delete_wall, delete_p99, delete_samples) = with_probe(&root, || {
            let started = Instant::now();
            thread::scope(|scope| {
                for path in &doomed {
                    scope.spawn(move || fs::remove_dir_all(path).unwrap());
                }
            });
            started.elapsed().as_secs_f64()
        });
        println!(
            "delete_in_place layers={layers} files_each={files} wall_s={delete_wall:.1} probe_p99_ms={delete_p99:.1} probe_samples={delete_samples}"
        );

        fs::remove_dir_all(&root).unwrap();
    }
}
