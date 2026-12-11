//! Update and Stack replace a Layer's files by atomic swap (vcs.md section 11): the incoming
//! file is staged in the trash item at the same relative path, then swapped with the Layer's
//! file in one call. The displaced file is left in the item with its expected hash, so a late
//! write to it, even through a handle opened before the swap, is caught by the byte check and
//! stashed rather than lost. A path some process has mapped writable is skipped and reported.

use std::{fs, io, path::Path};

use javelin_model::{LayerId, RepoPath};

use super::{
    ByteCheck, Expected, FileSetItem, ItemId, ItemKind, Shape, Trash, hash, kill, os_path, rename,
};
use crate::procs::Snapshot;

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
/// uninspectable process counts). The caller records it, and Publish refuses with
/// `update_incomplete` until it settles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Skipped {
    pub path: RepoPath,
    pub pids: Vec<u32>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Applied {
    pub item: Option<ItemId>,
    pub replaced: Vec<RepoPath>,
    pub added: Vec<RepoPath>,
    pub deleted: Vec<RepoPath>,
    pub skipped: Vec<Skipped>,
}

/// Applies `changes` to the Layer folder. `stage` writes a path's incoming bytes to the file
/// it is given. Every path is listed in the trash record before the first move.
pub fn apply(
    target: &Target<'_>,
    kind: ItemKind,
    changes: &[Change],
    stage: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    snapshot: &Snapshot,
) -> io::Result<Applied> {
    let mut check = ByteCheck {
        files: Default::default(),
        disposable: Default::default(),
        stash: target.stash.to_path_buf(),
        save_lock: target.save_lock.to_path_buf(),
    };
    let mut incoming = std::collections::BTreeMap::new();
    for change in changes {
        match change {
            Change::Write { path, old, new } => {
                if let Some(old) = old {
                    check.files.insert(path.clone(), *old);
                }
                incoming.insert(path.clone(), *new);
            }
            Change::Delete { path, old } => {
                check.files.insert(path.clone(), *old);
            }
        }
    }
    let id = target.trash.begin_file_set(FileSetItem {
        kind,
        layer: Some(target.layer),
        entries: changes.len() as u64,
        source: target.folder.to_path_buf(),
        paths: changes.iter().map(|change| change.path().clone()).collect(),
        incoming,
        check: Some(check),
    })?;
    kill::point("update:recorded");
    let mut applied = Applied {
        item: Some(id),
        ..Applied::default()
    };
    for change in changes {
        let staged = target.trash.file_set_path(&id, change.path());
        if let Change::Write { path, .. } = change {
            if let Some(parent) = staged.parent() {
                fs::create_dir_all(parent)?;
            }
            stage(path, &staged)?;
            kill::point("update:staged");
        }
        settle(target, &id, change, snapshot, &mut applied)?;
        kill::point("update:settled");
    }
    target.trash.finish_file_set(&id)?;
    Ok(applied)
}

/// Finishes an Update a kill interrupted, from its trash record: each path whose swap is not
/// made yet is made now (re-staged if its staged copy is missing), then the item may drain.
pub fn recover(
    target: &Target<'_>,
    id: &ItemId,
    stage: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    snapshot: &Snapshot,
) -> io::Result<Applied> {
    let record = target
        .trash
        .record(id)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("trash record {id}")))?;
    let mut applied = Applied {
        item: Some(*id),
        ..Applied::default()
    };
    if record.moved {
        return Ok(applied);
    }
    let Shape::FileSet { paths, incoming } = &record.shape else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a file-set item",
        ));
    };
    let check = record.check.as_ref();
    for path in paths {
        let staged = target.trash.file_set_path(id, path);
        let live = target.folder.join(os_path(path));
        let change = match incoming.get(path) {
            Some(new) => {
                if holds(&live, new)? {
                    continue;
                }
                if !holds(&staged, new)? {
                    if let Some(parent) = staged.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    // A partial staged copy is ours and holds nothing else.
                    remove_if_present(&staged)?;
                    stage(path, &staged)?;
                }
                Change::Write {
                    path: path.clone(),
                    old: check.and_then(|check| check.files.get(path).copied()),
                    new: *new,
                }
            }
            None => match check.and_then(|check| check.files.get(path)) {
                Some(old) => Change::Delete {
                    path: path.clone(),
                    old: *old,
                },
                None => continue,
            },
        };
        settle(target, id, &change, snapshot, &mut applied)?;
    }
    target.trash.finish_file_set(id)?;
    Ok(applied)
}

/// True if `path` is a file with exactly the expected content.
fn holds(path: &Path, expected: &Expected) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.len() != expected.size {
        return Ok(false);
    }
    Ok(hash::content_of(path, &meta)? == expected.hash)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn settle(
    target: &Target<'_>,
    id: &ItemId,
    change: &Change,
    snapshot: &Snapshot,
    applied: &mut Applied,
) -> io::Result<()> {
    let path = change.path();
    let live = target.folder.join(os_path(path));
    let staged = target.trash.file_set_path(id, path);
    let current = match fs::symlink_metadata(&live) {
        Ok(meta) => Some(meta),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(meta) = &current {
        let used = snapshot.file(meta);
        if !used.mapped.is_empty() || !used.unknown.is_empty() {
            if matches!(change, Change::Write { .. }) {
                // The staged copy is Javelin's own copy of bytes the store holds.
                remove_if_present(&staged)?;
            }
            let mut pids = used.mapped;
            pids.extend(used.unknown);
            applied.skipped.push(Skipped {
                path: path.clone(),
                pids,
            });
            return Ok(());
        }
    }
    match (change, current) {
        (Change::Write { .. }, Some(_)) => {
            rename::exchange(&staged, &live)?;
            applied.replaced.push(path.clone());
        }
        (Change::Write { .. }, None) => {
            if let Some(parent) = live.parent() {
                fs::create_dir_all(parent)?;
            }
            rename::rename_new(&staged, &live)?;
            applied.added.push(path.clone());
        }
        (Change::Delete { .. }, Some(_)) => {
            let record = target
                .trash
                .record(id)?
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            target.trash.move_file(&record, path)?;
            applied.deleted.push(path.clone());
        }
        (Change::Delete { .. }, None) => {}
    }
    Ok(())
}
