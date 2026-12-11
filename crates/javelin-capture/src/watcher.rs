//! The Linux watcher's logic, kept portable so it is tested everywhere (vcs.md section 7,
//! "Linux watcher"). The kernel side (the fanotify mark, reading events, turning handles into
//! paths) is in [crate::fanotify]; this module decides what each event means.
//!
//! - [Router]: turns events (a folder handle plus a name) into paths, keeps the
//!   handle-to-folder cache, drops what isn't a covered Layer's, reconciles folder moves at
//!   both places, recognizes sentinels, and starts a new watch generation on an overflow or
//!   an unresolvable handle.
//! - [GenerationFile]: watch generations, unique and rising across restarts and boots.
//! - [Coverage] and [WatcherSource]: the checkpoint's side of the sentinel protocol, and the
//!   [ChangeSource] a Linux checkpoint reads.
//! - [heartbeat_age]: how a Javelin invocation tells that the watcher thread stalled.
//!
//! Coverage, exactly as the spec's "Coverage" and "Routing" paragraphs say: the watcher drops
//! a Layer's events until it routes that Layer's opening sentinel, and keeps them from then
//! on, appending each routed path to the Layer's pending file. The checkpoint scans, writes a
//! closing sentinel, and the Layer is covered once both sentinels were routed in the same
//! generation and keep-epoch. A covered checkpoint writes a check sentinel and waits up to its
//! budget for it to be routed; everything appended before it is the Layer's change set.
//! A new generation (sender restart, overflow, unresolvable handle) ends every Layer's
//! coverage; the next checkpoint scans and re-covers.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use javelin_model::LayerId;
use javelin_os::FileLock;
use serde::{Deserialize, Serialize};

use crate::{
    journal::{ChangeSource, Coverage as JournalCoverage, JournalRead},
    pending::{self, Record, Sentinel, SentinelKind},
};

/// A kernel file handle with its filesystem ID, as an opaque key: the 8-byte fsid, the
/// 4-byte handle type (little-endian), then the handle bytes. Folder handles are about 12
/// bytes on XFS.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct FileHandle(Vec<u8>);

impl FileHandle {
    pub fn new(fsid: [u8; 8], handle_type: i32, handle: &[u8]) -> Self {
        let mut bytes = Vec::with_capacity(12 + handle.len());
        bytes.extend_from_slice(&fsid);
        bytes.extend_from_slice(&handle_type.to_le_bytes());
        bytes.extend_from_slice(handle);
        Self(bytes)
    }

    pub fn fsid(&self) -> [u8; 8] {
        self.0[..8].try_into().unwrap_or_default()
    }

    pub fn handle_type(&self) -> i32 {
        i32::from_le_bytes(self.0[8..12].try_into().unwrap_or_default())
    }

    pub fn handle(&self) -> &[u8] {
        &self.0[12..]
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// What turning a folder handle into a path gave.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Resolved {
    Path(PathBuf),
    /// The folder is gone. Its deletion is reported on its surviving parent.
    Stale,
    /// Anything else. Coverage can't be vouched for across it.
    Unresolvable(String),
}

/// Turns a folder handle on the watched filesystem into its current path. In production the
/// setup helper does this (it alone may open by handle); in tests and on the VM it is
/// [crate::fanotify::OpenByHandle], running as root.
pub trait HandleResolver: Send {
    fn resolve(&mut self, handle: &FileHandle) -> Resolved;
}

/// Event bits the router acts on (linux/fanotify.h). Others are kept but ignored.
pub mod mask {
    pub const MODIFY: u64 = 0x0000_0002;
    pub const ATTRIB: u64 = 0x0000_0004;
    pub const CLOSE_WRITE: u64 = 0x0000_0008;
    pub const MOVED_FROM: u64 = 0x0000_0040;
    pub const MOVED_TO: u64 = 0x0000_0080;
    pub const CREATE: u64 = 0x0000_0100;
    pub const DELETE: u64 = 0x0000_0200;
    pub const DELETE_SELF: u64 = 0x0000_0400;
    pub const MOVE_SELF: u64 = 0x0000_0800;
    pub const Q_OVERFLOW: u64 = 0x0000_4000;
    pub const RENAME: u64 = 0x1000_0000;
    pub const ONDIR: u64 = 0x4000_0000;
    /// What the watcher's mark asks for.
    pub const WATCHED: u64 = MODIFY | ATTRIB | CREATE | DELETE | RENAME | ONDIR;
}

/// One kernel event, before any path is known.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WatchEvent {
    /// Something happened to `name` in folder `dir` (`name` "." is the folder itself).
    Entry {
        mask: u64,
        dir: FileHandle,
        name: OsString,
    },
    /// `from_dir/from_name` moved to `to_dir/to_name`.
    Rename {
        mask: u64,
        from_dir: FileHandle,
        from_name: OsString,
        to_dir: FileHandle,
        to_name: OsString,
    },
    /// The kernel's bounded queue overflowed: events were lost.
    Overflow,
}

/// A Layer the watcher routes for. All folders explicit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchedLayer {
    pub layer: LayerId,
    pub folder: PathBuf,
    /// Where checkpoints write sentinels. Its other events are never the Layer's changes.
    pub control: PathBuf,
    pub pending: PathBuf,
}

#[derive(Clone, Debug)]
struct Route {
    spec: WatchedLayer,
    /// The opening sentinel since whose routing this Layer's events are kept; None while they
    /// are dropped.
    kept_since: Option<String>,
}

/// Counts the probe and status report.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouterStats {
    pub events: u64,
    pub routed: u64,
    pub sentinels: u64,
    pub dropped_prefix: u64,
    pub dropped_uncovered: u64,
    pub dropped_outside: u64,
    pub stale: u64,
    pub overflows: u64,
    pub generations: u64,
    pub resolves: u64,
    pub cached: u64,
}

/// Hands out watch generations.
pub trait Generations {
    fn next(&mut self) -> io::Result<u64>;
}

/// Generations persisted in the watcher's state folder: every sender start, overflow and
/// unresolvable handle takes the next number, so a generation is never reused, even across a
/// restart or a reboot.
#[derive(Clone, Debug)]
pub struct GenerationFile {
    path: PathBuf,
    lock: PathBuf,
}

impl GenerationFile {
    pub fn open(state: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(state)?;
        Ok(Self {
            path: state.join("generation"),
            lock: state.join("generation.lock"),
        })
    }

    /// The newest generation handed out, 0 if none.
    pub fn current(&self) -> io::Result<u64> {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => text.trim().parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: not a generation", self.path.display()),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }
}

impl Generations for GenerationFile {
    fn next(&mut self) -> io::Result<u64> {
        let _lock = FileLock::acquire(&self.lock)?;
        let next = self.current()? + 1;
        // Durable: a generation reused after a power cut could let a stale sentinel vouch
        // for coverage.
        javelin_os::write_atomic(&self.path, next.to_string().as_bytes(), true)?;
        Ok(next)
    }
}

/// What one batch of events asks the caller to do.
#[derive(Debug, Default)]
pub struct Batch {
    /// Records per pending file, in queue order.
    pub appends: BTreeMap<PathBuf, Vec<Record>>,
}

/// Sentinel files are named `sentinel.<kind>.<unique>` in a Layer's control folder.
pub const SENTINEL_PREFIX: &str = "sentinel.";

fn sentinel_kind(name: &OsStr) -> Option<(SentinelKind, String)> {
    let name = name.to_str()?;
    let rest = name.strip_prefix(SENTINEL_PREFIX)?;
    let kind = SentinelKind::parse(rest.split('.').next()?)?;
    (!name.contains([' ', '\n', '\\'])).then(|| (kind, name.to_owned()))
}

/// The watcher's routing state. It never touches the filesystem itself: resolution goes
/// through the [HandleResolver], new generations through [Generations], and appends come
/// back in a [Batch].
#[derive(Debug)]
pub struct Router {
    generation: u64,
    layers: Vec<Route>,
    drops: Vec<PathBuf>,
    cache: HashMap<FileHandle, PathBuf>,
    stats: RouterStats,
}

impl Router {
    /// A router for one watch generation. Events under any of `drops` (the store, the trash,
    /// build folders, spare clones, the watcher's own state) are dropped once resolved.
    pub fn new(generation: u64, drops: Vec<PathBuf>) -> Self {
        Self {
            generation,
            layers: Vec::new(),
            drops,
            cache: HashMap::new(),
            stats: RouterStats {
                generations: 1,
                ..RouterStats::default()
            },
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn stats(&self) -> RouterStats {
        RouterStats {
            cached: self.cache.len() as u64,
            ..self.stats
        }
    }

    /// The opening sentinel a Layer's events have been kept since, if any.
    pub fn kept_since(&self, layer: LayerId) -> Option<&str> {
        self.layers
            .iter()
            .find(|r| r.spec.layer == layer)
            .and_then(|r| r.kept_since.as_deref())
    }

    /// Replaces the set of Layers to route for. A Layer that stays keeps its coverage; a
    /// Layer that leaves (hibernated, closed) loses it and its cached folder handles.
    pub fn set_layers(&mut self, layers: Vec<WatchedLayer>) {
        let old = std::mem::take(&mut self.layers);
        for gone in old
            .iter()
            .filter(|r| !layers.iter().any(|l| l.layer == r.spec.layer))
        {
            self.forget_under(&gone.spec.folder);
            self.forget_under(&gone.spec.control);
        }
        self.layers = layers
            .into_iter()
            .map(|spec| {
                let kept_since = old
                    .iter()
                    .find(|r| r.spec == spec)
                    .and_then(|r| r.kept_since.clone());
                Route { spec, kept_since }
            })
            .collect();
    }

    /// Ends coverage for the Layer whose pending file this is, because a record for it could
    /// not be appended.
    pub fn uncover_pending(&mut self, pending_file: &Path) {
        for route in self
            .layers
            .iter_mut()
            .filter(|r| r.spec.pending == pending_file)
        {
            route.kept_since = None;
        }
    }

    /// Caches folder handles a scan recorded, each only after checking that it still
    /// resolves to that path. Returns how many were cached.
    pub fn add_handles(
        &mut self,
        entries: Vec<(FileHandle, PathBuf)>,
        resolver: &mut dyn HandleResolver,
    ) -> usize {
        let mut cached = 0;
        for (handle, path) in entries {
            self.stats.resolves += 1;
            if resolver.resolve(&handle) == Resolved::Path(path.clone()) {
                self.cache.insert(handle, path);
                cached += 1;
            }
        }
        cached
    }

    fn forget_under(&mut self, prefix: &Path) {
        self.cache.retain(|_, path| !path.starts_with(prefix));
    }

    fn new_generation(
        &mut self,
        generations: &mut dyn Generations,
        clear_cache: bool,
    ) -> io::Result<()> {
        self.generation = generations.next()?;
        self.stats.generations += 1;
        for route in &mut self.layers {
            route.kept_since = None;
        }
        if clear_cache {
            self.cache.clear();
        }
        Ok(())
    }

    /// The folder a handle names now, through the cache. None means the event is dropped
    /// (stale) or started a new generation (unresolvable).
    fn folder(
        &mut self,
        handle: &FileHandle,
        resolver: &mut dyn HandleResolver,
        generations: &mut dyn Generations,
    ) -> io::Result<Option<PathBuf>> {
        if let Some(path) = self.cache.get(handle) {
            return Ok(Some(path.clone()));
        }
        self.stats.resolves += 1;
        match resolver.resolve(handle) {
            Resolved::Path(path) => {
                self.cache.insert(handle.clone(), path.clone());
                Ok(Some(path))
            }
            Resolved::Stale => {
                self.stats.stale += 1;
                Ok(None)
            }
            Resolved::Unresolvable(_) => {
                self.new_generation(generations, false)?;
                Ok(None)
            }
        }
    }

    /// Routes one resolved path: to a pending file, as a sentinel, or nowhere.
    fn deliver(
        &mut self,
        path: PathBuf,
        record: fn(PathBuf) -> Record,
        created: bool,
        batch: &mut Batch,
    ) {
        if self.drops.iter().any(|d| path.starts_with(d)) {
            self.stats.dropped_prefix += 1;
            return;
        }
        let generation = self.generation;
        if let Some(route) = self
            .layers
            .iter_mut()
            .find(|r| path.starts_with(&r.spec.control))
        {
            if created
                && path.parent() == Some(route.spec.control.as_path())
                && let Some((kind, name)) = path.file_name().and_then(sentinel_kind)
            {
                if kind == SentinelKind::Open && route.kept_since.is_none() {
                    route.kept_since = Some(name.clone());
                }
                let sentinel = Sentinel {
                    kind,
                    name,
                    generation,
                    kept_since: route.kept_since.clone(),
                };
                batch
                    .appends
                    .entry(route.spec.pending.clone())
                    .or_default()
                    .push(Record::Sentinel(sentinel));
                self.stats.sentinels += 1;
            }
            return;
        }
        match self
            .layers
            .iter()
            .find(|r| path.starts_with(&r.spec.folder))
        {
            Some(route) if route.kept_since.is_some() => {
                batch
                    .appends
                    .entry(route.spec.pending.clone())
                    .or_default()
                    .push(record(path));
                self.stats.routed += 1;
            }
            Some(_) => self.stats.dropped_uncovered += 1,
            None => self.stats.dropped_outside += 1,
        }
    }

    /// Routes a batch of events in queue order.
    pub fn route(
        &mut self,
        events: &[WatchEvent],
        resolver: &mut dyn HandleResolver,
        generations: &mut dyn Generations,
    ) -> io::Result<Batch> {
        let mut batch = Batch::default();
        for event in events {
            self.stats.events += 1;
            match event {
                WatchEvent::Overflow => {
                    self.stats.overflows += 1;
                    // Lost events may include moves, so no cached path can be trusted.
                    self.new_generation(generations, true)?;
                }
                WatchEvent::Entry { mask: m, dir, name } => {
                    let Some(folder) = self.folder(dir, resolver, generations)? else {
                        continue;
                    };
                    let path = if name == "." {
                        folder
                    } else {
                        folder.join(name)
                    };
                    let is_dir = m & mask::ONDIR != 0;
                    if is_dir && m & mask::DELETE != 0 {
                        self.forget_under(&path);
                        self.deliver(path, Record::Rescan, false, &mut batch);
                    } else {
                        self.deliver(path, Record::Path, m & mask::CREATE != 0, &mut batch);
                    }
                }
                WatchEvent::Rename {
                    mask: m,
                    from_dir,
                    from_name,
                    to_dir,
                    to_name,
                } => {
                    let from = self.folder(from_dir, resolver, generations)?;
                    let to = self.folder(to_dir, resolver, generations)?;
                    let is_dir = m & mask::ONDIR != 0;
                    if let Some(from) = from {
                        let from = from.join(from_name);
                        if is_dir {
                            // Before any later event: cached paths under the old place are wrong now.
                            self.forget_under(&from);
                            self.deliver(from, Record::Rescan, false, &mut batch);
                        } else {
                            self.deliver(from, Record::Path, false, &mut batch);
                        }
                    }
                    if let Some(to) = to {
                        let to = to.join(to_name);
                        if is_dir {
                            self.deliver(to, Record::Rescan, false, &mut batch);
                        } else {
                            // A file renamed into place counts as created (sentinels may be).
                            self.deliver(to, Record::Path, true, &mut batch);
                        }
                    }
                }
            }
        }
        Ok(batch)
    }
}

/// How old the watcher's heartbeat is. None when there is no heartbeat file (no watcher
/// ever ran on this volume). Any invocation that finds it older than 30 s kills the sender.
pub fn heartbeat_age(state: &Path) -> io::Result<Option<Duration>> {
    match std::fs::metadata(state.join("heartbeat")) {
        Ok(meta) => Ok(Some(
            SystemTime::now()
                .duration_since(meta.modified()?)
                .unwrap_or(Duration::ZERO),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Touches the heartbeat file in the watcher's state folder.
pub fn touch_heartbeat(state: &Path) -> io::Result<()> {
    let path = state.join("heartbeat");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.set_modified(SystemTime::now())
}

/// Writes a sentinel of `kind` into a Layer's control folder and returns its name.
pub fn write_sentinel(control: &Path, kind: SentinelKind) -> io::Result<String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let name = format!(
        "{SENTINEL_PREFIX}{}.{}.{}.{nanos}",
        kind.as_str(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(control.join(&name))?;
    Ok(name)
}

/// Removes a sentinel file once it has served (its removal is a control-folder event, which
/// the watcher ignores).
pub fn remove_sentinel(control: &Path, name: &str) -> io::Result<()> {
    match std::fs::remove_file(control.join(name)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Waits until the watcher has routed the sentinel `name` into `pending_file`, reading from
/// byte `from`. Returns the records before it, the routed sentinel, and the offset just past
/// it; None if it wasn't routed by `deadline`. Polls the file: the wait is at most a
/// checkpoint's 200 ms and the file is in the page cache.
pub fn wait_routed(
    pending_file: &Path,
    from: u64,
    name: &str,
    deadline: Instant,
) -> io::Result<Option<(Vec<Record>, Sentinel, u64)>> {
    let mut offset = from;
    let mut before = Vec::new();
    loop {
        let (records, next) = pending::read_from_with_ends(pending_file, offset)?;
        for (record, end) in records {
            match record {
                Record::Sentinel(s) if s.name == name => return Ok(Some((before, s, end))),
                other => before.push(other),
            }
        }
        offset = next;
        if Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// The checkpoint's view of a Layer's watcher coverage (vcs.md section 7, "Coverage").
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum Coverage {
    /// Not covered: the next checkpoint scans, framed by sentinels.
    #[default]
    Uncovered,
    /// The opening sentinel was routed; the scan is in progress.
    Opened { generation: u64, kept_since: String },
    /// Both sentinels were routed in one generation and keep-epoch.
    Covered { generation: u64, kept_since: String },
}

impl Coverage {
    /// The state after a sentinel was routed.
    pub fn routed(self, sentinel: &Sentinel) -> Self {
        let Some(kept) = sentinel.kept_since.clone() else {
            return Self::Uncovered;
        };
        let same = |generation: u64, kept_since: &str| {
            sentinel.generation == generation && kept == kept_since
        };
        match (sentinel.kind, self) {
            (SentinelKind::Open, _) => Self::Opened {
                generation: sentinel.generation,
                kept_since: kept,
            },
            (
                SentinelKind::Close,
                Self::Opened {
                    generation,
                    kept_since,
                },
            ) if same(generation, &kept_since) => Self::Covered {
                generation,
                kept_since,
            },
            (
                SentinelKind::Check,
                Self::Covered {
                    generation,
                    kept_since,
                },
            ) if same(generation, &kept_since) => Self::Covered {
                generation,
                kept_since,
            },
            _ => Self::Uncovered,
        }
    }

    /// The state after a sentinel was not routed in time: coverage can't be vouched for.
    pub fn timed_out(self) -> Self {
        Self::Uncovered
    }

    pub fn is_covered(&self) -> bool {
        matches!(self, Self::Covered { .. })
    }
}

/// What a Layer's watcher source keeps between checkpoints, in its control folder.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
struct SourceState {
    coverage: Coverage,
    /// How far into the pending file the last committed read got, and which file that was
    /// (device and inode), so a pending file that was replaced or compacted is read from its
    /// start again rather than from a wrong offset.
    offset: u64,
    file: Option<(u64, u64)>,
}

#[cfg(unix)]
fn file_identity(path: &Path) -> io::Result<Option<(u64, u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some((m.dev(), m.ino(), m.len()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn file_identity(path: &Path) -> io::Result<Option<(u64, u64, u64)>> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some((0, 0, m.len()))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The [ChangeSource] a Linux checkpoint reads: the Layer's pending file, vouched for by a
/// check sentinel. Call it holding the Layer's save lock, so no one else drains the pending
/// file meanwhile.
///
/// A read of a covered Layer writes a check sentinel and waits up to the budget for it to be
/// routed: then every record appended before it is the change set (`h` records come back as
/// paths). An uncovered Layer, or a sentinel not routed in time, reads `Unbounded`: the
/// checkpoint finishes with a scan framed by [WatcherSource::open] and [WatcherSource::close],
/// which re-covers the Layer.
#[derive(Debug)]
pub struct WatcherSource {
    control: PathBuf,
    pending: PathBuf,
    state_file: PathBuf,
    uncommitted: Option<SourceState>,
}

impl WatcherSource {
    /// The source for a Layer whose control folder is `control` and pending file `pending`.
    pub fn new(control: &Path, pending: &Path) -> Self {
        Self {
            control: control.to_path_buf(),
            pending: pending.to_path_buf(),
            state_file: control.join("watcher-source.json"),
            uncommitted: None,
        }
    }

    fn load(&self) -> io::Result<SourceState> {
        match std::fs::read(&self.state_file) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(SourceState::default()),
            Err(error) => Err(error),
        }
    }

    fn save(&self, state: &SourceState) -> io::Result<()> {
        let bytes = serde_json::to_vec(state).map_err(io::Error::other)?;
        javelin_os::write_atomic(&self.state_file, &bytes, false)
    }

    /// Where reading resumes: the saved offset if the pending file is still the one it was
    /// taken in, else its start.
    fn start(&self, state: &SourceState) -> io::Result<u64> {
        let now = file_identity(&self.pending)?;
        Ok(match (state.file, now) {
            (Some((dev, ino)), Some((d, i, len)))
                if dev == d && ino == i && state.offset <= len =>
            {
                state.offset
            }
            _ => 0,
        })
    }

    pub fn coverage(&self) -> io::Result<Coverage> {
        Ok(self.load()?.coverage)
    }

    fn sentinel(
        &mut self,
        kind: SentinelKind,
        budget: Duration,
    ) -> io::Result<Option<(Vec<Record>, Sentinel, u64)>> {
        let deadline = Instant::now() + budget;
        let state = self.load()?;
        let from = self.start(&state)?;
        let name = write_sentinel(&self.control, kind)?;
        let routed = wait_routed(&self.pending, from, &name, deadline);
        remove_sentinel(&self.control, &name)?;
        routed
    }

    fn settle(&mut self, routed: Option<(Vec<Record>, Sentinel, u64)>) -> io::Result<Coverage> {
        let mut state = self.load()?;
        state.coverage = match &routed {
            Some((_, sentinel, _)) => state.coverage.routed(sentinel),
            None => state.coverage.timed_out(),
        };
        self.save(&state)?;
        Ok(state.coverage)
    }

    /// Before a covering scan: writes the opening sentinel and waits for it. From its routing
    /// on, the watcher keeps the Layer's events. Returns the coverage state after.
    pub fn open(&mut self, budget: Duration) -> io::Result<Coverage> {
        let routed = self.sentinel(SentinelKind::Open, budget)?;
        self.settle(routed)
    }

    /// After the covering scan: writes the closing sentinel and waits for it. The Layer is
    /// covered if it was routed in the opening sentinel's generation and keep-epoch. The
    /// records kept meanwhile are returned for the checkpoint to reconcile (they may repeat
    /// what the scan saw), and count as read: the next [ChangeSource::read] starts after them.
    pub fn close(&mut self, budget: Duration) -> io::Result<(Coverage, Vec<Record>)> {
        let routed = self.sentinel(SentinelKind::Close, budget)?;
        let records = routed
            .as_ref()
            .map(|(r, _, _)| r.clone())
            .unwrap_or_default();
        let end = routed.as_ref().map(|(_, _, end)| *end);
        let coverage = self.settle(routed)?;
        if let Some(end) = end {
            let mut state = self.load()?;
            state.offset = end;
            state.file = file_identity(&self.pending)?.map(|(d, i, _)| (d, i));
            self.save(&state)?;
        }
        Ok((coverage, records))
    }
}

impl ChangeSource for WatcherSource {
    fn read(&mut self, budget: Duration) -> io::Result<JournalRead> {
        let unbounded = |reason: &str| JournalRead {
            paths: Vec::new(),
            rescan: Vec::new(),
            coverage: JournalCoverage::Unbounded {
                reason: reason.to_owned(),
            },
        };
        let state = self.load()?;
        if !state.coverage.is_covered() {
            self.uncommitted = None;
            return Ok(unbounded(
                "the watcher has not covered this Layer since its last restart",
            ));
        }
        let routed = self.sentinel(SentinelKind::Check, budget)?;
        let after = self.settle(routed.clone())?;
        let Some((records, _, end)) = routed.filter(|_| after.is_covered()) else {
            self.uncommitted = None;
            return Ok(unbounded(
                "the watcher did not route the check sentinel in time, or restarted",
            ));
        };
        let mut read = JournalRead {
            paths: Vec::new(),
            rescan: Vec::new(),
            coverage: JournalCoverage::Clean,
        };
        for record in records {
            match record {
                Record::Path(p) | Record::Hash(p) => read.paths.push(p),
                Record::Rescan(p) => read.rescan.push(p),
                Record::Unbounded(reason) => read.coverage = JournalCoverage::Unbounded { reason },
                Record::Sentinel(_) => {}
            }
        }
        if read.coverage == JournalCoverage::Clean && !read.rescan.is_empty() {
            read.coverage = JournalCoverage::Bounded;
        }
        let mut next = self.load()?;
        next.offset = end;
        next.file = file_identity(&self.pending)?.map(|(d, i, _)| (d, i));
        self.uncommitted = Some(next);
        Ok(read)
    }

    fn commit(&mut self) -> io::Result<()> {
        match self.uncommitted.take() {
            Some(state) => {
                let mut current = self.load()?;
                current.offset = state.offset;
                current.file = state.file;
                self.save(&current)
            }
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct FakeResolver {
        paths: HashMap<FileHandle, Resolved>,
        calls: usize,
    }

    impl FakeResolver {
        fn set(&mut self, handle: &FileHandle, path: &str) {
            self.paths
                .insert(handle.clone(), Resolved::Path(path.into()));
        }
    }

    impl HandleResolver for FakeResolver {
        fn resolve(&mut self, handle: &FileHandle) -> Resolved {
            self.calls += 1;
            self.paths
                .get(handle)
                .cloned()
                .unwrap_or_else(|| Resolved::Unresolvable("unknown handle".into()))
        }
    }

    #[derive(Default)]
    struct Counter(u64);

    impl Generations for Counter {
        fn next(&mut self) -> io::Result<u64> {
            self.0 += 1;
            Ok(self.0)
        }
    }

    fn handle(n: u8) -> FileHandle {
        FileHandle::new([9; 8], 1, &[n; 8])
    }

    fn entry(m: u64, dir: &FileHandle, name: &str) -> WatchEvent {
        WatchEvent::Entry {
            mask: m,
            dir: dir.clone(),
            name: name.into(),
        }
    }

    fn layer(name: &str) -> WatchedLayer {
        WatchedLayer {
            layer: LayerId::generate().unwrap(),
            folder: format!("/jv/layers/{name}").into(),
            control: format!("/jv/control/{name}").into(),
            pending: format!("/jv/control/{name}/pending").into(),
        }
    }

    /// A router with Layer a (folder handle 1, control handle 2) already covered.
    fn covered() -> (Router, FakeResolver, Counter, WatchedLayer) {
        let a = layer("a");
        let mut router = Router::new(1, vec!["/jv/store".into(), "/jv/trash".into()]);
        router.set_layers(vec![a.clone()]);
        let mut resolver = FakeResolver::default();
        resolver.set(&handle(1), "/jv/layers/a");
        resolver.set(&handle(2), "/jv/control/a");
        let mut gens = Counter(1);
        let batch = router
            .route(
                &[entry(mask::CREATE, &handle(2), "sentinel.open.1")],
                &mut resolver,
                &mut gens,
            )
            .unwrap();
        assert_eq!(batch.appends[&a.pending].len(), 1);
        assert_eq!(router.kept_since(a.layer), Some("sentinel.open.1"));
        (router, resolver, gens, a)
    }

    fn records(batch: &Batch, l: &WatchedLayer) -> Vec<Record> {
        batch.appends.get(&l.pending).cloned().unwrap_or_default()
    }

    #[test]
    fn every_kind_of_change_is_routed_with_its_name_resolved_once_per_folder() {
        let (mut router, mut resolver, mut gens, a) = covered();
        resolver.set(&handle(3), "/jv/layers/a/src");
        let calls = resolver.calls;
        let events = [
            entry(mask::CREATE, &handle(1), "new.rs"),
            entry(mask::MODIFY, &handle(3), "lib.rs"),
            entry(mask::ATTRIB, &handle(3), "lib.rs"),
            entry(mask::DELETE, &handle(3), "old.rs"),
            entry(mask::CREATE | mask::ONDIR, &handle(1), "dir"),
            entry(mask::DELETE | mask::ONDIR, &handle(3), "gone"),
            entry(mask::ATTRIB | mask::ONDIR, &handle(3), "."),
        ];
        let batch = router.route(&events, &mut resolver, &mut gens).unwrap();
        assert_eq!(
            records(&batch, &a),
            [
                Record::Path("/jv/layers/a/new.rs".into()),
                Record::Path("/jv/layers/a/src/lib.rs".into()),
                Record::Path("/jv/layers/a/src/lib.rs".into()),
                Record::Path("/jv/layers/a/src/old.rs".into()),
                Record::Path("/jv/layers/a/dir".into()),
                Record::Rescan("/jv/layers/a/src/gone".into()),
                Record::Path("/jv/layers/a/src".into()),
            ]
        );
        // Handles 1 and 3 are each resolved once, then served from the cache.
        assert_eq!(resolver.calls - calls, 2);
    }

    #[test]
    fn each_layer_gets_only_its_own_paths_and_the_rest_is_dropped() {
        let (mut router, mut resolver, mut gens, a) = covered();
        let b = layer("b");
        router.set_layers(vec![a.clone(), b.clone()]);
        assert_eq!(
            router.kept_since(a.layer),
            Some("sentinel.open.1"),
            "a stays covered"
        );
        resolver.set(&handle(4), "/jv/layers/b");
        resolver.set(&handle(5), "/jv/store/objects");
        resolver.set(&handle(6), "/home/someone");
        let events = [
            entry(mask::MODIFY, &handle(1), "a.txt"),
            entry(mask::MODIFY, &handle(4), "b.txt"),
            entry(mask::MODIFY, &handle(5), "blob"),
            entry(mask::MODIFY, &handle(6), "notes"),
            entry(mask::MODIFY, &handle(2), "pending"),
        ];
        let batch = router.route(&events, &mut resolver, &mut gens).unwrap();
        assert_eq!(
            records(&batch, &a),
            [Record::Path("/jv/layers/a/a.txt".into())]
        );
        // b has not routed an opening sentinel, so its events are dropped, not kept.
        assert!(records(&batch, &b).is_empty());
        let stats = router.stats();
        assert_eq!(
            (
                stats.dropped_uncovered,
                stats.dropped_prefix,
                stats.dropped_outside
            ),
            (1, 1, 1)
        );
    }

    #[test]
    fn a_folder_move_reconciles_both_places_and_forgets_cached_paths_under_the_old_one() {
        let (mut router, mut resolver, mut gens, a) = covered();
        resolver.set(&handle(3), "/jv/layers/a/src");
        resolver.set(&handle(7), "/jv/layers/a/src/deep");
        router
            .route(
                &[
                    entry(mask::MODIFY, &handle(7), "x"),
                    entry(mask::MODIFY, &handle(1), "y"),
                ],
                &mut resolver,
                &mut gens,
            )
            .unwrap();
        // src moves to lib; afterwards the kernel resolves deep's handle to its new place.
        resolver.set(&handle(7), "/jv/layers/a/lib/deep");
        let calls = resolver.calls;
        let events = [
            WatchEvent::Rename {
                mask: mask::RENAME | mask::ONDIR,
                from_dir: handle(1),
                from_name: "src".into(),
                to_dir: handle(1),
                to_name: "lib".into(),
            },
            entry(mask::MODIFY, &handle(7), "x"),
            WatchEvent::Rename {
                mask: mask::RENAME,
                from_dir: handle(1),
                from_name: "a.txt".into(),
                to_dir: handle(1),
                to_name: "b.txt".into(),
            },
        ];
        let batch = router.route(&events, &mut resolver, &mut gens).unwrap();
        assert_eq!(
            records(&batch, &a),
            [
                Record::Rescan("/jv/layers/a/src".into()),
                Record::Rescan("/jv/layers/a/lib".into()),
                Record::Path("/jv/layers/a/lib/deep/x".into()),
                Record::Path("/jv/layers/a/a.txt".into()),
                Record::Path("/jv/layers/a/b.txt".into()),
            ]
        );
        assert_eq!(
            resolver.calls - calls,
            1,
            "deep's stale cache entry was dropped and re-resolved"
        );
    }

    #[test]
    fn a_stale_handle_is_dropped_and_an_unresolvable_one_starts_a_new_generation() {
        let (mut router, mut resolver, mut gens, a) = covered();
        resolver.paths.insert(handle(8), Resolved::Stale);
        let batch = router
            .route(
                &[entry(mask::MODIFY, &handle(8), "x")],
                &mut resolver,
                &mut gens,
            )
            .unwrap();
        assert!(records(&batch, &a).is_empty());
        assert_eq!((router.generation(), router.stats().stale), (1, 1));
        assert!(
            router.kept_since(a.layer).is_some(),
            "a stale handle keeps coverage"
        );

        let batch = router
            .route(
                &[
                    entry(mask::MODIFY, &handle(99), "x"),
                    entry(mask::MODIFY, &handle(1), "after"),
                ],
                &mut resolver,
                &mut gens,
            )
            .unwrap();
        assert_eq!(router.generation(), 2);
        assert_eq!(router.kept_since(a.layer), None);
        assert!(
            records(&batch, &a).is_empty(),
            "uncovered again: events dropped"
        );
    }

    #[test]
    fn an_overflow_ends_coverage_for_every_layer_and_empties_the_cache() {
        let (mut router, mut resolver, mut gens, a) = covered();
        let b = layer("b");
        router.set_layers(vec![a.clone(), b.clone()]);
        resolver.set(&handle(4), "/jv/control/b");
        router
            .route(
                &[entry(mask::CREATE, &handle(4), "sentinel.open.2")],
                &mut resolver,
                &mut gens,
            )
            .unwrap();
        assert!(router.kept_since(b.layer).is_some());
        let calls = resolver.calls;
        let batch = router
            .route(
                &[WatchEvent::Overflow, entry(mask::MODIFY, &handle(1), "x")],
                &mut resolver,
                &mut gens,
            )
            .unwrap();
        assert!(records(&batch, &a).is_empty());
        assert_eq!(
            (router.kept_since(a.layer), router.kept_since(b.layer)),
            (None, None)
        );
        assert_eq!(router.generation(), 2);
        assert_eq!(resolver.calls - calls, 1, "the cache was emptied");
        assert_eq!(router.stats().overflows, 1);
    }

    fn sentinel(kind: SentinelKind, generation: u64, kept: Option<&str>) -> Sentinel {
        Sentinel {
            kind,
            name: format!("sentinel.{}.x", kind.as_str()),
            generation,
            kept_since: kept.map(str::to_owned),
        }
    }

    #[test]
    fn coverage_needs_both_sentinels_in_one_generation_and_keep_epoch() {
        use SentinelKind::*;
        let open = Coverage::Uncovered.routed(&sentinel(Open, 3, Some("o1")));
        let covered = open.clone().routed(&sentinel(Close, 3, Some("o1")));
        assert!(covered.is_covered());
        assert!(
            covered
                .clone()
                .routed(&sentinel(Check, 3, Some("o1")))
                .is_covered()
        );
        // A restart or overflow between the sentinels: another generation.
        assert!(!open.clone().routed(&sentinel(Close, 4, None)).is_covered());
        assert!(
            !open
                .clone()
                .routed(&sentinel(Close, 4, Some("o1")))
                .is_covered()
        );
        // The Layer left the watcher and came back: another keep-epoch.
        assert!(!open.routed(&sentinel(Close, 3, Some("o2"))).is_covered());
        assert!(
            !covered
                .clone()
                .routed(&sentinel(Check, 4, Some("o1")))
                .is_covered()
        );
        assert!(!covered.clone().timed_out().is_covered());
        assert!(
            !Coverage::Uncovered
                .routed(&sentinel(Check, 3, Some("o1")))
                .is_covered()
        );
        assert!(
            !Coverage::Uncovered
                .routed(&sentinel(Close, 3, Some("o1")))
                .is_covered()
        );
    }

    #[test]
    fn sentinels_carry_generation_and_keep_epoch_through_the_router() {
        let (mut router, mut resolver, mut gens, a) = covered();
        let mut state = Coverage::Uncovered.routed(&Sentinel {
            kind: SentinelKind::Open,
            name: "sentinel.open.1".into(),
            generation: 1,
            kept_since: Some("sentinel.open.1".into()),
        });
        let mut route = |router: &mut Router, events: &[WatchEvent]| -> Vec<Sentinel> {
            let batch = router.route(events, &mut resolver, &mut gens).unwrap();
            records(&batch, &a)
                .into_iter()
                .filter_map(|r| match r {
                    Record::Sentinel(s) => Some(s),
                    _ => None,
                })
                .collect()
        };
        let close = route(
            &mut router,
            &[entry(mask::CREATE, &handle(2), "sentinel.close.1")],
        );
        state = state.routed(&close[0]);
        assert!(state.is_covered());
        // Not a sentinel creation: ignored.
        assert!(
            route(
                &mut router,
                &[entry(mask::MODIFY, &handle(2), "sentinel.check.9")]
            )
            .is_empty()
        );
        let check = route(
            &mut router,
            &[entry(mask::CREATE, &handle(2), "sentinel.check.1")],
        );
        assert!(state.clone().routed(&check[0]).is_covered());
        // The Layer hibernates and returns: same generation, new keep-epoch.
        router.set_layers(vec![]);
        router.set_layers(vec![a.clone()]);
        let check = route(
            &mut router,
            &[entry(mask::CREATE, &handle(2), "sentinel.check.2")],
        );
        assert_eq!(check[0].kept_since, None);
        assert!(!state.routed(&check[0]).is_covered());
    }

    #[test]
    fn scan_handles_are_cached_only_if_they_still_resolve_to_their_path() {
        let a = layer("a");
        let mut router = Router::new(1, vec![]);
        router.set_layers(vec![a.clone()]);
        let mut resolver = FakeResolver::default();
        resolver.set(&handle(1), "/jv/layers/a");
        resolver.set(&handle(3), "/jv/layers/a/moved-since");
        let cached = router.add_handles(
            vec![
                (handle(1), "/jv/layers/a".into()),
                (handle(3), "/jv/layers/a/src".into()),
            ],
            &mut resolver,
        );
        assert_eq!(cached, 1);
        assert_eq!(router.stats().cached, 1);
        // Hibernation frees the Layer's handle entries.
        router.set_layers(vec![]);
        assert_eq!(router.stats().cached, 0);
    }

    #[test]
    fn generations_rise_across_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let mut gens = GenerationFile::open(dir.path()).unwrap();
        assert_eq!(gens.current().unwrap(), 0);
        assert_eq!(gens.next().unwrap(), 1);
        assert_eq!(gens.next().unwrap(), 2);
        let mut reopened = GenerationFile::open(dir.path()).unwrap();
        assert_eq!(reopened.next().unwrap(), 3);
    }

    #[test]
    fn the_heartbeat_ages_until_touched() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(heartbeat_age(dir.path()).unwrap(), None);
        touch_heartbeat(dir.path()).unwrap();
        let path = dir.path().join("heartbeat");
        let old = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(heartbeat_age(dir.path()).unwrap().unwrap() >= Duration::from_secs(60));
        touch_heartbeat(dir.path()).unwrap();
        assert!(heartbeat_age(dir.path()).unwrap().unwrap() < Duration::from_secs(60));
    }

    #[test]
    fn wait_routed_finds_the_sentinel_and_what_came_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pending");
        let s = sentinel(SentinelKind::Check, 2, Some("o"));
        pending::append(
            &file,
            &[Record::Path("/l/a".into()), Record::Sentinel(s.clone())],
        )
        .unwrap();
        pending::append(&file, &[Record::Path("/l/after".into())]).unwrap();
        let (before, found, end) = wait_routed(&file, 0, &s.name, Instant::now())
            .unwrap()
            .unwrap();
        assert_eq!((before, found), (vec![Record::Path("/l/a".into())], s));
        let (rest, _) = pending::read_from(&file, end).unwrap();
        assert_eq!(rest, [Record::Path("/l/after".into())]);
        assert_eq!(
            wait_routed(&file, 0, "sentinel.check.absent", Instant::now()).unwrap(),
            None
        );
    }
}
