//! The trash queue (vcs.md section 4): nothing is deleted in place. A doomed folder is renamed
//! into the volume's trash folder under a durable record, and one drainer deletes items one at
//! a time. A file whose bytes are supposedly held elsewhere is deleted only after the byte
//! check: its hash, read uncached once no process can write it, still matches. Anything else
//! goes to the Layer's stash.
//!
//! The trash folder is the queue, so a killed drain resumes on its own. Records live in their
//! own folder; a folder in the trash with no record is reported and never deleted.
//!
//! A record is data, not authority. The trash folder sits directly in the machine's Javelin
//! folder, and an item's trash path is always that folder plus the item's ID, never the path a
//! record names. Every other path a record holds (the source, the stash, the save lock, a live
//! Layer folder) must lie inside the machine's Javelin folder, and is opened component by
//! component from it with no-follow ([`crate::at`]). A record that fails a check is kept and
//! reported, and nothing is moved or deleted for it. Before anything in an item is deleted, the
//! item folder's identity (device and inode, recorded before it was moved or made) must match.
//!
//! Every folder move into the trash, by its owner or by recovery, runs under one moves lock,
//! so an owner and a recovery can never interleave between each other's checks.

mod drain;
pub mod freeze;
pub mod hash;
pub(crate) mod kill;
pub(crate) mod place;
mod record;
pub mod rename;
pub mod update;

use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use javelin_model::{LayerId, RepoPath};
use javelin_os::{FileLock, flush_dir, write_atomic};

use crate::at::{self, Dir};

pub use drain::{
    DrainEvent, DrainOptions, DrainReport, Load, NoLoad, StashReason, Stashed, should_pause,
};
pub use record::{ByteCheck, Expected, Identity, ItemId, ItemKind, Record, Shape, SkipRecord};

/// One volume's trash: the folder items are renamed into, and the folder their records live
/// in. The trash folder sits directly in the machine's Javelin folder (its parent), and the
/// records folder must be inside that folder too.
#[derive(Clone, Debug)]
pub struct Trash {
    root: PathBuf,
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
    /// A preallocated ID, so the operation's intent can name the item before its record
    /// exists; None draws a fresh one.
    pub id: Option<ItemId>,
    pub kind: ItemKind,
    pub layer: Option<LayerId>,
    pub entries: u64,
    /// The folder the paths are relative to (the Layer folder).
    pub source: PathBuf,
    pub paths: Vec<RepoPath>,
    pub incoming: std::collections::BTreeMap<RepoPath, Expected>,
    /// Each path's identity in the source before the move, where the operation knows it.
    pub sources: std::collections::BTreeMap<RepoPath, Identity>,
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
    /// Records that failed a check, with why: kept, and nothing done for them.
    pub refused: Vec<(PathBuf, String)>,
}

/// Everything in the trash.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    pub records: Vec<Record>,
    /// Folders in the trash that no record names. Never deleted, only reported.
    pub unrecorded: Vec<PathBuf>,
    /// Record files that could not be read. Their items are left alone.
    pub damaged: Vec<PathBuf>,
    /// Record files that read but failed a check (wrong format, another item's ID, a path
    /// outside the machine's Javelin folder), with why. Their items are left alone.
    pub refused: Vec<(PathBuf, String)>,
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

/// Ignores a missing entry.
pub(crate) fn present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl Trash {
    /// Opens (creating if needed) a trash folder and its records folder. The trash folder's
    /// parent is the machine's Javelin folder; the records folder must be inside it.
    pub fn open(dir: &Path, records: &Path) -> io::Result<Self> {
        let root = dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the trash folder must sit in the machine's Javelin folder",
                )
            })?
            .to_path_buf();
        if at::inside(&root, records).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the records folder {} is outside {}",
                    records.display(),
                    root.display()
                ),
            ));
        }
        fs::create_dir_all(dir)?;
        fs::create_dir_all(records)?;
        Ok(Self {
            root,
            dir: dir.to_path_buf(),
            records: records.to_path_buf(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The machine's Javelin folder: every path a record names must be inside it.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `path` relative to the machine's Javelin folder, or an error if it lies outside.
    pub(crate) fn confined(&self, path: &Path) -> io::Result<PathBuf> {
        at::inside(&self.root, path).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is outside the machine's Javelin folder {}",
                    path.display(),
                    self.root.display()
                ),
            )
        })
    }

    fn root_dir(&self) -> io::Result<Dir> {
        Dir::open(&self.root)
    }

    /// A folder inside the machine's Javelin folder, opened from it with no-follow.
    pub(crate) fn open_under(&self, path: &Path, create: bool) -> io::Result<Dir> {
        let rel = self.confined(path)?;
        self.root_dir()?.walk(&rel, create)
    }

    /// The folder holding `path` (inside the machine's Javelin folder) and its last name.
    pub(crate) fn parent_under(&self, path: &Path, create: bool) -> io::Result<(Dir, OsString)> {
        let rel = self.confined(path)?;
        let (dir, name) = self.root_dir()?.parent(&rel, create)?;
        Ok((dir, name.to_os_string()))
    }

    pub(crate) fn trash_dir(&self) -> io::Result<Dir> {
        self.open_under(&self.dir, false)
    }

    /// Takes a Layer's save lock from a checked path: inside the machine's Javelin folder, no
    /// link on the way, and not a link itself.
    pub(crate) fn save_lock(&self, path: &Path) -> io::Result<FileLock> {
        let (dir, name) = self.parent_under(path, false)?;
        if dir
            .stat(&name)?
            .is_some_and(|stat| stat.kind != at::Kind::File)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not a plain lock file", path.display()),
            ));
        }
        FileLock::acquire(path)
    }

    /// The one lock every folder move into the trash runs under, owner and recovery alike.
    fn moves_lock(&self) -> io::Result<FileLock> {
        FileLock::acquire(&self.records.join("moves.lock"))
    }

    fn record_path(&self, id: &ItemId) -> PathBuf {
        self.records.join(format!("{id}.json"))
    }

    fn trash_path(&self, id: &ItemId) -> PathBuf {
        self.dir.join(id.to_string())
    }

    fn write_record(&self, record: &Record) -> io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        write_atomic(&self.record_path(&record.id), &bytes, true)
    }

    /// Why a record read from `id`'s file can't be trusted, if it can't.
    fn validate(&self, id: &ItemId, record: &Record) -> Result<(), String> {
        if record.format != record::FORMAT {
            return Err(format!("record format {}", record.format));
        }
        if record.id != *id {
            return Err(format!("the file for {id} holds item {}", record.id));
        }
        if record.trash_path != self.trash_path(id) {
            return Err(format!(
                "trash path {} is not {}",
                record.trash_path.display(),
                self.trash_path(id).display()
            ));
        }
        let mut paths = vec![&record.source];
        if let Some(check) = &record.check {
            paths.push(&check.stash);
            paths.push(&check.save_lock);
            paths.extend(check.live_folder.as_ref());
        }
        for path in paths {
            if at::inside(&self.root, path).is_none() {
                return Err(format!(
                    "{} is outside the machine's Javelin folder",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    /// Reads `id`'s record: None if there is none, Err(InvalidData) if it can't be read,
    /// Ok(Some(Err(why))) if it fails a check.
    fn load(&self, id: &ItemId) -> io::Result<Option<Result<Record, String>>> {
        let Some(bytes) = present(fs::read(self.record_path(id)))? else {
            return Ok(None);
        };
        let record: Record = serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(Some(self.validate(id, &record).map(|()| record)))
    }

    /// The record for `id`, if there is one. A record that fails a check is an InvalidData
    /// error saying why.
    pub fn record(&self, id: &ItemId) -> io::Result<Option<Record>> {
        match self.load(id)? {
            None => Ok(None),
            Some(Ok(record)) => Ok(Some(record)),
            Some(Err(why)) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("trash record {id} refused: {why}"),
            )),
        }
    }

    /// Removes a record. Its item must be gone, or kept by its owner on purpose.
    pub fn retire(&self, id: &ItemId) -> io::Result<()> {
        present(fs::remove_file(self.record_path(id)))?;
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
            trash_path: self.trash_path(&id),
            shape,
            key: None,
            check: None,
            moved: false,
            created: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos() as u64),
        }
    }

    fn refuse_invalid(&self, record: &Record) -> io::Result<()> {
        self.validate(&record.id, record)
            .map_err(|why| io::Error::new(io::ErrorKind::InvalidInput, why))
    }

    /// Moves a folder into the trash: the record is written and flushed, the folder renamed, both
    /// folders flushed, then the record is marked moved and flushed. If the ID already has a
    /// record (an owner resuming after a kill), that record's move is finished instead.
    pub fn trash_folder(&self, item: FolderItem) -> io::Result<ItemId> {
        at::require("the trash")?;
        let _moves = self.moves_lock()?;
        let id = match item.id {
            Some(id) => id,
            None => ItemId::generate()?,
        };
        if self.record(&id)?.is_some() {
            self.finish_move_locked(&id)?;
            return Ok(id);
        }
        let (source, leaf) = self.parent_under(&item.source, false)?;
        let identity = source
            .stat(&leaf)?
            .ok_or_else(|| not_found(item.source.display()))?
            .identity();
        let mut record = Record {
            layer: item.layer,
            entries: item.entries,
            key: item.key,
            check: item.check,
            ..self.new_record(id, item.kind, &item.source, Shape::Folder { identity })
        };
        self.refuse_invalid(&record)?;
        let trash = self.trash_dir()?;
        self.write_record(&record)?;
        kill::point("trash:recorded");
        if let Err(error) = source.rename_new(&leaf, &trash, &OsString::from(id.to_string())) {
            // Nothing moved; the record would only be retired by recovery.
            self.retire(&id)?;
            return Err(error);
        }
        kill::point("trash:renamed");
        trash.sync()?;
        source.sync()?;
        kill::point("trash:flushed");
        self.mark_moved(&mut record)?;
        Ok(id)
    }

    /// Finishes an unmoved folder record, by the three cases: the trash path has the recorded
    /// identity (mark it moved), else the source still has it (redo the rename), else retire
    /// the record. A folder rebuilt at the source has another identity, so it is never trashed.
    pub fn finish_move(&self, id: &ItemId) -> io::Result<MoveOutcome> {
        at::require("the trash")?;
        let _moves = self.moves_lock()?;
        self.finish_move_locked(id)
    }

    fn finish_move_locked(&self, id: &ItemId) -> io::Result<MoveOutcome> {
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
        let trash = self.trash_dir()?;
        let name = OsString::from(id.to_string());
        // The source's folder, if it is still a folder reachable without a link.
        let source = match self.parent_under(&record.source, false) {
            Ok(source) => Some(source),
            Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => None,
            Err(error) => return Err(error),
        };
        let in_trash = trash.stat(&name)?.map(|stat| stat.identity());
        kill::point("trash:recovery-checked");
        if in_trash == Some(identity) {
            trash.sync()?;
            if let Some((source, _)) = &source {
                source.sync()?;
            }
            self.mark_moved(&mut record)?;
            return Ok(MoveOutcome::Marked);
        }
        if let Some((source, leaf)) = &source
            && source.stat(leaf)?.map(|stat| stat.identity()) == Some(identity)
        {
            source.rename_new(leaf, &trash, &name)?;
            trash.sync()?;
            source.sync()?;
            self.mark_moved(&mut record)?;
            return Ok(MoveOutcome::Redone);
        }
        self.retire(id)?;
        Ok(MoveOutcome::Retired)
    }

    /// Starts a file-set item: the record, listing every path, is written and flushed before
    /// the operation moves anything; then the item folder is made and its identity recorded.
    /// The item's folder mirrors the source layout.
    pub fn begin_file_set(&self, item: FileSetItem) -> io::Result<ItemId> {
        at::require("the trash")?;
        let id = match item.id {
            Some(id) => id,
            None => ItemId::generate()?,
        };
        if self.load(&id)?.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("trash record {id} exists"),
            ));
        }
        let shape = Shape::FileSet {
            paths: item.paths,
            incoming: item.incoming,
            identity: None,
            sources: item.sources,
            staged: Default::default(),
            skipped: Vec::new(),
        };
        let mut record = Record {
            layer: item.layer,
            entries: item.entries,
            check: item.check,
            ..self.new_record(id, item.kind, &item.source, shape)
        };
        self.refuse_invalid(&record)?;
        let trash = self.trash_dir()?;
        self.write_record(&record)?;
        kill::point("fileset:recorded");
        let name = OsString::from(id.to_string());
        trash.mkdir(&name)?;
        kill::point("fileset:made");
        let made = trash
            .stat(&name)?
            .ok_or_else(|| not_found(self.trash_path(&id).display()))?;
        if let Shape::FileSet { identity, .. } = &mut record.shape {
            *identity = Some(made.identity());
        }
        self.write_record(&record)?;
        trash.sync()?;
        Ok(id)
    }

    /// Where `path` of a file-set item lives in the trash.
    pub fn file_set_path(&self, id: &ItemId, path: &RepoPath) -> PathBuf {
        self.trash_path(id).join(os_path(path))
    }

    /// The item folder of a record, checked against its recorded identity.
    pub(crate) fn item_dir(&self, record: &Record) -> io::Result<Dir> {
        let recorded = match &record.shape {
            Shape::Folder { identity } => Some(*identity),
            Shape::FileSet { identity, .. } => *identity,
        };
        let trash = self.trash_dir()?;
        let name = OsString::from(record.id.to_string());
        let dir = trash.open_dir(&name)?;
        if recorded != Some(dir.stat_self()?.identity()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "trash item {} is not the folder its record names",
                    record.id
                ),
            ));
        }
        Ok(dir)
    }

    /// Changes an unmoved file-set record (an Update's staged identities and skips).
    pub(crate) fn update_file_set(
        &self,
        id: &ItemId,
        change: impl FnOnce(&mut Shape),
    ) -> io::Result<Record> {
        let mut record = self
            .record(id)?
            .ok_or_else(|| not_found(format!("trash record {id}")))?;
        change(&mut record.shape);
        self.write_record(&record)?;
        Ok(record)
    }

    /// Moves one listed path from the source into the item. False if the source has nothing
    /// there that is the path's recorded entry; true if the item holds it (now or already).
    pub fn move_file(&self, record: &Record, path: &RepoPath) -> io::Result<bool> {
        let item = self.item_dir(record)?;
        let source = self.open_under(&record.source, false)?;
        let rel = os_path(path);
        let recorded = match &record.shape {
            Shape::FileSet { sources, .. } => sources.get(path).copied(),
            Shape::Folder { .. } => None,
        };
        if let Some(identity) = recorded
            && item.stat_rel(&rel)?.map(|stat| stat.identity()) == Some(identity)
        {
            return Ok(true);
        }
        let (from, leaf) = match source.parent(&rel, false) {
            Ok(found) => found,
            Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let Some(stat) = from.stat(leaf)? else {
            return Ok(false);
        };
        if recorded.is_some_and(|identity| identity != stat.identity()) {
            // A tool made a new entry at the path since it was recorded: not ours to move.
            return Ok(false);
        }
        let (to, to_leaf) = item.parent(&rel, true)?;
        from.rename_new(leaf, &to, to_leaf)?;
        Ok(true)
    }

    /// Ends a file-set item's moves: the item and the source folders are flushed, then the
    /// record is marked moved, so it may drain.
    pub fn finish_file_set(&self, id: &ItemId) -> io::Result<()> {
        let mut record = self
            .record(id)?
            .ok_or_else(|| not_found(format!("trash record {id}")))?;
        let item = self.item_dir(&record)?;
        let source = present(self.open_under(&record.source, false))?;
        if let Shape::FileSet { paths, .. } = &record.shape {
            let mut folders = std::collections::BTreeSet::new();
            for path in paths {
                folders.insert(os_path(path).parent().map(Path::to_path_buf));
            }
            for folder in folders {
                let (in_item, in_source) = match folder.filter(|f| !f.as_os_str().is_empty()) {
                    Some(folder) => (
                        present(item.walk(&folder, false))?,
                        match &source {
                            Some(source) => match source.walk(&folder, false) {
                                Ok(dir) => Some(dir),
                                Err(error)
                                    if error.kind() == io::ErrorKind::NotFound
                                        || at::blocked(&error) =>
                                {
                                    None
                                }
                                Err(error) => return Err(error),
                            },
                            None => None,
                        },
                    ),
                    None => (
                        Some(item.try_clone()?),
                        source.as_ref().map(Dir::try_clone).transpose()?,
                    ),
                };
                for dir in in_item.iter().chain(in_source.iter()) {
                    dir.sync()?;
                }
            }
        }
        self.trash_dir()?.sync()?;
        self.mark_moved(&mut record)
    }

    /// Drops a file-set item none of whose paths was moved (its operation was undone). Refuses
    /// if the item holds anything.
    pub fn cancel_file_set(&self, id: &ItemId) -> io::Result<()> {
        let trash = self.trash_dir()?;
        present(trash.remove(&OsString::from(id.to_string()), true))?;
        trash.sync()?;
        self.retire(id)
    }

    /// Recovers every unmoved folder record (the three cases), leaving file sets and
    /// evictions to their own operations.
    pub fn recover(&self) -> io::Result<Recovery> {
        let mut recovery = Recovery::default();
        let listing = self.list()?;
        recovery.refused = listing.refused;
        for record in listing.records {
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

    /// Every valid record, oldest first; every record refused or unreadable; and every folder
    /// in the trash no record names.
    pub fn list(&self) -> io::Result<Listing> {
        let mut listing = Listing::default();
        let mut named = std::collections::BTreeSet::new();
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
            named.insert(OsString::from(id.to_string()));
            match self.load(&id) {
                Ok(Some(Ok(record))) => listing.records.push(record),
                Ok(Some(Err(why))) => listing.refused.push((entry.path(), why)),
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

/// The budget's view of the trash ([`crate::hooks::Trash`]): a folder (or a file) the
/// machine crate drops (a half-made Layer, a spare clone, an old base) becomes one item,
/// deleted unchecked. A charge it names goes on the record, so whoever credits the drain knows
/// which charge the item's entries stay under until they are unlinked.
impl crate::hooks::Trash for Trash {
    fn trash(&mut self, path: &Path, charge: Option<&str>) -> crate::Result<()> {
        let entries = match fs::symlink_metadata(path)? {
            meta if meta.is_dir() => count_entries(path)? + 1,
            _ => 1,
        };
        let kind = match charge {
            Some(key) if key.starts_with("trash/spare/") => ItemKind::SpareClone,
            _ => ItemKind::BuildTree,
        };
        self.trash_folder(FolderItem {
            id: None,
            kind,
            layer: None,
            entries,
            source: path.to_path_buf(),
            key: charge.map(str::to_owned),
            check: None,
        })?;
        Ok(())
    }
}

// The scenarios need the anchored operations; [`crate::at`] tests the refusal elsewhere.
#[cfg(all(test, unix))]
mod tests;
