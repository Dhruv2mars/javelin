//! Reconcile: compare a Layer's folder (or part of it) with what the Layer holds, and save
//! what changed (vcs.md section 7, "Full scans", and section 8, "Save").
//!
//! A scan reads metadata only. It skips ignored folders that hold no base path, always checks
//! every base path, and hashes a file only when its size, mtime, ctime or inode changed, or
//! when its recorded stat was within 2 s of being written down. Hashing is a snapshot (see
//! `snapshot`), so a concurrent writer can't make a save torn. Then, per change: guards, the
//! save to the sink, and only after it the index entry (bytes before pointer). Deletions are
//! inferred only inside the caller's scope, so a sparse Layer's unmaterialized paths are "not
//! on disk", never "deleted".

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    time::Duration,
};

use javelin_model::{ContentId, ErrorCode, Mode, Position, RepoPath};
use serde::Serialize;

use crate::{
    Error, Result,
    base::BaseIndex,
    hold::{Hold, Holds},
    ignore::{FolderProbe, IgnoreRules, Origin, State},
    index::{IndexEntry, Known, LayerIndex},
    lock::{HOOK_LOCK_WAIT, LockRef, SaveLock, append_pending, mark_dirty},
    on_disk,
    secret::{self, Allowlist, Finding},
    sink::{Change, SaveSink},
    snapshot::{self, READ_WINDOW_NS, Snapshot, Taken},
    stat::{self, Kind, Stat, now_ns},
};

/// The folders of one Layer. Only the Layer runtime decides where they are.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayerDirs {
    /// The folder agents edit.
    pub folder: PathBuf,
    /// The Layer's control folder: index, pending file, save lock, dirty and checkpoint marks.
    pub control: PathBuf,
    /// The Layer's local-only stash: held saves.
    pub stash: PathBuf,
}

/// A file over this size is held until allowed (`--allow-large`).
pub const SIZE_CAP: u64 = 100_000_000;
/// A reconcile adding more than this many files under one new folder is held.
pub const BULK_FILES: usize = 5_000;
/// ...or more than this many bytes.
pub const BULK_BYTES: u64 = 200_000_000;

/// The bulk and size guards' thresholds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Guards {
    pub size_cap: u64,
    pub bulk_files: usize,
    pub bulk_bytes: u64,
}

impl Default for Guards {
    fn default() -> Self {
        Self {
            size_cap: SIZE_CAP,
            bulk_files: BULK_FILES,
            bulk_bytes: BULK_BYTES,
        }
    }
}

/// Per-repo capture settings from the repo config.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub guards: Guards,
    /// Declared warm build folders: ignored outright when new.
    pub warm: Vec<RepoPath>,
    /// Threads for a folder walk.
    pub threads: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            guards: Guards::default(),
            warm: Vec::new(),
            threads: std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
        }
    }
}

/// Which paths deletions may be inferred for (a sparse Layer's recorded scope).
pub type Scope<'a> = &'a (dyn Fn(&RepoPath) -> bool + Sync);

fn everywhere(_: &RepoPath) -> bool {
    true
}

/// Everything capture needs to know about one Layer.
#[derive(Clone, Copy)]
pub struct Layer<'a> {
    pub dirs: &'a LayerDirs,
    pub base: &'a dyn BaseIndex,
    pub settings: &'a Settings,
    pub scope: Scope<'a>,
}

impl<'a> Layer<'a> {
    /// A full Layer: deletions may be inferred anywhere.
    pub fn new(dirs: &'a LayerDirs, base: &'a dyn BaseIndex, settings: &'a Settings) -> Self {
        Self {
            dirs,
            base,
            settings,
            scope: &everywhere,
        }
    }

    pub fn with_scope(self, scope: Scope<'a>) -> Self {
        Self { scope, ..self }
    }
}

/// What a save recorded.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedChange {
    Write,
    Mode,
    Delete,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Saved {
    pub path: RepoPath,
    pub position: Position,
    pub change: SavedChange,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Held {
    pub path: RepoPath,
    pub codes: Vec<ErrorCode>,
}

/// A new path a rule ignored.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct IgnoredPath {
    pub path: RepoPath,
    pub folder: bool,
    pub rule: Option<String>,
    pub origin: Option<Origin>,
}

/// What one capture did.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Report {
    pub saved: Vec<Saved>,
    pub held: Vec<Held>,
    /// Holds dropped without a save: the path is ignored now, removed, or back to its saved
    /// content.
    pub settled: Vec<RepoPath>,
    pub ignored: Vec<IgnoredPath>,
    /// Paths that kept changing while being read; they keep their last saved state and are
    /// read again next time.
    pub uncertain: Vec<RepoPath>,
    /// Paths written too recently to read without a clone or an exclusive open (see
    /// `snapshot`); they keep their last saved state and are read again from `settles_at`.
    pub unsettled: Vec<RepoPath>,
    /// When every unsettled path can be read, nanoseconds since the epoch.
    pub settles_at: Option<i64>,
    /// Entries capture can't represent: names that aren't valid repo paths, sockets, devices.
    pub unsupported: Vec<String>,
    /// A hook met folders it may not walk; the Layer was marked dirty for the checkpoint.
    pub folders_left: bool,
    pub stats: usize,
    pub hashed: usize,
}

impl Report {
    fn merge(&mut self, other: Report) {
        self.saved.extend(other.saved);
        self.held.extend(other.held);
        self.settled.extend(other.settled);
        self.ignored.extend(other.ignored);
        self.uncertain.extend(other.uncertain);
        self.unsettled.extend(other.unsettled);
        self.settles_at = self.settles_at.max(other.settles_at);
        self.unsupported.extend(other.unsupported);
        self.folders_left |= other.folders_left;
        self.stats += other.stats;
        self.hashed += other.hashed;
    }

    /// Paths seen but not read: they keep their last saved state, so the change they hold is
    /// still to be saved. Empty when the capture is complete.
    pub fn unread(&self) -> Vec<RepoPath> {
        let paths: BTreeSet<RepoPath> = self
            .unsettled
            .iter()
            .chain(&self.uncertain)
            .cloned()
            .collect();
        paths.into_iter().collect()
    }

    /// How many new paths the default rules (not the repo's) ignored.
    pub fn ignored_by_default(&self) -> usize {
        self.ignored
            .iter()
            .filter(|ignored| ignored.origin == Some(Origin::Default))
            .count()
    }
}

pub(crate) enum Target<'t> {
    All,
    Paths(&'t [RepoPath]),
}

/// A changed file waiting for its guards and its save.
struct Candidate {
    path: RepoPath,
    /// A held folder or a key/cert name said hold.
    ambiguous: bool,
    previous: Option<(ContentId, Mode)>,
    snap: Snapshot,
    findings: Vec<Finding>,
}

#[derive(Default)]
struct Gathered {
    seen: Vec<RepoPath>,
    seen_present: usize,
    holds_seen: Vec<RepoPath>,
    changed: Vec<Candidate>,
    refreshed: Vec<(RepoPath, IndexEntry)>,
    hold_refresh: Vec<(RepoPath, Stat, bool)>,
    settle: Vec<RepoPath>,
    report: Report,
}

impl Gathered {
    fn merge(&mut self, other: Gathered) {
        self.seen.extend(other.seen);
        self.seen_present += other.seen_present;
        self.holds_seen.extend(other.holds_seen);
        self.changed.extend(other.changed);
        self.refreshed.extend(other.refreshed);
        self.hold_refresh.extend(other.hold_refresh);
        self.settle.extend(other.settle);
        self.report.merge(other.report);
    }
}

/// Read-only state shared by the walk's threads.
struct Ctx<'s> {
    folder: &'s Path,
    control: &'s Path,
    stash: &'s Path,
    scratch: PathBuf,
    base: &'s dyn BaseIndex,
    index: &'s LayerIndex,
    holds: &'s Holds,
    rules: &'s IgnoreRules,
    allow: &'s Allowlist,
    cap: u64,
    /// The reconcile's start: a stat is trusted only if settled 2 s before it.
    now: i64,
    threads: usize,
}

/// The Layer's current content at a path: (content, mode, size), the stat that vouches for it,
/// whether that stat is trusted, and the index entry if there is one.
type Current = (
    Option<(ContentId, Mode, u64)>,
    Option<Stat>,
    bool,
    Option<IndexEntry>,
);

impl Ctx<'_> {
    fn current(&self, path: &RepoPath) -> Current {
        match self.index.get(path) {
            Some(entry) => {
                let content = match entry.known {
                    Known::Base => self.base.get(path).map(|b| (b.content, b.mode, b.size)),
                    Known::Present {
                        content,
                        mode,
                        size,
                    } => Some((content, mode, size)),
                    Known::Deleted => None,
                };
                (content, entry.stat, entry.trusted, Some(*entry))
            }
            None => match self.base.get(path) {
                Some(base) => (
                    Some((base.content, base.mode, base.size)),
                    base.stat,
                    base.stat
                        .is_some_and(|s| s.settled_at(self.base.stats_recorded_at())),
                    None,
                ),
                None => (None, None, false, None),
            },
        }
    }

    fn present(&self, path: &RepoPath) -> bool {
        match self.index.get(path) {
            Some(entry) => match entry.known {
                Known::Base => self.base.get(path).is_some(),
                Known::Present { .. } => true,
                Known::Deleted => false,
            },
            None => self.base.get(path).is_some(),
        }
    }

    /// The state a folder hands its entries. Folder holds apply only to new folders: a dist/
    /// the base already has isn't ambiguous.
    fn enter(&self, state: State, folder: &RepoPath) -> (State, bool) {
        let tracked = self.base.holds_under(folder);
        match self
            .rules
            .step(state, folder, true, &FolderProbe(self.folder))
        {
            State::Ignore(rule) if !tracked => (State::Ignore(rule), false),
            State::Hold(_) if tracked => (state, true),
            next => (next, true),
        }
    }

    fn ignored(&self, path: &RepoPath, folder: bool, state: State) -> crate::scan::IgnoredPath {
        let verdict = self.rules.verdict(state);
        IgnoredPath {
            path: path.clone(),
            folder,
            rule: verdict.rule,
            origin: verdict.origin,
        }
    }

    fn visit_file(
        &self,
        path: RepoPath,
        stat: Stat,
        state: State,
        acc: &mut Gathered,
    ) -> io::Result<()> {
        acc.report.stats += 1;
        let mut ambiguous = false;
        if self.base.get(&path).is_none() {
            match self
                .rules
                .step(state, &path, false, &FolderProbe(self.folder))
            {
                ignored @ State::Ignore(_) => {
                    acc.report.ignored.push(self.ignored(&path, false, ignored));
                    if self.holds.get(&path).is_some() {
                        acc.settle.push(path);
                    }
                    return Ok(());
                }
                State::Hold(_) => ambiguous = true,
                State::Capture => {}
            }
        }
        let (current, known_stat, trusted, entry) = self.current(&path);
        let hold = self.holds.get(&path);
        let seen = |acc: &mut Gathered, path: &RepoPath| {
            acc.seen.push(path.clone());
            if current.is_some() {
                acc.seen_present += 1;
            }
            if hold.is_some() {
                acc.holds_seen.push(path.clone());
            }
        };
        let unchanged = match hold {
            Some(hold) => hold.stat == Some(stat) && hold.trusted,
            None => current.is_some() && known_stat == Some(stat) && trusted,
        };
        if unchanged {
            seen(acc, &path);
            return Ok(());
        }
        let full = on_disk(self.folder, &path);
        let snap = match snapshot::take(&full, &self.scratch, current.map(|c| c.1))? {
            Taken::Snap(snap) => snap,
            Taken::Gone => return Ok(()),
            Taken::NotFile | Taken::Unstable => {
                // It changed under the reader: keep its last saved state, read it next time.
                seen(acc, &path);
                acc.report.uncertain.push(path);
                return Ok(());
            }
            Taken::Unsettled { at } => {
                seen(acc, &path);
                acc.report.unsettled.push(path);
                acc.report.settles_at = acc.report.settles_at.max(Some(at));
                return Ok(());
            }
        };
        seen(acc, &path);
        acc.report.hashed += 1;
        let trusted_now = snap.stat.settled_at(self.now);
        if current.is_some_and(|(content, mode, _)| content == snap.content && mode == snap.mode) {
            if hold.is_some() {
                acc.settle.push(path.clone());
            }
            if known_stat != Some(snap.stat) || trusted != trusted_now {
                let refreshed = IndexEntry {
                    known: entry.map_or(Known::Base, |entry| entry.known),
                    stat: Some(snap.stat),
                    trusted: trusted_now,
                    position: entry.and_then(|entry| entry.position),
                };
                acc.refreshed.push((path, refreshed));
            }
            return Ok(());
        }
        if hold.is_some_and(|hold| hold.content == snap.content && hold.mode == snap.mode) {
            acc.hold_refresh.push((path, snap.stat, trusted_now));
            return Ok(());
        }
        let findings = if snap.size <= self.cap
            && snap.mode != Mode::Symlink
            && !self.allow.allows_path(&path)
        {
            secret::check(&snap.bytes()?)
        } else {
            Vec::new()
        };
        acc.changed.push(Candidate {
            path,
            ambiguous,
            previous: current.map(|(content, mode, _)| (content, mode)),
            snap,
            findings,
        });
        Ok(())
    }

    /// Lists one folder: files are visited, subfolders returned for the queue.
    fn list(
        &self,
        dir: Option<&RepoPath>,
        state: State,
        acc: &mut Gathered,
        subdirs: &mut Vec<(Option<RepoPath>, State)>,
    ) -> io::Result<()> {
        let full = match dir {
            Some(dir) => on_disk(self.folder, dir),
            None => self.folder.to_path_buf(),
        };
        let entries = match fs::read_dir(&full) {
            Ok(entries) => entries,
            // Removed after its parent was listed: nothing in it to capture.
            Err(error)
                if dir.is_some()
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                acc.report
                    .unsupported
                    .push(entry.path().display().to_string());
                continue;
            };
            if name.eq_ignore_ascii_case(".javelin") {
                continue;
            }
            let entry_path = entry.path();
            if entry_path == self.control || entry_path == self.stash {
                continue;
            }
            let path = match dir {
                Some(dir) => dir.join(name),
                None => RepoPath::parse(name),
            };
            let Ok(path) = path else {
                acc.report
                    .unsupported
                    .push(entry_path.display().to_string());
                continue;
            };
            let kind = match entry.file_type() {
                Ok(kind) => Kind::of(kind),
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            match kind {
                Kind::Dir => match self.enter(state, &path) {
                    (next, true) => subdirs.push((Some(path), next)),
                    (ignored, false) => acc.report.ignored.push(self.ignored(&path, true, ignored)),
                },
                Kind::File | Kind::Symlink => {
                    let stat = match stat::of_entry(&entry) {
                        Ok(stat) => stat,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    };
                    self.visit_file(path, stat, state, acc)?;
                }
                Kind::Other => acc.report.unsupported.push(path.to_string()),
            }
        }
        Ok(())
    }

    /// Walks folders on a small thread pool: a walk is bound by per-entry syscall latency, not
    /// CPU, so listing in parallel cuts a 100k-file scan severalfold.
    fn walk(&self, roots: Vec<(Option<RepoPath>, State)>, acc: &mut Gathered) -> io::Result<()> {
        struct Queue {
            pending: Vec<(Option<RepoPath>, State)>,
            busy: usize,
            error: Option<io::Error>,
        }
        let queue = Mutex::new(Queue {
            pending: roots,
            busy: 0,
            error: None,
        });
        let ready = Condvar::new();
        let results: Vec<Gathered> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..self.threads.max(1))
                .map(|_| {
                    scope.spawn(|| {
                        let mut acc = Gathered::default();
                        loop {
                            let (dir, state) = {
                                let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                                loop {
                                    if q.error.is_some() {
                                        return acc;
                                    }
                                    if let Some(next) = q.pending.pop() {
                                        q.busy += 1;
                                        break next;
                                    }
                                    if q.busy == 0 {
                                        return acc;
                                    }
                                    q = ready.wait(q).unwrap_or_else(|e| e.into_inner());
                                }
                            };
                            let mut subdirs = Vec::new();
                            let result = self.list(dir.as_ref(), state, &mut acc, &mut subdirs);
                            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
                            q.busy -= 1;
                            match result {
                                Ok(()) => q.pending.append(&mut subdirs),
                                Err(error) => {
                                    q.error.get_or_insert(error);
                                }
                            }
                            ready.notify_all();
                        }
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap_or_default())
                .collect()
        });
        if let Some(error) = queue.into_inner().unwrap_or_else(|e| e.into_inner()).error {
            return Err(error);
        }
        for result in results {
            acc.merge(result);
        }
        Ok(())
    }

    /// The state a path's parent hands it, deciding each ancestor as a folder on the way, and
    /// the first ancestor that is a new ignored folder, if any: then only a tracked path is
    /// captured there.
    fn parent_state(&self, path: &RepoPath) -> (State, Option<RepoPath>) {
        let mut state = State::Capture;
        for ancestor in path.ancestors() {
            match self.enter(state, &ancestor) {
                (next, true) => state = next,
                (ignored, false) => return (ignored, Some(ancestor)),
            }
        }
        (state, None)
    }
}

/// An open capture session: the save lock, the index, the holds and the rules, loaded once.
pub(crate) struct Session<'a> {
    layer: Layer<'a>,
    pub(crate) lock: LockRef<'a>,
    pub(crate) index: LayerIndex,
    pub(crate) holds: Holds,
    rules: IgnoreRules,
    allow: Allowlist,
    pub(crate) report: Report,
}

impl<'a> Session<'a> {
    pub(crate) fn open(
        layer: Layer<'a>,
        lock: impl Into<LockRef<'a>>,
        sink: &dyn SaveSink,
    ) -> Result<Self> {
        let lock = lock.into();
        let dirs = layer.dirs;
        fs::create_dir_all(&dirs.stash)?;
        Ok(Self {
            index: LayerIndex::open(&dirs.control, sink.tail(&lock))?,
            holds: Holds::load(&dirs.stash)?,
            rules: IgnoreRules::load(&dirs.folder, &layer.settings.warm)?,
            allow: Allowlist::load(&dirs.folder)?,
            layer,
            lock,
            report: Report::default(),
        })
    }

    /// Saves whatever the pending file queued. Hooks pass `walk: false` and leave folders to
    /// the next checkpoint.
    pub(crate) fn drain(&mut self, sink: &mut dyn SaveSink, walk: bool) -> Result<()> {
        let drained = self.lock.take_pending(self.layer.dirs)?;
        if drained.unbounded.is_some() {
            // Coverage was lost somewhere unknown: only a full scan settles it.
            mark_dirty(&self.layer.dirs.control)?;
        }
        let mut paths = drained.paths.clone();
        paths.extend(drained.rescan.iter().cloned());
        if !paths.is_empty() {
            self.reconcile(sink, Target::Paths(&paths), walk)?;
        }
        drained.done()?;
        Ok(())
    }

    /// Drains once more, then makes the holds and the index durable as the rules require.
    pub(crate) fn close(&mut self, sink: &mut dyn SaveSink, walk: bool) -> Result<Report> {
        self.drain(sink, walk)?;
        self.finish()
    }

    /// Makes the holds and the index durable without draining: for a hook, which drains only
    /// what its budget allows.
    pub(crate) fn finish(&mut self) -> Result<Report> {
        self.holds.save()?;
        self.index.write()?;
        Ok(std::mem::take(&mut self.report))
    }

    /// Reads unsettled and uncertain files again, first waiting out the read window of the
    /// unsettled ones, for at most `READ_ROUNDS` more rounds. Scans and finishers wait;
    /// hooks and journal checkpoints don't, they queue (see [`keep_unread`]).
    pub(crate) fn read_again(&mut self, sink: &mut dyn SaveSink, walk: bool) -> Result<()> {
        for _ in 0..READ_ROUNDS {
            if self.report.unsettled.is_empty() && self.report.uncertain.is_empty() {
                break;
            }
            if let Some(at) = self.report.settles_at.take() {
                let wait = at.saturating_sub(now_ns()).clamp(0, READ_WINDOW_NS);
                std::thread::sleep(Duration::from_nanos(wait as u64));
            }
            let rest = self.report.unread();
            self.report.unsettled.clear();
            self.report.uncertain.clear();
            self.reconcile(sink, Target::Paths(&rest), walk)?;
        }
        Ok(())
    }

    /// After a checkpoint through `position` flushed the log: compact a grown index, and drop
    /// stash bytes the log now holds.
    pub(crate) fn checkpointed(&mut self, position: Position) -> Result<()> {
        if self.index.grown() {
            self.index.compact()?;
        }
        self.holds.collect(position)?;
        Ok(())
    }

    pub(crate) fn reconcile(
        &mut self,
        sink: &mut dyn SaveSink,
        target: Target<'_>,
        walk: bool,
    ) -> Result<()> {
        let dirs = self.layer.dirs;
        let ctx = Ctx {
            folder: &dirs.folder,
            control: &dirs.control,
            stash: &dirs.stash,
            scratch: dirs.control.join("snap"),
            base: self.layer.base,
            index: &self.index,
            holds: &self.holds,
            rules: &self.rules,
            allow: &self.allow,
            cap: self.layer.settings.guards.size_cap,
            now: now_ns(),
            threads: self.layer.settings.threads,
        };
        let mut gathered = Gathered::default();
        // Subtrees whose every path was examined: deletions and settled holds are inferred
        // only inside these. `None`: the whole Layer.
        let mut examined: Option<Vec<RepoPath>> = None;
        match target {
            Target::All => ctx.walk(vec![(None, State::Capture)], &mut gathered)?,
            Target::Paths(paths) => {
                let mut roots = Vec::new();
                let mut walks = Vec::new();
                for path in replace_by_non_folder_ancestors(&ctx, paths, walk) {
                    let (parent, ignored_at) = ctx.parent_state(&path);
                    match stat::lstat(&on_disk(ctx.folder, &path)) {
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                            ) =>
                        {
                            roots.push(path);
                        }
                        Err(error) => return Err(error.into()),
                        Ok((Kind::File | Kind::Symlink, stat)) => {
                            if ignored_at.is_none() || ctx.base.get(&path).is_some() {
                                ctx.visit_file(path.clone(), stat, parent, &mut gathered)?;
                            } else {
                                gathered
                                    .report
                                    .ignored
                                    .push(ctx.ignored(&path, false, parent));
                            }
                            roots.push(path);
                        }
                        Ok((Kind::Dir, _)) if walk => {
                            match ctx.enter(parent, &path) {
                                (next, true) => walks.push((Some(path.clone()), next)),
                                (ignored, false) => gathered
                                    .report
                                    .ignored
                                    .push(ctx.ignored(&path, true, ignored)),
                            }
                            roots.push(path);
                        }
                        Ok((Kind::Dir, _)) => gathered.report.folders_left = true,
                        Ok((Kind::Other, _)) => {
                            gathered.report.unsupported.push(path.to_string());
                            roots.push(path);
                        }
                    }
                }
                if !walks.is_empty() {
                    ctx.walk(walks, &mut gathered)?;
                }
                examined = Some(roots);
            }
        }
        let absent = absent(&ctx, &gathered, examined.as_deref(), self.layer.scope);
        let mut settle: BTreeSet<RepoPath> = gathered.settle.drain(..).collect();
        let holds_seen: HashSet<&RepoPath> = gathered.holds_seen.iter().collect();
        for hold in self.holds.list() {
            let inside = match &examined {
                None => true,
                Some(roots) => roots.iter().any(|root| root.contains(&hold.path)),
            };
            if inside && !holds_seen.contains(&hold.path) {
                settle.insert(hold.path.clone());
            }
        }
        drop(holds_seen);
        let result = self.apply(sink, &mut gathered, absent, settle);
        // Whatever was appended before an error still gets its index entries.
        let written = self.index.write();
        self.report.merge(std::mem::take(&mut gathered.report));
        result?;
        written?;
        Ok(())
    }

    fn apply(
        &mut self,
        sink: &mut dyn SaveSink,
        gathered: &mut Gathered,
        absent: Vec<RepoPath>,
        settle: BTreeSet<RepoPath>,
    ) -> Result<()> {
        let report = &mut gathered.report;
        let guards = self.layer.settings.guards;
        let base = self.layer.base;
        let now = now_ns();
        // Paths new to the Layer, grouped by the topmost folder that is new in this Layer.
        let mut groups: BTreeMap<RepoPath, (usize, u64)> = BTreeMap::new();
        let new_folder =
            |path: &RepoPath| path.ancestors().find(|folder| !base.holds_under(folder));
        for candidate in &gathered.changed {
            if candidate.previous.is_none()
                && let Some(folder) = new_folder(&candidate.path)
            {
                let group = groups.entry(folder).or_default();
                group.0 += 1;
                group.1 += candidate.snap.size;
            }
        }
        let bulky: BTreeSet<RepoPath> = groups
            .into_iter()
            .filter(|(folder, (files, bytes))| {
                (*files > guards.bulk_files || *bytes > guards.bulk_bytes)
                    && !self.holds.allowed(folder, ErrorCode::BulkAddSuspected)
            })
            .map(|(folder, _)| folder)
            .collect();

        for path in absent {
            let position = sink.append(&self.lock, &path, Change::Delete)?;
            self.index.record(
                path.clone(),
                IndexEntry {
                    known: Known::Deleted,
                    stat: None,
                    trusted: false,
                    position: Some(position),
                },
            );
            if self.holds.settle(&path).is_some() {
                report.settled.push(path.clone());
            }
            report.saved.push(Saved {
                path,
                position,
                change: SavedChange::Delete,
            });
        }

        let mut changed = std::mem::take(&mut gathered.changed);
        changed.sort_by(|a, b| a.path.cmp(&b.path));
        changed.dedup_by(|later, earlier| later.path == earlier.path);
        for candidate in changed {
            let path = &candidate.path;
            let mut codes = Vec::new();
            if candidate.ambiguous && !self.holds.allowed(path, ErrorCode::AmbiguousPathHeld) {
                codes.push(ErrorCode::AmbiguousPathHeld);
            }
            if candidate.previous.is_none()
                && new_folder(path).is_some_and(|folder| bulky.contains(&folder))
            {
                codes.push(ErrorCode::BulkAddSuspected);
            }
            if candidate.snap.size > guards.size_cap
                && !self.holds.allowed(path, ErrorCode::LargeFileHeld)
            {
                codes.push(ErrorCode::LargeFileHeld);
            }
            let findings: Vec<Finding> = candidate
                .findings
                .into_iter()
                .filter(|f| {
                    !self.allow.allows(&f.fingerprint)
                        && !self.holds.allows_fingerprint(&f.fingerprint)
                })
                .collect();
            if !findings.is_empty() {
                codes.push(ErrorCode::SecretSuspected);
            }
            let trusted = candidate.snap.stat.settled_at(now);
            if !codes.is_empty() {
                codes.sort();
                let hold = Hold {
                    path: path.clone(),
                    codes: codes.clone(),
                    content: candidate.snap.content,
                    mode: candidate.snap.mode,
                    size: candidate.snap.size,
                    findings,
                    since: now,
                    stat: Some(candidate.snap.stat),
                    trusted,
                };
                self.holds.hold(hold, candidate.snap.data)?;
                report.held.push(Held {
                    path: path.clone(),
                    codes,
                });
                continue;
            }
            let bytes = candidate.snap.bytes()?;
            let change = match candidate.previous {
                Some((content, _)) if content == candidate.snap.content => Change::Mode {
                    content,
                    mode: candidate.snap.mode,
                },
                _ => Change::Write {
                    content: candidate.snap.content,
                    mode: candidate.snap.mode,
                    bytes: &bytes,
                },
            };
            let kind = match change {
                Change::Mode { .. } => SavedChange::Mode,
                _ => SavedChange::Write,
            };
            let position = sink.append(&self.lock, path, change)?;
            self.index.record(
                path.clone(),
                IndexEntry {
                    known: Known::Present {
                        content: candidate.snap.content,
                        mode: candidate.snap.mode,
                        size: candidate.snap.size,
                    },
                    stat: Some(candidate.snap.stat),
                    trusted,
                    position: Some(position),
                },
            );
            // A newer save supersedes whatever was held at this path.
            if self.holds.settle(path).is_some() {
                report.settled.push(path.clone());
            }
            report.saved.push(Saved {
                path: path.clone(),
                position,
                change: kind,
            });
        }

        for (path, entry) in gathered.refreshed.drain(..) {
            self.index.record(path, entry);
        }
        for (path, stat, trusted) in gathered.hold_refresh.drain(..) {
            self.holds.refresh(&path, stat, trusted);
        }
        for path in settle {
            if self.holds.settle(&path).is_some() {
                report.settled.push(path);
            }
        }
        self.holds.save()?;
        Ok(())
    }
}

/// A target whose ancestor is no longer a folder (a file or link replaced it, or it is gone)
/// is examined at that ancestor instead, since that is where the Layer changed. Without
/// `walk`, duplicate targets collapse; with it, a target inside another target is dropped.
fn replace_by_non_folder_ancestors(ctx: &Ctx<'_>, paths: &[RepoPath], walk: bool) -> Vec<RepoPath> {
    let mut known_dirs: HashSet<RepoPath> = HashSet::new();
    let mut out = BTreeSet::new();
    for path in paths {
        let mut target = path.clone();
        for ancestor in path.ancestors() {
            if known_dirs.contains(&ancestor) {
                continue;
            }
            match fs::symlink_metadata(on_disk(ctx.folder, &ancestor)) {
                Ok(meta) if meta.is_dir() => {
                    known_dirs.insert(ancestor);
                }
                _ => {
                    target = ancestor;
                    break;
                }
            }
        }
        out.insert(target);
    }
    let mut out: Vec<RepoPath> = out.into_iter().collect();
    if walk {
        let mut kept: Vec<RepoPath> = Vec::with_capacity(out.len());
        for path in out.drain(..) {
            if !kept.iter().any(|root| root.contains(&path)) {
                kept.push(path);
            }
        }
        out = kept;
    }
    out
}

/// Paths the Layer holds that the examined area no longer has, inside the scope.
fn absent(
    ctx: &Ctx<'_>,
    gathered: &Gathered,
    examined: Option<&[RepoPath]>,
    scope: Scope<'_>,
) -> Vec<RepoPath> {
    if examined.is_none() {
        // Every present path was seen exactly once: nothing is gone. The common case, and it
        // spares building a set of every path.
        let mut expected = ctx.base.len();
        for (path, entry) in ctx.index.iter() {
            let in_base = ctx.base.get(path).is_some();
            match entry.known {
                Known::Deleted if in_base => expected -= 1,
                Known::Present { .. } if !in_base => expected += 1,
                Known::Base if !in_base => {}
                _ => {}
            }
        }
        if gathered.seen_present == expected {
            return Vec::new();
        }
    }
    let seen: HashSet<&RepoPath> = gathered.seen.iter().collect();
    let mut out = BTreeSet::new();
    let mut consider = |path: &RepoPath| {
        if !seen.contains(path) && scope(path) && ctx.present(path) {
            out.insert(path.clone());
        }
    };
    match examined {
        None => {
            ctx.base.for_each_under(None, &mut |path, _| consider(path));
            for (path, _) in ctx.index.iter() {
                consider(path);
            }
        }
        Some(roots) => {
            for root in roots {
                ctx.base
                    .for_each_under(Some(root), &mut |path, _| consider(path));
                for (path, _) in ctx.index.under(root) {
                    consider(path);
                }
            }
        }
    }
    out.into_iter().collect()
}

/// Rounds of [`Session::read_again`].
const READ_ROUNDS: usize = 2;

/// Puts the paths a session saw but couldn't read into the pending file, so the next lock
/// taker reads them again; if that can't be done, marks the Layer dirty. Either way their
/// change is never dropped. Run after the session's last drain.
pub(crate) fn keep_unread(dirs: &LayerDirs, unread: &[RepoPath]) -> Result<bool> {
    if unread.is_empty() {
        return Ok(false);
    }
    if !append_pending(dirs, unread, HOOK_LOCK_WAIT)? {
        mark_dirty(&dirs.control)?;
    }
    Ok(true)
}

/// Turns absolute paths into repo paths inside the Layer folder. Paths outside it, inside its
/// control folder or stash, or with names outside the path model are dropped.
pub(crate) fn repo_paths(dirs: &LayerDirs, paths: &[PathBuf]) -> Vec<RepoPath> {
    let canonical = fs::canonicalize(&dirs.folder).ok();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if path.starts_with(&dirs.control) || path.starts_with(&dirs.stash) {
            continue;
        }
        let relative = path.strip_prefix(&dirs.folder).ok().or_else(|| {
            canonical
                .as_ref()
                .and_then(|folder| path.strip_prefix(folder).ok())
        });
        let Some(relative) = relative else { continue };
        let names: Option<Vec<&str>> = relative
            .components()
            .map(|c| c.as_os_str().to_str())
            .collect();
        if let Some(Ok(path)) = names
            .filter(|n| !n.is_empty())
            .map(|names| RepoPath::parse(&names.join("/")))
        {
            out.push(path);
        }
    }
    out
}

/// One stat scan of the whole Layer, saving what changed. Publish, Stack and Update run this
/// first, so nothing a hook or journal missed can pass them.
pub fn scan_layer(layer: Layer<'_>, sink: &mut dyn SaveSink) -> Result<Report> {
    crate::checkpoint::full_scan(layer, sink)
}

/// Releases the holds at `target` (a path, or a folder for everything held below it): each is
/// appended to the log at a new position, and its codes stop applying there.
pub fn release(layer: Layer<'_>, sink: &mut dyn SaveSink, target: &RepoPath) -> Result<Report> {
    let lock = SaveLock::acquire(&layer.dirs.control)?;
    let mut session = Session::open(layer, lock, sink)?;
    let holds = session.holds.under(target);
    if holds.is_empty() {
        return Err(Error::NotHeld(target.to_string()));
    }
    for hold in holds {
        let bytes = session.holds.read_bytes(&hold.content)?;
        let position = sink.append(
            &session.lock,
            &hold.path,
            Change::Write {
                content: hold.content,
                mode: hold.mode,
                bytes: &bytes,
            },
        )?;
        session.index.record(
            hold.path.clone(),
            IndexEntry {
                known: Known::Present {
                    content: hold.content,
                    mode: hold.mode,
                    size: hold.size,
                },
                stat: hold.stat,
                trusted: hold.trusted,
                position: Some(position),
            },
        );
        session.holds.released(&hold.path, target, position);
        session.report.saved.push(Saved {
            path: hold.path,
            position,
            change: SavedChange::Write,
        });
    }
    session.close(sink, true)
}

/// The Layer's holds, for status.
pub fn holds(stash: &Path) -> Result<Vec<Hold>> {
    Ok(Holds::load(stash)?.list().cloned().collect())
}
