//! Creating a Layer (vcs.md section 4, "Creating a Layer"): local first, under an intent
//! record, returning in milliseconds; the clone of the base copy happens after, under the
//! adaptive clone limit. A half-made Layer is finished or removed by the next command's
//! [`Repo::recover`].
//!
//! Create order, and what a kill after each step leaves:
//!
//! 1. intent record (owner, spare to claim) - recovery removes the Layer;
//! 2. the Layer folder and its subfolders - recovery removes them;
//! 3. budget reservation, owned by this process - the next lock taker releases it;
//! 4. the Layer record, state materializing, flushed - the stale reservation becomes the
//!    Layer's charge, and recovery materializes it;
//! 5. the reservation becomes the Layer's charge (keyed by Layer ID, so never twice);
//! 6. the intent is removed and create returns.
//!
//! A create that claims a spare clone writes the record, renames the spare into place and
//! moves the spare's charge onto the Layer; recovery finishes the move.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use javelin_model::LayerId;
use javelin_os::FileLock;

use crate::{
    CloneReport, CreateIntent, Error, LayerRecord, LayerState, LimitKind, Owner, Pressure, Repo,
    Request, Result, Scope, Slots, Tier, Trash,
    base::set_root_mode,
    budget::{layer_key, spare_key},
    clone,
};

/// What to create.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CreateOptions {
    pub scope: Scope,
    pub dependency_key: Option<String>,
    /// Register only; materialize on first use (`--lazy`).
    pub lazy: bool,
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            scope: Scope::full(),
            dependency_key: None,
            lazy: false,
        }
    }
}

/// A created Layer. Its record is durable when this is returned.
#[derive(Clone, Debug)]
pub struct Created {
    pub id: LayerId,
    pub record: LayerRecord,
    /// True when a spare clone was claimed: the Layer is already live.
    pub spare: bool,
}

/// A materialized Layer.
#[derive(Clone, Debug)]
pub struct Materialized {
    pub id: LayerId,
    /// How the folder was made; `None` when it already existed (a claimed spare, or an
    /// earlier materializer that died after its clone).
    pub clone: Option<CloneReport>,
    /// Time spent waiting for a clone slot.
    pub waited: Duration,
}

/// What [`Repo::recover`] did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Recovered {
    /// Half-made Layers with no record, handed to the trash.
    pub removed: Vec<LayerId>,
    /// Layers whose dead creator left them materializing, now live.
    pub finished: Vec<LayerId>,
}

/// The steps a kill test stops at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Step {
    Intent,
    Folders,
    Reserved,
    Record,
    SpareClaimed,
    Charged,
    Returned,
    SlotTaken,
    Cloned,
    Renamed,
    Live,
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Removes an intent. Not flushed, like its write: see [`CreateIntent::write`].
fn remove_intent(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

impl Repo {
    /// Folder entries a Layer of `scope` on `base` materializes.
    fn scope_entries(&self, base: u64, scope: &Scope) -> Result<u64> {
        let index = self.bases().index(base)?;
        match scope.prefixes() {
            None => Ok(index.entries()),
            Some(prefixes) => index.scope_entries(&prefixes.iter().cloned().collect::<Vec<_>>()),
        }
    }

    /// Creates a Layer and returns once its record is durable, without materializing it
    /// (unless a spare clone was claimed). Call [`Repo::materialize`] next.
    pub fn create(&self, options: CreateOptions, pressure: &mut dyn Pressure) -> Result<Created> {
        self.create_observed(options, pressure, &mut |_| {})
    }

    pub(crate) fn create_observed(
        &self,
        options: CreateOptions,
        pressure: &mut dyn Pressure,
        at: &mut dyn FnMut(Step),
    ) -> Result<Created> {
        self.check(&self.repo.layers_dir())?;
        let volume = self.machine.volume();
        volume.require_space()?;
        if options.scope.is_full() && volume.tier() == Tier::SparseOnly {
            return Err(Error::Unsupported(format!(
                "a full Layer needs a volume that can clone; {} is sparse-only ({}). Create a \
                 sparse Layer, or run `javelin setup`",
                volume.root().display(),
                volume.report().filesystem
            )));
        }
        let base = self
            .bases()
            .current()?
            .ok_or_else(|| Error::NotFound("this repo has no base copy yet".into()))?;
        let entries = self.scope_entries(base, &options.scope)?;
        let id = LayerId::generate()?;
        let paths = self.repo.layer(&id);
        let owner = Owner::current()?;
        // Spares to try, starting at a place this ID picks, so a burst of creates spreads
        // over the spares instead of all racing for the first.
        let mut spares = if options.scope.is_full() && !options.lazy {
            self.spares(base)?
        } else {
            Vec::new()
        };
        if !spares.is_empty() {
            let start = id.as_bytes()[0] as usize % spares.len();
            spares.rotate_left(start);
        }
        let intent = self.repo.create_intent(&id);
        let mut intent_record = CreateIntent {
            layer: id,
            owner: owner.clone(),
            spare: spares.first().cloned(),
        };
        intent_record.write(&intent)?;
        at(Step::Intent);
        let made = (|| -> Result<Created> {
            fs::create_dir(paths.dir())?;
            for dir in [paths.log_dir(), paths.control_dir(), paths.stash.clone()] {
                fs::create_dir(dir)?;
            }
            at(Step::Folders);
            let mut record = LayerRecord {
                format: LayerRecord::FORMAT,
                id,
                base,
                scope: options.scope.clone(),
                dependency_key: options.dependency_key.clone(),
                state: if options.lazy {
                    LayerState::Lazy
                } else {
                    LayerState::Materializing
                },
                entries: if options.lazy { 0 } else { entries },
                creator: owner.clone(),
                created_ms: now_ms(),
            };
            let layers_dir = self.repo.layers_dir();
            if options.lazy {
                // Lazy Layers register and materialize nothing, so they hold no charge.
                record.write_new(&paths.record(), &[&layers_dir])?;
                at(Step::Record);
                return Ok(Created {
                    id,
                    record,
                    spare: false,
                });
            }
            if !spares.is_empty() {
                record.write_new(&paths.record(), &[&layers_dir])?;
                at(Step::Record);
            }
            for (i, name) in spares.iter().enumerate() {
                // The intent names the spare before the attempt, so recovery knows whose
                // charge to move if this process dies right after winning it.
                if i > 0 {
                    intent_record.spare = Some(name.clone());
                    intent_record.write(&intent)?;
                }
                // The rename is the claim: of several creates, exactly one wins each spare.
                if fs::rename(self.repo.spares_dir().join(name), &paths.folder).is_ok() {
                    at(Step::SpareClaimed);
                    self.machine.budget().claim_spare_charge(
                        &spare_key(self.repo.name().as_str(), name),
                        id,
                        entries,
                        paths.dir(),
                    )?;
                    at(Step::Charged);
                    record.state = LayerState::Live;
                    record.write_unflushed(&paths.record())?;
                    return Ok(Created {
                        id,
                        record,
                        spare: true,
                    });
                }
            }
            let reserved = self
                .machine
                .budget()
                .admit(&Request::layer(id, entries, &paths.record()), pressure)?;
            at(Step::Reserved);
            if spares.is_empty() {
                record.write_new(&paths.record(), &[&layers_dir])?;
                at(Step::Record);
            }
            self.machine.budget().commit(&reserved)?;
            at(Step::Charged);
            Ok(Created {
                id,
                record,
                spare: false,
            })
        })();
        match made {
            Ok(created) => {
                remove_intent(&intent)?;
                at(Step::Returned);
                Ok(created)
            }
            Err(error) => {
                // Nothing of a refused create stays: its folder holds only what this call made.
                if paths.dir().exists() {
                    trash_folder(pressure, paths.dir(), None)?;
                }
                remove_intent(&intent)?;
                Err(error)
            }
        }
    }

    /// Makes the Layer's folder: a clone of its base copy (or of its scope), under the
    /// adaptive clone limit, waiting its turn for a slot. A lazy Layer is admitted first.
    /// Safe to call from any process at any time; one materializer runs per Layer.
    pub fn materialize(&self, id: &LayerId, pressure: &mut dyn Pressure) -> Result<Materialized> {
        self.materialize_observed(id, pressure, &mut |_| {})
    }

    pub(crate) fn materialize_observed(
        &self,
        id: &LayerId,
        pressure: &mut dyn Pressure,
        at: &mut dyn FnMut(Step),
    ) -> Result<Materialized> {
        let paths = self.repo.layer(id);
        self.check(paths.dir())?;
        // The record is durable but its empty subfolders may not be, after a power loss.
        fs::create_dir_all(paths.control_dir())?;
        let _materializer = FileLock::acquire(&paths.materialize_lock())?;
        let mut record = self.layer(id)?;
        match record.state {
            LayerState::Live => {
                return Ok(Materialized {
                    id: *id,
                    clone: None,
                    waited: Duration::ZERO,
                });
            }
            LayerState::Lazy | LayerState::Materializing => {}
            LayerState::Hibernated | LayerState::Recovering => {
                return Err(Error::Invalid(format!(
                    "Layer {id} is {:?}; it reopens through hibernation",
                    record.state
                )));
            }
        }
        let budget = self.machine.budget();
        if budget.charged(&layer_key(id))?.is_none() {
            let entries = self.scope_entries(record.base, &record.scope)?;
            let reserved =
                budget.admit(&Request::layer(*id, entries, &paths.record()), pressure)?;
            record.entries = entries;
            record.state = LayerState::Materializing;
            record.write(&paths.record())?;
            budget.commit(&reserved)?;
        }
        if paths.folder.exists() {
            // A claimed spare, or a clone renamed into place by a materializer that died.
            record.state = LayerState::Live;
            record.write_unflushed(&paths.record())?;
            return Ok(Materialized {
                id: *id,
                clone: None,
                waited: Duration::ZERO,
            });
        }
        let waiting = Instant::now();
        let _slot =
            Slots::new(self.machine.layout(), LimitKind::Clones).acquire(self.machine.layout())?;
        let waited = waiting.elapsed();
        at(Step::SlotTaken);
        let partial = paths.work_partial();
        if partial.exists() {
            set_root_mode(&partial, 0o755)?;
            pressure.trash(&partial, None)?;
        }
        let lease = match self.bases().lease_version(record.base)? {
            Some(lease) => lease,
            None => {
                // The base this Layer was registered on has moved on. It has no folder and
                // so no saves yet, so it starts from the current base instead.
                let lease = self.bases().lease()?;
                record.base = lease.version;
                record.entries = self.scope_entries(lease.version, &record.scope)?;
                record.write(&paths.record())?;
                budget.recharge_layer(*id, record.entries, paths.dir())?;
                lease
            }
        };
        let report = match record.scope.prefixes() {
            None => clone::clone_tree(&lease.tree, &partial)?,
            Some(prefixes) => clone::materialize_scope(
                &lease.tree,
                &partial,
                &prefixes.iter().cloned().collect::<Vec<_>>(),
            )?,
        };
        drop(lease);
        at(Step::Cloned);
        set_root_mode(&partial, 0o755)?;
        fs::rename(&partial, &paths.folder)?;
        javelin_os::flush_dir(paths.dir())?;
        at(Step::Renamed);
        record.state = LayerState::Live;
        record.write_unflushed(&paths.record())?;
        at(Step::Live);
        Ok(Materialized {
            id: *id,
            clone: Some(report),
            waited,
        })
    }

    /// Finishes or removes whatever a killed process left: a half-built base, creates whose
    /// owner died, Layers left materializing by a dead creator, and spare clones being
    /// filled or dropped. Every Javelin command runs this first; it is cheap when there is
    /// nothing to do.
    pub fn recover(&self, pressure: &mut dyn Pressure) -> Result<Recovered> {
        let mut out = Recovered::default();
        self.recount_after_restart()?;
        self.bases().recover(pressure)?;
        // Folders are listed before intents are read: a create writes its intent before its
        // folder, so a folder seen here whose intent is gone has a record.
        let ids = self.layer_ids()?;
        let mut live_intents = std::collections::HashSet::new();
        for entry in fs::read_dir(self.repo.intents_dir())? {
            let path = entry?.path();
            // Another process's intent mid-write is a temporary sibling of its final name: not
            // an intent yet, and not this process's to read or remove.
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(intent) = CreateIntent::read(&path)? else {
                continue;
            };
            if intent.owner.is_alive() {
                live_intents.insert(intent.layer);
                continue;
            }
            let paths = self.repo.layer(&intent.layer);
            match LayerRecord::read(&paths.record())? {
                None => {
                    if paths.dir().exists() {
                        pressure.trash(paths.dir(), None)?;
                    }
                    out.removed.push(intent.layer);
                }
                Some(mut record) => {
                    if let Some(name) = &intent.spare
                        && record.state == LayerState::Materializing
                        && paths.folder.exists()
                    {
                        self.machine.budget().claim_spare_charge(
                            &spare_key(self.repo.name().as_str(), name),
                            record.id,
                            record.entries,
                            paths.dir(),
                        )?;
                        record.state = LayerState::Live;
                        record.write_unflushed(&paths.record())?;
                        out.finished.push(record.id);
                    }
                }
            }
            remove_intent(&path)?;
        }
        for id in ids {
            if live_intents.contains(&id) || out.removed.contains(&id) {
                continue;
            }
            let paths = self.repo.layer(&id);
            let Some(record) = LayerRecord::read(&paths.record())? else {
                // No record and no intent: never finished, and nobody is finishing it.
                if paths.dir().exists() {
                    pressure.trash(paths.dir(), None)?;
                    out.removed.push(id);
                }
                continue;
            };
            if record.state != LayerState::Materializing || record.creator.is_alive() {
                continue;
            }
            // A free materialize lock means no one is cloning it now.
            if FileLock::is_held(&paths.materialize_lock())? {
                continue;
            }
            self.materialize(&id, pressure)?;
            if !out.finished.contains(&id) {
                out.finished.push(id);
            }
        }
        self.recover_spares(pressure)?;
        Ok(out)
    }
}

impl Repo {
    /// Once per boot: the budget's writes aren't flushed, so after a restart this repo's
    /// Layer and spare charges are recounted from their records and folders.
    fn recount_after_restart(&self) -> Result<bool> {
        let budget = self.machine.budget();
        let boot = crate::record::current_boot();
        if budget.record()?.recounted.get(self.repo.name().as_str()) == Some(&boot) {
            return Ok(false);
        }
        let mut layers = Vec::new();
        for record in self.layers()? {
            let dir = self.repo.layer(&record.id).dir().to_path_buf();
            layers.push((record, dir));
        }
        let mut spares = Vec::new();
        if let Some(base) = self.bases().current()? {
            let entries = self.bases().index(base)?.entries();
            for name in self.spares(base)? {
                let path = self.repo.spares_dir().join(&name);
                spares.push((name, path, entries));
            }
        }
        budget.recount_repo(
            self.repo.name().as_str(),
            &self.repo.layers_dir(),
            &self.repo.spares_dir(),
            &layers,
            &spares,
        )
    }
}

/// Hands a folder to the trash, making it writable first: base copies and their clones have
/// a read-only root, which would stop the drainer.
pub(crate) fn trash_folder(trash: &mut dyn Trash, path: &Path, charge: Option<&str>) -> Result<()> {
    set_root_mode(path, 0o755)?;
    trash.trash(path, charge)
}
