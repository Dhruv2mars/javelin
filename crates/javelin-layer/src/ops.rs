//! Hibernate, reopen, widen and narrow: the machine's steps, under the Layer's save lock, with
//! the real scan and the real log as their reconcile.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use javelin_capture::{Layer, holds, lock::SaveLock, pending, scan_held, turn};
use javelin_machine::{
    LayerPaths, LayerRecord, LayerState, Request, Scope,
    hibernate::{
        self, Dependencies, Facts, Ineligible, Outcome, Reconciler, ReopenOutcome, Scan,
        eligibility,
    },
    procs::{Snapshot, Uninspectable},
    scope::{self, NarrowCheck, NarrowError, ScopeTarget},
    trash::{Expected, ItemId},
};
use javelin_model::{ErrorCode, RepoPath};

use crate::{
    Error, Result,
    base::MappedBase,
    error::machine_io,
    kill,
    outside::{KeptSink, Scoped},
    rebuild,
    runtime::{Ctx, Runtime, capture_dirs, item_key},
    tree::tree,
};

/// What a hibernation did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Hibernation {
    Hibernated {
        item: ItemId,
        /// Paths moved to the stash (ignored and local files), relative to the folder.
        stashed: Vec<PathBuf>,
        trashed: u64,
    },
    /// Not now, and nothing changed.
    Ineligible(Vec<Ineligible>),
    /// Rolled back after the scan saved something or a process turned up; files tools wrote
    /// into the stub meanwhile were handed back and saved.
    Aborted(hibernate::Abort),
    AlreadyHibernated,
}

/// What a reopen did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reopen {
    Reopened {
        /// Files a tool wrote into the stub, handed back into the folder and saved.
        handed_back: Vec<PathBuf>,
        /// Stash entries that met a taken name and were kept beside it.
        recovery_copies: Vec<PathBuf>,
    },
    NotHibernated,
}

/// What a narrow did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Narrowed {
    Narrowed {
        scope: Scope,
        item: ItemId,
    },
    /// Nothing changed: these paths have unsaved, held or changed content.
    Refused(Vec<RepoPath>),
}

/// The base content a widen brings in, written into staging.
pub(crate) struct Stager {
    index: javelin_machine::BaseIndex,
    tree: javelin_machine::BaseLease,
    log: PathBuf,
}

impl Stager {
    /// Writes the Layer's content under `prefix` (the base's, with the log's changes) into
    /// `staging` at the same relative path.
    pub(crate) fn stage(&self, prefix: &RepoPath, staging: &Path) -> io::Result<()> {
        for i in self.index.under(prefix).map_err(machine_io)? {
            let entry = self.index.entry(i).map_err(machine_io)?;
            let path = RepoPath::parse(entry.path).map_err(io::Error::other)?;
            let mut from = self.tree.tree.clone();
            from.extend(path.components());
            let bytes = rebuild::read_entry(&from)?;
            rebuild::write_entry(staging, &path, &bytes, entry.mode)?;
        }
        let (reader, state) = rebuild::log_state(&self.log)?;
        if let Some(mut reader) = reader {
            rebuild::apply(staging, &self.tree.tree, &state, &mut reader, &|path| {
                prefix.contains(path)
            })?;
        }
        Ok(())
    }
}

/// Hibernation's step 3, with capture's full scan under the lock the hibernation holds.
struct Reconcile<'a> {
    runtime: &'a Runtime,
    ctx: &'a Ctx,
    base: &'a MappedBase,
    lock: &'a SaveLock,
    scoped: &'a Scoped<'a>,
    sink: &'a mut KeptSink<'a>,
}

impl Reconcile<'_> {
    fn scan_folder(&mut self, folder: &Path) -> io::Result<javelin_capture::Report> {
        let dirs = capture_dirs(&self.ctx.paths, folder);
        let in_scope = self.scoped.in_scope();
        let layer = Layer::new(&dirs, self.base, &self.runtime.settings).with_scope(&in_scope);
        scan_held(layer, self.lock, self.sink).map_err(|error| io::Error::other(error.to_string()))
    }

    /// Every file whose bytes the log or base holds, minus what is held (its bytes are only
    /// in the held store, so the folder's copy must be stashed, never trashed as known).
    fn expected(
        &mut self,
        prefixes: Option<&[RepoPath]>,
    ) -> io::Result<BTreeMap<RepoPath, Expected>> {
        let state = self.sink.inner.with_log(self.lock, |log| log.state())?;
        let base_prefixes: Option<Vec<RepoPath>> = match prefixes {
            Some(prefixes) => Some(prefixes.to_vec()),
            None => self
                .scoped
                .scope()
                .prefixes()
                .map(|set| set.iter().cloned().collect()),
        };
        let mut out = tree(
            self.base.index(),
            &state,
            base_prefixes.as_deref(),
            prefixes,
        )
        .map_err(machine_io)?;
        for hold in holds(&self.ctx.dirs.stash).map_err(|e| io::Error::other(e.to_string()))? {
            out.remove(&hold.path);
        }
        Ok(out)
    }
}

impl Reconciler for Reconcile<'_> {
    fn scan(&mut self, folder: &Path) -> io::Result<Scan> {
        let report = self.scan_folder(folder)?;
        kill::point("hibernate:reconciled");
        let mut index = self.expected(None)?;
        for path in &report.uncertain {
            index.remove(path);
        }
        Ok(Scan {
            saved: report.saved.len() + report.held.len(),
            index,
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.sink.inner.flush(self.lock).map(drop)
    }
}

impl NarrowCheck for Reconcile<'_> {
    fn blocked(&mut self, prefixes: &[RepoPath]) -> io::Result<Vec<RepoPath>> {
        let folder = self.ctx.paths.folder.clone();
        let report = self.scan_folder(&folder)?;
        let under = |path: &RepoPath| prefixes.iter().any(|prefix| prefix.contains(path));
        let mut blocked: BTreeSet<RepoPath> = report.uncertain.into_iter().filter(under).collect();
        for hold in holds(&self.ctx.dirs.stash).map_err(|e| io::Error::other(e.to_string()))? {
            if under(&hold.path) {
                blocked.insert(hold.path);
            }
        }
        Ok(blocked.into_iter().collect())
    }

    fn expected(&mut self, prefixes: &[RepoPath]) -> io::Result<BTreeMap<RepoPath, Expected>> {
        Reconcile::expected(self, Some(prefixes))
    }

    fn recorded(&mut self, _before: &Scope) -> io::Result<Scope> {
        Ok(self.scoped.scope())
    }
}

impl Runtime {
    /// What only the runtime knows about a Layer, for hibernation's eligibility.
    pub(crate) fn facts(&self, ctx: &Ctx) -> Result<Facts> {
        let control = &ctx.dirs.control;
        let positions = if ctx.paths.log_dir().is_dir() {
            javelin_log::positions(ctx.paths.log_dir())?
        } else {
            javelin_log::Positions::default()
        };
        let queued = !pending::read(&control.join(pending::PENDING))?.is_empty();
        let unsaved_work = javelin_capture::lock::dirty_since(control)?.is_some()
            || queued
            || javelin_capture::checkpoint::pending_since(control)?.is_some()
            || !holds(&ctx.dirs.stash)?.is_empty();
        Ok(Facts {
            open_turn: !turn::open_turns(control)?.is_empty(),
            unsaved_work,
            saves_flushed: positions.checkpointed == positions.saved,
            node_holds_all: positions.uploaded >= positions.saved,
            dependencies: match ctx.record.dependency_key {
                Some(_) => Dependencies::SharedLink,
                None => Dependencies::Absent,
            },
        })
    }

    /// Hibernates an idle Layer (vcs.md section 4): its folder becomes a stub, ignored and
    /// local files go to the stash, the rest to the trash with the byte check. `now` is the
    /// clock the quiet window is measured on.
    pub fn hibernate(&self, id: &javelin_model::LayerId, now: SystemTime) -> Result<Hibernation> {
        let ctx = self.enter(id)?;
        match ctx.record.state {
            LayerState::Hibernated => return Ok(Hibernation::AlreadyHibernated),
            LayerState::Live => {}
            other => {
                return Err(Error::refused(
                    ErrorCode::InvalidInput,
                    format!("Layer {id} is {other:?}: only a live Layer hibernates"),
                ));
            }
        }
        let facts = self.facts(&ctx)?;
        let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored)?;
        let reasons = eligibility(&ctx.paths.folder, &facts, &snapshot, now)?;
        if !reasons.is_empty() {
            return Ok(Hibernation::Ineligible(reasons));
        }
        let lock = SaveLock::acquire(&ctx.dirs.control)?;
        kill::point("hibernate:locked");
        // Read again under the lock: another process may have changed the scope since.
        let mut record = self.repo.layer(id)?;
        let base = self.base(&ctx)?;
        // The scan reads the renamed folder while the stub stands in the Layer's place.
        let scoped = Scoped::new(self, &ctx.paths, &ctx.paths.aside, &record.scope);
        let mut sink = scoped.sink(self.sink(&ctx));
        let outcome = {
            let mut reconcile = Reconcile {
                runtime: self,
                ctx: &ctx,
                base: &base,
                lock: &lock,
                scoped: &scoped,
                sink: &mut sink,
            };
            hibernate::hibernate_held(
                &ctx.paths,
                lock.file_lock(),
                &self.trash,
                &self.rules,
                &mut reconcile,
                Uninspectable::OtherUsersIgnored,
            )?
        };
        match outcome {
            Outcome::Hibernated {
                item,
                stashed,
                trashed,
            } => {
                kill::point("hibernate:returned");
                self.become_hibernated(&ctx.paths, &mut record, Some((item, trashed)))?;
                Ok(Hibernation::Hibernated {
                    item,
                    stashed,
                    trashed,
                })
            }
            Outcome::Aborted { reason, unsaved } => {
                drop(lock);
                self.save_handed_back(&ctx, &unsaved)?;
                Ok(Hibernation::Aborted(reason))
            }
            Outcome::AlreadyHibernated => {
                self.become_hibernated(&ctx.paths, &mut record, None)?;
                Ok(Hibernation::AlreadyHibernated)
            }
            Outcome::Recovered(recovered) => {
                drop(lock);
                self.save_handed_back(&ctx, &recovered.unsaved)?;
                // A previous operation was settled; this one starts over.
                self.hibernate(id, now)
            }
        }
    }

    /// Reopens a hibernated Layer: the folder is rebuilt from base plus log, the stash goes
    /// back in, and files a tool wrote into the stub are handed back and saved.
    pub fn reopen(&self, id: &javelin_model::LayerId) -> Result<Reopen> {
        let ctx = self.enter(id)?;
        if ctx.record.state != LayerState::Hibernated {
            return Ok(Reopen::NotHibernated);
        }
        let paths = &ctx.paths;
        let budget = self.machine().budget();
        let reserved = budget.admit(
            &Request::layer(*id, ctx.record.entries, &paths.record()),
            &mut self.pressure(Some(*id)),
        )?;
        let lock = SaveLock::acquire(&ctx.dirs.control)?;
        // Read again under the lock: another process may have changed the scope since.
        let mut record = self.repo.layer(id)?;
        let lease = self
            .repo
            .bases()
            .lease_version(record.base)?
            .ok_or_else(|| {
                Error::refused(
                    ErrorCode::NotFound,
                    format!(
                        "base version {} is no longer on this machine",
                        ctx.record.base
                    ),
                )
            })?;
        let scope = record.scope.clone();
        let log = paths.log_dir();
        let mut make = |dst: &Path| {
            kill::point("reopen:rebuilding");
            rebuild::rebuild(dst, &lease.tree, &scope, &log)
        };
        let outcome = hibernate::reopen_held(paths, lock.file_lock(), &self.trash, &mut make)?;
        drop(lease);
        let recovered = match outcome {
            ReopenOutcome::Reopened(recovered) | ReopenOutcome::Recovered(recovered) => recovered,
            ReopenOutcome::NotHibernated => hibernate::Recovered::default(),
        };
        kill::point("reopen:returned");
        if paths.folder.join(hibernate::MARKER).exists() {
            // A recovered earlier operation left it hibernated: give the room back.
            budget.release(&reserved)?;
            drop(lock);
            self.save_handed_back(&ctx, &recovered.unsaved)?;
            return self.reopen(id);
        }
        budget.commit(&reserved)?;
        self.become_live(paths, &mut record)?;
        self.write_marker(&paths.folder, &record)?;
        drop(lock);
        let ctx = Ctx { record, ..ctx };
        self.save_handed_back(&ctx, &recovered.unsaved)?;
        Ok(Reopen::Reopened {
            handed_back: recovered.unsaved,
            recovery_copies: recovered.recovery_copies,
        })
    }

    pub(crate) fn stager(&self, record: &LayerRecord) -> Result<Stager> {
        let paths = self.paths(&record.id);
        let tree = self
            .repo
            .bases()
            .lease_version(record.base)?
            .ok_or_else(|| {
                Error::refused(
                    ErrorCode::NotFound,
                    format!("base version {} is no longer on this machine", record.base),
                )
            })?;
        Ok(Stager {
            index: self.repo.bases().index(record.base)?,
            tree,
            log: paths.log_dir(),
        })
    }

    /// Records a new scope: the record, the Layer's charge, and the sparse marker.
    pub(crate) fn commit_scope(
        &self,
        paths: &LayerPaths,
        record: &mut LayerRecord,
        to: &Scope,
    ) -> Result<()> {
        self.commit_scope_at(paths, &paths.folder, record, to)
    }

    /// [`Runtime::commit_scope`] with the marker in `folder`: the Layer's own, or the one
    /// hibernation renamed aside while its stub stands in the Layer's place.
    pub(crate) fn commit_scope_at(
        &self,
        paths: &LayerPaths,
        folder: &Path,
        record: &mut LayerRecord,
        to: &Scope,
    ) -> Result<()> {
        let index = self.repo.bases().index(record.base)?;
        let entries = match to.prefixes() {
            None => index.entries(),
            Some(prefixes) => index.scope_entries(&prefixes.iter().cloned().collect::<Vec<_>>())?,
        };
        record.scope = to.clone();
        record.entries = entries;
        record.write(&paths.record())?;
        self.machine()
            .budget()
            .recharge_layer(paths.layer, entries, paths.dir())?;
        if to.is_full() {
            scope::remove_marker(folder)?;
        } else {
            scope::write_marker(folder, index.entries().saturating_sub(entries))?;
        }
        Ok(())
    }

    fn target<'a>(paths: &'a LayerPaths, staging: &'a Path, intent: &'a Path) -> ScopeTarget<'a> {
        ScopeTarget {
            layer: paths.layer,
            folder: &paths.folder,
            staging,
            intent,
            stash: &paths.stash,
            save_lock: &paths.save_lock,
        }
    }

    /// Brings `add` (paths or folders) into a sparse Layer's folder, with the Layer's own
    /// changes there. Admitted against the budget for what it adds.
    pub fn widen(&self, id: &javelin_model::LayerId, add: &[RepoPath]) -> Result<Scope> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        let paths = &ctx.paths;
        let record = &ctx.record;
        let to = record.scope.widened(add);
        if to == record.scope {
            return Ok(to);
        }
        let index = self.repo.bases().index(record.base)?;
        let after = match to.prefixes() {
            None => index.entries(),
            Some(prefixes) => index.scope_entries(&prefixes.iter().cloned().collect::<Vec<_>>())?,
        };
        let budget = self.machine().budget();
        let mut request =
            Request::layer(*id, after.saturating_sub(record.entries), &paths.record());
        request.key = format!("widen/{id}");
        request.on_stale = javelin_machine::StaleRule::Release;
        let reserved = budget.admit(&request, &mut self.pressure(Some(*id)))?;
        let lock = SaveLock::acquire(&ctx.dirs.control)?;
        // Read again under the lock: a save outside the scope may have widened it since.
        let mut record = self.repo.layer(id)?;
        let stage = self.stager(&record)?;
        let staging = paths.scope_staging();
        let intent = paths.scope_intent();
        let target = Self::target(paths, &staging, &intent);
        let from = record.scope.clone();
        let mut content = |prefix: &RepoPath, at: &Path| stage.stage(prefix, at);
        let mut commit = |to: &Scope| {
            self.commit_scope(paths, &mut record, to)
                .map_err(|error| io::Error::other(error.to_string()))
        };
        let widened = scope::widen_held(
            &target,
            lock.file_lock(),
            &from,
            add,
            &mut content,
            &mut commit,
        );
        budget.release(&reserved)?;
        Ok(widened?)
    }

    /// Takes `remove` (paths or folders) out of a Layer's folder, refused with nothing
    /// changed when any of it has unsaved, held or changed content.
    pub fn narrow(&self, id: &javelin_model::LayerId, remove: &[RepoPath]) -> Result<Narrowed> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        let paths = &ctx.paths;
        let lock = SaveLock::acquire(&ctx.dirs.control)?;
        // Read again under the lock: a save outside the scope may have widened it since.
        let mut record = self.repo.layer(id)?;
        let base = self.base(&ctx)?;
        let scoped = Scoped::new(self, paths, &paths.folder, &record.scope);
        let mut sink = scoped.sink(self.sink(&ctx));
        let from = record.scope.clone();
        let staging = paths.scope_staging();
        let intent = paths.scope_intent();
        let target = Self::target(paths, &staging, &intent);
        let children = |folder: Option<&RepoPath>| children(base.index(), folder);
        let mut check = Reconcile {
            runtime: self,
            ctx: &ctx,
            base: &base,
            lock: &lock,
            scoped: &scoped,
            sink: &mut sink,
        };
        let mut commit = |to: &Scope| {
            self.commit_scope(paths, &mut record, to)
                .map_err(|error| io::Error::other(error.to_string()))
        };
        let narrowed = scope::narrow_held(
            &target,
            lock.file_lock(),
            &self.trash,
            &from,
            remove,
            &children,
            &mut check,
            &mut commit,
        );
        match narrowed {
            Ok((scope, item)) => {
                if let Some(trashed) = self.trash.record(&item)? {
                    self.machine().budget().charge(
                        &item_key(&item),
                        javelin_machine::Charge {
                            kind: javelin_machine::ChargeKind::Trash,
                            entries: trashed.entries,
                            layer: Some(*id),
                            path: None,
                        },
                    )?;
                }
                Ok(Narrowed::Narrowed { scope, item })
            }
            Err(NarrowError::Refused(paths)) => Ok(Narrowed::Refused(paths)),
            Err(NarrowError::Io(error)) => Err(error.into()),
        }
    }
}

/// The names directly inside `folder` (the root for `None`) in the base, as paths.
fn children(index: &javelin_machine::BaseIndex, folder: Option<&RepoPath>) -> Vec<RepoPath> {
    let range = match folder {
        Some(folder) => match index.under(folder) {
            Ok(range) => range,
            Err(_) => return Vec::new(),
        },
        None => 0..index.files(),
    };
    let skip = folder.map_or(0, |folder| folder.components().count());
    let mut out = BTreeSet::new();
    for i in range {
        let Ok(entry) = index.entry(i) else { continue };
        let names: Vec<&str> = entry.path.split('/').collect();
        if names.len() <= skip {
            continue;
        }
        if let Ok(path) = RepoPath::parse(&names[..=skip].join("/")) {
            out.insert(path);
        }
    }
    out.into_iter().collect()
}
