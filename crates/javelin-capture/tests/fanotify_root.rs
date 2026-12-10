//! The fanotify watcher against a real kernel. These need root (a fanotify filesystem mark
//! and open_by_handle_at), so they build only with `--cfg javelin_root_tests` and run on the
//! Linux VM:
//!
//!     sudo -E env "PATH=$PATH" RUSTUP_TOOLCHAIN=1.99.0 RUSTFLAGS="--cfg javelin_root_tests" \
//!         JAVELIN_WATCH_TEST_DIR=/mnt/jv cargo test -p javelin-capture --test fanotify_root
//!
//! `JAVELIN_WATCH_TEST_DIR` names a folder on the filesystem to watch (the XFS volume); it
//! defaults to the temp folder. The mark covers that whole filesystem, so other activity on
//! it shows up as dropped events, never as a Layer's.
#![cfg(all(target_os = "linux", javelin_root_tests))]

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use javelin_capture::{
    fanotify::{OpenByHandle, Support, Watcher, WatcherConfig, handle_of, open_mark, probe},
    journal::{ChangeSource, Coverage as Read},
    pending::{self, Record},
    watcher::{
        Coverage, FileHandle, HandleResolver, Resolved, WatchedLayer, WatcherSource, heartbeat_age,
    },
};
use javelin_model::LayerId;

const WAIT: Duration = Duration::from_secs(5);

fn base() -> tempfile::TempDir {
    let root = std::env::var_os("JAVELIN_WATCH_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    tempfile::tempdir_in(root).unwrap()
}

struct Fixture {
    dir: tempfile::TempDir,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = base();
        let state = dir.path().join("state");
        fs::create_dir_all(&state).unwrap();
        Self { dir, state }
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn layer(&self, name: &str) -> WatchedLayer {
        let folder = self.root().join("layers").join(name);
        let control = self.root().join("control").join(name);
        fs::create_dir_all(&folder).unwrap();
        fs::create_dir_all(&control).unwrap();
        WatchedLayer {
            layer: LayerId::generate().unwrap(),
            pending: control.join("pending"),
            folder,
            control,
        }
    }

    fn config(&self) -> WatcherConfig {
        let mut config = WatcherConfig::new(&self.state);
        config.drops = vec![self.root().join("store")];
        config
    }

    fn start(&self, layers: &[WatchedLayer]) -> Watcher {
        self.start_with(
            layers,
            Box::new(OpenByHandle::new(self.root()).unwrap()),
            self.config(),
        )
    }

    fn start_with(
        &self,
        layers: &[WatchedLayer],
        resolver: Box<dyn HandleResolver>,
        config: WatcherConfig,
    ) -> Watcher {
        let watcher = Watcher::start(open_mark(self.root()).unwrap(), resolver, config).unwrap();
        watcher.set_layers(layers.to_vec());
        watcher
    }
}

fn source(layer: &WatchedLayer) -> WatcherSource {
    WatcherSource::new(&layer.control, &layer.pending)
}

/// What a checkpoint does to cover a Layer: opening sentinel, (scan), closing sentinel.
fn cover(layer: &WatchedLayer) -> WatcherSource {
    let mut s = source(layer);
    assert!(matches!(s.open(WAIT).unwrap(), Coverage::Opened { .. }));
    let (coverage, _) = s.close(WAIT).unwrap();
    assert!(coverage.is_covered(), "{coverage:?}");
    s
}

fn set(paths: &[PathBuf]) -> HashSet<PathBuf> {
    paths.iter().cloned().collect()
}

#[test]
fn the_probe_finds_every_needed_feature_as_root() {
    let dir = base();
    assert_eq!(probe(dir.path()), Support::Available);
}

#[test]
fn every_kind_of_change_is_routed_with_its_name_resolved() {
    let fx = Fixture::new();
    let a = fx.layer("a");
    let f = &a.folder;
    fs::create_dir_all(f.join("dir/inner")).unwrap();
    fs::create_dir_all(f.join("empty")).unwrap();
    fs::write(f.join("old"), b"1").unwrap();
    fs::write(f.join("doomed"), b"1").unwrap();
    let watcher = fx.start(std::slice::from_ref(&a));
    let mut s = cover(&a);

    fs::write(f.join("new"), b"created").unwrap();
    fs::write(f.join("dir/inner/deep"), b"deep").unwrap();
    fs::write(f.join("old"), b"rewritten").unwrap();
    fs::rename(f.join("old"), f.join("renamed")).unwrap();
    fs::remove_file(f.join("doomed")).unwrap();
    let mut perms = fs::metadata(f.join("renamed")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
    fs::set_permissions(f.join("renamed"), perms).unwrap();
    fs::create_dir(f.join("made")).unwrap();
    fs::rename(f.join("dir"), f.join("moved")).unwrap();
    fs::remove_dir(f.join("empty")).unwrap();

    let read = s.read(WAIT).unwrap();
    let paths = set(&read.paths);
    for name in ["new", "dir/inner/deep", "old", "renamed", "doomed", "made"] {
        assert!(paths.contains(&f.join(name)), "{name} missing: {paths:?}");
    }
    let rescan = set(&read.rescan);
    for name in ["dir", "moved", "empty"] {
        assert!(
            rescan.contains(&f.join(name)),
            "{name} not rescanned: {rescan:?}"
        );
    }
    assert_eq!(read.coverage, Read::Bounded);
    s.commit().unwrap();
    let again = s.read(WAIT).unwrap();
    assert!(
        again.paths.is_empty() && again.rescan.is_empty(),
        "{again:?}"
    );
    assert_eq!(again.coverage, Read::Clean);
    assert_eq!(watcher.stop().error, None);
}

#[test]
fn each_layer_gets_only_its_own_paths_and_uncovered_layers_get_none() {
    let fx = Fixture::new();
    let (a, b, c) = (fx.layer("a"), fx.layer("b"), fx.layer("c"));
    let _watcher = fx.start(&[a.clone(), b.clone(), c.clone()]);
    let (mut sa, mut sb) = (cover(&a), cover(&b));
    fs::write(a.folder.join("x"), b"a").unwrap();
    fs::write(b.folder.join("y"), b"b").unwrap();
    fs::write(c.folder.join("z"), b"c").unwrap();
    fs::create_dir_all(fx.root().join("store")).unwrap();
    fs::write(fx.root().join("store/blob"), b"dropped").unwrap();
    assert_eq!(
        set(&sa.read(WAIT).unwrap().paths),
        HashSet::from([a.folder.join("x")])
    );
    assert_eq!(
        set(&sb.read(WAIT).unwrap().paths),
        HashSet::from([b.folder.join("y")])
    );
    // c never routed an opening sentinel: its events were dropped, not kept.
    assert!(pending::read(&c.pending).unwrap().is_empty());
    let read_c = source(&c).read(WAIT).unwrap();
    assert!(matches!(read_c.coverage, Read::Unbounded { .. }));
}

#[test]
fn coverage_holds_within_one_generation_and_ends_at_a_restart() {
    let fx = Fixture::new();
    let a = fx.layer("a");
    let first = fx.start(std::slice::from_ref(&a));
    let mut s = cover(&a);
    fs::write(a.folder.join("x"), b"1").unwrap();
    let read = s.read(WAIT).unwrap();
    assert_eq!(read.coverage, Read::Clean);
    s.commit().unwrap();
    let generation = first.stop().generation;

    // The sender restarts: a new generation, so the old coverage vouches for nothing.
    let second = fx.start(std::slice::from_ref(&a));
    assert!(second.status().generation > generation);
    fs::write(a.folder.join("during-restart"), b"2").unwrap();
    let read = s.read(WAIT).unwrap();
    assert!(matches!(read.coverage, Read::Unbounded { .. }), "{read:?}");
    // The checkpoint's scan, framed by sentinels, covers it again.
    let mut s = cover(&a);
    fs::write(a.folder.join("y"), b"3").unwrap();
    let read = s.read(WAIT).unwrap();
    assert_eq!(read.coverage, Read::Clean);
    assert!(read.paths.contains(&a.folder.join("y")));
}

/// Wraps the real resolver and, once armed, blocks on the first handle it is asked about
/// until released, so the test can fill the kernel queue while the reader is held.
struct Gate {
    inner: OpenByHandle,
    armed: Arc<Mutex<bool>>,
    blocked: mpsc::Sender<()>,
    release: Arc<Mutex<mpsc::Receiver<()>>>,
}

impl HandleResolver for Gate {
    fn resolve(&mut self, handle: &FileHandle) -> Resolved {
        if std::mem::take(&mut *self.armed.lock().unwrap()) {
            self.blocked.send(()).unwrap();
            self.release.lock().unwrap().recv().unwrap();
        }
        self.inner.resolve(handle)
    }
}

#[test]
fn an_overflow_ends_coverage_for_every_layer_on_the_volume() {
    let fx = Fixture::new();
    let (a, b) = (fx.layer("a"), fx.layer("b"));
    let armed = Arc::new(Mutex::new(false));
    let (blocked_tx, blocked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let gate = Gate {
        inner: OpenByHandle::new(fx.root()).unwrap(),
        armed: Arc::clone(&armed),
        blocked: blocked_tx,
        release: Arc::new(Mutex::new(release_rx)),
    };
    let watcher = fx.start_with(&[a.clone(), b.clone()], Box::new(gate), fx.config());
    let (mut sa, mut sb) = (cover(&a), cover(&b));
    let generation = watcher.status().generation;

    // Hold the reader on an unknown folder, then queue more events than the kernel keeps.
    *armed.lock().unwrap() = true;
    let flood = fx.root().join("flood");
    fs::create_dir(&flood).unwrap();
    fs::write(flood.join("trigger"), b"").unwrap();
    blocked_rx.recv_timeout(WAIT).unwrap();
    let limit: usize = fs::read_to_string("/proc/sys/fs/fanotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for i in 0..limit + 1000 {
        fs::write(flood.join(format!("f{i}")), b"").unwrap();
    }
    release_tx.send(()).unwrap();

    for s in [&mut sa, &mut sb] {
        let read = s.read(WAIT).unwrap();
        assert!(matches!(read.coverage, Read::Unbounded { .. }), "{read:?}");
    }
    let status = watcher.status();
    assert!(status.router.overflows >= 1);
    assert!(status.generation > generation);
}

#[test]
fn a_folder_move_reconciles_both_places_and_later_events_use_the_new_path() {
    let fx = Fixture::new();
    let (a, b) = (fx.layer("a"), fx.layer("b"));
    fs::create_dir_all(a.folder.join("src/deep")).unwrap();
    let _watcher = fx.start(&[a.clone(), b.clone()]);
    let (mut sa, mut sb) = (cover(&a), cover(&b));
    fs::write(a.folder.join("src/deep/x"), b"cached").unwrap();
    sa.read(WAIT).unwrap();
    sa.commit().unwrap();

    fs::rename(a.folder.join("src"), a.folder.join("lib")).unwrap();
    fs::write(a.folder.join("lib/deep/y"), b"after").unwrap();
    let read = sa.read(WAIT).unwrap();
    let rescan = set(&read.rescan);
    assert!(
        rescan.contains(&a.folder.join("src")) && rescan.contains(&a.folder.join("lib")),
        "{rescan:?}"
    );
    assert!(
        read.paths.contains(&a.folder.join("lib/deep/y")),
        "{read:?}"
    );
    assert!(!read.paths.contains(&a.folder.join("src/deep/y")));
    sa.commit().unwrap();

    fs::rename(a.folder.join("lib"), b.folder.join("lib")).unwrap();
    assert!(set(&sa.read(WAIT).unwrap().rescan).contains(&a.folder.join("lib")));
    assert!(set(&sb.read(WAIT).unwrap().rescan).contains(&b.folder.join("lib")));
}

#[test]
fn a_stale_folder_handle_is_dropped_without_a_new_generation() {
    let fx = Fixture::new();
    let a = fx.layer("a");
    let gone = a.folder.join("gone");
    fs::create_dir(&gone).unwrap();
    // Queue events on a folder, delete it, and only then let a reader resolve its handle.
    let mark = open_mark(fx.root()).unwrap();
    fs::write(gone.join("x"), b"1").unwrap();
    fs::remove_file(gone.join("x")).unwrap();
    fs::remove_dir(&gone).unwrap();
    let watcher = Watcher::start(
        mark,
        Box::new(OpenByHandle::new(fx.root()).unwrap()),
        fx.config(),
    )
    .unwrap();
    watcher.set_layers(vec![a.clone()]);
    let generation = watcher.status().generation;
    let s = cover(&a);
    let status = watcher.status();
    assert!(status.router.stale >= 1, "{status:?}");
    assert_eq!(status.generation, generation);
    assert!(s.coverage().unwrap().is_covered());
}

#[test]
fn scan_handles_are_cached_after_they_are_checked() {
    let fx = Fixture::new();
    let a = fx.layer("a");
    fs::create_dir_all(a.folder.join("src")).unwrap();
    let watcher = fx.start(std::slice::from_ref(&a));
    let handle = handle_of(&a.folder.join("src")).unwrap();
    watcher.add_handles(vec![
        (handle.clone(), a.folder.join("src")),
        (handle, a.folder.join("wrong")),
    ]);
    // A routed sentinel proves the reader took the command before it.
    let _ = cover(&a);
    let before = watcher.status().router.resolves;
    let mut s = source(&a);
    fs::write(a.folder.join("src/x"), b"1").unwrap();
    assert!(
        s.read(WAIT)
            .unwrap()
            .paths
            .contains(&a.folder.join("src/x"))
    );
    assert_eq!(
        watcher.status().router.resolves,
        before,
        "src came from the cache"
    );
}

#[test]
fn the_reader_thread_touches_its_heartbeat() {
    let fx = Fixture::new();
    let mut config = fx.config();
    config.heartbeat_every = Duration::from_millis(20);
    let watcher = fx.start_with(&[], Box::new(OpenByHandle::new(fx.root()).unwrap()), config);
    let file = fx.state.join("heartbeat");
    let old = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    let deadline = Instant::now() + WAIT;
    while heartbeat_age(&fx.state).unwrap().unwrap() > Duration::from_secs(60) {
        assert!(Instant::now() < deadline, "heartbeat not touched");
        std::thread::yield_now();
    }
    let status = watcher.stop();
    assert_eq!(status.error, None);
}

#[test]
fn write_then_sentinel_ten_thousand_times_misses_nothing() {
    let fx = Fixture::new();
    let a = fx.layer("a");
    let _watcher = fx.start(std::slice::from_ref(&a));
    let mut s = cover(&a);
    let mut misses = Vec::new();
    for i in 0..10_000 {
        let path = a.folder.join(format!("w{}", i % 100));
        fs::write(&path, i.to_string()).unwrap();
        let read = s.read(WAIT).unwrap();
        if read.coverage != Read::Clean || !read.paths.contains(&path) {
            misses.push((i, read));
        }
        s.commit().unwrap();
    }
    assert!(
        misses.is_empty(),
        "{} misses, first {:?}",
        misses.len(),
        misses.first()
    );
    // Hash marks from the mapped-write pass ride the same file.
    pending::append(&a.pending, &[Record::Hash(a.folder.join("w0"))]).unwrap();
    assert!(s.read(WAIT).unwrap().paths.contains(&a.folder.join("w0")));
}
