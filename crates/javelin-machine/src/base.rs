//! Base copies: one read-only materialized folder per recent version, which Layers clone.
//!
//! A new base is built beside the current one (clone it, apply the change list, verify every
//! file by hash, write its index), then swapped in by replacing the `current` pointer, all
//! under an intent record. A create reads the pointer and holds a shared lease on that
//! version while it clones, so it never sees a half-moved base, and an old base is handed
//! to the trash only once no lease holds it.

use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

use javelin_model::{ContentId, Mode, RepoPath};
use javelin_os::FileLock;
use serde::{Deserialize, Serialize};

use crate::{
    BaseIndex, CloneReport, Error, IndexEntry, RepoLayout, Result, Trash, Volume, clone,
    index::write_index,
};

/// Where the bytes of a base's files come from: the local store, in the product.
pub trait ContentSource {
    fn read(&self, id: &ContentId) -> io::Result<Vec<u8>>;
}

/// One entry of a change list between two versions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    Put {
        path: RepoPath,
        content: ContentId,
        mode: Mode,
    },
    Delete {
        path: RepoPath,
    },
}

impl Change {
    fn path(&self) -> &RepoPath {
        match self {
            Self::Put { path, .. } | Self::Delete { path } => path,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// The new base is being written; recovery throws it away.
    Building,
    /// Folder and index are complete and verified; recovery finishes the swap.
    Built,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SwapIntent {
    version: u64,
    from: Option<u64>,
    stage: Stage,
}

/// What a build made.
#[derive(Clone, Debug)]
pub struct BuiltBase {
    pub version: u64,
    pub files: usize,
    /// Folder entries a full Layer of this base materializes.
    pub entries: u64,
    /// How the previous base was carried over; a copy only on a sparse-only volume.
    pub carried: Option<CloneReport>,
}

/// A shared hold on one base version: while it lives, that base copy is not retired.
#[derive(Debug)]
pub struct BaseLease {
    pub version: u64,
    pub tree: PathBuf,
    _lock: FileLock,
}

/// One repo's base copies.
pub struct Bases<'a> {
    repo: &'a RepoLayout,
    volume: &'a Volume,
}

const READ_ONLY_ROOT: u32 = 0o555;
const WRITABLE_ROOT: u32 = 0o755;

/// The base copy's root folder is mode 0555, so a stray write at its top fails; its files
/// keep their own modes, because clones copy modes and a Layer must be writable.
pub(crate) fn set_root_mode(dir: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, mode);
        Ok(())
    }
}

fn join(root: &Path, path: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    out.extend(path.split('/'));
    out
}

fn mtime_ns(meta: &fs::Metadata) -> io::Result<i64> {
    let since = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Ok(since.as_nanos().min(i64::MAX as u128) as i64)
}

impl<'a> Bases<'a> {
    pub fn new(repo: &'a RepoLayout, volume: &'a Volume) -> Self {
        Self { repo, volume }
    }

    /// The current base version, or `None` before the first build.
    pub fn current(&self) -> Result<Option<u64>> {
        match fs::read_to_string(self.repo.base_current()) {
            Ok(text) => text
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| Error::Corrupt(format!("base pointer holds {text:?}"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn index(&self, version: u64) -> Result<BaseIndex> {
        BaseIndex::open(&self.repo.base_index(version)).map_err(|e| match e {
            Error::Io(io) if io.kind() == io::ErrorKind::NotFound => {
                Error::NotFound(format!("base index of version {version}"))
            }
            other => other,
        })
    }

    /// A lease on the current base. Retries when the base it read was retired before the
    /// lease took hold, so it always holds a base that exists.
    pub fn lease(&self) -> Result<BaseLease> {
        for _ in 0..64 {
            let version = self
                .current()?
                .ok_or_else(|| Error::NotFound("this repo has no base copy yet".into()))?;
            if let Some(lease) = self.lease_version(version)? {
                return Ok(lease);
            }
        }
        Err(Error::Busy(
            "the base kept moving while a create read it".into(),
        ))
    }

    /// A lease on one version, or `None` when that base copy is gone.
    pub fn lease_version(&self, version: u64) -> Result<Option<BaseLease>> {
        let lock = FileLock::acquire_shared(&self.repo.base_lock(version))?;
        let tree = self.repo.base_copy(version);
        Ok(tree.is_dir().then_some(BaseLease {
            version,
            tree,
            _lock: lock,
        }))
    }

    /// Builds `version` from the current base plus `changes` (or from nothing, when there is
    /// no base yet) and swaps it in. Holds no budget lock; waits for another build to finish.
    pub fn build(
        &self,
        version: u64,
        changes: &[Change],
        content: &dyn ContentSource,
        trash: &mut dyn Trash,
    ) -> Result<BuiltBase> {
        self.volume.check(&self.repo.bases_dir())?;
        let _build = FileLock::acquire(&self.repo.base_build_lock())?;
        self.recover_locked(trash)?;
        let from = self.current()?;
        if from.is_some_and(|from| from >= version) {
            return Err(Error::Invalid(format!(
                "base version {version} is not newer than the current {}",
                from.unwrap_or_default()
            )));
        }
        self.write_intent(&SwapIntent {
            version,
            from,
            stage: Stage::Building,
        })?;
        let building = self.repo.base_building(version);
        let (mut entries, carried) = match from {
            Some(from) => {
                let report = clone::clone_or_copy_tree(&self.repo.base_copy(from), &building)?;
                let index = self.index(from)?;
                let mut entries = BTreeMap::new();
                for entry in index.iter() {
                    let entry = entry?.to_index_entry()?;
                    entries.insert(entry.path.as_str().to_owned(), entry);
                }
                (entries, Some(report))
            }
            None => {
                clone::create_base_dir(&building)?;
                (BTreeMap::new(), None)
            }
        };
        set_root_mode(&building, WRITABLE_ROOT)?;
        let written = apply(&building, changes, content, &mut entries)?;
        let entries: Vec<IndexEntry> = entries.into_values().collect();
        verify_tree(&building, &entries)?;
        let files = entries.len();
        write_index(&self.repo.base_index(version), version, entries)?;
        let index = self.index(version)?;
        index.verify()?;
        durable_tree(&building, &written)?;
        self.write_intent(&SwapIntent {
            version,
            from,
            stage: Stage::Built,
        })?;
        self.finish_swap(version)?;
        self.retire_old(trash)?;
        Ok(BuiltBase {
            version,
            files,
            entries: index.entries(),
            carried,
        })
    }

    /// Moves a complete build into place and points `current` at it.
    fn finish_swap(&self, version: u64) -> Result<()> {
        let building = self.repo.base_building(version);
        let copy = self.repo.base_copy(version);
        if building.exists() {
            // Renamed while its root is writable: macOS 15 refuses to rename a folder its
            // owner cannot write, even inside one parent.
            set_root_mode(&building, WRITABLE_ROOT)?;
            fs::rename(&building, &copy)?;
            javelin_os::flush_dir(&self.repo.bases_dir())?;
        }
        if !copy.is_dir() {
            return Err(Error::Corrupt(format!(
                "base {version} was recorded as built but its folder is gone"
            )));
        }
        // Read-only from here on, also after a kill between the rename and this line: the
        // intent is still there, so recovery comes back through here.
        set_root_mode(&copy, READ_ONLY_ROOT)?;
        javelin_os::flush_dir(&copy)?;
        javelin_os::write_atomic(
            &self.repo.base_current(),
            version.to_string().as_bytes(),
            true,
        )?;
        remove_durably(&self.repo.base_intent())?;
        Ok(())
    }

    fn write_intent(&self, intent: &SwapIntent) -> Result<()> {
        let bytes = serde_json::to_vec(intent).map_err(io::Error::other)?;
        javelin_os::write_atomic(&self.repo.base_intent(), &bytes, true)?;
        Ok(())
    }

    /// Finishes or undoes a build a killed process left, then retires unused old bases.
    /// Skips when a live builder holds the build lock.
    pub fn recover(&self, trash: &mut dyn Trash) -> Result<()> {
        let Some(_build) = FileLock::try_acquire(&self.repo.base_build_lock())? else {
            return Ok(());
        };
        self.recover_locked(trash)
    }

    fn recover_locked(&self, trash: &mut dyn Trash) -> Result<()> {
        let intent = match fs::read(self.repo.base_intent()) {
            Ok(bytes) => Some(
                serde_json::from_slice::<SwapIntent>(&bytes)
                    .map_err(|e| Error::Corrupt(format!("base swap intent: {e}")))?,
            ),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        match intent {
            Some(SwapIntent {
                version,
                stage: Stage::Built,
                ..
            }) => self.finish_swap(version)?,
            Some(SwapIntent {
                version,
                stage: Stage::Building,
                ..
            }) => {
                let building = self.repo.base_building(version);
                if building.exists() {
                    set_root_mode(&building, WRITABLE_ROOT)?;
                    trash.trash(&building, None)?;
                }
                let index = self.repo.base_index(version);
                if index.exists() {
                    trash.trash(&index, None)?;
                }
                remove_durably(&self.repo.base_intent())?;
            }
            None => {}
        }
        self.retire_old(trash)
    }

    /// Hands every base copy other than the current one to the trash, once no lease holds
    /// it. A base still leased is left for the next call. Indexes stay: Layers on an old
    /// base still read it.
    pub fn retire_old(&self, trash: &mut dyn Trash) -> Result<()> {
        let current = self.current()?;
        for entry in fs::read_dir(self.repo.bases_dir())? {
            let entry = entry?;
            let name = entry.file_name();
            // A retired base whose hand-over to the trash failed goes again.
            if name.to_str().is_some_and(|n| n.ends_with(".retired")) {
                trash.trash(&entry.path(), None)?;
                continue;
            }
            let Some(version) = name.to_str().and_then(|n| n.parse::<u64>().ok()) else {
                continue;
            };
            if Some(version) != current {
                self.retire(version, trash)?;
            }
        }
        Ok(())
    }

    /// Retires one base copy if no create holds a lease on it. True when it went to the trash.
    pub fn retire(&self, version: u64, trash: &mut dyn Trash) -> Result<bool> {
        if self.current()? == Some(version) {
            return Err(Error::Invalid(format!("base {version} is current")));
        }
        let copy = self.repo.base_copy(version);
        let doomed = {
            let Some(_exclusive) = FileLock::try_acquire(&self.repo.base_lock(version))? else {
                return Ok(false);
            };
            if !copy.exists() {
                return Ok(false);
            }
            let doomed = self
                .repo
                .bases_dir()
                .join(format!("{}.retired", version_name(version)));
            set_root_mode(&copy, WRITABLE_ROOT)?;
            fs::rename(&copy, &doomed)?;
            doomed
        };
        trash.trash(&doomed, None)?;
        Ok(true)
    }

    /// Removes the indexes of old versions that no Layer is on any more. `in_use` names the
    /// base versions of the repo's existing Layers.
    pub fn retire_indexes(&self, in_use: &HashSet<u64>, trash: &mut dyn Trash) -> Result<usize> {
        let current = self.current()?;
        let mut retired = 0;
        for entry in fs::read_dir(self.repo.bases_dir())? {
            let name = entry?.file_name();
            let Some(version) = name
                .to_str()
                .and_then(|n| n.strip_suffix(".index"))
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            if Some(version) != current && !in_use.contains(&version) {
                trash.trash(&self.repo.base_index(version), None)?;
                retired += 1;
            }
        }
        Ok(retired)
    }
}

fn version_name(version: u64) -> String {
    format!("{version:020}")
}

fn remove_durably(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => javelin_os::flush_dir(path.parent().unwrap_or(Path::new("."))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Applies a change list to a base being built and updates its entries. Returns the files
/// written, which need flushing before the swap.
fn apply(
    root: &Path,
    changes: &[Change],
    content: &dyn ContentSource,
    entries: &mut BTreeMap<String, IndexEntry>,
) -> Result<Vec<PathBuf>> {
    let mut written = Vec::new();
    for change in changes {
        let path = join(root, change.path().as_str());
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                return Err(Error::Invalid(format!(
                    "{} is a folder in the base",
                    change.path()
                )));
            }
            Ok(_) => fs::remove_file(&path)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        entries.remove(change.path().as_str());
        let Change::Put {
            path: repo_path,
            content: id,
            mode,
        } = change
        else {
            remove_empty_parents(root, change.path())?;
            continue;
        };
        let bytes = content.read(id)?;
        id.verify(&bytes)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match mode {
            Mode::Symlink => {
                let target = String::from_utf8(bytes.clone()).map_err(|_| {
                    Error::Invalid(format!("{repo_path}: symlink target is not UTF-8"))
                })?;
                clone::symlink(Path::new(&target), &path)?;
            }
            Mode::File | Mode::Executable => {
                fs::write(&path, &bytes)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let bits = if *mode == Mode::Executable {
                        0o755
                    } else {
                        0o644
                    };
                    fs::set_permissions(&path, fs::Permissions::from_mode(bits))?;
                }
                written.push(path.clone());
            }
        }
        let meta = fs::symlink_metadata(&path)?;
        entries.insert(
            repo_path.as_str().to_owned(),
            IndexEntry {
                path: repo_path.clone(),
                content: *id,
                size: bytes.len() as u64,
                mode: *mode,
                mtime_ns: mtime_ns(&meta)?,
            },
        );
    }
    Ok(written)
}

/// A delete that empties a folder removes the folder too: folders exist only as parents.
fn remove_empty_parents(root: &Path, path: &RepoPath) -> io::Result<()> {
    let mut ancestors: Vec<RepoPath> = path.ancestors().collect();
    ancestors.reverse();
    for ancestor in ancestors {
        let dir = join(root, ancestor.as_str());
        match fs::remove_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
    }
    Ok(())
}

/// Hashes every file of the new base against its entry and refuses any stray path, so a
/// base is swapped in only when it holds exactly the version.
fn verify_tree(root: &Path, entries: &[IndexEntry]) -> Result<()> {
    let expected: BTreeMap<&str, &IndexEntry> =
        entries.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut seen = 0usize;
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for item in fs::read_dir(&dir)? {
            let item = item?;
            let name = item
                .file_name()
                .into_string()
                .map_err(|_| Error::Corrupt("a base path is not UTF-8".into()))?;
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let kind = item.file_type()?;
            if kind.is_dir() {
                stack.push((item.path(), rel));
                continue;
            }
            let entry = expected
                .get(rel.as_str())
                .ok_or_else(|| Error::Corrupt(format!("the new base holds a stray path {rel}")))?;
            let bytes = if kind.is_symlink() {
                fs::read_link(item.path())?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| Error::Corrupt(format!("{rel}: symlink target is not UTF-8")))?
                    .into_bytes()
            } else {
                fs::read(item.path())?
            };
            entry.content.verify(&bytes).map_err(|e| {
                Error::Corrupt(format!("the new base's {rel} failed its hash check: {e}"))
            })?;
            seen += 1;
        }
    }
    if seen != expected.len() {
        return Err(Error::Corrupt(format!(
            "the new base holds {seen} of {} paths",
            expected.len()
        )));
    }
    Ok(())
}

/// Makes the new base's written files and its folder survive power loss before the swap.
/// Cloned files are already as durable as the base they came from.
fn durable_tree(root: &Path, written: &[PathBuf]) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let _ = written;
        let handle = fs::File::open(root)?;
        // SAFETY: the descriptor is open for the call. One syncfs flushes the whole volume.
        if unsafe { libc::syncfs(handle.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        for path in written {
            let file = fs::File::open(path)?;
            // SAFETY: the descriptor is open for the call. Plain fsync moves the file's pages
            // to the drive; the one F_FULLFSYNC below then flushes the drive's cache for all.
            if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        javelin_os::flush_dir(root)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        // Windows flushes only through a handle opened for writing.
        for path in written {
            fs::OpenOptions::new().write(true).open(path)?.sync_all()?;
        }
        javelin_os::flush_dir(root)
    }
}

/// An in-memory content source, for tests and probes.
#[derive(Default)]
pub struct MemoryContent(pub std::collections::HashMap<ContentId, Vec<u8>>);

impl MemoryContent {
    /// Stores bytes and returns their ID.
    pub fn put(&mut self, bytes: impl Into<Vec<u8>>) -> ContentId {
        let bytes = bytes.into();
        let id = ContentId::of(&bytes);
        self.0.insert(id, bytes);
        id
    }
}

impl ContentSource for MemoryContent {
    fn read(&self, id: &ContentId) -> io::Result<Vec<u8>> {
        self.0
            .get(id)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no content {id}")))
    }
}
