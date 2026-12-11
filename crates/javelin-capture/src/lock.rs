//! The save lock, the pending file and the dirty mark (vcs.md section 7, "Hooks").
//!
//! A per-Layer file lock serializes saves from subagents that share a Layer; it is never held
//! across network I/O. A hook that can't get it within 5 ms appends its paths to the Layer's
//! pending file and returns. Every lock taker drains that file when it gets the lock and again
//! before it lets go.
//!
//! The pending file takes appends from many processes at once. Each record is one line,
//! `<checksum> <escaped path>`, preceded by a newline of its own, so a record torn by a kill
//! mid-append spoils only itself: the next record still starts on a fresh line. Appenders hold
//! a shared lock on `pending.lock` for the length of one append; a drainer takes it exclusively
//! only to rename the file aside, so an append is never lost in a rename. The renamed file is
//! deleted only after its paths were saved, so a drainer killed in between leaves it for the
//! next one.

use std::{
    collections::BTreeSet,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, ErrorKind, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, Instant},
};

use javelin_model::RepoPath;
use javelin_os::{FileLock, write_atomic};
use sha2::{Digest, Sha256};

use crate::stat::now_ns;

pub const SAVE_LOCK: &str = "save.lock";
pub const PENDING: &str = "pending";
const PENDING_LOCK: &str = "pending.lock";
const DRAINING: &str = "pending.drain.";
pub const DIRTY: &str = "dirty";
const DIRTY_CLAIMED: &str = "dirty.claimed";

/// How long a hook tries for the save lock before it queues its paths instead.
pub const HOOK_LOCK_WAIT: Duration = Duration::from_millis(5);

/// The Layer's save lock, held until dropped. The OS releases it if the holder dies.
#[derive(Debug)]
pub struct SaveLock {
    _lock: FileLock,
    control: PathBuf,
    /// Leftovers of a killed drainer were looked for. Only a holder of this lock drains, so
    /// none can appear after the first look.
    swept: AtomicBool,
}

impl SaveLock {
    /// Waits for the lock.
    pub fn acquire(control: &Path) -> io::Result<Self> {
        fs::create_dir_all(control)?;
        Ok(Self {
            _lock: FileLock::acquire(&control.join(SAVE_LOCK))?,
            control: control.to_path_buf(),
            swept: AtomicBool::new(false),
        })
    }

    /// Tries for the lock for at most `wait`.
    pub fn acquire_within(control: &Path, wait: Duration) -> io::Result<Option<Self>> {
        fs::create_dir_all(control)?;
        Ok(
            FileLock::acquire_within(&control.join(SAVE_LOCK), wait)?.map(|lock| Self {
                _lock: lock,
                control: control.to_path_buf(),
                swept: AtomicBool::new(false),
            }),
        )
    }

    pub fn control(&self) -> &Path {
        &self.control
    }

    /// Takes every path queued in the pending file, plus any a killed drainer left. Call
    /// [`Drained::done`] once they are saved.
    pub fn take_pending(&self) -> io::Result<Drained> {
        let lock = open_pending_lock(&self.control)?;
        lock.lock()?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let aside = self.control.join(format!(
            "{DRAINING}{}.{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let renamed = match fs::rename(self.control.join(PENDING), &aside) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(error),
        };
        lock.unlock()?;
        let mut files = Vec::new();
        if !self.swept.swap(true, Ordering::Relaxed) {
            for entry in fs::read_dir(&self.control)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(DRAINING))
                {
                    files.push(entry.path());
                }
            }
        }
        if renamed && !files.contains(&aside) {
            files.push(aside);
        }
        let mut paths = BTreeSet::new();
        for file in &files {
            match fs::read(file) {
                Ok(bytes) => paths.extend(parse_pending(&bytes)),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Drained {
            paths: paths.into_iter().collect(),
            files,
        })
    }
}

/// Paths taken from the pending file.
#[derive(Debug)]
pub struct Drained {
    pub paths: Vec<RepoPath>,
    files: Vec<PathBuf>,
}

impl Drained {
    /// The paths are saved: forget them.
    pub fn done(self) -> io::Result<()> {
        for file in self.files {
            match fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn open_pending_lock(control: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(control.join(PENDING_LOCK))
}

fn checksum(escaped: &[u8]) -> String {
    Sha256::digest(escaped)[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn escape(path: &RepoPath) -> Vec<u8> {
    let mut out = Vec::with_capacity(path.as_str().len());
    for &b in path.as_str().as_bytes() {
        match b {
            b'%' => out.extend_from_slice(b"%25"),
            b'\n' => out.extend_from_slice(b"%0A"),
            b'\r' => out.extend_from_slice(b"%0D"),
            other => out.push(other),
        }
    }
    out
}

fn unescape(bytes: &[u8]) -> Option<String> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_pending(bytes: &[u8]) -> Vec<RepoPath> {
    bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let (sum, escaped) = (line.get(..16)?, line.get(17..)?);
            if line.get(16) != Some(&b' ') || checksum(escaped).as_bytes() != sum {
                return None;
            }
            RepoPath::parse(&unescape(escaped)?).ok()
        })
        .collect()
}

/// Appends paths to the Layer's pending file for the next lock taker. Safe from many processes
/// at once and across a kill mid-append. `false` when even the pending file's own lock stayed
/// busy for `wait` (a drainer is renaming it): the caller marks the Layer dirty instead.
pub fn append_pending(control: &Path, paths: &[RepoPath], wait: Duration) -> io::Result<bool> {
    if paths.is_empty() {
        return Ok(true);
    }
    fs::create_dir_all(control)?;
    let lock = open_pending_lock(control)?;
    let deadline = Instant::now() + wait;
    loop {
        match lock.try_lock_shared() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Ok(false);
                }
                std::thread::sleep((deadline - now).min(Duration::from_micros(200)));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    let mut records = Vec::with_capacity(paths.len() * 48);
    for path in paths {
        let escaped = escape(path);
        records.push(b'\n');
        records.extend_from_slice(checksum(&escaped).as_bytes());
        records.push(b' ');
        records.extend_from_slice(&escaped);
        records.push(b'\n');
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(control.join(PENDING))?;
    file.write_all(&records)?;
    drop(file);
    lock.unlock()?;
    Ok(true)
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

    #[test]
    fn appended_paths_drain_once_and_odd_names_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let odd = [p("a%b"), p("new\nline"), p("ret\rurn"), p("plain/x.rs")];
        assert!(append_pending(dir.path(), &odd, HOOK_LOCK_WAIT).unwrap());
        let lock = SaveLock::acquire(dir.path()).unwrap();
        let drained = lock.take_pending().unwrap();
        let mut want = odd.to_vec();
        want.sort();
        assert_eq!(drained.paths, want);
        drained.done().unwrap();
        assert!(lock.take_pending().unwrap().paths.is_empty());
    }

    #[test]
    fn a_torn_record_spoils_only_itself() {
        let dir = tempfile::tempdir().unwrap();
        append_pending(dir.path(), &[p("first")], HOOK_LOCK_WAIT).unwrap();
        // A writer killed mid-record, then another writer's whole record.
        let mut file = OpenOptions::new()
            .append(true)
            .open(dir.path().join(PENDING))
            .unwrap();
        file.write_all(b"\n0123456789abcdef par").unwrap();
        drop(file);
        append_pending(dir.path(), &[p("second")], HOOK_LOCK_WAIT).unwrap();
        let lock = SaveLock::acquire(dir.path()).unwrap();
        assert_eq!(
            lock.take_pending().unwrap().paths,
            [p("first"), p("second")]
        );
    }

    #[test]
    fn a_drainer_killed_before_saving_leaves_its_paths_for_the_next() {
        let dir = tempfile::tempdir().unwrap();
        append_pending(dir.path(), &[p("kept")], HOOK_LOCK_WAIT).unwrap();
        let lock = SaveLock::acquire(dir.path()).unwrap();
        let first = lock.take_pending().unwrap();
        assert_eq!(first.paths, [p("kept")]);
        // No done(): the drainer died before saving, and its lock went with it.
        drop(first);
        drop(lock);
        append_pending(dir.path(), &[p("later")], HOOK_LOCK_WAIT).unwrap();
        let lock = SaveLock::acquire(dir.path()).unwrap();
        let second = lock.take_pending().unwrap();
        assert_eq!(second.paths, [p("kept"), p("later")]);
        second.done().unwrap();
        assert!(lock.take_pending().unwrap().paths.is_empty());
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
