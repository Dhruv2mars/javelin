//! The save lock and the dirty mark (vcs.md section 7, "Hooks").
//!
//! A per-Layer file lock serializes saves from subagents that share a Layer; it is never held
//! across network I/O. A hook that can't get it within 5 ms appends its paths to the Layer's
//! pending file ([`crate::pending`]) and returns. Every lock taker drains that file when it
//! gets the lock and again before it lets go.

use std::{
    any::Any,
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use javelin_model::RepoPath;
use javelin_os::{FileLock, write_atomic};

use crate::{
    on_disk,
    pending::{self, Record, Sentinel},
    scan::{LayerDirs, repo_paths},
    stat::now_ns,
};

pub use crate::pending::PENDING;

pub const SAVE_LOCK: &str = "save.lock";
pub const DIRTY: &str = "dirty";
const DIRTY_CLAIMED: &str = "dirty.claimed";

/// How long a hook tries for the save lock before it queues its paths instead.
pub const HOOK_LOCK_WAIT: Duration = Duration::from_millis(5);

type Attached = Box<dyn Any + Send>;

/// The Layer's save lock, held until dropped. The OS releases it if the holder dies.
pub struct SaveLock {
    /// What may exist only while the lock is held: the save log's writer, which the sink opens
    /// on first use. Declared first, so it is dropped before the lock is let go.
    attached: Mutex<Option<Attached>>,
    lock: FileLock,
    control: PathBuf,
    /// Leftovers of a killed drainer were looked for. Only a holder of this lock drains, so
    /// none can appear after the first look.
    swept: AtomicBool,
}

impl std::fmt::Debug for SaveLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveLock")
            .field("control", &self.control)
            .finish_non_exhaustive()
    }
}

impl SaveLock {
    fn held(lock: FileLock, control: &Path) -> Self {
        Self {
            attached: Mutex::new(None),
            lock,
            control: control.to_path_buf(),
            swept: AtomicBool::new(false),
        }
    }

    /// Waits for the lock.
    pub fn acquire(control: &Path) -> io::Result<Self> {
        fs::create_dir_all(control)?;
        Ok(Self::held(
            FileLock::acquire(&control.join(SAVE_LOCK))?,
            control,
        ))
    }

    /// Tries for the lock for at most `wait`.
    pub fn acquire_within(control: &Path, wait: Duration) -> io::Result<Option<Self>> {
        fs::create_dir_all(control)?;
        Ok(FileLock::acquire_within(&control.join(SAVE_LOCK), wait)?
            .map(|lock| Self::held(lock, control)))
    }

    pub fn control(&self) -> &Path {
        &self.control
    }

    /// The file lock itself: proof, for other crates' calls that must run under the save
    /// lock (a queue item made before a save), that it is held.
    pub fn file_lock(&self) -> &FileLock {
        &self.lock
    }

    /// Runs `f` on a value that lives exactly as long as this lock is held, made by `open`
    /// the first time (or when a value of another type is attached). The save log's writer
    /// lives here, so its own writer lock is never held past the save lock.
    pub fn attached<T: Any + Send, R>(
        &self,
        open: impl FnOnce() -> io::Result<T>,
        f: impl FnOnce(&mut T) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut slot = self.attached.lock().unwrap_or_else(|e| e.into_inner());
        if !slot.as_ref().is_some_and(|value| value.is::<T>()) {
            *slot = None;
            *slot = Some(Box::new(open()?));
        }
        let value = slot
            .as_mut()
            .and_then(|value| value.downcast_mut::<T>())
            .ok_or_else(|| io::Error::other("the attached value has another type"))?;
        f(value)
    }

    /// Drops what is attached (after a failed write, so the next use opens it afresh).
    pub fn detach(&self) {
        *self.attached.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Takes everything queued in the pending file, plus whatever a killed drainer left. Call
    /// [`Drained::done`] once it is saved. A sentinel the Linux watcher routed is put back for
    /// the checkpoint still waiting on it (its file is still in the control folder).
    pub fn take_pending(&self, dirs: &LayerDirs) -> io::Result<Drained> {
        let sweep = !self.swept.swap(true, Ordering::Relaxed);
        let drained = pending::drain(&self.control.join(PENDING), sweep)?;
        let mut out = Drained {
            paths: Vec::new(),
            rescan: Vec::new(),
            unbounded: None,
            inner: None,
        };
        let mut paths = Vec::new();
        let mut rescan = Vec::new();
        let mut waiting: Vec<Record> = Vec::new();
        for record in &drained.records {
            match record {
                // A hash record says "don't trust the stat"; a reconcile of the path is the
                // most capture can do with it today (see the crate docs).
                Record::Path(path) | Record::Hash(path) => paths.push(path.clone()),
                Record::Rescan(path) => rescan.push(path.clone()),
                Record::Unbounded(reason) => out.unbounded = Some(reason.clone()),
                Record::Sentinel(Sentinel { name, .. }) => {
                    if self.control.join(name).exists() {
                        waiting.push(record.clone());
                    }
                }
            }
        }
        pending::append(&self.control.join(PENDING), &waiting)?;
        let unique = |list: Vec<RepoPath>| {
            let mut list = list;
            list.sort();
            list.dedup();
            list
        };
        out.paths = unique(repo_paths(dirs, &paths));
        out.rescan = unique(repo_paths(dirs, &rescan));
        out.inner = Some(drained);
        Ok(out)
    }
}

/// The save lock a session works under: its own, or one its caller holds for a longer step.
pub(crate) enum LockRef<'a> {
    Owned(SaveLock),
    Borrowed(&'a SaveLock),
}

impl std::ops::Deref for LockRef<'_> {
    type Target = SaveLock;

    fn deref(&self) -> &SaveLock {
        match self {
            Self::Owned(lock) => lock,
            Self::Borrowed(lock) => lock,
        }
    }
}

impl From<SaveLock> for LockRef<'_> {
    fn from(lock: SaveLock) -> Self {
        Self::Owned(lock)
    }
}

impl<'a> From<&'a SaveLock> for LockRef<'a> {
    fn from(lock: &'a SaveLock) -> Self {
        Self::Borrowed(lock)
    }
}

/// What was taken from the pending file, as repo paths of the Layer.
#[derive(Debug)]
pub struct Drained {
    /// Paths that changed.
    pub paths: Vec<RepoPath>,
    /// Folders whose whole subtree must be reconciled.
    pub rescan: Vec<RepoPath>,
    /// Coverage was lost for an unknown area: only a full scan settles it.
    pub unbounded: Option<String>,
    inner: Option<pending::Drained>,
}

impl Drained {
    /// Everything taken is saved (or durably marked dirty): forget it.
    pub fn done(self) -> io::Result<()> {
        match self.inner {
            Some(inner) => inner.done(),
            None => Ok(()),
        }
    }
}

/// Appends paths to the Layer's pending file for the next lock taker. Safe from many processes
/// at once and across a kill mid-append. `false` when even the pending file's own lock stayed
/// busy for `wait` (a drainer is renaming it): the caller marks the Layer dirty instead.
pub fn append_pending(dirs: &LayerDirs, paths: &[RepoPath], wait: Duration) -> io::Result<bool> {
    let records: Vec<Record> = paths
        .iter()
        .map(|path| Record::Path(on_disk(&dirs.folder, path)))
        .collect();
    pending::append_within(&dirs.control.join(PENDING), &records, wait)
}

fn read_mark(path: &Path) -> io::Result<Option<i64>> {
    match fs::read_to_string(path) {
        // An unreadable time still means dirty: report the epoch.
        Ok(text) => Ok(Some(text.trim().parse().unwrap_or(0))),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Marks the Layer "dirty since T" durably and returns T: something changed that no journal
/// vouched for, so the next checkpoint must scan. Cheap once marked: an existing mark is kept.
pub fn mark_dirty(control: &Path) -> io::Result<i64> {
    if let Some(since) = read_mark(&control.join(DIRTY))? {
        return Ok(since);
    }
    fs::create_dir_all(control)?;
    let now = now_ns();
    write_atomic(&control.join(DIRTY), now.to_string().as_bytes(), true)?;
    Ok(now)
}

/// The earliest "dirty since" time, if the Layer is dirty (including a mark a scan claimed
/// but didn't finish).
pub fn dirty_since(control: &Path) -> io::Result<Option<i64>> {
    let marks = [
        read_mark(&control.join(DIRTY))?,
        read_mark(&control.join(DIRTY_CLAIMED))?,
    ];
    Ok(marks.into_iter().flatten().min())
}

/// A full scan is about to start: it covers every change marked before now. A mark written
/// during the scan stays for the next one.
pub(crate) fn claim_dirty(control: &Path) -> io::Result<()> {
    let dirty = control.join(DIRTY);
    let claimed = control.join(DIRTY_CLAIMED);
    let result = if claimed.exists() {
        fs::remove_file(&dirty)
    } else {
        fs::rename(&dirty, &claimed)
    };
    match result {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The scan that claimed the mark finished.
pub(crate) fn clear_claimed(control: &Path) -> io::Result<()> {
    match fs::remove_file(control.join(DIRTY_CLAIMED)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> RepoPath {
        RepoPath::parse(s).unwrap()
    }

    fn dirs(root: &Path) -> LayerDirs {
        LayerDirs {
            folder: root.join("work"),
            control: root.join("control"),
            stash: root.join("stash"),
        }
    }

    #[test]
    fn appended_paths_drain_once_and_odd_names_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        let odd = [
            p("a%b"),
            p("sp ace/ünï"),
            p("100% done.txt"),
            p("plain/x.rs"),
        ];
        assert!(append_pending(&dirs, &odd, HOOK_LOCK_WAIT).unwrap());
        let lock = SaveLock::acquire(&dirs.control).unwrap();
        let drained = lock.take_pending(&dirs).unwrap();
        let mut want = odd.to_vec();
        want.sort();
        assert_eq!(drained.paths, want);
        drained.done().unwrap();
        assert!(lock.take_pending(&dirs).unwrap().paths.is_empty());
    }

    #[test]
    fn a_drainer_killed_before_saving_leaves_its_paths_for_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        append_pending(&dirs, &[p("kept")], HOOK_LOCK_WAIT).unwrap();
        let lock = SaveLock::acquire(&dirs.control).unwrap();
        let first = lock.take_pending(&dirs).unwrap();
        assert_eq!(first.paths, [p("kept")]);
        // No done(): the drainer died before saving, and its lock went with it.
        drop(first);
        drop(lock);
        append_pending(&dirs, &[p("later")], HOOK_LOCK_WAIT).unwrap();
        let lock = SaveLock::acquire(&dirs.control).unwrap();
        let second = lock.take_pending(&dirs).unwrap();
        assert_eq!(second.paths, [p("kept"), p("later")]);
        second.done().unwrap();
        assert!(lock.take_pending(&dirs).unwrap().paths.is_empty());
    }

    #[test]
    fn journal_records_drain_as_paths_folders_and_lost_coverage() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        let file = dirs.control.join(PENDING);
        pending::append(
            &file,
            &[
                Record::Path(dirs.folder.join("a.rs")),
                Record::Hash(dirs.folder.join("db")),
                Record::Rescan(dirs.folder.join("moved")),
                Record::Path(dir.path().join("elsewhere")),
                Record::Unbounded("overflow".into()),
            ],
        )
        .unwrap();
        let lock = SaveLock::acquire(&dirs.control).unwrap();
        let drained = lock.take_pending(&dirs).unwrap();
        assert_eq!(drained.paths, [p("a.rs"), p("db")]);
        assert_eq!(drained.rescan, [p("moved")]);
        assert_eq!(drained.unbounded.as_deref(), Some("overflow"));
    }

    #[test]
    fn a_sentinel_still_awaited_is_put_back_and_a_finished_one_is_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = dirs(dir.path());
        fs::create_dir_all(&dirs.control).unwrap();
        fs::write(dirs.control.join("sentinel.check.1"), b"").unwrap();
        let sentinel = |name: &str| {
            Record::Sentinel(Sentinel {
                kind: crate::pending::SentinelKind::Check,
                name: name.into(),
                generation: 3,
                kept_since: Some("sentinel.open.1".into()),
            })
        };
        let file = dirs.control.join(PENDING);
        pending::append(
            &file,
            &[sentinel("sentinel.check.1"), sentinel("sentinel.check.0")],
        )
        .unwrap();
        let lock = SaveLock::acquire(&dirs.control).unwrap();
        lock.take_pending(&dirs).unwrap().done().unwrap();
        assert_eq!(
            pending::read(&file).unwrap(),
            [sentinel("sentinel.check.1")]
        );
    }

    #[test]
    fn an_attached_value_lives_only_while_the_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let lock = SaveLock::acquire(dir.path()).unwrap();
        let mut opened = 0;
        for _ in 0..3 {
            lock.attached(
                || {
                    opened += 1;
                    Ok(FileLock::try_acquire(&dir.path().join("inner.lock"))?.unwrap())
                },
                |_| Ok(()),
            )
            .unwrap();
        }
        assert_eq!(opened, 1);
        assert!(FileLock::is_held(&dir.path().join("inner.lock")).unwrap());
        drop(lock);
        assert!(!FileLock::is_held(&dir.path().join("inner.lock")).unwrap());
    }

    #[test]
    fn the_dirty_mark_keeps_its_first_time_and_survives_an_unfinished_scan() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(dirty_since(dir.path()).unwrap(), None);
        let since = mark_dirty(dir.path()).unwrap();
        assert_eq!(mark_dirty(dir.path()).unwrap(), since);
        claim_dirty(dir.path()).unwrap();
        // Claimed by a scan that hasn't finished: still dirty.
        assert_eq!(dirty_since(dir.path()).unwrap(), Some(since));
        // A change during the scan marks again; finishing the scan keeps that mark.
        let later = mark_dirty(dir.path()).unwrap();
        clear_claimed(dir.path()).unwrap();
        assert_eq!(dirty_since(dir.path()).unwrap(), Some(later));
        claim_dirty(dir.path()).unwrap();
        clear_claimed(dir.path()).unwrap();
        assert_eq!(dirty_since(dir.path()).unwrap(), None);
    }
}
