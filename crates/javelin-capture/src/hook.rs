//! Hooks (vcs.md section 7, "Hooks"). A hook never scans and never blocks the agent: p95
//! under 30 ms.
//!
//! - Edit and write tools pass exact paths: the cost is those files only.
//! - Shell commands and unknown agents: the change journal is asked, within the hook budget.
//!   If it can't vouch for what changed, the Layer is marked "dirty since T" and the hook
//!   returns; the next checkpoint scans.
//! - The save lock is tried for 5 ms. A hook that can't get it queues its paths in the
//!   pending file for the next lock taker.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    time::{Duration, Instant},
};

use crate::{
    RepoPath, Result,
    checkpoint::needs_finisher,
    journal::{ChangeSource, Coverage},
    lock::{HOOK_LOCK_WAIT, SaveLock, append_pending, mark_dirty},
    scan::LayerDirs,
    scan::{Layer, Report, Session, Target, repo_paths},
    sink::SaveSink,
};

/// The whole hook's budget (p95).
pub const HOOK_BUDGET: Duration = Duration::from_millis(30);
/// The share of it a journal read may take.
pub const JOURNAL_BUDGET: Duration = Duration::from_millis(15);
/// A hook starts no new batch of saves after this; the rest of the budget closes the session.
const SAVE_BUDGET: Duration = Duration::from_millis(15);
/// Paths saved between two looks at the clock.
const SAVE_BATCH: usize = 8;

/// What a hook did.
#[derive(Debug, Default)]
pub struct Hook {
    /// What was saved under the save lock.
    pub saved: Option<Report>,
    /// Paths queued in the pending file, because the lock was busy or the budget ran out.
    pub queued: usize,
    /// Set when the Layer was marked dirty: the next checkpoint scans.
    pub dirty_since: Option<i64>,
    /// A pending checkpoint has no finisher running: start one detached
    /// ([`crate::checkpoint::detach`]); the hook itself never scans.
    pub finish_checkpoint: bool,
}

/// An edit or write tool's hook: the exact paths it touched.
pub fn on_paths(layer: Layer<'_>, sink: &mut dyn SaveSink, paths: &[PathBuf]) -> Result<Hook> {
    let mut hook = Hook::default();
    save_or_queue(layer, sink, &repo_paths(layer.dirs, paths), &mut hook)?;
    hook.finish_checkpoint = needs_finisher(&layer.dirs.control)?;
    Ok(hook)
}

/// A shell command's (or unknown agent's) hook: asks the change source, if there is one.
pub fn on_command(
    layer: Layer<'_>,
    sink: &mut dyn SaveSink,
    source: Option<&mut dyn ChangeSource>,
) -> Result<Hook> {
    let control = &layer.dirs.control;
    let mut hook = Hook::default();
    match source {
        None => hook.dirty_since = Some(mark_dirty(control)?),
        Some(source) => match source.read(JOURNAL_BUDGET) {
            // Nothing was read, so there is no cursor to move.
            Err(_) => hook.dirty_since = Some(mark_dirty(control)?),
            Ok(read) => {
                match read.coverage {
                    Coverage::Clean => {
                        save_or_queue(layer, sink, &repo_paths(layer.dirs, &read.paths), &mut hook)?
                    }
                    Coverage::Bounded => {
                        save_or_queue(
                            layer,
                            sink,
                            &repo_paths(layer.dirs, &read.paths),
                            &mut hook,
                        )?;
                        // The flagged folders need a walk, which a hook doesn't do.
                        hook.dirty_since = Some(mark_dirty(control)?);
                    }
                    Coverage::Unbounded { .. } => hook.dirty_since = Some(mark_dirty(control)?),
                }
                // Processed, queued or durably marked dirty: the cursor may move.
                source.commit()?;
            }
        },
    }
    hook.finish_checkpoint = needs_finisher(control)?;
    Ok(hook)
}

fn save_or_queue(
    layer: Layer<'_>,
    sink: &mut dyn SaveSink,
    paths: &[RepoPath],
    hook: &mut Hook,
) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let dirs = layer.dirs;
    let control = &dirs.control;
    match SaveLock::acquire_within(control, HOOK_LOCK_WAIT)? {
        Some(lock) => {
            let started = Instant::now();
            let mut session = Session::open(layer, lock, sink)?;
            // The hook's own paths first, then what earlier hooks queued, all within the budget.
            let drained = session.lock.take_pending(dirs)?;
            if drained.unbounded.is_some() {
                hook.dirty_since = Some(mark_dirty(control)?);
            }
            let mine: BTreeSet<&RepoPath> = paths.iter().collect();
            let mut todo = paths.to_vec();
            // A folder to rescan is reconciled as a path: without a walk it marks folders left.
            todo.extend(
                drained
                    .paths
                    .iter()
                    .chain(&drained.rescan)
                    .filter(|path| !mine.contains(path))
                    .cloned(),
            );
            let mut done = 0;
            for batch in todo.chunks(SAVE_BATCH) {
                // The first batch always goes: a slow start still makes progress.
                if done > 0 && started.elapsed() >= SAVE_BUDGET {
                    break;
                }
                session.reconcile(sink, Target::Paths(batch), false)?;
                done += batch.len();
            }
            let report = session.finish()?;
            if report.folders_left {
                hook.dirty_since = Some(mark_dirty(control)?);
            }
            hook.saved = Some(report);
            // The rest, and what couldn't be read yet, go back in the queue before the drained
            // files are forgotten, so a kill in between leaves duplicates, never a lost path.
            let mut rest = todo[done..].to_vec();
            if let Some(report) = &hook.saved {
                rest.extend(report.unread());
            }
            queue(dirs, &rest, hook)?;
            drained.done()?;
        }
        None => queue(dirs, paths, hook)?,
    }
    Ok(())
}

fn queue(dirs: &LayerDirs, paths: &[RepoPath], hook: &mut Hook) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    if append_pending(dirs, paths, HOOK_LOCK_WAIT)? {
        hook.queued += paths.len();
    } else {
        hook.dirty_since = Some(mark_dirty(&dirs.control)?);
    }
    Ok(())
}
