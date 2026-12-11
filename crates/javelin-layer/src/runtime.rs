//! The Layer runtime: each operation is a short call that leaves no process behind and runs
//! [`Runtime::enter`] first, finishing or rolling back whatever a killed earlier call left.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use javelin_capture::{
    Checkpoint, LayerDirs, Report, Settings, checkpoint as capture_checkpoint, finish_pending,
    hook::{self, Hook},
    journal::ChangeSource,
    lock::SaveLock,
    needs_finisher,
};
use javelin_machine::{
    Charge, ChargeKind, CreateOptions, Created, LayerPaths, LayerRecord, LayerState, Layout,
    Machine, Materialized, Repo, RepoName, at, hibernate, layer_key,
    procs::Uninspectable,
    scope::{self, ScopeTarget},
    trash::{DrainEvent, DrainOptions, DrainReport, ItemKind, NoLoad, Trash},
};
use javelin_model::{DeviceId, ErrorCode, LayerId, RepoPath};
use javelin_sender::{Nodes, QueueFolder, SenderPaths};
use std::sync::Arc;

use crate::{
    Error, Result, base::MappedBase, kill, outside::Scoped, pressure::RuntimePressure, rebuild,
    sink::LogSink,
};

/// Where the sender's files are on a machine: all in the machine folder, beside the queue.
pub fn sender_paths(layout: &Layout) -> SenderPaths {
    SenderPaths {
        queue: layout.queue_dir(),
        unsendable: layout.unsendable_dir(),
        lock: layout.sender_lock(),
        wake: layout.machine_dir().join("sender.wake"),
        limits: layout.limits_file(),
        heartbeat: layout.machine_dir().join("sender.heartbeat"),
    }
}

/// The budget key of a hibernated Layer's stash.
pub fn stash_key(layer: &LayerId) -> String {
    format!("stash/{layer}")
}

/// The budget key of a trash item charged on its own.
pub fn item_key(item: &javelin_machine::trash::ItemId) -> String {
    format!("trash/{item}")
}

/// One repo's Layers on this machine.
pub struct Runtime {
    pub(crate) repo: Repo,
    pub(crate) trash: Trash,
    pub(crate) queue: QueueFolder,
    pub(crate) wake: PathBuf,
    pub(crate) settings: Settings,
    pub(crate) rules: hibernate::Rules,
    /// The node routes and this device, for unclean-start recovery's log step; without them
    /// the local log wins and the Layer waits for an offline-suffix resend.
    pub(crate) nodes: Option<(Arc<dyn Nodes>, DeviceId)>,
}

/// One Layer, loaded for an operation.
pub(crate) struct Ctx {
    pub paths: LayerPaths,
    pub record: LayerRecord,
    pub dirs: LayerDirs,
}

/// The folders capture uses for a Layer. Held saves live in the control folder, not in the
/// machine's stash: hibernation moves the stash's contents into the rebuilt folder on reopen,
/// and held bytes must never land in the folder agents edit.
pub(crate) fn capture_dirs(paths: &LayerPaths, folder: &Path) -> LayerDirs {
    LayerDirs {
        folder: folder.to_path_buf(),
        control: paths.control_dir(),
        stash: paths.control_dir().join("held"),
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl Runtime {
    /// The repo `name` on the machine at `machine`.
    pub fn new(machine: &Machine, name: &RepoName) -> Result<Self> {
        let repo = machine.repo(name)?;
        let layout = machine.layout();
        // The trash folder must sit directly in the machine folder, so byte-check paths (a
        // Layer's stash, its save lock) are inside the root the trash trusts.
        let trash = Trash::open(&layout.trash_dir(), &layout.trash_records_dir())?;
        let paths = sender_paths(layout);
        Ok(Self {
            repo,
            trash,
            queue: paths.queue_folder(),
            wake: paths.wake,
            settings: Settings::default(),
            rules: hibernate::Rules::default(),
            nodes: None,
        })
    }

    /// Capture's settings (guards, warm folders, scan threads) from the repo config.
    pub fn with_settings(mut self, settings: Settings) -> Self {
        self.rules.warm_folders = settings.warm.iter().cloned().collect();
        self.settings = settings;
        self
    }

    /// Lets unclean-start recovery ask the node about each Layer's log (vcs.md section 10,
    /// "If the node is reachable at restart").
    pub fn with_nodes(mut self, nodes: Arc<dyn Nodes>, device: DeviceId) -> Self {
        self.nodes = Some((nodes, device));
        self
    }

    pub fn repo(&self) -> &Repo {
        &self.repo
    }

    pub fn machine(&self) -> &Machine {
        self.repo.machine()
    }

    pub fn trash(&self) -> &Trash {
        &self.trash
    }

    pub fn queue(&self) -> &QueueFolder {
        &self.queue
    }

    pub fn sender_paths(&self) -> SenderPaths {
        sender_paths(self.machine().layout())
    }

    pub fn paths(&self, id: &LayerId) -> LayerPaths {
        self.repo.layout().layer(id)
    }

    pub(crate) fn pressure(&self, exclude: Option<LayerId>) -> RuntimePressure<'_> {
        RuntimePressure::new(self, exclude)
    }

    pub(crate) fn sink(&self, ctx: &Ctx) -> LogSink {
        LogSink::new(
            ctx.paths.log_dir(),
            ctx.paths.layer,
            ctx.record.base,
            self.queue.clone(),
            self.wake.clone(),
        )
    }

    pub(crate) fn base(&self, ctx: &Ctx) -> Result<MappedBase> {
        Ok(MappedBase::new(self.repo.bases().index(ctx.record.base)?))
    }

    /// Creates a Layer and returns once its record is durable, before the clone: call
    /// [`Runtime::materialize`] next (or let the first use do it, for a lazy Layer).
    pub fn create(&self, options: CreateOptions) -> Result<Created> {
        let mut pressure = self.pressure(None);
        self.repo.recover(&mut pressure)?;
        Ok(self.repo.create(options, &mut pressure)?)
    }

    /// The machine's and the repo's own recovery: half-made Layers finished or removed, an
    /// interrupted base swap settled. What every operation runs first, for a command (a list)
    /// that touches no one Layer.
    pub fn recover(&self) -> Result<javelin_machine::Recovered> {
        let mut pressure = self.pressure(None);
        Ok(self.repo.recover(&mut pressure)?)
    }

    /// Makes the Layer's folder.
    pub fn materialize(&self, id: &LayerId) -> Result<Materialized> {
        self.enter(id)?;
        let mut pressure = self.pressure(Some(*id));
        let materialized = self.repo.materialize(id, &mut pressure)?;
        let record = self.repo.layer(id)?;
        if record.state == LayerState::Live {
            self.write_marker(&self.paths(id).folder, &record)?;
        }
        Ok(materialized)
    }

    /// The marker at a sparse Layer's root, saying how many paths are not on disk (vcs.md
    /// section 4, "Agents are never misled silently").
    pub(crate) fn write_marker(&self, folder: &Path, record: &LayerRecord) -> Result<()> {
        if !record.scope.is_full() {
            let index = self.repo.bases().index(record.base)?;
            scope::write_marker(folder, index.entries().saturating_sub(record.entries))?;
        }
        Ok(())
    }

    /// Runs first in every operation: the machine's own recovery, then this Layer's: an
    /// interrupted hibernation, reopen, widen or narrow is finished or rolled back, the record
    /// is brought in line with the folder, and a deleted folder is rebuilt. Cheap when there
    /// is nothing to do: a few file checks, no lock.
    pub(crate) fn enter(&self, id: &LayerId) -> Result<Ctx> {
        at::require("the Layer runtime")?;
        let mut pressure = self.pressure(Some(*id));
        self.repo.recover(&mut pressure)?;
        let paths = self.paths(id);
        // Unclean start (the machine restarted while this Layer was open): the log first,
        // before anything reads or writes it.
        let unclean = crate::recover::unclean(&paths)?;
        if unclean {
            self.recover_unclean_log(&paths)?;
        }
        let mut record = self.repo.layer(id)?;
        let mut handed_back = Vec::new();
        if unclean || needs_recovery(&paths, &record) {
            let lock = SaveLock::acquire(&paths.control_dir())?;
            if let Some(recovered) = hibernate::recover_held(&paths, lock.file_lock(), &self.trash)?
            {
                handed_back = recovered.unsaved;
            }
            record = self.repo.layer(id)?;
            if paths.scope_intent().exists() {
                self.recover_scope(&paths, &lock, &mut record)?;
            }
            self.settle(&paths, &mut record, &lock)?;
        }
        let ctx = Ctx {
            dirs: capture_dirs(&paths, &paths.folder),
            paths,
            record,
        };
        if !handed_back.is_empty() {
            self.save_handed_back(&ctx, &handed_back)?;
        }
        if unclean {
            self.finish_unclean(&ctx)?;
        } else if ctx.record.state == LayerState::Live
            && ctx.paths.folder.is_dir()
            && !ctx.paths.folder.join(hibernate::MARKER).exists()
        {
            crate::recover::mark_open(&ctx.paths)?;
        }
        Ok(ctx)
    }

    /// Brings the record and the budget in line with what is on disk, under the save lock:
    /// the stub's marker says hibernated, a real folder says live, no folder at all means it
    /// is rebuilt from base plus log.
    fn settle(&self, paths: &LayerPaths, record: &mut LayerRecord, lock: &SaveLock) -> Result<()> {
        let stub = paths.folder.join(hibernate::MARKER).exists();
        let folder = paths.folder.is_dir();
        match record.state {
            LayerState::Live | LayerState::Recovering if stub => {
                self.become_hibernated(paths, record, None)?;
            }
            LayerState::Hibernated if folder && !stub => self.become_live(paths, record)?,
            LayerState::Live | LayerState::Recovering if !folder => {
                self.rebuild_locked(paths, record, lock)?;
            }
            LayerState::Recovering => {
                record.state = LayerState::Live;
                record.write(&paths.record())?;
            }
            _ => {}
        }
        Ok(())
    }

    /// The record and charges of a Layer whose folder is a stub now. `item` is the
    /// hibernation's trash item when the caller knows it; recovery finds it in the trash.
    pub(crate) fn become_hibernated(
        &self,
        paths: &LayerPaths,
        record: &mut LayerRecord,
        item: Option<(javelin_machine::trash::ItemId, u64)>,
    ) -> Result<()> {
        let budget = self.machine().budget();
        let mut items = Vec::new();
        match item {
            Some(found) => items.push(found),
            None => {
                for trashed in self.trash.list()?.records {
                    if trashed.layer == Some(paths.layer)
                        && trashed.kind == ItemKind::Hibernation
                        && trashed.key.is_none()
                    {
                        items.push((trashed.id, trashed.entries));
                    }
                }
            }
        }
        for (item, entries) in items {
            let key = item_key(&item);
            if budget.charged(&key)?.is_none() {
                budget.charge(
                    &key,
                    Charge {
                        kind: ChargeKind::Trash,
                        entries,
                        layer: Some(paths.layer),
                        path: None,
                    },
                )?;
            }
        }
        let stashed = count_entries(&paths.stash)?;
        if stashed > 0 {
            budget.charge(
                &stash_key(&paths.layer),
                Charge {
                    kind: ChargeKind::Stash,
                    entries: stashed,
                    layer: Some(paths.layer),
                    path: Some(paths.stash.clone()),
                },
            )?;
        }
        budget.uncharge(&layer_key(&paths.layer))?;
        record.state = LayerState::Hibernated;
        record.write(&paths.record())?;
        // A stub holds nothing the log doesn't: a clean close.
        crate::recover::clear_open(paths)?;
        Ok(())
    }

    /// The record and charges of a Layer whose folder is real again.
    pub(crate) fn become_live(&self, paths: &LayerPaths, record: &mut LayerRecord) -> Result<()> {
        let budget = self.machine().budget();
        budget.recharge_layer(paths.layer, record.entries, paths.dir())?;
        budget.uncharge(&stash_key(&paths.layer))?;
        record.state = LayerState::Live;
        record.write(&paths.record())?;
        Ok(())
    }

    /// Makes the folder again from base plus log. A folder still there (damaged) is moved to
    /// the machine's recovery folder first, whole, so no byte of it is lost.
    pub(crate) fn rebuild_locked(
        &self,
        paths: &LayerPaths,
        record: &mut LayerRecord,
        _lock: &SaveLock,
    ) -> Result<()> {
        if record.state != LayerState::Recovering {
            record.state = LayerState::Recovering;
            record.write(&paths.record())?;
        }
        kill::point("rebuild:recovering");
        let partial = paths.work_partial();
        if fs::symlink_metadata(&partial).is_ok() {
            // Javelin's own half-made rebuild: nothing else writes there.
            rebuild::set_mode(&partial, 0o755)?;
            fs::remove_dir_all(&partial)?;
        }
        let lease = self
            .repo
            .bases()
            .lease_version(record.base)?
            .ok_or_else(|| {
                Error::refused(
                    ErrorCode::NotFound,
                    format!(
                        "base version {} of Layer {} is no longer on this machine",
                        record.base, record.id
                    ),
                )
            })?;
        rebuild::rebuild(&partial, &lease.tree, &record.scope, &paths.log_dir())?;
        drop(lease);
        kill::point("rebuild:built");
        if fs::symlink_metadata(&paths.folder).is_ok() {
            let recovery = self.machine().layout().recovery_dir();
            fs::create_dir_all(&recovery)?;
            let aside = recovery.join(format!("{}-{}", record.id, now_ms()));
            fs::rename(&paths.folder, &aside)?;
        }
        fs::rename(&partial, &paths.folder)?;
        javelin_os::flush_dir(paths.dir())?;
        kill::point("rebuild:renamed");
        self.write_marker(&paths.folder, record)?;
        record.state = LayerState::Live;
        record.write(&paths.record())?;
        Ok(())
    }

    /// Rebuilds a Layer's folder from base plus log: for a folder deleted or damaged by
    /// something other than Javelin. The damaged folder is kept in the recovery folder.
    pub fn rebuild(&self, id: &LayerId) -> Result<()> {
        let ctx = self.enter(id)?;
        let mut record = ctx.record;
        match record.state {
            LayerState::Live | LayerState::Recovering => {}
            other => {
                return Err(Error::refused(
                    ErrorCode::InvalidInput,
                    format!("Layer {id} is {other:?}: only a live Layer's folder is rebuilt"),
                ));
            }
        }
        let lock = SaveLock::acquire(&ctx.paths.control_dir())?;
        self.rebuild_locked(&ctx.paths, &mut record, &lock)
    }

    /// Saves files a tool wrote into a hibernated Layer's stub, now back in the folder.
    pub(crate) fn save_handed_back(&self, ctx: &Ctx, files: &[PathBuf]) -> Result<Hook> {
        let paths: Vec<PathBuf> = files
            .iter()
            .map(|file| {
                if file.is_absolute() {
                    file.clone()
                } else {
                    ctx.paths.folder.join(file)
                }
            })
            .collect();
        self.capture_hook(ctx, &paths)
    }

    pub(crate) fn require_live(&self, ctx: &Ctx) -> Result<()> {
        match ctx.record.state {
            LayerState::Live => Ok(()),
            other => Err(Error::refused(
                ErrorCode::InvalidInput,
                format!(
                    "Layer {} is {other:?}: {}",
                    ctx.record.id,
                    match other {
                        LayerState::Hibernated => "reopen it first",
                        LayerState::Lazy | LayerState::Materializing => "materialize it first",
                        _ => "it is being rebuilt",
                    }
                ),
            )),
        }
    }

    /// The scope capture works with in `ctx`'s own folder, widened by each save outside it.
    pub(crate) fn scoped<'a>(&'a self, ctx: &'a Ctx) -> Scoped<'a> {
        Scoped::new(self, &ctx.paths, &ctx.dirs.folder, &ctx.record.scope)
    }

    pub(crate) fn capture_hook(&self, ctx: &Ctx, files: &[PathBuf]) -> Result<Hook> {
        let base = self.base(ctx)?;
        let scoped = self.scoped(ctx);
        let in_scope = scoped.in_scope();
        let layer =
            javelin_capture::Layer::new(&ctx.dirs, &base, &self.settings).with_scope(&in_scope);
        let mut sink = scoped.sink(self.sink(ctx));
        Ok(hook::on_paths(layer, &mut sink, files)?)
    }

    /// The per-tool-call hook with the paths the tool touched (absolute, or relative to the
    /// Layer's folder). Never scans a folder and never blocks on the save lock for more than
    /// 5 ms: what it can't save in its budget is queued for the next lock taker.
    pub fn hook(&self, id: &LayerId, files: &[PathBuf]) -> Result<Hook> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        let files: Vec<PathBuf> = files
            .iter()
            .map(|file| {
                if file.is_absolute() {
                    file.clone()
                } else {
                    ctx.paths.folder.join(file)
                }
            })
            .collect();
        let hook = self.capture_hook(&ctx, &files)?;
        kill::point("save:hooked");
        Ok(hook)
    }

    /// The hook of a shell command (or an agent that names no paths): asks the volume's change
    /// journal, if there is one, else marks the Layer dirty for its checkpoint.
    pub fn hook_command(
        &self,
        id: &LayerId,
        source: Option<&mut dyn ChangeSource>,
    ) -> Result<Hook> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        let base = self.base(&ctx)?;
        let scoped = self.scoped(&ctx);
        let in_scope = scoped.in_scope();
        let layer =
            javelin_capture::Layer::new(&ctx.dirs, &base, &self.settings).with_scope(&in_scope);
        let mut sink = scoped.sink(self.sink(&ctx));
        Ok(hook::on_command(layer, &mut sink, source)?)
    }

    /// A checkpoint (turn end, session end): capture made complete, the log fully flushed and
    /// a checkpoint record with the Layer's state hash appended, then the sender asked to send
    /// the log through it at once. A pending checkpoint nobody is finishing is finished here
    /// first, with a full scan.
    pub fn checkpoint(
        &self,
        id: &LayerId,
        source: Option<&mut dyn ChangeSource>,
    ) -> Result<Checkpoint> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        let base = self.base(&ctx)?;
        let scoped = self.scoped(&ctx);
        let in_scope = scoped.in_scope();
        let layer =
            javelin_capture::Layer::new(&ctx.dirs, &base, &self.settings).with_scope(&in_scope);
        let mut sink = scoped.sink(self.sink(&ctx));
        if needs_finisher(&ctx.dirs.control)?
            && let Some(done) = finish_pending(layer, &mut sink)?
        {
            return Ok(done);
        }
        let checkpoint = capture_checkpoint(layer, &mut sink, source)?;
        kill::point("checkpoint:returned");
        // No journal could vouch for coverage: capture left a pending checkpoint for a
        // finisher. This call is that finisher (a detached one is the command line's choice).
        if let Checkpoint::PendingCapture { .. } = checkpoint
            && needs_finisher(&ctx.dirs.control)?
            && let Some(done) = finish_pending(layer, &mut sink)?
        {
            return Ok(done);
        }
        Ok(checkpoint)
    }

    /// Releases the holds at `target` (a path, or a folder for everything held below it):
    /// each is saved at a new log position.
    pub fn release(&self, id: &LayerId, target: &RepoPath) -> Result<Report> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        let base = self.base(&ctx)?;
        let scoped = self.scoped(&ctx);
        let in_scope = scoped.in_scope();
        let layer =
            javelin_capture::Layer::new(&ctx.dirs, &base, &self.settings).with_scope(&in_scope);
        let mut sink = scoped.sink(self.sink(&ctx));
        Ok(javelin_capture::release(layer, &mut sink, target)?)
    }

    /// Drains the machine's trash queue, crediting the budget as entries are unlinked and
    /// charging each Layer's stash for what the byte check kept.
    pub fn drain_trash(&self) -> Result<DrainReport> {
        let budget = self.machine().budget();
        let keys: HashMap<_, _> = self
            .trash
            .list()?
            .records
            .into_iter()
            .map(|record| {
                let key = record.key.clone().unwrap_or_else(|| item_key(&record.id));
                (record.id, key)
            })
            .collect();
        let mut failed: Option<javelin_machine::Error> = None;
        let report = self.trash.drain(
            &DrainOptions::new(Uninspectable::OtherUsersIgnored),
            &NoLoad,
            &mut |event| {
                let result = match event {
                    DrainEvent::Unlinked { item, entries, .. } => match keys.get(item) {
                        Some(key) => budget.credit(key, *entries),
                        None => budget.credit(&item_key(item), *entries),
                    },
                    DrainEvent::Stashed(stashed) => match stashed.layer {
                        Some(layer) => add_charge(budget, &stash_key(&layer), layer, 1),
                        None => Ok(()),
                    },
                };
                if let Err(error) = result {
                    failed.get_or_insert(error);
                }
            },
        )?;
        if let Some(error) = failed {
            return Err(error.into());
        }
        for item in &report.retired {
            match keys.get(item) {
                Some(key) => budget.uncharge(key)?,
                None => budget.uncharge(&item_key(item))?,
            };
        }
        Ok(report)
    }

    fn recover_scope(
        &self,
        paths: &LayerPaths,
        lock: &SaveLock,
        record: &mut LayerRecord,
    ) -> Result<()> {
        let staging = paths.scope_staging();
        let intent = paths.scope_intent();
        let target = ScopeTarget {
            layer: paths.layer,
            folder: &paths.folder,
            staging: &staging,
            intent: &intent,
            stash: &paths.stash,
            save_lock: &paths.save_lock,
        };
        let recorded = record.scope.clone();
        let stage = self.stager(record)?;
        let mut content = |prefix: &RepoPath, at: &Path| stage.stage(prefix, at);
        let mut commit = |to: &javelin_machine::Scope| {
            self.commit_scope(paths, record, to)
                .map_err(|error| io::Error::other(error.to_string()))
        };
        scope::recover_held(
            &target,
            lock.file_lock(),
            &self.trash,
            &recorded,
            &mut content,
            &mut commit,
        )?;
        Ok(())
    }
}

/// Adds `entries` to a charge, making it if missing.
fn add_charge(
    budget: &javelin_machine::Budget,
    key: &str,
    layer: LayerId,
    entries: u64,
) -> javelin_machine::Result<()> {
    let charge = match budget.charged(key)? {
        Some(mut charge) => {
            charge.entries += entries;
            charge
        }
        None => Charge {
            kind: ChargeKind::Stash,
            entries,
            layer: Some(layer),
            path: None,
        },
    };
    budget.charge(key, charge)
}

/// True when the Layer may hold something a killed operation left: an intent, a record that
/// disagrees with the folder, or a rebuild in progress. A few file checks.
fn needs_recovery(paths: &LayerPaths, record: &LayerRecord) -> bool {
    if paths.intent.exists() || paths.scope_intent().exists() {
        return true;
    }
    let stub = paths.folder.join(hibernate::MARKER).exists();
    match record.state {
        LayerState::Live => stub || !paths.folder.is_dir(),
        LayerState::Hibernated => !stub,
        LayerState::Recovering => true,
        LayerState::Lazy | LayerState::Materializing => false,
    }
}

/// Every entry below `dir` (files, links and folders), not counting `dir` itself.
pub(crate) fn count_entries(dir: &Path) -> io::Result<u64> {
    let mut count = 0;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        let entries = match fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            count += 1;
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(count)
}
