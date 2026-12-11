//! Hibernation (vcs.md section 4): an idle Layer's folder is replaced by a small stub and its
//! contents go to the trash queue, keeping in the Layer's stash everything the log and the
//! base can't rebuild. Reopen rebuilds the folder from base plus log and puts the stash back.
//!
//! Every step that changes the folder writes an intent record first, so a kill at any point is
//! finished or rolled back by the next command ([`recover`]). Before the stash step a
//! hibernation rolls back; from it on, it rolls forward.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    ops::Bound,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use javelin_model::{LayerId, RepoPath};
use javelin_os::{FileLock, flush_dir, write_atomic};
use serde::{Deserialize, Serialize};

use crate::{
    procs::{FolderUse, Snapshot, Uninspectable},
    trash::{
        ByteCheck, Expected, FolderItem, ItemId, ItemKind, Trash, count_entries, kill,
        place::place, rename, repo_path,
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

/// One Layer's files and folders. `aside` must be on the folder's volume and absent between
/// operations: hibernation parks the real folder there while it works, and reopen builds the
/// new folder there.
#[derive(Clone, Debug)]
pub struct LayerPaths {
    pub layer: LayerId,
    pub folder: PathBuf,
    pub aside: PathBuf,
    pub stash: PathBuf,
    pub save_lock: PathBuf,
    /// The intent record file for this Layer's hibernate and reopen.
    pub intent: PathBuf,
}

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
    match fs::remove_file(&paths.intent) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    flush_dir(parent_of(&paths.intent))
}

fn parent_of(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn is_stub(folder: &Path) -> bool {
    exists(&folder.join(MARKER))
}

fn flush_parents(paths: &LayerPaths) -> io::Result<()> {
    flush_dir(parent_of(&paths.folder))?;
    if parent_of(&paths.aside) != parent_of(&paths.folder) {
        flush_dir(parent_of(&paths.aside))?;
    }
    Ok(())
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
    // 1. The save lock.
    let _save = FileLock::acquire(&paths.save_lock)?;
    if let Some(recovered) = recover_locked(paths, trash)? {
        return Ok(Outcome::Recovered(recovered));
    }
    if is_stub(&paths.folder) {
        return Ok(Outcome::AlreadyHibernated);
    }
    if exists(&paths.aside) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is in the way", paths.aside.display()),
        ));
    }
    let mut intent = Intent {
        format: 1,
        op: Op::Hibernate,
        layer: paths.layer,
        item: ItemId::generate()?,
        stage: Stage::Swapping,
        rules: rules.clone(),
        index: None,
    };
    write_intent(paths, &intent)?;
    kill::point("hibernate:intent");

    // 2. The stub is made beside the folder, marker included, then swapped in: the original
    //    path is never missing, and anything written to it from now on lands in the stub.
    fs::create_dir(&paths.aside)?;
    write_atomic(&paths.aside.join(MARKER), STUB_NOTE, true)?;
    kill::point("hibernate:stub");
    rename::exchange(&paths.aside, &paths.folder)?;
    flush_parents(paths)?;
    kill::point("hibernate:swapped");

    // 3. The full scan of the renamed folder, saving what changed.
    let scan = reconciler.scan(&paths.aside)?;
    kill::point("hibernate:scanned");
    // 4. Flush the log. Any save means the Layer wasn't idle.
    reconciler.flush()?;
    if scan.saved > 0 {
        let unsaved = roll_back(paths)?;
        retire_intent(paths)?;
        return Ok(Outcome::Aborted {
            reason: Abort::ScanSaved(scan.saved),
            unsaved,
        });
    }
    // 5. Re-check for live processes on the renamed folder.
    let used = Snapshot::take(policy)?.folder(&paths.aside)?;
    if used.in_use() {
        let unsaved = roll_back(paths)?;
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
    let mut stashed = Vec::new();
    let mut trashed = 0;
    if exists(&paths.aside) {
        // 6. Stash what the rule doesn't allow deleting.
        let mut disposable = BTreeSet::new();
        let tag = intent.item.to_string();
        stash_walk(
            &paths.aside,
            Path::new(""),
            index,
            rules,
            &paths.stash,
            &tag,
            &mut disposable,
            &mut stashed,
        )?;
        // The stash exists for every hibernated Layer, even when nothing needed stashing.
        fs::create_dir_all(&paths.stash)?;
        flush_dir(&paths.stash)?;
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
            }),
        })?;
    } else if trash.record(&intent.item)?.is_some() {
        trash.finish_move(&intent.item)?;
    }
    kill::point("hibernate:trashed");
    // 8. The marker says how to reopen.
    write_atomic(&paths.folder.join(MARKER), MARKER_NOTE, true)?;
    kill::point("hibernate:marked");
    retire_intent(paths)?;
    Ok(Outcome::Hibernated {
        item: intent.item,
        stashed,
        trashed,
    })
}

/// True if `folder` (at `rel`, named `name`) is reproducible build or cache output.
fn disposable_folder(abs: &Path, rel: &RepoPath, rules: &Rules) -> bool {
    let name = rel.name();
    rules.warm_folders.contains(rel)
        || CACHE_FOLDERS.contains(&name)
        || (name == "target"
            && abs
                .parent()
                .is_some_and(|parent| parent.join("Cargo.toml").is_file()))
        || (rules.python_env_disposable
            && (name == ".venv" || name == "venv")
            && abs.join("pyvenv.cfg").is_file())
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
    abs: &Path,
    rel: &Path,
    index: &BTreeMap<RepoPath, Expected>,
    rules: &Rules,
    stash: &Path,
    tag: &str,
    disposable: &mut BTreeSet<RepoPath>,
    stashed: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(abs)? {
        let entry = entry?;
        let name = entry.file_name();
        let (child_abs, child_rel) = (abs.join(&name), rel.join(&name));
        let repo = repo_path(&child_rel);
        if entry.file_type()?.is_dir() {
            if let Some(folder) = &repo {
                if disposable_folder(&child_abs, folder, rules) {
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
                        &child_abs, &child_rel, index, rules, stash, tag, disposable, stashed,
                    )?;
                    continue;
                }
            }
        } else if repo.as_ref().is_some_and(|path| index.contains_key(path)) {
            continue;
        }
        place(&child_abs, stash, &child_rel, tag)?;
        kill::point("hibernate:stashed");
        stashed.push(child_rel);
    }
    Ok(())
}

/// Puts the real folder back where the stub is, if they were swapped, then moves every file a
/// tool wrote into the stub into the folder. A file the folder already has at that path goes
/// to the stash as a recovery copy, so neither is lost. Returns the stub files' paths.
fn roll_back(paths: &LayerPaths) -> io::Result<Vec<PathBuf>> {
    if is_stub(&paths.folder) && exists(&paths.aside) && !is_stub(&paths.aside) {
        rename::exchange(&paths.aside, &paths.folder)?;
        flush_parents(paths)?;
        kill::point("hibernate:swapped-back");
    }
    if is_stub(&paths.aside) {
        let unsaved = take_stub_files(&paths.aside, &paths.folder, &paths.stash)?;
        return Ok(unsaved);
    }
    Ok(Vec::new())
}

/// Moves every non-marker file from the stub into `folder`, then removes the stub.
fn take_stub_files(stub: &Path, folder: &Path, stash: &Path) -> io::Result<Vec<PathBuf>> {
    let mut moved = Vec::new();
    take_from(stub, Path::new(""), folder, stash, &mut moved)?;
    for path in &moved {
        if let Some(parent) = folder.join(path).parent() {
            flush_dir(parent)?;
        }
    }
    remove_stub(stub)?;
    Ok(moved)
}

fn take_from(
    stub_dir: &Path,
    rel: &Path,
    folder: &Path,
    stash: &Path,
    moved: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(stub_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let child_rel = rel.join(&name);
        if rel.as_os_str().is_empty() && name == MARKER {
            continue;
        }
        if entry.file_type()?.is_dir() {
            take_from(&entry.path(), &child_rel, folder, stash, moved)?;
            continue;
        }
        let dest = folder.join(&child_rel);
        if exists(&dest) {
            place(&dest, stash, &child_rel, "stub")?;
        }
        match dest.parent().map(fs::create_dir_all).transpose() {
            Ok(_) => rename::rename_new(&entry.path(), &dest)?,
            // A file in the folder blocks a stub folder's path: keep the stub file in the stash.
            Err(_) => {
                place(&entry.path(), stash, &child_rel, "stub")?;
            }
        }
        moved.push(child_rel);
    }
    Ok(())
}

/// Removes a stub that holds only its marker and empty folders. These are Javelin's own.
fn remove_stub(stub: &Path) -> io::Result<()> {
    match fs::remove_file(stub.join(MARKER)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    remove_empty_tree(stub)?;
    flush_dir(parent_of(stub))
}

fn remove_empty_tree(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_empty_tree(&entry.path())?;
        }
    }
    fs::remove_dir(dir)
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
    let _save = FileLock::acquire(&paths.save_lock)?;
    if let Some(recovered) = recover_locked(paths, trash)? {
        return Ok(ReopenOutcome::Recovered(recovered));
    }
    if !is_stub(&paths.folder) {
        return Ok(ReopenOutcome::NotHibernated);
    }
    if exists(&paths.aside) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is in the way", paths.aside.display()),
        ));
    }
    let mut intent = Intent {
        format: 1,
        op: Op::Reopen,
        layer: paths.layer,
        item: ItemId::generate()?,
        stage: Stage::Rebuilding,
        rules: Rules::default(),
        index: None,
    };
    write_intent(paths, &intent)?;
    rebuild(&paths.aside)?;
    kill::point("reopen:rebuilt");
    intent.stage = Stage::Rebuilt;
    write_intent(paths, &intent)?;
    finish_reopen(paths).map(ReopenOutcome::Reopened)
}

fn finish_reopen(paths: &LayerPaths) -> io::Result<Recovered> {
    let mut done = Recovered::default();
    if exists(&paths.aside) && !is_stub(&paths.aside) {
        if exists(&paths.stash) {
            restore(
                &paths.stash,
                Path::new(""),
                &paths.aside,
                &mut done.recovery_copies,
            )?;
        }
        kill::point("reopen:restored");
        if is_stub(&paths.folder) {
            rename::exchange(&paths.aside, &paths.folder)?;
            flush_parents(paths)?;
        }
        kill::point("reopen:swapped");
    }
    if is_stub(&paths.aside) {
        done.unsaved = take_stub_files(&paths.aside, &paths.folder, &paths.stash)?;
    }
    retire_intent(paths)?;
    Ok(done)
}

/// Moves the stash's contents into the rebuilt folder. Folders on both sides merge; a name the
/// rebuilt folder already has keeps both, the stash's copy beside it as a recovery copy.
fn restore(
    stash_dir: &Path,
    rel: &Path,
    folder: &Path,
    copies: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(stash_dir)? {
        let entry = entry?;
        let child_rel = rel.join(entry.file_name());
        let dest = folder.join(&child_rel);
        let is_dir = entry.file_type()?.is_dir();
        if is_dir && fs::symlink_metadata(&dest).is_ok_and(|meta| meta.is_dir()) {
            restore(&entry.path(), &child_rel, folder, copies)?;
            fs::remove_dir(entry.path())?;
            continue;
        }
        let landed = place(&entry.path(), folder, &child_rel, "stash")?;
        kill::point("reopen:put-back");
        if landed != dest {
            copies.push(landed);
        }
    }
    Ok(())
}

/// Finishes or rolls back an interrupted hibernate or reopen of this Layer, under its save
/// lock. None when there was nothing to do.
pub fn recover(paths: &LayerPaths, trash: &Trash) -> io::Result<Option<Recovered>> {
    let _save = FileLock::acquire(&paths.save_lock)?;
    recover_locked(paths, trash)
}

fn recover_locked(paths: &LayerPaths, trash: &Trash) -> io::Result<Option<Recovered>> {
    let Some(intent) = read_intent(paths)? else {
        return Ok(None);
    };
    let recovered = match (intent.op, intent.stage) {
        (Op::Hibernate, Stage::Swapping) => {
            // A stub made but never swapped in is still at the aside path, with nothing else.
            let unsaved = roll_back(paths)?;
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
            if exists(&paths.aside) && !is_stub(&paths.aside) {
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
        (Op::Reopen, _) => finish_reopen(paths)?,
    };
    Ok(Some(recovered))
}

#[cfg(test)]
mod tests;
