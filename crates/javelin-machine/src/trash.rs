//! The trash queue (vcs.md section 4): nothing is deleted in place. A doomed folder is renamed
//! into the volume's trash folder under a durable record, and one drainer deletes items one at
//! a time. A file whose bytes are supposedly held elsewhere is deleted only after the byte
//! check: its hash, read uncached once no process can write it, still matches. Anything else
//! goes to the Layer's stash.
//!
//! The trash folder is the queue, so a killed drain resumes on its own. Records live in their
//! own folder; a folder in the trash with no record is reported and never deleted.

mod drain;
pub mod freeze;
pub mod hash;
pub(crate) mod kill;
pub(crate) mod place;
mod record;
pub mod rename;
pub mod update;

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use javelin_model::{LayerId, RepoPath};
use javelin_os::{flush_dir, write_atomic};

pub use drain::{
    DrainEvent, DrainOptions, DrainReport, Load, NoLoad, StashReason, Stashed, should_pause,
};
pub use record::{ByteCheck, Expected, Identity, ItemId, ItemKind, Record, Shape};

/// One volume's trash: the folder items are renamed into, and the folder their records live
/// in. Both must be on the Layers' volume.
#[derive(Clone, Debug)]
pub struct Trash {
    dir: PathBuf,
    records: PathBuf,
}

/// A folder to trash whole.
#[derive(Clone, Debug)]
pub struct FolderItem {
    /// A fixed ID lets an owner resume its own move after a kill; None draws a fresh one.
    pub id: Option<ItemId>,
    pub kind: ItemKind,
    pub layer: Option<LayerId>,
    pub entries: u64,
    pub source: PathBuf,
    pub key: Option<String>,
    pub check: Option<ByteCheck>,
}

/// Files an operation moves into the trash one by one.
#[derive(Clone, Debug)]
pub struct FileSetItem {
    pub kind: ItemKind,
    pub layer: Option<LayerId>,
    pub entries: u64,
    /// The folder the paths are relative to (the Layer folder).
    pub source: PathBuf,
    pub paths: Vec<RepoPath>,
    pub incoming: std::collections::BTreeMap<RepoPath, Expected>,
    pub check: Option<ByteCheck>,
}

/// What recovering one unmoved folder record did (the three cases of vcs.md section 4).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MoveOutcome {
    /// It was already marked moved.
    AlreadyMoved,
    /// The trash path held the recorded folder; the record is now marked moved.
    Marked,
    /// The source still held the recorded folder; the rename was redone.
    Redone,
    /// Neither path held it (a folder rebuilt at the source is a different folder); the record
    /// is retired and nothing moved.
    Retired,
}

/// What [`Trash::recover`] found.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Recovery {
    pub marked: Vec<ItemId>,
    pub redone: Vec<ItemId>,
    pub retired: Vec<ItemId>,
    /// Unmoved records their own operation must finish: file sets and evictions.
    pub waiting: Vec<ItemId>,
}

/// Everything in the trash.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub records: Vec<Record>,
    /// Folders in the trash that no record names. Never deleted, only reported.
    pub unrecorded: Vec<PathBuf>,
    /// Record files that could not be read. Their items are left alone.
    pub damaged: Vec<PathBuf>,
}

fn not_found(what: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, what.to_string())
}

/// A relative OS path as a repo path, if it is one.
pub(crate) fn repo_path(rel: &Path) -> Option<RepoPath> {
    let mut text = String::new();
    for component in rel.components() {
        let std::path::Component::Normal(name) = component else {
            return None;
        };
        if !text.is_empty() {
            text.push('/');
        }
        text.push_str(name.to_str()?);
    }
    RepoPath::parse(&text).ok()
}

/// A repo path as a relative OS path.
pub(crate) fn os_path(path: &RepoPath) -> PathBuf {
    path.components().collect()
}

/// Counts every entry below `path` (files, links and folders), not `path` itself.
pub(crate) fn count_entries(path: &Path) -> io::Result<u64> {
    let mut count = 0;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            count += 1;
            if entry.file_type()?.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(count)
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

impl Trash {
    /// Opens (creating if needed) a trash folder and its records folder.
    pub fn open(dir: &Path, records: &Path) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        fs::create_dir_all(records)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            records: records.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn record_path(&self, id: &ItemId) -> PathBuf {
        self.records.join(format!("{id}.json"))
    }

    fn write_record(&self, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        write_atomic(&self.record_path(&record.id), &bytes, true)
    }

    /// The record for `id`, if there is one.
    pub fn record(&self, id: &ItemId) -> io::Result<Option<Record>> {
        match fs::read(self.record_path(id)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Removes a record. Its item must be gone, or kept by its owner on purpose.
    pub fn retire(&self, id: &ItemId) -> io::Result<()> {
        match fs::remove_file(self.record_path(id)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        flush_dir(&self.records)
    }

    fn mark_moved(&self, record: &mut Record) -> io::Result<()> {
        record.moved = true;
        self.write_record(record)
    }

    /// A fresh, unmoved record; callers fill in the rest.
    fn new_record(&self, id: ItemId, kind: ItemKind, source: &Path, shape: Shape) -> Record {
        Record {
            format: record::FORMAT,
            id,
            kind,
            layer: None,
            entries: 0,
            source: source.to_path_buf(),
            trash_path: self.dir.join(id.to_string()),
            shape,
            key: None,
            check: None,
            moved: false,
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos() as u64),
        }
    }

    /// Moves a folder into the trash: the record is written and flushed, the folder renamed, both
    /// folders flushed, then the record is marked moved and flushed. If the ID already has a
    /// record (an owner resuming after a kill), that record's move is finished instead.
    pub fn trash_folder(&self, item: FolderItem) -> io::Result<ItemId> {
        let id = match item.id {
            Some(id) => id,
            None => ItemId::generate()?,
        };
        if self.record(&id)?.is_some() {
            self.finish_move(&id)?;
            return Ok(id);
        }
        let identity =
            Identity::of(&item.source)?.ok_or_else(|| not_found(item.source.display()))?;
        let mut record = Record {
            layer: item.layer,
            entries: item.entries,
            key: item.key,
            check: item.check,
            ..self.new_record(id, item.kind, &item.source, Shape::Folder { identity })
        };
        self.write_record(&record)?;
        kill::point("trash:recorded");
        if let Err(error) = rename::rename_new(&item.source, &record.trash_path) {
            // A drainer's recovery may have moved it first; then the item is in the trash.
            if Identity::of(&record.trash_path)? == Some(identity) {
                record.moved = true;
                self.write_record(&record)?;
                return Ok(id);
            }
            // Nothing moved; the record would only be retired by recovery.
            self.retire(&id)?;
            return Err(error);
        }
        kill::point("trash:renamed");
        flush_dir(&self.dir)?;
        flush_dir(parent_of(&item.source))?;
        kill::point("trash:flushed");
        self.mark_moved(&mut record)?;
        Ok(id)
    }

    /// Finishes an unmoved folder record, by the three cases: the trash path has the recorded
    /// identity (mark it moved), else the source still has it (redo the rename), else retire
    /// the record. A folder rebuilt at the source has another identity, so it is never trashed.
    pub fn finish_move(&self, id: &ItemId) -> io::Result<MoveOutcome> {
        let mut record = self
            .record(id)?
            .ok_or_else(|| not_found(format!("trash record {id}")))?;
        if record.moved {
            return Ok(MoveOutcome::AlreadyMoved);
        }
        let Shape::Folder { identity } = record.shape else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a file set is finished by its own operation",
            ));
        };
        if Identity::of(&record.trash_path)? == Some(identity) {
            flush_dir(&self.dir)?;
            self.mark_moved(&mut record)?;
            return Ok(MoveOutcome::Marked);
        }
        if Identity::of(&record.source)? == Some(identity) {
            if let Err(error) = rename::rename_new(&record.source, &record.trash_path) {
                // The owner, still running, may have moved it first.
                if Identity::of(&record.trash_path)? == Some(identity) {
                    flush_dir(&self.dir)?;
                    self.mark_moved(&mut record)?;
                    return Ok(MoveOutcome::Marked);
                }
                return Err(error);
            }
            flush_dir(&self.dir)?;
            flush_dir(parent_of(&record.source))?;
            self.mark_moved(&mut record)?;
            return Ok(MoveOutcome::Redone);
        }
        self.retire(id)?;
        Ok(MoveOutcome::Retired)
    }

    /// Starts a file-set item: the record, listing every path, is written and flushed before
    /// the operation moves anything. The item's folder mirrors the source layout.
    pub fn begin_file_set(&self, item: FileSetItem) -> io::Result<ItemId> {
        let id = ItemId::generate()?;
        let shape = Shape::FileSet {
            paths: item.paths,
            incoming: item.incoming,
        };
        let record = Record {
            layer: item.layer,
            entries: item.entries,
            check: item.check,
            ..self.new_record(id, item.kind, &item.source, shape)
        };
        self.write_record(&record)?;
        fs::create_dir(&record.trash_path)?;
        flush_dir(&self.dir)?;
        Ok(id)
    }

    /// Where `path` of a file-set item lives in the trash.
    pub fn file_set_path(&self, id: &ItemId, path: &RepoPath) -> PathBuf {
        self.dir.join(id.to_string()).join(os_path(path))
    }

    /// Moves one listed path from the source into the item. False if the source had nothing
    /// there; an error if the item already holds that path.
    pub fn move_file(&self, record: &Record, path: &RepoPath) -> io::Result<bool> {
        let from = record.source.join(os_path(path));
        if fs::symlink_metadata(&from).is_err() {
            return Ok(false);
        }
        let to = self.file_set_path(&record.id, path);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        rename::rename_new(&from, &to)?;
        Ok(true)
    }

    /// Ends a file-set item's moves: the item and the source folders are flushed, then the
    /// record is marked moved, so it may drain.
    pub fn finish_file_set(&self, id: &ItemId) -> io::Result<()> {
        let mut record = self
            .record(id)?
            .ok_or_else(|| not_found(format!("trash record {id}")))?;
        if let Shape::FileSet { paths, .. } = &record.shape {
            let mut folders = std::collections::BTreeSet::new();
            for path in paths {
                let rel = os_path(path);
                folders.insert(parent_of(&record.trash_path.join(&rel)).to_path_buf());
                folders.insert(parent_of(&record.source.join(&rel)).to_path_buf());
            }
            for folder in folders {
                match flush_dir(&folder) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                    _ => {}
                }
            }
        }
        flush_dir(&self.dir)?;
        self.mark_moved(&mut record)
    }

    /// Drops a file-set item none of whose paths was moved (its operation was undone). Refuses
    /// if the item holds anything.
    pub fn cancel_file_set(&self, id: &ItemId) -> io::Result<()> {
        let dir = self.dir.join(id.to_string());
        match fs::remove_dir(&dir) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        flush_dir(&self.dir)?;
        self.retire(id)
    }

    /// Recovers every unmoved folder record (the three cases), leaving file sets and
    /// evictions to their own operations.
    pub fn recover(&self) -> io::Result<Recovery> {
        let mut recovery = Recovery::default();
        for record in self.list()?.records {
            if record.moved {
                continue;
            }
            if matches!(record.shape, Shape::FileSet { .. }) || record.kind == ItemKind::Eviction {
                recovery.waiting.push(record.id);
                continue;
            }
            match self.finish_move(&record.id)? {
                MoveOutcome::Marked => recovery.marked.push(record.id),
                MoveOutcome::Redone => recovery.redone.push(record.id),
                MoveOutcome::Retired => recovery.retired.push(record.id),
                MoveOutcome::AlreadyMoved => {}
            }
        }
        Ok(recovery)
    }

    /// Every record, oldest first, and every folder in the trash no record names.
    pub fn list(&self) -> io::Result<Listing> {
        let mut listing = Listing::default();
        for entry in fs::read_dir(&self.records)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .and_then(ItemId::parse)
            else {
                continue;
            };
            match self.record(&id) {
                Ok(Some(record)) => listing.records.push(record),
                Ok(None) => {}
                Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                    listing.damaged.push(entry.path())
                }
                Err(error) => return Err(error),
            }
        }
        listing
            .records
            .sort_by_key(|record| (record.created, record.id));
        let named: std::collections::BTreeSet<_> = listing
            .records
            .iter()
            .filter_map(|record| {
                record
                    .trash_path
                    .file_name()
                    .map(|name| name.to_os_string())
            })
            .chain(
                listing
                    .damaged
                    .iter()
                    .filter_map(|path| path.file_stem().map(|stem| stem.to_os_string())),
            )
            .collect();
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !named.contains(&entry.file_name()) {
                listing.unrecorded.push(entry.path());
            }
        }
        listing.unrecorded.sort();
        Ok(listing)
    }
}

#[cfg(test)]
mod tests;
