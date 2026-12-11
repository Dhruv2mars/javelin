//! Hibernation (vcs.md section 4): an idle Layer's folder is replaced by a small stub and its
//! contents go to the trash queue, keeping in the Layer's stash everything the log and the
//! base can't rebuild. Reopen rebuilds the folder from base plus log and puts the stash back.
//!
//! Every step that changes the folder writes an intent record first, so a kill at any point is
//! finished or rolled back by the next command ([`recover`]). Before the stash step a
//! hibernation rolls back; from it on, it rolls forward. The intent journals the identity
//! (device and inode) of every folder it makes or moves: the real Layer folder, the stub, the
//! rebuilt folder. Recovery tells which folder is which by those identities, never by whether
//! a marker file is there, so a kill between making a folder and marking it, or between
//! unmarking a stub and removing it, leaves nothing that recovery strands.
//!
//! Every move is root-anchored ([`crate::at`]): a link in the Layer, the stub or the stash is
//! moved as a link, never followed. Where the platform has no atomic exchange, hibernation and
//! reopen refuse before they change anything.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs, io,
    ops::Bound,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use javelin_model::{LayerId, RepoPath};
use javelin_os::{FileLock, flush_dir, write_atomic};
use serde::{Deserialize, Serialize};

use crate::{
    LayerPaths,
    at::{self, Dir, Kind},
    procs::{FolderUse, Snapshot, Uninspectable},
    trash::{
        ByteCheck, Expected, FolderItem, Identity, ItemId, ItemKind, Trash, count_entries, kill,
        place::place, present, repo_path,
    },
};

/// The marker file in a hibernated Layer's stub. It says how to reopen.
pub const MARKER: &str = ".javelin-hibernated";

/// A Layer written to within this long is not idle.
pub const QUIET: Duration = Duration::from_secs(15 * 60);

/// The reproducible build and cache folders hibernation deletes rather than stashes, beside
/// declared warm folders and `target` next to a Cargo.toml (vcs.md section 7's unambiguous
/// list, without node_modules and Python environments).
pub const CACHE_FOLDERS: [&str; 8] = [
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".turbo",
    "__pycache__",
    ".gradle",
    "DerivedData",
    ".zig-cache",
];

const STUB_NOTE: &[u8] =
    b"This Layer is being hibernated by Javelin. Anything written here is kept.\n";
const MARKER_NOTE: &[u8] =
    b"This Layer is hibernated: its files were put away to save disk entries.\n\
Reopen it with `javelin layer open`, or run any javelin command in this folder.\n\
Anything written here before then is kept and saved when it reopens.\n";

/// What only the caller knows about a Layer.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub open_turn: bool,
    pub unsaved_work: bool,
    /// Every save has had a full local flush.
    pub saves_flushed: bool,
    /// The node holds all of the Layer's saves.
    pub node_holds_all: bool,
    pub dependencies: Dependencies,
}

/// The Layer's dependency tree, as the Layer record and section 5 describe it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Dependencies {
    SharedLink,
    Absent,
    PrivateMatchesBaseline,
    /// A private tree changed since its clean baseline: kept, and the Layer stays.
    PrivateChanged,
    /// A real tree no wrapper built.
    PrivateWithoutBaseline,
}

/// Why a Layer may not hibernate now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Ineligible {
    OpenTurn,
    UnsavedWork,
    SavesNotFlushed,
    NodeMissingSaves,
    InUse(FolderUse),
    /// The newest write found inside the quiet window.
    RecentWrite(PathBuf),
    Dependencies(Dependencies),
}

/// Checks every hibernation condition. An empty list means eligible. `now` is a parameter so
/// the quiet window can be tested.
pub fn eligibility(
    folder: &Path,
    facts: &Facts,
    snapshot: &Snapshot,
    now: SystemTime,
) -> io::Result<Vec<Ineligible>> {
    let mut reasons = Vec::new();
    if facts.open_turn {
        reasons.push(Ineligible::OpenTurn);
    }
    if facts.unsaved_work {
        reasons.push(Ineligible::UnsavedWork);
    }
    if !facts.saves_flushed {
        reasons.push(Ineligible::SavesNotFlushed);
    }
    if !facts.node_holds_all {
        reasons.push(Ineligible::NodeMissingSaves);
    }
    if matches!(
        facts.dependencies,
        Dependencies::PrivateChanged | Dependencies::PrivateWithoutBaseline
    ) {
        reasons.push(Ineligible::Dependencies(facts.dependencies));
    }
    let used = snapshot.folder(folder)?;
    if used.in_use() {
        reasons.push(Ineligible::InUse(used));
    }
    if let Some(path) = recent_write(
        folder,
        now.checked_sub(QUIET).unwrap_or(SystemTime::UNIX_EPOCH),
    )? {
        reasons.push(Ineligible::RecentWrite(path));
    }
    Ok(reasons)
}

/// The first entry (folder included) modified or changed after `since`.
fn recent_write(folder: &Path, since: SystemTime) -> io::Result<Option<PathBuf>> {
    let recent = |meta: &fs::Metadata| {
        let changed = {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                u64::try_from(meta.ctime()).ok().map(|secs| {
                    SystemTime::UNIX_EPOCH + Duration::new(secs, meta.ctime_nsec() as u32)
                })
            }
            #[cfg(not(unix))]
            {
                None::<SystemTime>
            }
        };
        meta.modified()
            .ok()
            .into_iter()
            .chain(changed)
            .any(|time| time > since)
    };
    if recent(&fs::symlink_metadata(folder)?) {
        return Ok(Some(folder.to_path_buf()));
    }
    let mut stack = vec![folder.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            if recent(&meta) {
                return Ok(Some(entry.path()));
            }
            if meta.is_dir() {
                stack.push(entry.path());
            }
        }
    }
    Ok(None)
}

/// What the repo config adds to the delete-or-stash rule.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Rules {
    /// Declared warm build folders, relative to the Layer root.
    pub warm_folders: BTreeSet<RepoPath>,
    /// The repo marks Python environments (.venv, venv) disposable; otherwise they are stashed.
    pub python_env_disposable: bool,
}

/// The full scan of step 3, supplied by the capture layer. It runs under the save lock the
/// hibernation holds, so it must not take that lock itself.
pub trait Reconciler {
    /// Scans `folder` against the Layer's index and saves what changed.
    fn scan(&mut self, folder: &Path) -> io::Result<Scan>;
    /// Gives the Layer's log a full local flush.
    fn flush(&mut self) -> io::Result<()>;
}

/// What a scan did and wrote.
#[derive(Clone, Debug, Default)]
pub struct Scan {
    /// Saves it made. Any at all means the Layer wasn't idle.
    pub saved: usize,
    /// Every file whose exact bytes the log or the base holds, path to expected content.
    pub index: BTreeMap<RepoPath, Expected>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Abort {
    /// The scan saved this many changes.
    ScanSaved(usize),
    /// Something is live in the folder.
    InUse(FolderUse),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    Hibernated {
        item: ItemId,
        /// Paths (files, or whole folders) moved to the stash, relative to the Layer root.
        stashed: Vec<PathBuf>,
        /// Entries in the trash item.
        trashed: u64,
    },
    /// Rolled back. `unsaved` lists files tools wrote into the stub meanwhile; they are back
    /// in the folder now, and the caller saves them as unsaved work.
    Aborted {
        reason: Abort,
        unsaved: Vec<PathBuf>,
    },
    AlreadyHibernated,
    /// A previous operation's intent was finished or rolled back first; nothing else was done.
    Recovered(Recovered),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Recovered {
    /// The interrupted operation was undone (rather than finished).
    pub rolled_back: bool,
    /// Files written into the stub, now in the folder, for the caller to save.
    pub unsaved: Vec<PathBuf>,
    /// Stash entries that met a taken name on the way back and were kept beside it.
    pub recovery_copies: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Op {
    Hibernate,
    Reopen,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    /// Hibernate, steps 2 to 5: rolled back after a kill.
    Swapping,
    /// Hibernate, steps 6 to 8: finished after a kill.
    Stashing,
    /// Reopen, building the new folder: a partial one is trashed after a kill.
    Rebuilding,
    /// Reopen, the new folder is whole: finished after a kill.
    Rebuilt,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Intent {
    format: u32,
    op: Op,
    layer: LayerId,
    item: ItemId,
    stage: Stage,
    /// The rules a resumed stash step must apply, as the hibernation that started it did.
    #[serde(default)]
    rules: Rules,
    #[serde(default)]
    index: Option<BTreeMap<RepoPath, Expected>>,
    /// The real Layer folder (hibernate), recorded before anything moves.
    #[serde(default)]
    real: Option<Identity>,
    /// The stub folder, recorded as soon as it is made (hibernate) or before anything moves
    /// (reopen). Absent only between a hibernation making the aside folder and recording it.
    #[serde(default)]
    stub: Option<Identity>,
    /// The rebuilt folder (reopen), recorded once the rebuild returns.
    #[serde(default)]
    rebuilt: Option<Identity>,
}

fn write_intent(paths: &LayerPaths, intent: &Intent) -> io::Result<()> {
    let bytes = serde_json::to_vec(intent).map_err(io::Error::other)?;
    write_atomic(&paths.intent, &bytes, true)
}

fn read_intent(paths: &LayerPaths) -> io::Result<Option<Intent>> {
    match fs::read(&paths.intent) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn retire_intent(paths: &LayerPaths) -> io::Result<()> {
    present(fs::remove_file(&paths.intent))?;
    flush_dir(parent_of(&paths.intent))
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

/// One of a Layer's two folder names (the folder, the aside), opened through its parent.
struct Spot {
    parent: Dir,
    name: OsString,
}

impl Spot {
    fn of(path: &Path) -> io::Result<Spot> {
        let name = path.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no name", path.display()),
            )
        })?;
        Ok(Spot {
            parent: Dir::open(parent_of(path))?,
            name: name.to_os_string(),
        })
    }

    fn identity(&self) -> io::Result<Option<Identity>> {
        Ok(self.parent.stat(&self.name)?.map(|stat| stat.identity()))
    }

    fn open(&self) -> io::Result<Dir> {
        self.parent.open_dir(&self.name)
    }

    /// True if a folder is here holding the marker.
    fn is_stub(&self) -> io::Result<bool> {
        match self.open() {
            Ok(dir) => Ok(dir.stat(OsStr::new(MARKER))?.is_some()),
            Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

fn spots(paths: &LayerPaths) -> io::Result<(Spot, Spot)> {
    Ok((Spot::of(&paths.folder)?, Spot::of(&paths.aside)?))
}

fn flush_parents(folder: &Spot, aside: &Spot) -> io::Result<()> {
    folder.parent.sync()?;
    aside.parent.sync()
}

fn in_the_way(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} is in the way", path.display()),
    )
}

/// Hibernates a Layer, steps 1 to 8 of vcs.md section 4. The caller checks [`eligibility`]
/// first; this re-checks for live processes itself (step 5).
pub fn hibernate(
    paths: &LayerPaths,
    trash: &Trash,
    rules: &Rules,
    reconciler: &mut dyn Reconciler,
    policy: Uninspectable,
) -> io::Result<Outcome> {
    at::require("hibernation")?;
    // 1. The save lock.
    let save = FileLock::acquire(&paths.save_lock)?;
    hibernate_held(paths, &save, trash, rules, reconciler, policy)
}

/// [`hibernate`] for a caller that already holds the Layer's save lock (`_save`, taken on
/// `paths.save_lock`), so the reconciler can run its scan under that same lock.
pub fn hibernate_held(
    paths: &LayerPaths,
    _save: &FileLock,
    trash: &Trash,
    rules: &Rules,
    reconciler: &mut dyn Reconciler,
    policy: Uninspectable,
) -> io::Result<Outcome> {
    at::require("hibernation")?;
    if let Some(recovered) = recover_locked(paths, trash)? {
        return Ok(Outcome::Recovered(recovered));
    }
    let (folder, aside) = spots(paths)?;
    if folder.is_stub()? {
        return Ok(Outcome::AlreadyHibernated);
    }
    if aside.identity()?.is_some() {
        return Err(in_the_way(&paths.aside));
    }
    let real = folder.identity()?.ok_or_else(|| {
        io::Error::new(io::ErrorKind::NotFound, paths.folder.display().to_string())
    })?;
    let mut intent = Intent {
        format: 1,
        op: Op::Hibernate,
        layer: paths.layer,
        item: ItemId::generate()?,
        stage: Stage::Swapping,
        rules: rules.clone(),
        index: None,
        real: Some(real),
        stub: None,
        rebuilt: None,
    };
    write_intent(paths, &intent)?;
    kill::point("hibernate:intent");

    // 2. The stub is made beside the folder, marker included, then swapped in: the original
    //    path is never missing, and anything written to it from now on lands in the stub.
    aside.parent.mkdir(&aside.name)?;
    kill::point("hibernate:aside");
    intent.stub = aside.identity()?;
    write_intent(paths, &intent)?;
    aside.open()?.write_control(OsStr::new(MARKER), STUB_NOTE)?;
    kill::point("hibernate:stub");
    aside
        .parent
        .exchange(&aside.name, &folder.parent, &folder.name)?;
    flush_parents(&folder, &aside)?;
    kill::point("hibernate:swapped");

    // 3. The full scan of the renamed folder, saving what changed.
    let scan = reconciler.scan(&paths.aside)?;
    kill::point("hibernate:scanned");
    // 4. Flush the log. Any save means the Layer wasn't idle.
    reconciler.flush()?;
    if scan.saved > 0 {
        let unsaved = roll_back(paths, &intent)?;
        retire_intent(paths)?;
        return Ok(Outcome::Aborted {
            reason: Abort::ScanSaved(scan.saved),
            unsaved,
        });
    }
    // 5. Re-check for live processes on the renamed folder.
    let used = Snapshot::take(policy)?.folder(&paths.aside)?;
    if used.in_use() {
        let unsaved = roll_back(paths, &intent)?;
        retire_intent(paths)?;
        return Ok(Outcome::Aborted {
            reason: Abort::InUse(used),
            unsaved,
        });
    }
    kill::point("hibernate:checked");

    // 6 to 8 roll forward from here on.
    intent.stage = Stage::Stashing;
    intent.index = Some(scan.index);
    write_intent(paths, &intent)?;
    kill::point("hibernate:stashing");
    finish_hibernation(paths, trash, &intent)
}

fn finish_hibernation(paths: &LayerPaths, trash: &Trash, intent: &Intent) -> io::Result<Outcome> {
    let rules = &intent.rules;
    let empty = BTreeMap::new();
    let index = intent.index.as_ref().unwrap_or(&empty);
    let (folder, aside) = spots(paths)?;
    let mut stashed = Vec::new();
    let mut trashed = 0;
    match aside.identity()? {
        Some(found) if Some(found) == intent.real => {
            // 6. Stash what the rule doesn't allow deleting.
            let mut disposable = BTreeSet::new();
            let tag = intent.item.to_string();
            let stash = Dir::create(&paths.stash)?;
            stash_walk(
                &aside.open()?,
                Path::new(""),
                index,
                rules,
                &stash,
                &tag,
                &mut disposable,
                &mut stashed,
            )?;
            // The stash exists for every hibernated Layer, even when nothing needed stashing.
            stash.sync()?;
            // 7. Trash the rest, with the index the scan wrote.
            trashed = count_entries(&paths.aside)? + 1;
            trash.trash_folder(FolderItem {
                id: Some(intent.item),
                kind: ItemKind::Hibernation,
                layer: Some(paths.layer),
                entries: trashed,
                source: paths.aside.clone(),
                key: None,
                check: Some(ByteCheck {
                    files: index.clone(),
                    disposable,
                    stash: paths.stash.clone(),
                    save_lock: paths.save_lock.clone(),
                    live_folder: Some(paths.folder.clone()),
                }),
            })?;
        }
        Some(_) => return Err(in_the_way(&paths.aside)),
        None => {
            if trash.record(&intent.item)?.is_some() {
                trash.finish_move(&intent.item)?;
            }
        }
    }
    kill::point("hibernate:trashed");
    // 8. The marker says how to reopen; it goes only into the stub this hibernation made.
    if folder.identity()? != intent.stub {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} is not the stub this hibernation made",
                paths.folder.display()
            ),
        ));
    }
    folder
        .open()?
        .write_control(OsStr::new(MARKER), MARKER_NOTE)?;
    kill::point("hibernate:marked");
    retire_intent(paths)?;
    Ok(Outcome::Hibernated {
        item: intent.item,
        stashed,
        trashed,
    })
}

/// True if the folder `name` in `parent` (at `rel`) is reproducible build or cache output.
fn disposable_folder(parent: &Dir, child: &Dir, rel: &RepoPath, rules: &Rules) -> io::Result<bool> {
    let name = rel.name();
    let file = |dir: &Dir, name: &str| -> io::Result<bool> {
        Ok(dir
            .stat(OsStr::new(name))?
            .is_some_and(|stat| stat.kind == Kind::File))
    };
    Ok(rules.warm_folders.contains(rel)
        || CACHE_FOLDERS.contains(&name)
        || (name == "target" && file(parent, "Cargo.toml")?)
        || (rules.python_env_disposable
            && (name == ".venv" || name == "venv")
            && file(child, "pyvenv.cfg")?))
}

/// True if some indexed path is below `folder`.
fn indexed_below(index: &BTreeMap<RepoPath, Expected>, folder: &RepoPath) -> bool {
    let prefix = format!("{folder}/");
    index
        .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .next()
        .is_some_and(|(path, _)| path.as_str().starts_with(&prefix))
}

/// Step 6: everything that is neither indexed nor reproducible goes to the stash. A folder with
/// nothing indexed below it moves whole, in one rename (node_modules and Python environments
/// included: dependency trees are kept, never deleted, until section 5 decides otherwise).
#[allow(clippy::too_many_arguments)]
fn stash_walk(
    dir: &Dir,
    rel: &Path,
    index: &BTreeMap<RepoPath, Expected>,
    rules: &Rules,
    stash: &Dir,
    tag: &str,
    disposable: &mut BTreeSet<RepoPath>,
    stashed: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for name in dir.list()? {
        let Some(stat) = dir.stat(&name)? else {
            continue;
        };
        let child_rel = rel.join(&name);
        let repo = repo_path(&child_rel);
        if stat.is_dir() {
            if let Some(folder) = &repo {
                let child = dir.open_dir(&name)?;
                if disposable_folder(dir, &child, folder, rules)? {
                    disposable.insert(folder.clone());
                    continue;
                }
                // A folder with nothing indexed below moves whole, unless a declared warm
                // folder is inside it. (Cache folders inside such a folder are kept with it:
                // the safe side, and it saves walking whole untracked trees.)
                if indexed_below(index, folder)
                    || rules.warm_folders.iter().any(|warm| folder.contains(warm))
                {
                    stash_walk(
                        &child, &child_rel, index, rules, stash, tag, disposable, stashed,
                    )?;
                    continue;
                }
            }
        } else if repo.as_ref().is_some_and(|path| index.contains_key(path)) {
            continue;
        }
        place(dir, &name, stash, &child_rel, tag)?;
        kill::point("hibernate:stashed");
        stashed.push(child_rel);
    }
    Ok(())
}

/// Puts the real folder back where the stub is, if they were swapped, then moves every file a
/// tool wrote into the stub into the folder. A file the folder already has at that path goes
/// to the stash as a recovery copy, so neither is lost. Returns the stub files' paths. Which
/// folder is which comes from the identities the intent recorded.
fn roll_back(paths: &LayerPaths, intent: &Intent) -> io::Result<Vec<PathBuf>> {
    let (folder, aside) = spots(paths)?;
    if intent.stub.is_some()
        && folder.identity()? == intent.stub
        && aside.identity()? == intent.real
    {
        aside
            .parent
            .exchange(&aside.name, &folder.parent, &folder.name)?;
        flush_parents(&folder, &aside)?;
        kill::point("hibernate:swapped-back");
    }
    let at_aside = aside.identity()?;
    match intent.stub {
        Some(stub) if at_aside == Some(stub) => take_stub_files(&aside, &folder, &paths.stash),
        // Killed between making the aside folder and recording it: it is ours and holds nothing
        // anyone could have written (nothing knows its path). Removing an empty folder can't
        // lose a byte; a folder that isn't empty is refused, never removed.
        None if at_aside.is_some() && at_aside != intent.real => {
            if let Ok(dir) = aside.open() {
                present(dir.remove(OsStr::new(MARKER), false))?;
            }
            aside.parent.remove(&aside.name, true)?;
            aside.parent.sync()?;
            Ok(Vec::new())
        }
        _ => Ok(Vec::new()),
    }
}

/// Moves every non-marker file from the stub into `folder`, then removes the stub.
fn take_stub_files(stub: &Spot, folder: &Spot, stash: &Path) -> io::Result<Vec<PathBuf>> {
    let mut moved = Vec::new();
    let stub_dir = stub.open()?;
    let folder_dir = folder.open()?;
    let stash = Dir::create(stash)?;
    take_from(&stub_dir, Path::new(""), &folder_dir, &stash, &mut moved)?;
    let mut parents = BTreeSet::new();
    for path in &moved {
        parents.insert(path.parent().map(Path::to_path_buf));
    }
    for parent in parents {
        match parent.filter(|p| !p.as_os_str().is_empty()) {
            Some(parent) => {
                if let Some(dir) = present(folder_dir.walk(&parent, false))? {
                    dir.sync()?;
                }
            }
            None => folder_dir.sync()?,
        }
    }
    stash.sync()?;
    // The stub holds only its marker and empty folders now. These are Javelin's own.
    present(stub_dir.remove(OsStr::new(MARKER), false))?;
    kill::point("stub:unmarked");
    remove_empty_tree(&stub_dir)?;
    stub.parent.remove(&stub.name, true)?;
    stub.parent.sync()?;
    Ok(moved)
}

fn take_from(
    stub_dir: &Dir,
    rel: &Path,
    folder: &Dir,
    stash: &Dir,
    moved: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for name in stub_dir.list()? {
        if rel.as_os_str().is_empty() && name == MARKER {
            continue;
        }
        let Some(stat) = stub_dir.stat(&name)? else {
            continue;
        };
        let child_rel = rel.join(&name);
        if stat.is_dir() {
            take_from(&stub_dir.open_dir(&name)?, &child_rel, folder, stash, moved)?;
            continue;
        }
        // A file the folder already has at that path is kept in the stash as a recovery copy.
        match folder.parent(&child_rel, false) {
            Ok((dest, leaf)) if dest.stat(leaf)?.is_some() => {
                place(&dest, leaf, stash, &child_rel, "stub")?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound || at::blocked(&error) => {}
            Err(error) => return Err(error),
        }
        match folder.parent(&child_rel, true) {
            Ok((dest, leaf)) => stub_dir.rename_new(&name, &dest, leaf)?,
            // A file or a link in the folder blocks a stub folder's path: keep the stub file in
            // the stash.
            Err(error) if at::blocked(&error) => {
                place(stub_dir, &name, stash, &child_rel, "stub")?;
            }
            Err(error) => return Err(error),
        }
        moved.push(child_rel);
    }
    Ok(())
}

/// Removes every empty folder below `dir`; anything else in it is an error, and stays.
fn remove_empty_tree(dir: &Dir) -> io::Result<()> {
    for name in dir.list()? {
        if dir.stat(&name)?.is_some_and(|stat| stat.is_dir()) {
            remove_empty_tree(&dir.open_dir(&name)?)?;
            dir.remove(&name, true)?;
        }
    }
    Ok(())
}

/// What a reopen returned.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReopenOutcome {
    Reopened(Recovered),
    NotHibernated,
    /// A previous operation's intent was finished or rolled back first; nothing else was done.
    Recovered(Recovered),
}

/// Reopens a hibernated Layer: `rebuild` makes the folder at the path it is given (clone the
/// base and apply the log), the stash goes back in, the rebuilt folder is swapped with the
/// stub, and every file a tool wrote into the stub is moved in and returned as unsaved work.
pub fn reopen(
    paths: &LayerPaths,
    trash: &Trash,
    rebuild: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<ReopenOutcome> {
    at::require("reopen")?;
    let save = FileLock::acquire(&paths.save_lock)?;
    reopen_held(paths, &save, trash, rebuild)
}

/// [`reopen`] for a caller that already holds the Layer's save lock (`_save`).
pub fn reopen_held(
    paths: &LayerPaths,
    _save: &FileLock,
    trash: &Trash,
    rebuild: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<ReopenOutcome> {
    at::require("reopen")?;
    if let Some(recovered) = recover_locked(paths, trash)? {
        return Ok(ReopenOutcome::Recovered(recovered));
    }
    let (folder, aside) = spots(paths)?;
    if !folder.is_stub()? {
        return Ok(ReopenOutcome::NotHibernated);
    }
    if aside.identity()?.is_some() {
        return Err(in_the_way(&paths.aside));
    }
    let mut intent = Intent {
        format: 1,
        op: Op::Reopen,
        layer: paths.layer,
        item: ItemId::generate()?,
        stage: Stage::Rebuilding,
        rules: Rules::default(),
        index: None,
        real: None,
        stub: folder.identity()?,
        rebuilt: None,
    };
    write_intent(paths, &intent)?;
    rebuild(&paths.aside)?;
    kill::point("reopen:rebuilt");
    intent.stage = Stage::Rebuilt;
    intent.rebuilt = aside.identity()?;
    write_intent(paths, &intent)?;
    finish_reopen(paths, &intent).map(ReopenOutcome::Reopened)
}

fn finish_reopen(paths: &LayerPaths, intent: &Intent) -> io::Result<Recovered> {
    let mut done = Recovered::default();
    let (folder, aside) = spots(paths)?;
    if intent.rebuilt.is_some() && aside.identity()? == intent.rebuilt {
        if let Some(stash) = present(Dir::open(&paths.stash))? {
            let mut copies = Vec::new();
            restore(&stash, Path::new(""), &aside.open()?, &mut copies)?;
            done.recovery_copies = copies.iter().map(|rel| paths.folder.join(rel)).collect();
        }
        kill::point("reopen:restored");
        if folder.identity()? == intent.stub {
            aside
                .parent
                .exchange(&aside.name, &folder.parent, &folder.name)?;
            flush_parents(&folder, &aside)?;
        }
        kill::point("reopen:swapped");
    }
    if intent.stub.is_some() && aside.identity()? == intent.stub {
        done.unsaved = take_stub_files(&aside, &folder, &paths.stash)?;
    }
    retire_intent(paths)?;
    Ok(done)
}

/// Moves the stash's contents into the rebuilt folder. Folders on both sides merge; a name the
/// rebuilt folder already has keeps both, the stash's copy beside it as a recovery copy
/// (returned relative to the folder).
fn restore(stash: &Dir, rel: &Path, folder: &Dir, copies: &mut Vec<PathBuf>) -> io::Result<()> {
    for name in stash.list()? {
        let Some(stat) = stash.stat(&name)? else {
            continue;
        };
        let child_rel = rel.join(&name);
        let merge = stat.is_dir()
            && match folder.stat_rel(&child_rel) {
                Ok(found) => found.is_some_and(|stat| stat.is_dir()),
                Err(error) if at::blocked(&error) => false,
                Err(error) => return Err(error),
            };
        if merge {
            restore(&stash.open_dir(&name)?, &child_rel, folder, copies)?;
            stash.remove(&name, true)?;
            continue;
        }
        let landed = place(stash, &name, folder, &child_rel, "stash")?;
        kill::point("reopen:put-back");
        if landed != child_rel {
            copies.push(landed);
        }
    }
    Ok(())
}

/// Finishes or rolls back an interrupted hibernate or reopen of this Layer, under its save
/// lock. None when there was nothing to do.
pub fn recover(paths: &LayerPaths, trash: &Trash) -> io::Result<Option<Recovered>> {
    at::require("hibernation's recovery")?;
    let _save = FileLock::acquire(&paths.save_lock)?;
    recover_locked(paths, trash)
}

/// [`recover`] for a caller that already holds the Layer's save lock (`_save`).
pub fn recover_held(
    paths: &LayerPaths,
    _save: &FileLock,
    trash: &Trash,
) -> io::Result<Option<Recovered>> {
    at::require("hibernation's recovery")?;
    recover_locked(paths, trash)
}

fn recover_locked(paths: &LayerPaths, trash: &Trash) -> io::Result<Option<Recovered>> {
    let Some(intent) = read_intent(paths)? else {
        return Ok(None);
    };
    let recovered = match (intent.op, intent.stage) {
        (Op::Hibernate, Stage::Swapping) => {
            let unsaved = roll_back(paths, &intent)?;
            retire_intent(paths)?;
            Recovered {
                rolled_back: true,
                unsaved,
                recovery_copies: Vec::new(),
            }
        }
        (Op::Hibernate, _) => {
            finish_hibernation(paths, trash, &intent)?;
            Recovered::default()
        }
        (Op::Reopen, Stage::Rebuilding) => {
            // A partial rebuild holds only what base and log can make again.
            let (_, aside) = spots(paths)?;
            if let Some(found) = aside.identity()?
                && Some(found) != intent.stub
            {
                let entries = count_entries(&paths.aside)? + 1;
                trash.trash_folder(FolderItem {
                    id: None,
                    kind: ItemKind::BuildTree,
                    layer: Some(paths.layer),
                    entries,
                    source: paths.aside.clone(),
                    key: None,
                    check: None,
                })?;
            }
            retire_intent(paths)?;
            Recovered {
                rolled_back: true,
                ..Recovered::default()
            }
        }
        (Op::Reopen, _) => finish_reopen(paths, &intent)?,
    };
    Ok(Some(recovered))
}

// The scenarios need the anchored operations; [`crate::at`] tests the refusal elsewhere.
#[cfg(all(test, unix))]
mod tests;
