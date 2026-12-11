use std::{
    fs, io,
    path::{Path, PathBuf},
};

use javelin_model::{LayerId, Mode};
use javelin_os::FileLock;

use super::{ByteCheck, Expected, ItemId, Record, Trash, freeze, hash, kill, place, repo_path};
use crate::procs::{Snapshot, Uninspectable};

/// How the drainer runs.
#[derive(Clone, Debug)]
pub struct DrainOptions {
    /// Who may be writing that can't be seen. Only matters for items with a byte check.
    pub uninspectable: Uninspectable,
    /// Entries unlinked between credits and between load checks.
    pub batch: usize,
    /// Pause between batches while the load probe is over its target (the Linux rule; on macOS
    /// the drainer's thread runs at IOPOL_THROTTLE instead).
    pub pause_on_load: bool,
    /// Drain only this item (close asks for its Layer's item next).
    pub only: Option<ItemId>,
}

impl DrainOptions {
    pub fn new(uninspectable: Uninspectable) -> Self {
        Self {
            uninspectable,
            batch: 256,
            pause_on_load: cfg!(any(target_os = "linux", target_os = "android")),
            only: None,
        }
    }
}

/// The load signals the drainer obeys between batches, supplied by the sender.
pub trait Load {
    /// The load probe's p99 is over its target right now.
    fn over_target(&self) -> bool;
    /// An admission is waiting on space the trash holds.
    fn admission_waiting(&self) -> bool;
    /// Blocks until either answer may have changed (the probe's next sample).
    fn wait(&self);
}

/// No load signals: never over target.
pub struct NoLoad;

impl Load for NoLoad {
    fn over_target(&self) -> bool {
        false
    }
    fn admission_waiting(&self) -> bool {
        false
    }
    fn wait(&self) {}
}

/// The pause rule: pause while the probe is over its target, except while an admission waits
/// on the space the trash holds (then deleting is the point).
pub fn should_pause(over_target: bool, admission_waiting: bool) -> bool {
    over_target && !admission_waiting
}

/// Why a file went to the stash instead of being deleted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StashReason {
    /// A covered file whose stat or hash no longer matches its entry.
    Changed,
    /// A file in a checked item with no entry, outside the disposable folders.
    Unlisted,
}

/// One file the byte check kept.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Stashed {
    pub item: ItemId,
    pub layer: Option<LayerId>,
    /// The file's path relative to the item.
    pub path: PathBuf,
    /// Where it is now: the stash path, or a recovery copy beside a taken one.
    pub to: PathBuf,
    pub reason: StashReason,
}

/// What the drainer reports as it goes, for the budget's accounting.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DrainEvent {
    /// Entries unlinked from an item: credit them.
    Unlinked {
        item: ItemId,
        layer: Option<LayerId>,
        entries: u64,
    },
    /// A file left the item for the stash: it is charged to the stash now.
    Stashed(Stashed),
}

/// What one drain did.
#[derive(Clone, Debug, Default)]
pub struct DrainReport {
    /// False when another drainer holds the queue.
    pub ran: bool,
    pub retired: Vec<ItemId>,
    pub unlinked: u64,
    pub stashed: Vec<Stashed>,
    /// Items left for a later drain because something may still write them.
    pub busy: Vec<ItemId>,
    /// Unmoved items their own operation must finish first.
    pub waiting: Vec<ItemId>,
    /// Folders in the trash with no record: reported, never deleted.
    pub unrecorded: Vec<PathBuf>,
    pub damaged: Vec<PathBuf>,
}

impl Trash {
    /// Drains the queue: one drainer at a time (others return at once with `ran: false`), one
    /// item at a time, oldest first. Unmoved folder records are recovered first. Every entry
    /// unlinked is credited through `events` in batches; a killed drain resumes where the
    /// trash folder says it stopped.
    pub fn drain(
        &self,
        options: &DrainOptions,
        load: &dyn Load,
        events: &mut dyn FnMut(&DrainEvent),
    ) -> io::Result<DrainReport> {
        let mut report = DrainReport::default();
        let Some(_queue) = FileLock::try_acquire(&self.records.join("drain.lock"))? else {
            return Ok(report);
        };
        report.ran = true;
        report.waiting = self.recover()?.waiting;
        let listing = self.list()?;
        report.unrecorded = listing.unrecorded;
        report.damaged = listing.damaged;
        let _low = hash::LowPriority::enter();
        for record in listing.records {
            if !record.moved || options.only.is_some_and(|only| only != record.id) {
                continue;
            }
            let mut item = ItemDrain {
                record: &record,
                check: record.check.as_ref(),
                snapshot: None,
                options,
                load,
                events,
                credit: 0,
                since_check: 0,
                busy: false,
                report: &mut report,
            };
            let done = item.run()?;
            if done {
                self.retire(&record.id)?;
                report.retired.push(record.id);
            } else {
                report.busy.push(record.id);
            }
        }
        Ok(report)
    }
}

struct ItemDrain<'a> {
    record: &'a Record,
    check: Option<&'a ByteCheck>,
    snapshot: Option<Snapshot>,
    options: &'a DrainOptions,
    load: &'a dyn Load,
    events: &'a mut dyn FnMut(&DrainEvent),
    credit: u64,
    since_check: usize,
    busy: bool,
    report: &'a mut DrainReport,
}

impl ItemDrain<'_> {
    /// Drains one item. True when its folder is gone.
    fn run(&mut self) -> io::Result<bool> {
        let root = self.record.trash_path.clone();
        if fs::symlink_metadata(&root).is_err() {
            return Ok(true);
        }
        if self.check.is_some() {
            // One pass per item is enough: no tool knows a path inside the trash, so a writer
            // must have opened its file before the move, and the pass sees it. A process that can
            // open files inside without holding them yet (its working directory or an open
            // folder inside, so relative opens) or one that can't be ruled out holds the whole
            // item. Any holder of a file, read-only included, holds that file.
            let snapshot = Snapshot::take(self.options.uninspectable)?;
            if snapshot.folder(&root)?.may_open_inside() {
                return Ok(false);
            }
            self.snapshot = Some(snapshot);
        }
        let gone = self.folder(&root, Path::new(""), false)?;
        self.flush_credit();
        Ok(gone && !self.busy)
    }

    fn flush_credit(&mut self) {
        if self.credit > 0 {
            (self.events)(&DrainEvent::Unlinked {
                item: self.record.id,
                layer: self.record.layer,
                entries: self.credit,
            });
            self.credit = 0;
        }
    }

    /// One entry gone: credit it, and between batches obey the pause rule.
    fn unlinked(&mut self) {
        self.credit += 1;
        self.report.unlinked += 1;
        self.since_check += 1;
        if self.since_check >= self.options.batch.max(1) {
            self.since_check = 0;
            self.flush_credit();
            while self.options.pause_on_load
                && should_pause(self.load.over_target(), self.load.admission_waiting())
            {
                self.load.wait();
            }
        }
    }

    /// Empties and removes a folder. True when it is gone.
    fn folder(&mut self, abs: &Path, rel: &Path, disposable: bool) -> io::Result<bool> {
        let entries = match fs::read_dir(abs) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) if freeze::refused(&error) => {
                freeze::unfreeze(abs)?;
                fs::read_dir(abs)?
            }
            Err(error) => return Err(error),
        };
        let mut kept = false;
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let (child_abs, child_rel) = (abs.join(&name), rel.join(&name));
            let gone = if entry.file_type()?.is_dir() {
                let disposable = disposable
                    || self.check.is_some_and(|check| {
                        repo_path(&child_rel)
                            .is_some_and(|folder| check.disposable.contains(&folder))
                    });
                self.folder(&child_abs, &child_rel, disposable)?
            } else {
                self.file(&child_abs, &child_rel, disposable)?
            };
            kept |= !gone;
        }
        if kept {
            return Ok(false);
        }
        freeze::remove_entry(abs, true)?;
        self.unlinked();
        Ok(true)
    }

    /// Deletes, keeps for later, or stashes one non-folder entry. True when it left the item.
    fn file(&mut self, abs: &Path, rel: &Path, disposable: bool) -> io::Result<bool> {
        let Some(check) = self.check else {
            freeze::remove_entry(abs, false)?;
            self.unlinked();
            return Ok(true);
        };
        let expected = repo_path(rel).and_then(|path| check.files.get(&path).copied());
        match expected {
            Some(expected) => self.verify(abs, rel, &expected),
            None if disposable => {
                let meta = match fs::symlink_metadata(abs) {
                    Ok(meta) => meta,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
                    Err(error) => return Err(error),
                };
                if self.held(&meta) {
                    return Ok(false);
                }
                freeze::remove_entry(abs, false)?;
                self.unlinked();
                Ok(true)
            }
            None => self.stash(abs, rel, StashReason::Unlisted),
        }
    }

    /// The byte check: never deleted on stat evidence. Size and mode must match, then the
    /// uncached hash, then a second lstat must show nothing changed while it was read.
    fn verify(&mut self, abs: &Path, rel: &Path, expected: &Expected) -> io::Result<bool> {
        let before = match fs::symlink_metadata(abs) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error),
        };
        if self.held(&before) {
            return Ok(false);
        }
        if !stat_matches(&before, expected) {
            return self.stash(abs, rel, StashReason::Changed);
        }
        let Ok(actual) = hash::content_of(abs, &before) else {
            return self.stash(abs, rel, StashReason::Changed);
        };
        let after = fs::symlink_metadata(abs)?;
        if actual != expected.hash || !unchanged(&before, &after) {
            return self.stash(abs, rel, StashReason::Changed);
        }
        kill::point("drain:verified");
        freeze::remove_entry(abs, false)?;
        self.unlinked();
        kill::point("drain:unlinked");
        Ok(true)
    }

    /// Some process holds this file (by device and inode): it waits for a later drain.
    fn held(&mut self, meta: &fs::Metadata) -> bool {
        let held = self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.file(meta).held());
        self.busy |= held;
        held
    }

    /// Moves a file to the Layer's stash under the Layer's save lock. A taken name keeps both.
    fn stash(&mut self, abs: &Path, rel: &Path, reason: StashReason) -> io::Result<bool> {
        let check = self.check.expect("only checked items stash");
        let _save = FileLock::acquire(&check.save_lock)?;
        let to = place::place(abs, &check.stash, rel, &self.record.id.to_string())?;
        kill::point("drain:stashed");
        let stashed = Stashed {
            item: self.record.id,
            layer: self.record.layer,
            path: rel.to_path_buf(),
            to,
            reason,
        };
        (self.events)(&DrainEvent::Stashed(stashed.clone()));
        self.report.stashed.push(stashed);
        Ok(true)
    }
}

fn stat_matches(meta: &fs::Metadata, expected: &Expected) -> bool {
    let kind = meta.file_type();
    let mode_ok = match expected.mode {
        Mode::Symlink => kind.is_symlink(),
        Mode::File | Mode::Executable if !kind.is_file() => false,
        #[cfg(unix)]
        mode => {
            use std::os::unix::fs::PermissionsExt;
            let executable = meta.permissions().mode() & 0o100 != 0;
            executable == (mode == Mode::Executable)
        }
        #[cfg(not(unix))]
        _ => true,
    };
    mode_ok && meta.len() == expected.size
}

/// Nothing about the file changed between two lstats.
fn unchanged(before: &fs::Metadata, after: &fs::Metadata) -> bool {
    let same = before.len() == after.len() && before.modified().ok() == after.modified().ok();
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        same && before.ino() == after.ino()
            && before.ctime() == after.ctime()
            && before.ctime_nsec() == after.ctime_nsec()
    }
    #[cfg(not(unix))]
    {
        same
    }
}
