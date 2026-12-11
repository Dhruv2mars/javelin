use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs, io,
    path::{Path, PathBuf},
};

use javelin_model::{ActionId, ContentId, LayerId, Mode, RepoPath};
use serde::{Deserialize, Serialize};

/// One trash item, named by a random 128-bit ID. Its folder in the trash and its record share
/// the name, so a folder without a record is recognisable as one.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ItemId(ActionId);

impl ItemId {
    pub fn generate() -> io::Result<Self> {
        ActionId::generate()
            .map(Self)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    pub fn parse(value: &str) -> Option<Self> {
        ActionId::parse(value).ok().map(Self)
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// What a trash item came from (vcs.md section 4: one item per operation, never per file).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// A hibernated Layer's folder, with the index its scan wrote.
    Hibernation,
    /// The files an Update displaced.
    Update,
    /// The files a Stack displaced.
    Stack,
    /// The files a narrow removed from a sparse Layer.
    Narrow,
    /// A closed Layer's folder.
    Close,
    /// An evicted dependency tree; the record names its key.
    Eviction,
    /// A dropped warm build folder.
    WarmFolder,
    /// A spare clone of the base.
    SpareClone,
    /// A base copy that was replaced.
    OldBase,
    /// A leftover or discarded build tree, or a half-made rebuild.
    BuildTree,
    /// What is left of a hibernation stub once a reopen has taken its files.
    Stub,
}

/// A folder's identity: device and inode, plus the birth time where the filesystem keeps one,
/// because Linux filesystems reuse inode numbers and a rebuilt folder must never match.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
    pub born: Option<(u64, u32)>,
}

impl Identity {
    /// The identity of what `path` names (never following a link), or `None` if nothing is there.
    /// The same form [`crate::at::Stat::identity`] gives.
    pub fn of(path: &Path) -> io::Result<Option<Self>> {
        #[cfg(unix)]
        {
            Ok(crate::at::lstat(path)?.map(|stat| stat.identity()))
        }
        #[cfg(not(unix))]
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(Self::from_meta(&meta))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn from_meta(meta: &fs::Metadata) -> Self {
        let born = meta
            .created()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|since| (since.as_secs(), since.subsec_nanos()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            #[cfg(target_vendor = "apple")]
            let dev = u64::from(meta.dev() as u32);
            #[cfg(not(target_vendor = "apple"))]
            let dev = meta.dev();
            Self {
                dev,
                ino: meta.ino(),
                born,
            }
        }
        #[cfg(not(unix))]
        {
            // Stable Rust on Windows exposes no file index; the creation time stands in.
            Self {
                dev: 0,
                ino: 0,
                born,
            }
        }
    }
}

/// What a covered file must still be for the drainer to delete it: the content the log or the
/// base holds, its size and its mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Expected {
    pub hash: ContentId,
    pub size: u64,
    pub mode: Mode,
}

impl Expected {
    pub fn of_bytes(bytes: &[u8], mode: Mode) -> Self {
        Self {
            hash: ContentId::of(bytes),
            size: bytes.len() as u64,
            mode,
        }
    }
}

/// The byte check an item carries: the path-to-hash list of files it covers (paths relative to
/// the item's root), the disposable build and cache folders where only listed files are
/// checked, and where mismatches go: the Layer's stash, moved under its save lock. Both paths
/// must lie inside the machine's Javelin folder; a record naming anything else is refused.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ByteCheck {
    pub files: BTreeMap<RepoPath, Expected>,
    pub disposable: BTreeSet<RepoPath>,
    pub stash: PathBuf,
    pub save_lock: PathBuf,
    /// A hibernation's Layer folder. When the Layer has been reopened by the time a mismatch is
    /// found, the file goes back into the live folder at its path (beside a taken name as a
    /// recovery copy, never over it) rather than into the stash.
    #[serde(default)]
    pub live_folder: Option<PathBuf>,
}

impl ByteCheck {
    /// True when `folder` is a disposable folder or inside one.
    pub fn disposable_folder(&self, folder: &RepoPath) -> bool {
        self.disposable.contains(folder) || folder.ancestors().any(|a| self.disposable.contains(&a))
    }
}

/// How an item was moved into the trash.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shape {
    /// One folder renamed whole; recovery tells the moved folder from a rebuilt one by identity.
    Folder { identity: Identity },
    /// Files an operation moves one by one (Update, Stack, narrow). Every path is listed before
    /// the first move. `incoming` is what an Update put in place of each path.
    FileSet {
        paths: Vec<RepoPath>,
        #[serde(default)]
        incoming: BTreeMap<RepoPath, Expected>,
        /// The item folder's own identity, recorded once it is made and before anything moves
        /// into it; the drainer checks it before deleting anything.
        #[serde(default)]
        identity: Option<Identity>,
        /// Each path's identity in the source before the move (a narrow's prefixes), so its
        /// recovery recognises a finished move and never moves a path a tool recreated.
        #[serde(default)]
        sources: BTreeMap<RepoPath, Identity>,
        /// Each staged incoming file's identity, recorded before the first exchange, so an
        /// Update's recovery tells its own staging from displaced content.
        #[serde(default)]
        staged: BTreeMap<RepoPath, Identity>,
        /// Paths an Update left alone because a process maps them writable, with their old and
        /// intended states. Written before the item may drain; recovery hands them back.
        #[serde(default)]
        skipped: Vec<SkipRecord>,
    },
}

/// One skipped path, as the trash record keeps it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SkipRecord {
    pub path: RepoPath,
    /// The reference state it had (None: untracked).
    pub old: Option<Expected>,
    /// The state the Update meant to put there (None: a delete).
    pub new: Option<Expected>,
    pub pids: Vec<u32>,
}

/// One trash item's durable record, written and flushed before anything moves.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub format: u32,
    pub id: ItemId,
    pub kind: ItemKind,
    pub layer: Option<LayerId>,
    /// Entries the item holds; they stay charged until unlinked.
    pub entries: u64,
    /// Where the folder (or, for a file set, the root its paths are under) was.
    pub source: PathBuf,
    /// The item's folder in the trash.
    pub trash_path: PathBuf,
    pub shape: Shape,
    /// The dependency key, for evictions. For other items, the budget charge the item's
    /// entries stay under until they are unlinked, when the item was charged under a key of
    /// its own (see [`crate::hooks::Trash`]).
    pub key: Option<String>,
    /// None for items deleted unchecked: evictions, spare clones, old bases, build trees.
    pub check: Option<ByteCheck>,
    /// Set, and flushed, once the item is wholly in the trash; only then may it drain.
    pub moved: bool,
    /// Nanoseconds since the epoch when the record was written; the drain order.
    pub created: u64,
}

pub const FORMAT: u32 = 1;
