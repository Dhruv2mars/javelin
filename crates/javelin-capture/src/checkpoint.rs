//! Checkpoint capture (vcs.md section 7, "Checkpoint capture"; section 8, "Local flush per
//! checkpoint").
//!
//! - Clean journal: reconcile only the named paths.
//! - Bounded (the journal flagged folders): a targeted reconcile of those folders.
//! - Unbounded, no usable journal, or a Layer marked dirty: return `pending_capture` at once
//!   and leave a durable pending-checkpoint mark. The checkpoint's own process finishes it
//!   with a full scan after the hook returned, detached from the hook's process group; if it
//!   is killed, the next Javelin invocation in the Layer sees the mark and finishes it.
//!
//! A checkpoint completes only when capture is complete and the save log's full flush
//! returned.

use std::{
    fs, io,
    process::{Child, Command, Stdio},
    time::Duration,
};

use javelin_model::Position;
use javelin_os::{FileLock, write_atomic};

use crate::{
    Result,
    journal::{ChangeSource, Coverage},
    lock::{LockRef, SaveLock, claim_dirty, clear_claimed, dirty_since},
    scan::{Layer, Report, Session, Target, keep_unread, repo_paths},
    sink::SaveSink,
    stat::now_ns,
};

pub const PENDING_CHECKPOINT: &str = "checkpoint.pending";
const FINISHER_LOCK: &str = "checkpoint.lock";
/// How long a checkpoint waits for the journal to flush before it treats coverage as unknown.
pub const JOURNAL_FLUSH_BUDGET: Duration = Duration::from_millis(200);

#[derive(Debug)]
// Returned once per checkpoint and matched at once: boxing the report would buy nothing.
#[allow(clippy::large_enum_variant)]
pub enum Checkpoint {
    /// Capture is complete and the log is flushed through `position`.
    Complete { position: Position, report: Report },
    /// `pending_capture`: a full scan must finish it (see [`finish_pending`]).
    PendingCapture { since: i64 },
}

/// When the Layer's pending checkpoint was marked, if it has one.
pub fn pending_since(control: &std::path::Path) -> io::Result<Option<i64>> {
    match fs::read_to_string(control.join(PENDING_CHECKPOINT)) {
        Ok(text) => Ok(Some(text.trim().parse().unwrap_or(0))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// True while some process is finishing the Layer's pending checkpoint.
pub fn finisher_running(control: &std::path::Path) -> io::Result<bool> {
    fs::create_dir_all(control)?;
    FileLock::is_held(&control.join(FINISHER_LOCK))
}

/// A pending checkpoint exists and nobody is finishing it: the caller should finish it (a
/// command) or start a detached finisher (a hook, which never scans).
pub fn needs_finisher(control: &std::path::Path) -> io::Result<bool> {
    Ok(pending_since(control)?.is_some() && !finisher_running(control)?)
}

fn mark_pending(control: &std::path::Path) -> io::Result<i64> {
    if let Some(since) = pending_since(control)? {
        return Ok(since);
    }
    fs::create_dir_all(control)?;
    let now = now_ns();
    write_atomic(
        &control.join(PENDING_CHECKPOINT),
        now.to_string().as_bytes(),
        true,
    )?;
    Ok(now)
}

fn clear_pending(control: &std::path::Path) -> io::Result<()> {
    match fs::remove_file(control.join(PENDING_CHECKPOINT)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Makes a checkpoint at a turn end or session end, or before Stack, Update and Publish.
pub fn checkpoint(
    layer: Layer<'_>,
    sink: &mut dyn SaveSink,
    source: Option<&mut dyn ChangeSource>,
) -> Result<Checkpoint> {
    let dirs = layer.dirs;
    let control = &dirs.control;
    if let Some(since) = pending_since(control)? {
        return Ok(Checkpoint::PendingCapture { since });
    }
    let mut source = source;
    // The journal is read before the lock is taken: its flush may take up to 200 ms, and
    // hooks shouldn't queue behind it.
    let read = match (dirty_since(control)?, source.as_deref_mut()) {
        (None, Some(source)) => source
            .read(JOURNAL_FLUSH_BUDGET)
            .ok()
            .filter(|read| !matches!(read.coverage, Coverage::Unbounded { .. })),
        _ => None,
    };
    let Some(read) = read else {
        let since = mark_pending(control)?;
        // The pending full scan covers everything the journal held: its cursor may move.
        if let Some(source) = source {
            source.commit()?;
        }
        return Ok(Checkpoint::PendingCapture { since });
    };
    let lock = SaveLock::acquire(control)?;
    if let Some(since) = pending_since(control)?.or(dirty_since(control)?.map(|_| 0)) {
        // Marked while the journal was read: only a full scan can complete it now.
        let since = if since == 0 {
            mark_pending(control)?
        } else {
            since
        };
        return Ok(Checkpoint::PendingCapture { since });
    }
    let mut session = Session::open(layer, lock, sink)?;
    let mut paths = repo_paths(dirs, &read.paths);
    if read.coverage == Coverage::Bounded {
        paths.extend(repo_paths(dirs, &read.rescan));
    }
    session.reconcile(sink, Target::Paths(&paths), true)?;
    let report = session.close(sink, true)?;
    let unread = report.unread();
    if keep_unread(dirs, &unread)? {
        // A file it couldn't read yet: not complete. The full scan of the finisher waits out
        // the read windows.
        drop(session);
        let since = mark_pending(control)?;
        if let Some(source) = source {
            source.commit()?;
        }
        return Ok(Checkpoint::PendingCapture { since });
    }
    let position = sink.checkpoint(&session.lock)?;
    session.checkpointed(position)?;
    drop(session);
    if let Some(source) = source {
        source.commit()?;
    }
    Ok(Checkpoint::Complete { position, report })
}

/// Finishes the Layer's pending checkpoint with a full scan, if it has one and no other process
/// is finishing it. Run by the checkpoint's own detached process, and by any later Javelin
/// command in the Layer that finds the mark.
pub fn finish_pending(layer: Layer<'_>, sink: &mut dyn SaveSink) -> Result<Option<Checkpoint>> {
    let control = &layer.dirs.control;
    fs::create_dir_all(control)?;
    let Some(_finisher) = FileLock::try_acquire(&control.join(FINISHER_LOCK))? else {
        return Ok(None);
    };
    if pending_since(control)?.is_none() {
        return Ok(None);
    }
    let (report, position) = full(layer, sink, true, None)?;
    let Some(position) = position else {
        // Some file is still unread; it is queued and the mark stays for the next invocation.
        let since = pending_since(control)?.unwrap_or(0);
        return Ok(Some(Checkpoint::PendingCapture { since }));
    };
    Ok(Some(Checkpoint::Complete { position, report }))
}

/// The stat scan of the whole Layer behind [`crate::scan::scan_layer`]. A pending checkpoint
/// it happens to cover is completed too.
pub(crate) fn full_scan(layer: Layer<'_>, sink: &mut dyn SaveSink) -> Result<Report> {
    Ok(full(layer, sink, false, None)?.0)
}

/// [`crate::scan::scan_layer`] for a caller that already holds the save lock for a longer step
/// (hibernate's reconcile, a narrow's check), so it can't change between the scan and the step.
pub fn scan_held(layer: Layer<'_>, lock: &SaveLock, sink: &mut dyn SaveSink) -> Result<Report> {
    Ok(full(layer, sink, false, Some(lock))?.0)
}

fn full<'a>(
    layer: Layer<'a>,
    sink: &mut dyn SaveSink,
    checkpoint: bool,
    held: Option<&'a SaveLock>,
) -> Result<(Report, Option<Position>)> {
    let control = &layer.dirs.control;
    let lock: LockRef<'a> = match held {
        Some(lock) => lock.into(),
        None => SaveLock::acquire(control)?.into(),
    };
    // Everything marked dirty before this point is covered by the scan that starts now.
    claim_dirty(control)?;
    let mut session = Session::open(layer, lock, sink)?;
    session.reconcile(sink, Target::All, true)?;
    session.read_again(sink, true)?;
    let report = session.close(sink, true)?;
    if keep_unread(layer.dirs, &report.unread())? {
        // Incomplete: the pending mark and the claimed dirty mark both stay.
        return Ok((report, None));
    }
    let position = if checkpoint || pending_since(control)?.is_some() {
        let position = sink.checkpoint(&session.lock)?;
        session.checkpointed(position)?;
        clear_pending(control)?;
        Some(position)
    } else {
        None
    };
    clear_claimed(control)?;
    Ok((report, position))
}

/// Starts `command` detached: in its own session and process group with no inherited stdio,
/// so a harness that kills the hook's process group, or waits for its pipes to close, neither
/// stops it nor waits for it. Used for the pending-checkpoint finisher.
pub fn detach(command: &mut Command) -> io::Result<Child> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe, which is all that may run between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn()
}
