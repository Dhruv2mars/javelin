use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

use javelin_model::{LayerId, Mode};

use super::{
    ByteCheck, Expected, ItemId, ItemKind, Record, Trash, freeze, hash, kill, place, repo_path,
};
use crate::{
    at::{self, Dir, Kind, Stat},
    procs::{Snapshot, Uninspectable},
};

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
    /// Where it is now: the stash path, or a recovery copy beside a taken one (for a
    /// hibernation whose Layer is live again, the Layer's own path, or a copy beside it).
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
    /// Records refused by a check, and items whose folder is not the one their record names,
    /// with why: kept, and nothing deleted for them.
    pub refused: Vec<(PathBuf, String)>,
}

/// How one item's drain ended.
enum Ended {
    Gone,
    Busy,
    Refused(String),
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
        at::require("the drainer")?;
        let mut report = DrainReport::default();
        let Some(_queue) = javelin_os::FileLock::try_acquire(&self.records.join("drain.lock"))?
        else {
            return Ok(report);
        };
        report.ran = true;
        let recovery = self.recover()?;
        report.waiting = recovery.waiting;
        let listing = self.list()?;
        report.unrecorded = listing.unrecorded;
        report.damaged = listing.damaged;
        report.refused = listing.refused;
        let _low = hash::LowPriority::enter();
        for record in listing.records {
            if !record.moved || options.only.is_some_and(|only| only != record.id) {
                continue;
            }
            let mut item = ItemDrain {
                trash: self,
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
            match item.run()? {
                Ended::Gone => {
                    self.retire(&record.id)?;
                    report.retired.push(record.id);
                }
                Ended::Busy => report.busy.push(record.id),
                Ended::Refused(why) => report.refused.push((record.trash_path.clone(), why)),
            }
        }
        Ok(report)
    }
}

struct ItemDrain<'a> {
    trash: &'a Trash,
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
    /// Drains one item: only the folder at the trash path the item's ID names, and only if it
    /// is the folder its record names (by identity).
    fn run(&mut self) -> io::Result<Ended> {
        let trash = self.trash.trash_dir()?;
        let name = OsString::from(self.record.id.to_string());
        if trash.stat(&name)?.is_none() {
            return Ok(Ended::Gone);
        }
        if self.check.is_some() {
            // Taken before this drainer opens anything inside the item. One pass per item is enough: no tool knows a path inside the trash, so a writer
            // must have opened its file before the move, and the pass sees it. A process that can
            // open files inside without holding them yet (its working directory or an open
            // folder inside, so relative opens) or one that can't be ruled out holds the whole
            // item. Any holder of a file, read-only included, holds that file.
            let snapshot = Snapshot::take(self.options.uninspectable)?;
            if snapshot.folder(&self.record.trash_path)?.may_open_inside() {
                return Ok(Ended::Busy);
            }
            self.snapshot = Some(snapshot);
        }
        let item = match self.trash.item_dir(self.record) {
            Ok(item) => item,
            Err(error) if freeze::refused(&error) => {
                freeze::unfreeze_at(&trash, &name)?;
                self.trash.item_dir(self.record)?
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Ok(Ended::Refused(error.to_string()));
            }
            Err(error) => return Err(error),
        };
        let emptied = self.folder(&item, Path::new(""), false)?;
        let gone = emptied && !self.busy;
        if gone {
            freeze::remove_at(&trash, &name, true)?;
            self.unlinked();
        }
        self.flush_credit();
        Ok(if gone { Ended::Gone } else { Ended::Busy })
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

    /// Empties an open folder of the item (never following a link). True when it is empty.
    fn folder(&mut self, dir: &Dir, rel: &Path, disposable: bool) -> io::Result<bool> {
        let mut kept = false;
        for name in dir.list()? {
            let Some(stat) = dir.stat(&name)? else {
                continue;
            };
            let child_rel = rel.join(&name);
            let gone = if stat.is_dir() {
                let disposable = disposable
                    || self.check.is_some_and(|check| {
                        repo_path(&child_rel)
                            .is_some_and(|folder| check.disposable.contains(&folder))
                    });
                let child = match dir.open_dir(&name) {
                    Ok(child) => child,
                    Err(error) if freeze::refused(&error) => {
                        freeze::unfreeze_at(dir, &name)?;
                        dir.open_dir(&name)?
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let emptied = self.folder(&child, &child_rel, disposable)?;
                if emptied {
                    freeze::remove_at(dir, &name, true)?;
                    self.unlinked();
                }
                emptied
            } else {
                self.file(dir, &name, &stat, &child_rel, disposable)?
            };
            kept |= !gone;
        }
        Ok(!kept)
    }

    /// Deletes, keeps for later, or stashes one non-folder entry. True when it left the item.
    fn file(
        &mut self,
        dir: &Dir,
        name: &OsStr,
        stat: &Stat,
        rel: &Path,
        disposable: bool,
    ) -> io::Result<bool> {
        let Some(check) = self.check else {
            freeze::remove_at(dir, name, false)?;
            self.unlinked();
            return Ok(true);
        };
        let expected = repo_path(rel).and_then(|path| check.files.get(&path).copied());
        match expected {
            Some(expected) => self.verify(dir, name, stat, rel, &expected),
            None if disposable => {
                if self.held(stat) {
                    return Ok(false);
                }
                freeze::remove_at(dir, name, false)?;
                self.unlinked();
                Ok(true)
            }
            None => self.stash(dir, name, rel, StashReason::Unlisted),
        }
    }

    /// Some process holds this file (by device and inode): it waits for a later drain.
    fn held(&mut self, stat: &Stat) -> bool {
        let held = self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.file_by_id(stat.dev, stat.ino).held());
        self.busy |= held;
        held
    }

    /// The byte check: never deleted on stat evidence. Size and mode must match, then the
    /// uncached hash of the very entry stat-ed, then a second stat must show nothing changed
    /// while it was read.
    fn verify(
        &mut self,
        dir: &Dir,
        name: &OsStr,
        before: &Stat,
        rel: &Path,
        expected: &Expected,
    ) -> io::Result<bool> {
        if self.held(before) {
            return Ok(false);
        }
        if !stat_matches(before, expected) {
            return self.stash(dir, name, rel, StashReason::Changed);
        }
        let Ok(Some(actual)) = hash::content_at(dir, name, before) else {
            return self.stash(dir, name, rel, StashReason::Changed);
        };
        let Some(after) = dir.stat(name)? else {
            return Ok(true);
        };
        if actual != expected.hash || !unchanged(before, &after) {
            return self.stash(dir, name, rel, StashReason::Changed);
        }
        kill::point("drain:verified");
        freeze::remove_at(dir, name, false)?;
        self.unlinked();
        kill::point("drain:unlinked");
        Ok(true)
    }

    /// Where a kept file goes: a hibernation's Layer folder when the Layer has been reopened
    /// (vcs.md section 4: "If the Layer was reopened and the path is taken, the file is kept as
    /// a recovery copy beside it"), otherwise the Layer's stash. Called under the save lock.
    fn destination(&self, check: &ByteCheck) -> io::Result<Dir> {
        if self.record.kind == ItemKind::Hibernation
            && let Some(folder) = &check.live_folder
        {
            match self.trash.open_under(folder, false) {
                Ok(live) if live.stat(OsStr::new(crate::hibernate::MARKER))?.is_none() => {
                    return Ok(live);
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => {}
                Err(error) => return Err(error),
            }
        }
        self.trash.open_under(&check.stash, true)
    }

    /// Moves a file out of the item under the Layer's save lock, to the Layer's stash, or back
    /// into the Layer if it is live again. A taken name keeps both.
    fn stash(
        &mut self,
        dir: &Dir,
        name: &OsStr,
        rel: &Path,
        reason: StashReason,
    ) -> io::Result<bool> {
        let check = self.check.expect("only checked items stash");
        let _save = self.trash.save_lock(&check.save_lock)?;
        let to = self.destination(check)?;
        let landed = place::place(dir, name, &to, rel, &self.record.id.to_string())?;
        to.sync()?;
        kill::point("drain:stashed");
        let stashed = Stashed {
            item: self.record.id,
            layer: self.record.layer,
            path: rel.to_path_buf(),
            to: to.path().join(landed),
            reason,
        };
        (self.events)(&DrainEvent::Stashed(stashed.clone()));
        self.report.stashed.push(stashed);
        Ok(true)
    }
}

fn stat_matches(stat: &Stat, expected: &Expected) -> bool {
    let mode_ok = match expected.mode {
        Mode::Symlink => stat.kind == Kind::Symlink,
        Mode::File | Mode::Executable if stat.kind != Kind::File => false,
        mode => (stat.mode & 0o100 != 0) == (mode == Mode::Executable),
    };
    mode_ok && stat.size == expected.size
}

/// Nothing about the entry changed between two stats.
fn unchanged(before: &Stat, after: &Stat) -> bool {
    before.size == after.size
        && before.mtime == after.mtime
        && before.ctime == after.ctime
        && before.ino == after.ino
        && before.dev == after.dev
}
