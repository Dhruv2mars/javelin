//! Sparse Layers and the scope contract (vcs.md section 4). A sparse Layer records its
//! materialized scope as a canonical set of path prefixes. Reconcile infers a deletion only
//! inside the scope; a tracked path outside it is "not materialized". Widen and narrow change
//! the scope together with the folder, and a write outside the scope widens it to that path.
//!
//! Widen, narrow and their recovery run under the Layer's save lock, which they take
//! themselves, so two scope operations never share staging or overwrite each other's intent.
//! Every move is root-anchored ([`crate::at`]): a link in the Layer is never followed.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    path::Path,
};

use javelin_model::{ErrorCode, LayerId, RepoPath};
use javelin_os::{FileLock, flush_dir, write_atomic};
use serde::{Deserialize, Serialize};

use crate::{
    at::{self, Dir},
    trash::{
        ByteCheck, Expected, FileSetItem, ItemId, ItemKind, Shape, Trash, kill, os_path, present,
        repo_path,
    },
};

/// Javelin's own control folder at a Layer's root. `.javelin` (in any letter case, at any
/// depth) is not a valid repository path, so nothing in it is ever a user's tracked file, and
/// capture must skip it.
pub const CONTROL_FOLDER: &str = ".javelin";

/// The marker at a sparse Layer's root that tells agents and people what is missing. It lives
/// in the reserved control folder, so it can never be (or overwrite, or remove) a file of the
/// repository: `javelin-sparse.txt` and every other valid path stay the user's.
pub const SPARSE_MARKER: &str = ".javelin/sparse.txt";

const MARKER_NAME: &str = "sparse.txt";

/// A repo of this many entries or more is sparse by default.
pub const SPARSE_THRESHOLD: u64 = 100_000;

/// What part of the repo a Layer has on disk.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "ScopeRecord", into = "ScopeRecord")]
pub struct Scope(Option<BTreeSet<RepoPath>>);

/// The serialized form for the Layer record: `"full"` or `{"sparse": [prefixes]}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScopeRecord {
    Full,
    Sparse(Vec<RepoPath>),
}

impl From<Scope> for ScopeRecord {
    fn from(scope: Scope) -> Self {
        match scope.0 {
            None => Self::Full,
            Some(prefixes) => Self::Sparse(prefixes.into_iter().collect()),
        }
    }
}

impl TryFrom<ScopeRecord> for Scope {
    type Error = String;
    fn try_from(record: ScopeRecord) -> Result<Self, String> {
        Ok(match record {
            ScopeRecord::Full => Self::full(),
            ScopeRecord::Sparse(prefixes) => Self::sparse(prefixes),
        })
    }
}

/// Why a path is not on disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Absence {
    /// Inside the scope: the Layer deleted it.
    Deleted,
    /// Outside the scope: it was never materialized. Never a deletion.
    NotMaterialized,
}

impl Scope {
    pub fn full() -> Self {
        Self(None)
    }

    /// A sparse scope in canonical form: no prefix inside another.
    pub fn sparse(prefixes: impl IntoIterator<Item = RepoPath>) -> Self {
        let mut sorted: Vec<RepoPath> = prefixes.into_iter().collect();
        sorted.sort();
        sorted.dedup();
        let mut kept: BTreeSet<RepoPath> = BTreeSet::new();
        for prefix in sorted {
            if !prefix.ancestors().any(|ancestor| kept.contains(&ancestor)) {
                kept.insert(prefix);
            }
        }
        Self(Some(kept))
    }

    pub fn is_full(&self) -> bool {
        self.0.is_none()
    }

    /// The prefixes of a sparse scope; None when full.
    pub fn prefixes(&self) -> Option<&BTreeSet<RepoPath>> {
        self.0.as_ref()
    }

    /// True for a path at or below one of the prefixes.
    pub fn in_scope(&self, path: &RepoPath) -> bool {
        match &self.0 {
            None => true,
            Some(prefixes) => {
                prefixes.contains(path)
                    || path
                        .ancestors()
                        .any(|ancestor| prefixes.contains(&ancestor))
            }
        }
    }

    /// True if any of the scope lies at or below `folder`: a reconcile walk must enter it.
    pub fn reaches(&self, folder: &RepoPath) -> bool {
        match &self.0 {
            None => true,
            Some(prefixes) => {
                self.in_scope(folder) || {
                    let below = format!("{folder}/");
                    prefixes
                        .range::<str, _>((
                            std::ops::Bound::Included(below.as_str()),
                            std::ops::Bound::Unbounded,
                        ))
                        .next()
                        .is_some_and(|prefix| prefix.as_str().starts_with(&below))
                }
            }
        }
    }

    /// What a tracked path missing from disk means.
    pub fn absence(&self, path: &RepoPath) -> Absence {
        if self.in_scope(path) {
            Absence::Deleted
        } else {
            Absence::NotMaterialized
        }
    }

    /// The tracked paths a reconcile may record as deleted: missing from disk and in scope.
    pub fn deletions<'a>(
        &self,
        tracked: impl IntoIterator<Item = &'a RepoPath>,
        present: impl Fn(&RepoPath) -> bool,
    ) -> Vec<RepoPath> {
        tracked
            .into_iter()
            .filter(|path| self.in_scope(path) && !present(path))
            .cloned()
            .collect()
    }

    /// The scope with `paths` added.
    pub fn widened<'a>(&self, paths: impl IntoIterator<Item = &'a RepoPath>) -> Self {
        match &self.0 {
            None => Self::full(),
            Some(prefixes) => {
                Self::sparse(prefixes.iter().cloned().chain(paths.into_iter().cloned()))
            }
        }
    }

    /// The scope after a write at `path`: widened to include exactly that path, or None if it
    /// was already in scope. The write itself is saved as a normal save against the base.
    pub fn after_write(&self, path: &RepoPath) -> Option<Self> {
        (!self.in_scope(path)).then(|| self.widened([path]))
    }

    /// The scope with `paths` removed. A prefix inside a removed path goes; a prefix that holds
    /// a removed path is split into its tracked children (`children` lists a folder's tracked
    /// entries, the root for None), down to the removed path, which is left out.
    pub fn narrowed(
        &self,
        paths: &[RepoPath],
        children: &dyn Fn(Option<&RepoPath>) -> Vec<RepoPath>,
    ) -> Self {
        let mut prefixes: BTreeSet<RepoPath> = match &self.0 {
            Some(prefixes) => prefixes.clone(),
            None => children(None).into_iter().collect(),
        };
        for removed in paths {
            prefixes.retain(|prefix| !removed.contains(prefix));
            let holder = prefixes
                .iter()
                .find(|prefix| prefix.contains(removed))
                .cloned();
            let Some(holder) = holder else { continue };
            prefixes.remove(&holder);
            // Split the holder level by level along the way to the removed path.
            let mut level = holder;
            while &level != removed {
                let mut next = None;
                for child in children(Some(&level)) {
                    if &child == removed || child.contains(removed) {
                        next = Some(child);
                    } else {
                        prefixes.insert(child);
                    }
                }
                match next {
                    Some(child) if &child != removed => level = child,
                    _ => break,
                }
            }
        }
        Self::sparse(prefixes)
    }
}

/// How a new Layer is shaped, from the default rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayerShape {
    Full,
    /// Sparse, using the repo's declared scope.
    SparseDeclared,
    /// Sparse, using the computed closure (task paths plus the node's build closure).
    SparseClosure,
}

/// What the default rule needs to know.
#[derive(Clone, Copy, Debug, Default)]
pub struct ShapeInputs {
    /// Entries in the repo's tree at the target version.
    pub entries: u64,
    pub declared_scope: bool,
    /// A computed closure for this repo has had its first build pass.
    pub closure_passed: bool,
    /// `--full` was asked for.
    pub full_requested: bool,
    pub budget_allows_full: bool,
    /// The volume can clone (APFS, btrfs, XFS with reflink, ReFS).
    pub volume_clones: bool,
}

/// Why `--full` was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShapeRefusal {
    /// Non-cloning volumes hold sparse Layers only.
    NeedsCloning,
    FullOverBudget,
}

impl ShapeRefusal {
    pub fn code(self) -> ErrorCode {
        match self {
            Self::NeedsCloning => ErrorCode::Unsupported,
            Self::FullOverBudget => ErrorCode::BudgetExceeded,
        }
    }
}

/// The default rule. `--full` wins where the volume clones and the budget allows. A declared
/// scope is used at any size. Below 100k entries a repo with no declared scope is full. From
/// 100k up it is sparse on a closure whose first build passed; with none yet, full when the
/// budget allows, else the closure. Non-cloning volumes are sparse only.
pub fn default_shape(inputs: &ShapeInputs) -> Result<LayerShape, ShapeRefusal> {
    if inputs.full_requested {
        return if !inputs.volume_clones {
            Err(ShapeRefusal::NeedsCloning)
        } else if !inputs.budget_allows_full {
            Err(ShapeRefusal::FullOverBudget)
        } else {
            Ok(LayerShape::Full)
        };
    }
    if inputs.declared_scope {
        return Ok(LayerShape::SparseDeclared);
    }
    if !inputs.volume_clones {
        return Ok(LayerShape::SparseClosure);
    }
    if inputs.entries < SPARSE_THRESHOLD {
        return Ok(LayerShape::Full);
    }
    if inputs.closure_passed || !inputs.budget_allows_full {
        Ok(LayerShape::SparseClosure)
    } else {
        Ok(LayerShape::Full)
    }
}

/// Writes or refreshes the marker at a sparse Layer's root, in the control folder. A link or a
/// file where the control folder belongs is refused and left as it is.
pub fn write_marker(folder: &Path, not_on_disk: u64) -> io::Result<()> {
    at::require("the sparse marker")?;
    let text = format!(
        "This Layer is sparse: {not_on_disk} paths of the repository are not on disk.\n\
         `javelin ls`, `javelin search` and `javelin show` answer for the whole repository.\n\
         Add a path with `javelin widen <path>`.\n"
    );
    let control = Dir::open(folder)?.walk(Path::new(CONTROL_FOLDER), true)?;
    control.write_control(OsStr::new(MARKER_NAME), text.as_bytes())
}

/// Removes the marker from a Layer that is full again, and the control folder if nothing else
/// is in it. Nothing outside the control folder is touched.
pub fn remove_marker(folder: &Path) -> io::Result<()> {
    at::require("the sparse marker")?;
    let layer = Dir::open(folder)?;
    let control = match layer.open_dir(OsStr::new(CONTROL_FOLDER)) {
        Ok(control) => control,
        Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => {
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    present(control.remove(OsStr::new(MARKER_NAME), false))?;
    match layer.remove(OsStr::new(CONTROL_FOLDER), true) {
        Ok(()) => Ok(()),
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                || error.kind() == io::ErrorKind::DirectoryNotEmpty
                || error.raw_os_error() == Some(libc_enotempty()) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

fn libc_enotempty() -> i32 {
    #[cfg(unix)]
    {
        libc::ENOTEMPTY
    }
    #[cfg(not(unix))]
    {
        145
    }
}

/// One Layer's folders for widen and narrow.
#[derive(Clone, Copy, Debug)]
pub struct ScopeTarget<'a> {
    pub layer: LayerId,
    pub folder: &'a Path,
    /// An empty or missing folder on the same volume, where widened content is built.
    pub staging: &'a Path,
    /// The intent record file for this Layer's scope changes.
    pub intent: &'a Path,
    pub stash: &'a Path,
    pub save_lock: &'a Path,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ScopeIntent {
    /// `from` is the scope before: paths it already covered are never brought back.
    Widen {
        to: Scope,
        from: Scope,
        added: Vec<RepoPath>,
    },
    /// Written, with the item's ID drawn in advance, before the item's trash record exists.
    Narrow { to: Scope, item: ItemId },
}

/// A set of prefixes in canonical form: sorted, no duplicates, none inside another.
fn canonical(paths: &[RepoPath]) -> Vec<RepoPath> {
    Scope::sparse(paths.iter().cloned())
        .prefixes()
        .map(|prefixes| prefixes.iter().cloned().collect())
        .unwrap_or_default()
}

fn write_intent(target: &ScopeTarget<'_>, intent: &ScopeIntent) -> io::Result<()> {
    let bytes = serde_json::to_vec(intent).map_err(io::Error::other)?;
    write_atomic(target.intent, &bytes, true)
}

fn retire_intent(target: &ScopeTarget<'_>) -> io::Result<()> {
    match fs::remove_file(target.intent) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    match target.intent.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => flush_dir(parent),
        _ => Ok(()),
    }
}

/// Widens a sparse Layer, under its save lock. `content` writes the tracked files under a
/// prefix into the folder it is given (at the prefix's own relative path); only the paths the
/// current scope did not cover are moved into the Layer, never replacing anything already there
/// (so a tracked file the Layer deleted inside the old scope stays deleted). Then `commit`
/// records the new scope (the Layer record). The scope is recorded only after the files are in
/// place, so a kill between leaves files outside the recorded scope, which the next reconcile
/// treats as writes outside the scope. `content` and `commit` run under the save lock and must
/// not take it.
pub fn widen(
    target: &ScopeTarget<'_>,
    current: &Scope,
    add: &[RepoPath],
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<Scope> {
    at::require("widen")?;
    let save = FileLock::acquire(target.save_lock)?;
    widen_held(target, &save, current, add, content, commit)
}

/// [`widen`] for a caller that already holds the Layer's save lock (`_save`).
pub fn widen_held(
    target: &ScopeTarget<'_>,
    _save: &FileLock,
    current: &Scope,
    add: &[RepoPath],
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<Scope> {
    at::require("widen")?;
    let to = current.widened(add);
    if &to == current {
        return Ok(to);
    }
    let added: Vec<RepoPath> = canonical(add)
        .into_iter()
        .filter(|path| !current.in_scope(path))
        .collect();
    write_intent(
        target,
        &ScopeIntent::Widen {
            to: to.clone(),
            from: current.clone(),
            added: added.clone(),
        },
    )?;
    finish_widen(target, current, &to, &added, content, commit)?;
    Ok(to)
}

fn finish_widen(
    target: &ScopeTarget<'_>,
    from: &Scope,
    to: &Scope,
    added: &[RepoPath],
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<()> {
    clear_staging(target.staging)?;
    let staging = Dir::create(target.staging)?;
    let layer = Dir::open(target.folder)?;
    for prefix in added {
        content(prefix, target.staging)?;
        merge(&staging, &layer, &os_path(prefix), from)?;
        kill::point("widen:merged");
    }
    layer.sync()?;
    commit(to)?;
    kill::point("widen:committed");
    clear_staging(target.staging)?;
    retire_intent(target)
}

/// Moves the staged entry at `rel` into the Layer at `rel`; folders merge, and an entry already
/// at the destination is kept (it is a write the Layer made), dropping the staged copy. A path
/// the old scope `from` covered is never moved: the Layer's state there is the truth, deletions
/// included. A link or a file in the Layer where a folder belongs keeps the Layer's entry.
fn merge(staging: &Dir, layer: &Dir, rel: &Path, from: &Scope) -> io::Result<()> {
    let Some(stat) = staging.stat_rel(rel)? else {
        return Ok(());
    };
    let repo = repo_path(rel);
    let covered = repo.as_ref().is_some_and(|path| from.in_scope(path));
    let reached = repo.as_ref().is_none_or(|path| from.reaches(path));
    if covered {
        return Ok(());
    }
    if stat.is_dir() && reached {
        // Part of this folder was in scope already: decide entry by entry.
        let dir = staging.walk(rel, false)?;
        for name in dir.list()? {
            merge(staging, layer, &rel.join(name), from)?;
        }
        return Ok(());
    }
    let (source, leaf) = staging.parent(rel, false)?;
    let (dest, dest_leaf) = match layer.parent(rel, true) {
        Ok(found) => found,
        Err(error) if at::blocked(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    match source.rename_new(leaf, &dest, dest_leaf) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // Something is there already: a folder merges, anything else is kept.
            if stat.is_dir() && dest.stat(dest_leaf)?.is_some_and(|found| found.is_dir()) {
                let dir = staging.walk(rel, false)?;
                for name in dir.list()? {
                    merge(staging, layer, &rel.join(name), from)?;
                }
            }
            Ok(())
        }
        Err(error) if at::blocked(&error) => Ok(()),
        other => other,
    }
}

/// Staging holds only copies of tracked content Javelin wrote, so it is cleared directly.
fn clear_staging(staging: &Path) -> io::Result<()> {
    match fs::remove_dir_all(staging) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The reconcile a narrow runs first, supplied by the capture layer. It runs under the save
/// lock the narrow holds, so it must not take that lock itself.
pub trait NarrowCheck {
    /// Reconciles under `prefixes` and returns the paths with unsaved, held or changed content.
    fn blocked(&mut self, prefixes: &[RepoPath]) -> io::Result<Vec<RepoPath>>;
    /// Every tracked file under `prefixes` whose bytes the log or base holds, with its content.
    fn expected(&mut self, prefixes: &[RepoPath]) -> io::Result<BTreeMap<RepoPath, Expected>>;
    /// The scope recorded once [`NarrowCheck::blocked`] has run: its reconcile saves what
    /// changed, and a save outside the scope widens it, so the narrow starts from this rather
    /// than from `before`, the scope it was called with.
    fn recorded(&mut self, before: &Scope) -> io::Result<Scope> {
        Ok(before.clone())
    }
}

#[derive(Debug)]
pub enum NarrowError {
    /// Nothing changed: these paths have unsaved, held or changed content.
    Refused(Vec<RepoPath>),
    Io(io::Error),
}

impl From<io::Error> for NarrowError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Narrows a sparse Layer, under its save lock. Refused, with nothing changed, for any path
/// the reconcile says has unsaved, held or changed content. Otherwise the narrowed-away files
/// go through the trash with the byte check: the intent (naming the item's ID) is written,
/// then the trash record listing the canonical prefixes and their identities, then the new
/// scope is recorded (so no reconcile can read them as deleted), then they move. `check` and
/// `commit` run under the save lock and must not take it.
pub fn narrow(
    target: &ScopeTarget<'_>,
    trash: &Trash,
    current: &Scope,
    remove: &[RepoPath],
    children: &dyn Fn(Option<&RepoPath>) -> Vec<RepoPath>,
    check: &mut dyn NarrowCheck,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> Result<(Scope, ItemId), NarrowError> {
    at::require("narrow")?;
    let save = FileLock::acquire(target.save_lock)?;
    narrow_held(
        target, &save, trash, current, remove, children, check, commit,
    )
}

/// [`narrow`] for a caller that already holds the Layer's save lock (`_save`).
#[allow(clippy::too_many_arguments)]
pub fn narrow_held(
    target: &ScopeTarget<'_>,
    _save: &FileLock,
    trash: &Trash,
    current: &Scope,
    remove: &[RepoPath],
    children: &dyn Fn(Option<&RepoPath>) -> Vec<RepoPath>,
    check: &mut dyn NarrowCheck,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> Result<(Scope, ItemId), NarrowError> {
    at::require("narrow")?;
    // A prefix inside another moves with it; listing both would move the child first and
    // leave the parent's move to fail on the child's destination.
    let remove = canonical(remove);
    let blocked = check.blocked(&remove)?;
    if !blocked.is_empty() {
        return Err(NarrowError::Refused(blocked));
    }
    let current = &check.recorded(current)?;
    let files = check.expected(&remove)?;
    let to = current.narrowed(&remove, children);
    let layer = Dir::open(target.folder)?;
    // The item is charged for everything it will hold, untracked files included; each
    // prefix's identity lets recovery recognise a finished move.
    let mut entries = 0;
    let mut sources = BTreeMap::new();
    for prefix in &remove {
        let rel = os_path(prefix);
        let stat = match layer.stat_rel(&rel) {
            Err(error) if at::blocked(&error) => None,
            other => other?,
        };
        let Some(stat) = stat else { continue };
        sources.insert(prefix.clone(), stat.identity());
        entries += if stat.is_dir() {
            crate::trash::count_entries(&target.folder.join(&rel))? + 1
        } else {
            1
        };
    }
    let item = ItemId::generate()?;
    write_intent(
        target,
        &ScopeIntent::Narrow {
            to: to.clone(),
            item,
        },
    )?;
    kill::point("narrow:intent");
    trash.begin_file_set(FileSetItem {
        id: Some(item),
        kind: ItemKind::Narrow,
        layer: Some(target.layer),
        entries,
        source: target.folder.to_path_buf(),
        paths: remove.clone(),
        incoming: BTreeMap::new(),
        sources,
        check: Some(ByteCheck {
            files,
            disposable: BTreeSet::new(),
            stash: target.stash.to_path_buf(),
            save_lock: target.save_lock.to_path_buf(),
            live_folder: None,
        }),
    })?;
    kill::point("narrow:recorded");
    commit(&to)?;
    kill::point("narrow:committed");
    finish_narrow(target, trash, &item)?;
    Ok((to, item))
}

fn finish_narrow(target: &ScopeTarget<'_>, trash: &Trash, item: &ItemId) -> io::Result<()> {
    if let Some(record) = trash.record(item)?
        && !record.moved
    {
        if let Shape::FileSet { paths, .. } = &record.shape {
            for path in paths {
                trash.move_file(&record, path)?;
                kill::point("narrow:moved");
            }
        }
        trash.finish_file_set(item)?;
    }
    retire_intent(target)
}

/// Finishes an interrupted widen or narrow, under the Layer's save lock. `recorded` is the scope
/// the Layer record holds now. A widen whose scope was recorded is only cleaned up; one that
/// wasn't is redone (moves never replace, so this is safe). A narrow whose scope was recorded
/// finishes its moves (a path a tool recreated since is left alone); one that wasn't is
/// undone: its trash item held nothing yet and is retired. A narrow killed before its trash
/// record existed moved nothing, and its intent is retired.
pub fn recover(
    target: &ScopeTarget<'_>,
    trash: &Trash,
    recorded: &Scope,
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<bool> {
    at::require("scope recovery")?;
    let save = FileLock::acquire(target.save_lock)?;
    recover_held(target, &save, trash, recorded, content, commit)
}

/// [`recover`] for a caller that already holds the Layer's save lock (`_save`).
pub fn recover_held(
    target: &ScopeTarget<'_>,
    _save: &FileLock,
    trash: &Trash,
    recorded: &Scope,
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<bool> {
    at::require("scope recovery")?;
    let intent = match fs::read(target.intent) {
        Ok(bytes) => serde_json::from_slice::<ScopeIntent>(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match intent {
        ScopeIntent::Widen { to, from, added } => {
            if &to == recorded {
                clear_staging(target.staging)?;
                retire_intent(target)?;
            } else {
                finish_widen(target, &from, &to, &added, content, commit)?;
            }
        }
        ScopeIntent::Narrow { to, item } => match trash.record(&item)? {
            // No record: killed before it was written (nothing moved), or the item was
            // finished and has drained since.
            None => retire_intent(target)?,
            Some(record) if record.moved => retire_intent(target)?,
            Some(_) if &to == recorded => finish_narrow(target, trash, &item)?,
            Some(_) => {
                // The scope was never recorded, so nothing was moved.
                trash.cancel_file_set(&item)?;
                retire_intent(target)?;
            }
        },
    }
    Ok(true)
}

// The scenarios need the anchored operations; [`crate::at`] tests the refusal elsewhere.
#[cfg(all(test, unix))]
mod tests;
