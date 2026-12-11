use std::{
    fmt, fs, io,
    path::{Path, PathBuf},
};

use javelin_model::LayerId;

use crate::{Error, Result};

/// The marker file at the Javelin root that proves the volume is mounted (see [`crate::Volume`]).
pub const VOLUME_MARKER: &str = ".javelin-volume";
/// Spotlight skips a volume or folder that holds this file.
pub const NEVER_INDEX: &str = ".metadata_never_index";

/// One repo on this machine, by the name its folders use. Letters, digits, `.`, `_` and `-`,
/// not starting with `.`, at most 128 bytes, so it is a safe file name everywhere.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct RepoName(String);

impl RepoName {
    pub fn parse(value: &str) -> Result<Self> {
        let ok = !value.is_empty()
            && value.len() <= 128
            && !value.starts_with('.')
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if ok {
            Ok(Self(value.into()))
        } else {
            Err(Error::Invalid(format!("invalid repo name {value:?}")))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RepoName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Every folder and file Javelin keeps on a machine, named in one place. Nothing else in
/// the local core builds these paths; other crates are handed them.
///
/// Everything sits under one root on one volume, so clones between any two of these
/// folders are free where the volume can clone. The tree is drawn in the crate docs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Layout {
    root: PathBuf,
}

impl Layout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The Javelin root. On Linux this is the mount point of the volume `javelin setup` makes.
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn volume_marker(&self) -> PathBuf {
        self.root.join(VOLUME_MARKER)
    }

    pub fn never_index(&self) -> PathBuf {
        self.root.join(NEVER_INDEX)
    }

    /// Per-machine records and locks.
    pub fn machine_dir(&self) -> PathBuf {
        self.root.join("machine")
    }

    /// The one machine-wide budget record: the total, charges and reservations.
    pub fn budget_record(&self) -> PathBuf {
        self.machine_dir().join("budget.json")
    }

    /// The short lock every budget read-modify-write takes.
    pub fn budget_lock(&self) -> PathBuf {
        self.machine_dir().join("budget.lock")
    }

    /// The adaptive limits and the idle probe baseline.
    pub fn limits_file(&self) -> PathBuf {
        self.machine_dir().join("limits.json")
    }

    pub fn limits_lock(&self) -> PathBuf {
        self.machine_dir().join("limits.lock")
    }

    /// The probe's scratch file: the small write and flush it times.
    pub fn probe_file(&self) -> PathBuf {
        self.machine_dir().join("probe")
    }

    /// One lock file per slot of a cross-process limit, plus the queue lock waiters line up on.
    pub fn slots_dir(&self, kind: crate::LimitKind) -> PathBuf {
        self.machine_dir().join("slots").join(kind.as_str())
    }

    /// Held by the sender for its whole life; it only marks the sender as alive.
    pub fn sender_lock(&self) -> PathBuf {
        self.machine_dir().join("sender.lock")
    }

    /// Sendable queue items: the folder the OS retry job watches.
    pub fn queue_dir(&self) -> PathBuf {
        self.machine_dir().join("queue")
    }

    /// Items that can't be sent now; kept apart so they never wake the retry job.
    pub fn unsendable_dir(&self) -> PathBuf {
        self.machine_dir().join("queue-unsendable")
    }

    /// Mismatches and stashes from closed Layers, kept 7 days.
    pub fn recovery_dir(&self) -> PathBuf {
        self.machine_dir().join("recovery")
    }

    /// The trash folder of this volume. Everything Javelin owns is on one volume, so there is
    /// one. Doomed folders are renamed into `items`; each has a record in `records`.
    pub fn trash_dir(&self) -> PathBuf {
        self.root.join("trash")
    }

    pub fn trash_items_dir(&self) -> PathBuf {
        self.trash_dir().join("items")
    }

    pub fn trash_records_dir(&self) -> PathBuf {
        self.trash_dir().join("records")
    }

    pub fn repos_dir(&self) -> PathBuf {
        self.root.join("repos")
    }

    pub fn repo(&self, name: &RepoName) -> RepoLayout {
        RepoLayout {
            dir: self.repos_dir().join(name.as_str()),
            name: name.clone(),
        }
    }

    /// Makes every machine folder (idempotent) and keeps Spotlight and Time Machine out of
    /// the whole root: 100 Layers of clones would otherwise be indexed and backed up 100 times.
    pub fn create(&self) -> io::Result<()> {
        for dir in [
            self.root.clone(),
            self.machine_dir(),
            self.queue_dir(),
            self.unsendable_dir(),
            self.recovery_dir(),
            self.trash_items_dir(),
            self.trash_records_dir(),
            self.repos_dir(),
        ] {
            fs::create_dir_all(dir)?;
        }
        for kind in crate::LimitKind::ALL {
            fs::create_dir_all(self.slots_dir(kind))?;
        }
        if !self.never_index().exists() {
            fs::write(self.never_index(), b"")?;
        }
        exclude_from_backup(&self.root)
    }
}

/// Sets the sticky Time Machine exclusion, the attribute `tmutil addexclusion` writes, so
/// no subprocess runs. Elsewhere nothing backs the root up on its own.
#[cfg(target_os = "macos")]
fn exclude_from_backup(root: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    // A binary property list holding the string "com.apple.backupd".
    const VALUE: [u8; 61] = [
        0x62, 0x70, 0x6c, 0x69, 0x73, 0x74, 0x30, 0x30, 0x5f, 0x10, 0x11, 0x63, 0x6f, 0x6d, 0x2e,
        0x61, 0x70, 0x70, 0x6c, 0x65, 0x2e, 0x62, 0x61, 0x63, 0x6b, 0x75, 0x70, 0x64, 0x08, 0, 0,
        0, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0x1c,
    ];
    let path = CString::new(root.as_os_str().as_bytes())?;
    let name = c"com.apple.metadata:com_apple_backup_excludeItem";
    // SAFETY: both strings are NUL-terminated and VALUE is a readable buffer of its length.
    let status = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name.as_ptr(),
            VALUE.as_ptr().cast(),
            VALUE.len(),
            0,
            0,
        )
    };
    if status == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    // A volume without extended attributes (some network disks) has no Time Machine either.
    if error.raw_os_error() == Some(libc::ENOTSUP) {
        Ok(())
    } else {
        Err(error)
    }
}

#[cfg(not(target_os = "macos"))]
fn exclude_from_backup(_: &Path) -> io::Result<()> {
    Ok(())
}

/// One repo's folders.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RepoLayout {
    dir: PathBuf,
    name: RepoName,
}

/// Version numbers are zero-padded so folder listings sort in version order.
fn version_name(version: u64) -> String {
    format!("{version:020}")
}

impl RepoLayout {
    pub fn name(&self) -> &RepoName {
        &self.name
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Content fetched from the node and published versions: a size-capped cache.
    pub fn store_dir(&self) -> PathBuf {
        self.dir.join("store")
    }

    pub fn bases_dir(&self) -> PathBuf {
        self.dir.join("bases")
    }

    /// The read-only materialized folder of one version.
    pub fn base_copy(&self, version: u64) -> PathBuf {
        self.bases_dir().join(version_name(version))
    }

    /// A base being built beside the current one; never cloned.
    pub fn base_building(&self, version: u64) -> PathBuf {
        self.bases_dir()
            .join(format!("{}.building", version_name(version)))
    }

    /// The immutable shared index of one base version.
    pub fn base_index(&self, version: u64) -> PathBuf {
        self.bases_dir()
            .join(format!("{}.index", version_name(version)))
    }

    /// Creates hold this shared while they clone the base; retiring the base takes it exclusive.
    pub fn base_lock(&self, version: u64) -> PathBuf {
        self.bases_dir()
            .join(format!("{}.lock", version_name(version)))
    }

    /// Names the current base version. Replacing it is the swap.
    pub fn base_current(&self) -> PathBuf {
        self.bases_dir().join("current")
    }

    /// The intent record of a base build and swap in progress.
    pub fn base_intent(&self) -> PathBuf {
        self.bases_dir().join("swap.intent")
    }

    /// Serializes base builds of this repo (one at a time; creates never take it).
    pub fn base_build_lock(&self) -> PathBuf {
        self.bases_dir().join("build.lock")
    }

    /// Ready clones of the current base, claimed by rename.
    pub fn spares_dir(&self) -> PathBuf {
        self.dir.join("spares")
    }

    /// Intent records of creates in progress.
    pub fn intents_dir(&self) -> PathBuf {
        self.dir.join("intents")
    }

    pub fn create_intent(&self, layer: &LayerId) -> PathBuf {
        self.intents_dir().join(format!("create-{layer}.json"))
    }

    pub fn layers_dir(&self) -> PathBuf {
        self.dir.join("layers")
    }

    pub fn layer(&self, id: &LayerId) -> LayerPaths {
        LayerPaths::new(*id, self.layers_dir().join(id.to_string()))
    }

    pub fn create(&self) -> io::Result<()> {
        for dir in [
            self.store_dir(),
            self.bases_dir(),
            self.spares_dir(),
            self.intents_dir(),
            self.layers_dir(),
        ] {
            fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

/// One Layer's files, named in one place. The working folder sits beside the Layer's own
/// records, never inside them, so tools walking the working folder never see Javelin's files.
///
/// The fields are the paths every operation on the Layer's folder takes (hibernation, reopen,
/// the trash's byte check); [`LayerPaths::new`] puts them in the machine layout. Tests may
/// build one by hand with other folders, all inside one machine root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayerPaths {
    pub layer: LayerId,
    /// The Layer's own folder: its record, log, control folder, stash and working folder.
    pub dir: PathBuf,
    /// The folder agents work in.
    pub folder: PathBuf,
    /// Beside the folder, on its volume, and absent between operations: hibernation parks the
    /// real folder here while it works, and reopen builds the new folder here.
    pub aside: PathBuf,
    /// Local-only: never uploaded.
    pub stash: PathBuf,
    /// The save lock every writer of the Layer takes.
    pub save_lock: PathBuf,
    /// The intent record of this Layer's hibernate and reopen.
    pub intent: PathBuf,
}

impl LayerPaths {
    /// The Layer's paths in the machine layout, under its folder `dir`.
    pub fn new(layer: LayerId, dir: PathBuf) -> Self {
        let control = dir.join("control");
        Self {
            layer,
            folder: dir.join("work"),
            aside: dir.join("work.aside"),
            stash: dir.join("stash"),
            save_lock: control.join("save.lock"),
            intent: control.join("hibernate.json"),
            dir,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The Layer record: ID, base, recorded scope, dependency key, state.
    pub fn record(&self) -> PathBuf {
        self.dir.join("layer.json")
    }

    /// The Layer's log segments.
    pub fn log_dir(&self) -> PathBuf {
        self.dir.join("log")
    }

    /// The Layer's own index: its changed paths plus the stat data of its clone.
    pub fn index(&self) -> PathBuf {
        self.control_dir().join("index")
    }

    /// What a hook or a journal reader couldn't save in time, drained by the next lock taker.
    pub fn pending(&self) -> PathBuf {
        self.control_dir().join("pending")
    }

    /// The save lock, the index, the pending file, sentinels, marks and intents of commands
    /// working on this Layer.
    pub fn control_dir(&self) -> PathBuf {
        self.dir.join("control")
    }

    /// The intent record of this Layer's widen and narrow.
    pub fn scope_intent(&self) -> PathBuf {
        self.control_dir().join("scope.json")
    }

    /// Where a widen builds the content it adds; absent between operations.
    pub fn scope_staging(&self) -> PathBuf {
        self.dir.join("staging")
    }

    /// Held by whoever is materializing the Layer; a free lock on a materializing Layer means
    /// its materializer died.
    pub fn materialize_lock(&self) -> PathBuf {
        self.control_dir().join("materialize.lock")
    }

    /// A clone in progress. It becomes `work` by rename only when complete.
    pub fn work_partial(&self) -> PathBuf {
        self.dir.join("work.partial")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_names_are_safe_file_names() {
        for good in ["javelin", "a.b-c_d", "R2"] {
            assert!(RepoName::parse(good).is_ok(), "{good}");
        }
        for bad in ["", ".hidden", "a/b", "..", "a b", "x\\y", &"a".repeat(129)] {
            assert!(RepoName::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_path_is_under_the_root_and_none_repeats() {
        let layout = Layout::new("/j");
        let repo = layout.repo(&RepoName::parse("r").unwrap());
        let layer = repo.layer(&LayerId::from_bytes([7; 16]));
        let mut paths = vec![
            layout.volume_marker(),
            layout.never_index(),
            layout.budget_record(),
            layout.budget_lock(),
            layout.limits_file(),
            layout.limits_lock(),
            layout.probe_file(),
            layout.sender_lock(),
            layout.queue_dir(),
            layout.unsendable_dir(),
            layout.recovery_dir(),
            layout.trash_items_dir(),
            layout.trash_records_dir(),
            repo.store_dir(),
            repo.base_copy(3),
            repo.base_building(3),
            repo.base_index(3),
            repo.base_lock(3),
            repo.base_current(),
            repo.base_intent(),
            repo.base_build_lock(),
            repo.spares_dir(),
            repo.create_intent(&LayerId::from_bytes([7; 16])),
            layer.record(),
            layer.log_dir(),
            layer.index(),
            layer.pending(),
            layer.save_lock.clone(),
            layer.control_dir(),
            layer.materialize_lock(),
            layer.scope_intent(),
            layer.scope_staging(),
            layer.stash.clone(),
            layer.folder.clone(),
            layer.aside.clone(),
            layer.intent.clone(),
            layer.work_partial(),
        ];
        for kind in crate::LimitKind::ALL {
            paths.push(layout.slots_dir(kind));
        }
        assert!(paths.iter().all(|p| p.starts_with("/j")));
        let count = paths.len();
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), count);
    }

    #[test]
    fn base_folders_sort_in_version_order() {
        let repo = Layout::new("/j").repo(&RepoName::parse("r").unwrap());
        assert!(repo.base_copy(9) < repo.base_copy(10));
        assert!(repo.base_copy(10) < repo.base_copy(u64::MAX));
    }

    #[test]
    fn create_makes_the_tree_and_keeps_indexers_out() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("root"));
        layout.create().unwrap();
        layout.create().unwrap();
        assert!(layout.never_index().is_file());
        assert!(layout.trash_items_dir().is_dir());
        assert!(layout.slots_dir(crate::LimitKind::Clones).is_dir());
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("xattr")
                .arg("-p")
                .arg("com.apple.metadata:com_apple_backup_excludeItem")
                .arg(layout.root())
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(String::from_utf8_lossy(&out.stdout).contains("com.apple.backupd"));
        }
    }
}
