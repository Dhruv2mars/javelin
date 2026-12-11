//! A write outside a sparse Layer's scope (vcs.md section 4): it is saved as a normal save
//! against the base, and the recorded scope widens to exactly that path first, so the
//! reconcile reads its later absence as "deleted", never "not materialized".
//!
//! Every save goes through [`KeptSink`], whichever way it came (the edit hook, the command
//! hook, a checkpoint's scan, a release, the pending paths a lock taker drains, the scans of
//! hibernation and narrow, a stub write handed back). The scope is widened under the save lock
//! the save holds, before the save is appended: the machine's widen writes its intent, then
//! [`Runtime::commit_scope`] records the scope, the Layer's charge and the sparse marker,
//! then the intent goes. A kill before the record leaves the intent, which the next call's
//! recovery finishes; a kill after it leaves a scope that holds a path not saved yet, which
//! the next scan saves. So no save is ever outside the recorded scope.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{PoisonError, RwLock},
};

use javelin_capture::{Change, SaveSink, lock::SaveLock};
use javelin_machine::{LayerPaths, Scope, scope};
use javelin_model::{Position, RepoPath};

use crate::{Runtime, error::machine_io, kill, sink::LogSink};

/// One operation's view of a Layer's scope: what capture may infer deletions for, widened by
/// each save outside it.
pub(crate) struct Scoped<'a> {
    runtime: &'a Runtime,
    paths: &'a LayerPaths,
    /// The folder capture is reading: the Layer's own, or hibernation's renamed one, where the
    /// marker belongs while the stub stands in the Layer's place.
    folder: PathBuf,
    scope: RwLock<Scope>,
}

impl<'a> Scoped<'a> {
    pub(crate) fn new(
        runtime: &'a Runtime,
        paths: &'a LayerPaths,
        folder: &Path,
        scope: &Scope,
    ) -> Self {
        Self {
            runtime,
            paths,
            folder: folder.to_path_buf(),
            scope: RwLock::new(scope.clone()),
        }
    }

    /// The scope as this operation knows it now.
    pub(crate) fn scope(&self) -> Scope {
        self.scope
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Capture's scope test, reading the scope as it widens.
    pub(crate) fn in_scope(&self) -> impl Fn(&RepoPath) -> bool + Sync + '_ {
        let scope = &self.scope;
        move |path| {
            scope
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .in_scope(path)
        }
    }

    /// The Layer's sink, widening the scope before each save outside it.
    pub(crate) fn sink(&self, inner: LogSink) -> KeptSink<'_> {
        KeptSink {
            inner,
            scoped: self,
        }
    }

    /// Before a save at `path`, under the save lock: a path outside the recorded scope widens
    /// it (the record read afresh under the lock, so another process's change is kept).
    fn before_save(&self, lock: &SaveLock, path: &RepoPath) -> io::Result<()> {
        if self
            .scope
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .in_scope(path)
        {
            return Ok(());
        }
        let mut record = self
            .runtime
            .repo
            .layer(&self.paths.layer)
            .map_err(machine_io)?;
        if record.scope.after_write(path).is_some() {
            let staging = self.paths.scope_staging();
            let intent = self.paths.scope_intent();
            let target = scope::ScopeTarget {
                layer: self.paths.layer,
                folder: &self.folder,
                staging: &staging,
                intent: &intent,
                stash: &self.paths.stash,
                save_lock: &self.paths.save_lock,
            };
            let from = record.scope.clone();
            // The write is the content: nothing is brought in from the base.
            let mut content = |_: &RepoPath, _: &Path| Ok(());
            let mut commit = |to: &Scope| {
                self.runtime
                    .commit_scope_at(self.paths, &self.folder, &mut record, to)
                    .map_err(|error| io::Error::other(error.to_string()))
            };
            scope::widen_held(
                &target,
                lock.file_lock(),
                &from,
                std::slice::from_ref(path),
                &mut content,
                &mut commit,
            )?;
            kill::point("save:widened");
        }
        *self.scope.write().unwrap_or_else(PoisonError::into_inner) = record.scope;
        Ok(())
    }
}

/// Capture's sink for one operation: the Layer's log, with the scope widened before a save
/// outside it.
pub(crate) struct KeptSink<'s> {
    pub(crate) inner: LogSink,
    scoped: &'s Scoped<'s>,
}

impl SaveSink for KeptSink<'_> {
    fn append(
        &mut self,
        lock: &SaveLock,
        path: &RepoPath,
        change: Change<'_>,
    ) -> io::Result<Position> {
        // A deletion is only ever inferred inside the scope; a write or a mode change means
        // the path is on disk.
        if !matches!(change, Change::Delete) {
            self.scoped.before_save(lock, path)?;
        }
        self.inner.append(lock, path, change)
    }

    fn checkpoint(&mut self, lock: &SaveLock) -> io::Result<Position> {
        self.inner.checkpoint(lock)
    }

    fn tail(&self, lock: &SaveLock) -> Position {
        self.inner.tail(lock)
    }
}
