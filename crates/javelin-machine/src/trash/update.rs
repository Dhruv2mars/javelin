//! Update and Stack replace a Layer's files by atomic swap (vcs.md section 11): every incoming
//! file is staged in the trash item at the same relative path, the staged files' identities are
//! recorded, then each is swapped with the Layer's file in one call. The displaced file is left
//! in the item with its expected hash, so a late write to it, even through a handle opened
//! before the swap, is caught by the byte check and stashed rather than lost. Recovery tells
//! its own staging from displaced content by the recorded identities, never by content.
//!
//! A path some process has mapped writable is skipped. Skipped paths, with their old and
//! intended states, are written into the trash record and handed to the caller's `record`
//! callback before the item may drain, and recovery hands them back again.
//!
//! Every move is root-anchored ([`crate::at`]): a link in the Layer where a folder belongs
//! is refused, never followed. Where the platform has no atomic exchange, an Update refuses
//! before it changes anything.

use std::{collections::BTreeMap, io, path::Path};

use javelin_model::{LayerId, RepoPath};

use super::{
    ByteCheck, Expected, FileSetItem, Identity, ItemId, ItemKind, Record, Shape, SkipRecord, Trash,
    kill, os_path, present,
};
use crate::{
    at::{self, Dir},
    procs::Snapshot,
};

/// One path an Update changes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// Put `new` at `path`. `old` is what the Layer's base says is there now (None for a path
    /// the Layer doesn't track); a file there that isn't `old` is kept by the byte check.
    Write {
        path: RepoPath,
        old: Option<Expected>,
        new: Expected,
    },
    /// Remove `path`, whose tracked content is `old`.
    Delete { path: RepoPath, old: Expected },
}

impl Change {
    pub fn path(&self) -> &RepoPath {
        match self {
            Self::Write { path, .. } | Self::Delete { path, .. } => path,
        }
    }

    fn before(&self) -> Option<Expected> {
        match self {
            Self::Write { old, .. } => *old,
            Self::Delete { old, .. } => Some(*old),
        }
    }

    fn after(&self) -> Option<Expected> {
        match self {
            Self::Write { new, .. } => Some(*new),
            Self::Delete { .. } => None,
        }
    }
}

/// The Layer an Update applies to.
#[derive(Clone, Copy, Debug)]
pub struct Target<'a> {
    pub trash: &'a Trash,
    pub layer: LayerId,
    pub folder: &'a Path,
    pub stash: &'a Path,
    pub save_lock: &'a Path,
}

/// A path left as it was because a process holds a writable mapping of it (or may: an
/// uninspectable process counts). The caller records it, with its old reference state and
/// intended incoming state, and Publish refuses with `update_incomplete` until it settles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Skipped {
    pub path: RepoPath,
    pub pids: Vec<u32>,
    /// The reference state the path has (None: untracked).
    pub old: Option<Expected>,
    /// The state the Update meant to put there (None: a delete).
    pub new: Option<Expected>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Applied {
    /// None when a recovery found the Update had not started and undid it.
    pub item: Option<ItemId>,
    pub replaced: Vec<RepoPath>,
    pub added: Vec<RepoPath>,
    pub deleted: Vec<RepoPath>,
    pub skipped: Vec<Skipped>,
}

/// Records skipped paths durably for Publish's `update_incomplete` check. Called before the
/// trash item may drain, and again by recovery if a kill came before the item was marked
/// moved, so it must be idempotent.
pub type RecordSkips<'a> = dyn FnMut(&[Skipped]) -> io::Result<()> + 'a;

/// Applies `changes` to the Layer folder. `stage` writes a path's incoming bytes to the file
/// it is given. Every path is listed in the trash record before the first move.
pub fn apply(
    target: &Target<'_>,
    kind: ItemKind,
    changes: &[Change],
    stage: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    snapshot: &Snapshot,
    record: &mut RecordSkips<'_>,
) -> io::Result<Applied> {
    at::require("an Update")?;
    let layer = target.trash.open_under(target.folder, false)?;
    let mut check = ByteCheck {
        files: Default::default(),
        disposable: Default::default(),
        stash: target.stash.to_path_buf(),
        save_lock: target.save_lock.to_path_buf(),
        live_folder: None,
    };
    let mut incoming = BTreeMap::new();
    for change in changes {
        if let Some(old) = change.before() {
            check.files.insert(change.path().clone(), old);
        }
        if let Some(new) = change.after() {
            incoming.insert(change.path().clone(), new);
        }
    }
    let id = target.trash.begin_file_set(FileSetItem {
        id: None,
        kind,
        layer: Some(target.layer),
        entries: changes.len() as u64,
        source: target.folder.to_path_buf(),
        paths: changes.iter().map(|change| change.path().clone()).collect(),
        incoming,
        sources: Default::default(),
        check: Some(check),
    })?;
    kill::point("update:recorded");
    let item = target
        .trash
        .item_dir(&target.trash.record(&id)?.ok_or_else(missing(&id))?)?;
    let mut run = Run {
        target,
        layer: &layer,
        item: &item,
        id,
        applied: Applied {
            item: Some(id),
            ..Applied::default()
        },
    };
    let writes: Vec<&RepoPath> = changes
        .iter()
        .filter(|change| change.after().is_some())
        .map(Change::path)
        .collect();
    for path in &writes {
        run.stage(path, stage)?;
        kill::point("update:staged");
    }
    let staged = run.identify(&writes)?;
    kill::point("update:identified");
    for change in changes {
        run.settle(change, staged.get(change.path()).copied(), snapshot)?;
        kill::point("update:settled");
    }
    run.finish(record)
}

/// Finishes an Update a kill interrupted, from its trash record. Paths already swapped are
/// recognised by the staged identities and left; paths not yet swapped are swapped now
/// (re-staged if their staged copy is missing). Content in the item that is not the staged
/// copy is displaced content and is left for the byte check. If the kill came before the
/// staged files were identified, nothing in the Layer was touched: the staging is redone. If
/// it came before the item folder was made, the Update is undone (`item: None`).
pub fn recover(
    target: &Target<'_>,
    id: &ItemId,
    stage: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    snapshot: &Snapshot,
    record: &mut RecordSkips<'_>,
) -> io::Result<Applied> {
    at::require("an Update's recovery")?;
    let saved = target.trash.record(id)?.ok_or_else(missing(id))?;
    let Shape::FileSet {
        paths,
        incoming,
        identity,
        staged,
        skipped,
        ..
    } = &saved.shape
    else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a file-set item",
        ));
    };
    if saved.moved {
        return Ok(Applied {
            item: Some(*id),
            skipped: skipped.iter().map(from_record).collect(),
            ..Applied::default()
        });
    }
    if identity.is_none() {
        // Killed between the record and the item folder's identity: nothing was staged or
        // moved. Undo; the next command runs the Update again.
        target.trash.cancel_file_set(id)?;
        return Ok(Applied::default());
    }
    let layer = target.trash.open_under(target.folder, false)?;
    let item = target.trash.item_dir(&saved)?;
    let changes = changes_of(&saved, paths, incoming);
    let mut run = Run {
        target,
        layer: &layer,
        item: &item,
        id: *id,
        applied: Applied {
            item: Some(*id),
            ..Applied::default()
        },
    };
    let writes: Vec<&RepoPath> = changes
        .iter()
        .filter(|change| change.after().is_some())
        .map(Change::path)
        .collect();
    let mut staged = staged.clone();
    if staged.is_empty() {
        // No swap happens before the staged files are identified, so everything in the item
        // is a partial staging of our own.
        for path in &writes {
            run.remove_staged(path, None)?;
            run.stage(path, stage)?;
        }
        staged = run.identify(&writes)?;
    }
    for change in &changes {
        let path = change.path();
        let rel = os_path(path);
        let in_item = present(item.stat_rel(&rel))?.flatten();
        match change {
            Change::Write { .. } => {
                let mine = staged.get(path).copied();
                let live = layer_stat(&layer, &rel)?;
                if mine.is_some() && live.map(|stat| stat.identity()) == mine {
                    // Swapped (or added) already; anything in the item is displaced content.
                    if in_item.is_some() {
                        run.applied.replaced.push(path.clone());
                    } else {
                        run.applied.added.push(path.clone());
                    }
                    continue;
                }
                match in_item {
                    Some(stat) if Some(stat.identity()) == mine => {}
                    // Not our staged copy: what a finished swap displaced. Left for the check.
                    Some(_) => {
                        run.applied.replaced.push(path.clone());
                        continue;
                    }
                    None => {
                        // Skipped before the kill (its staged copy removed), or never staged:
                        // stage again and retry against the current file.
                        run.stage(path, stage)?;
                        let fresh = run.identify(&[path])?;
                        staged.extend(fresh);
                    }
                }
                run.settle(change, staged.get(path).copied(), snapshot)?;
            }
            Change::Delete { .. } => {
                if in_item.is_some() {
                    run.applied.deleted.push(path.clone());
                    continue;
                }
                run.settle(change, None, snapshot)?;
            }
        }
    }
    run.finish(record)
}

fn missing(id: &ItemId) -> impl FnOnce() -> io::Error + '_ {
    move || io::Error::new(io::ErrorKind::NotFound, format!("trash record {id}"))
}

fn from_record(skip: &SkipRecord) -> Skipped {
    Skipped {
        path: skip.path.clone(),
        pids: skip.pids.clone(),
        old: skip.old,
        new: skip.new,
    }
}

/// The changes a record describes: each incoming path is a write, each other covered path a
/// delete.
fn changes_of(
    record: &Record,
    paths: &[RepoPath],
    incoming: &BTreeMap<RepoPath, Expected>,
) -> Vec<Change> {
    let files = record.check.as_ref().map(|check| &check.files);
    paths
        .iter()
        .filter_map(|path| {
            let old = files.and_then(|files| files.get(path)).copied();
            match incoming.get(path) {
                Some(new) => Some(Change::Write {
                    path: path.clone(),
                    old,
                    new: *new,
                }),
                None => old.map(|old| Change::Delete {
                    path: path.clone(),
                    old,
                }),
            }
        })
        .collect()
}

/// The Layer entry at `rel`, or None if absent or not reachable without a link.
fn layer_stat(layer: &Dir, rel: &Path) -> io::Result<Option<at::Stat>> {
    match layer.stat_rel(rel) {
        Err(error) if at::blocked(&error) => Ok(None),
        other => other,
    }
}

struct Run<'a> {
    target: &'a Target<'a>,
    layer: &'a Dir,
    item: &'a Dir,
    id: ItemId,
    applied: Applied,
}

impl Run<'_> {
    fn stage(
        &self,
        path: &RepoPath,
        stage: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        // The item's folders are made from its own descriptor; the staging callback then
        // writes the file the item's ID names.
        self.item.parent(&os_path(path), true)?;
        stage(path, &self.target.trash.file_set_path(&self.id, path))
    }

    /// Records the staged files' identities, in one record write, before any swap.
    fn identify(&self, paths: &[&RepoPath]) -> io::Result<BTreeMap<RepoPath, Identity>> {
        let mut found = BTreeMap::new();
        for path in paths {
            let stat = self.item.stat_rel(&os_path(path))?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("the staged copy of {path} is missing"),
                )
            })?;
            found.insert((*path).clone(), stat.identity());
        }
        self.target.trash.update_file_set(&self.id, |shape| {
            if let Shape::FileSet { staged, .. } = shape {
                staged.extend(found.clone());
            }
        })?;
        Ok(found)
    }

    /// Removes the staged copy of `path`, only if it is ours: the identity recorded for it,
    /// or (before identities exist) whatever regular file staging left.
    fn remove_staged(&self, path: &RepoPath, mine: Option<Identity>) -> io::Result<()> {
        let rel = os_path(path);
        let (dir, leaf) = match self.item.parent(&rel, false) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => {
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let Some(stat) = dir.stat(leaf)? else {
            return Ok(());
        };
        let ours = match mine {
            Some(identity) => stat.identity() == identity,
            None => stat.kind == at::Kind::File,
        };
        if ours {
            present(dir.remove(leaf, false))?;
        }
        Ok(())
    }

    fn settle(
        &mut self,
        change: &Change,
        staged: Option<Identity>,
        snapshot: &Snapshot,
    ) -> io::Result<()> {
        let path = change.path();
        let rel = os_path(path);
        let write = change.after().is_some();
        let (live, leaf) = match self.layer.parent(&rel, write) {
            Ok(found) => found,
            Err(error)
                if !write && (error.kind() == io::ErrorKind::NotFound || at::blocked(&error)) =>
            {
                // Nothing reachable at the path: nothing to delete.
                return Ok(());
            }
            Err(error) if at::blocked(&error) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("a link or a file is where a folder of {path} belongs; refused"),
                ));
            }
            Err(error) => return Err(error),
        };
        let current = live.stat(leaf)?;
        if let Some(stat) = &current {
            let used = snapshot.file_by_id(stat.dev, stat.ino);
            if !used.mapped.is_empty() || !used.unknown.is_empty() {
                if write {
                    // The staged copy is Javelin's own copy of bytes the store holds.
                    self.remove_staged(path, staged)?;
                }
                let mut pids = used.mapped;
                pids.extend(used.unknown);
                self.applied.skipped.push(Skipped {
                    path: path.clone(),
                    pids,
                    old: change.before(),
                    new: change.after(),
                });
                return Ok(());
            }
        }
        match (write, current) {
            (true, Some(_)) => {
                let (from, from_leaf) = self.item.parent(&rel, false)?;
                from.exchange(from_leaf, &live, leaf)?;
                self.applied.replaced.push(path.clone());
            }
            (true, None) => {
                let (from, from_leaf) = self.item.parent(&rel, false)?;
                from.rename_new(from_leaf, &live, leaf)?;
                self.applied.added.push(path.clone());
            }
            (false, Some(_)) => {
                let (to, to_leaf) = self.item.parent(&rel, true)?;
                live.rename_new(leaf, &to, to_leaf)?;
                self.applied.deleted.push(path.clone());
            }
            (false, None) => {}
        }
        Ok(())
    }

    /// Skips are made durable (record, then the caller) before the item may drain.
    fn finish(self, record: &mut RecordSkips<'_>) -> io::Result<Applied> {
        let skips: Vec<SkipRecord> = self
            .applied
            .skipped
            .iter()
            .map(|skip| SkipRecord {
                path: skip.path.clone(),
                old: skip.old,
                new: skip.new,
                pids: skip.pids.clone(),
            })
            .collect();
        self.target.trash.update_file_set(&self.id, |shape| {
            if let Shape::FileSet { skipped, .. } = shape {
                *skipped = skips;
            }
        })?;
        kill::point("update:skips-recorded");
        record(&self.applied.skipped)?;
        kill::point("update:skips-reported");
        self.target.trash.finish_file_set(&self.id)?;
        Ok(self.applied)
    }
}
