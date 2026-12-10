//! Sparse Layers and the scope contract (vcs.md section 4). A sparse Layer records its
//! materialized scope as a canonical set of path prefixes. Reconcile infers a deletion only
//! inside the scope; a tracked path outside it is "not materialized". Widen and narrow change
//! the scope together with the folder, and a write outside the scope widens it to that path.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::Path,
};

use javelin_model::{ErrorCode, LayerId, RepoPath};
use javelin_os::{flush_dir, write_atomic};
use serde::{Deserialize, Serialize};

use crate::trash::{
    ByteCheck, Expected, FileSetItem, ItemId, ItemKind, Shape, Trash, kill, os_path, rename,
};

/// The visible file at a sparse Layer's root that tells agents and people what is missing.
/// Capture must ignore it.
pub const SPARSE_MARKER: &str = "javelin-sparse.txt";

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

/// Writes or refreshes the visible marker at a sparse Layer's root.
pub fn write_marker(folder: &Path, not_on_disk: u64) -> io::Result<()> {
    let text = format!(
        "This Layer is sparse: {not_on_disk} paths of the repository are not on disk.\n\
         `javelin ls`, `javelin search` and `javelin show` answer for the whole repository.\n\
         Add a path with `javelin widen <path>`.\n"
    );
    write_atomic(&folder.join(SPARSE_MARKER), text.as_bytes(), false)
}

/// Removes the marker from a Layer that is full again.
pub fn remove_marker(folder: &Path) -> io::Result<()> {
    match fs::remove_file(folder.join(SPARSE_MARKER)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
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
    Widen { to: Scope, added: Vec<RepoPath> },
    Narrow { to: Scope, item: ItemId },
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

/// Widens a sparse Layer. `content` writes the tracked files under a prefix into the folder it
/// is given (at the prefix's own relative path); they are moved into the Layer without
/// replacing anything already there. Then `commit` records the new scope (the Layer record).
/// The scope is recorded only after the files are in place, so a kill between leaves files
/// outside the recorded scope, which the next reconcile treats as writes outside the scope.
pub fn widen(
    target: &ScopeTarget<'_>,
    current: &Scope,
    add: &[RepoPath],
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<Scope> {
    let to = current.widened(add);
    if &to == current {
        return Ok(to);
    }
    let added: Vec<RepoPath> = add
        .iter()
        .filter(|path| !current.in_scope(path))
        .cloned()
        .collect();
    write_intent(
        target,
        &ScopeIntent::Widen {
            to: to.clone(),
            added: added.clone(),
        },
    )?;
    finish_widen(target, &to, &added, content, commit)?;
    Ok(to)
}

fn finish_widen(
    target: &ScopeTarget<'_>,
    to: &Scope,
    added: &[RepoPath],
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<()> {
    clear_staging(target.staging)?;
    fs::create_dir_all(target.staging)?;
    for prefix in added {
        content(prefix, target.staging)?;
        let rel = os_path(prefix);
        merge(&target.staging.join(&rel), &target.folder.join(&rel))?;
        kill::point("widen:merged");
    }
    flush_dir(target.folder)?;
    commit(to)?;
    kill::point("widen:committed");
    clear_staging(target.staging)?;
    retire_intent(target)
}

/// Moves `from` to `to`; folders merge, and an entry already at the destination is kept (it
/// is a write the Layer made), dropping the staged copy of tracked content.
fn merge(from: &Path, to: &Path) -> io::Result<()> {
    let Ok(meta) = fs::symlink_metadata(from) else {
        return Ok(());
    };
    match fs::symlink_metadata(to) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            match rename::rename_new(from, to) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => merge(from, to),
                other => other,
            }
        }
        Err(error) => Err(error),
        Ok(existing) if existing.is_dir() && meta.is_dir() => {
            for entry in fs::read_dir(from)? {
                let entry = entry?;
                merge(&entry.path(), &to.join(entry.file_name()))?;
            }
            Ok(())
        }
        Ok(_) => Ok(()),
    }
}

/// Staging holds only copies of tracked content Javelin wrote, so it is cleared directly.
fn clear_staging(staging: &Path) -> io::Result<()> {
    match fs::remove_dir_all(staging) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// The reconcile a narrow runs first, supplied by the capture layer.
pub trait NarrowCheck {
    /// Reconciles under `prefixes` and returns the paths with unsaved, held or changed content.
    fn blocked(&mut self, prefixes: &[RepoPath]) -> io::Result<Vec<RepoPath>>;
    /// Every tracked file under `prefixes` whose bytes the log or base holds, with its content.
    fn expected(&mut self, prefixes: &[RepoPath]) -> io::Result<BTreeMap<RepoPath, Expected>>;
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

/// Narrows a sparse Layer. Refused, with nothing changed, for any path the reconcile says has
/// unsaved, held or changed content. Otherwise the narrowed-away files go through the trash
/// with the byte check: the trash record lists them first, the new scope is recorded (so no
/// reconcile can read them as deleted), then they move.
pub fn narrow(
    target: &ScopeTarget<'_>,
    trash: &Trash,
    current: &Scope,
    remove: &[RepoPath],
    children: &dyn Fn(Option<&RepoPath>) -> Vec<RepoPath>,
    check: &mut dyn NarrowCheck,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> Result<(Scope, ItemId), NarrowError> {
    let blocked = check.blocked(remove)?;
    if !blocked.is_empty() {
        return Err(NarrowError::Refused(blocked));
    }
    let files = check.expected(remove)?;
    let to = current.narrowed(remove, children);
    // The item is charged for everything it will hold, untracked files included.
    let mut entries = 0;
    for prefix in remove {
        let path = target.folder.join(os_path(prefix));
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => entries += crate::trash::count_entries(&path)? + 1,
            Ok(_) => entries += 1,
            Err(_) => {}
        }
    }
    let item = trash.begin_file_set(FileSetItem {
        kind: ItemKind::Narrow,
        layer: Some(target.layer),
        entries,
        source: target.folder.to_path_buf(),
        paths: remove.to_vec(),
        incoming: BTreeMap::new(),
        check: Some(ByteCheck {
            files,
            disposable: BTreeSet::new(),
            stash: target.stash.to_path_buf(),
            save_lock: target.save_lock.to_path_buf(),
        }),
    })?;
    write_intent(
        target,
        &ScopeIntent::Narrow {
            to: to.clone(),
            item,
        },
    )?;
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

/// Finishes an interrupted widen or narrow. `recorded` is the scope the Layer record holds now.
/// A widen whose scope was recorded is only cleaned up; one that wasn't is redone (moves never
/// replace, so this is safe). A narrow whose scope was recorded finishes its moves; one that
/// wasn't is undone: its trash item held nothing yet and is retired.
pub fn recover(
    target: &ScopeTarget<'_>,
    trash: &Trash,
    recorded: &Scope,
    content: &mut dyn FnMut(&RepoPath, &Path) -> io::Result<()>,
    commit: &mut dyn FnMut(&Scope) -> io::Result<()>,
) -> io::Result<bool> {
    let intent = match fs::read(target.intent) {
        Ok(bytes) => serde_json::from_slice::<ScopeIntent>(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match intent {
        ScopeIntent::Widen { to, added } => {
            if &to == recorded {
                clear_staging(target.staging)?;
                retire_intent(target)?;
            } else {
                finish_widen(target, &to, &added, content, commit)?;
            }
        }
        ScopeIntent::Narrow { to, item } => {
            if &to == recorded {
                finish_narrow(target, trash, &item)?;
            } else {
                if let Some(record) = trash.record(&item)?
                    && !record.moved
                {
                    // The scope was never recorded, so nothing was moved.
                    trash.cancel_file_set(&item)?;
                }
                retire_intent(target)?;
            }
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests;
