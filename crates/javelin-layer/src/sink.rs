//! [`LogSink`]: capture's [`SaveSink`] over the Layer's real save log.
//!
//! Every call runs under the Layer's save lock, which capture holds and passes in. The log's
//! writer is opened on first use and kept on that lock ([`SaveLock::attached`]), so it lives
//! exactly as long as the lock is held and no second writer can meet it.

use std::{io, path::PathBuf};

use javelin_capture::{Change, SaveSink, lock::SaveLock};
use javelin_log::{Append, Data, Log, NewChunk, NewSave};
use javelin_model::{CHUNK_THRESHOLD, Chunker, LayerId, Position, RepoPath};
use javelin_sender::QueueFolder;

use crate::{error::log_io, kill, tree::state_hash};

/// The save log of one Layer, as capture appends to it.
pub struct LogSink {
    pub(crate) log_dir: PathBuf,
    pub(crate) layer: LayerId,
    /// The base version the Layer's log is relative to; part of every state hash.
    pub(crate) base: u64,
    pub(crate) queue: QueueFolder,
    /// The sender's wake socket, poked once a checkpoint asked to send.
    pub(crate) wake: PathBuf,
    /// The last checkpoint this sink wrote.
    pub(crate) checkpointed: Option<Position>,
}

impl LogSink {
    pub fn new(
        log_dir: PathBuf,
        layer: LayerId,
        base: u64,
        queue: QueueFolder,
        wake: PathBuf,
    ) -> Self {
        Self {
            log_dir,
            layer,
            base,
            queue,
            wake,
            checkpointed: None,
        }
    }

    /// Runs `f` on the log's writer, held on `lock`. A failed write drops the writer, so the
    /// next call reopens the log (which cuts any torn tail) instead of meeting a broken one.
    pub(crate) fn with_log<R>(
        &self,
        lock: &SaveLock,
        f: impl FnOnce(&mut Log) -> javelin_log::Result<R>,
    ) -> io::Result<R> {
        let dir = self.log_dir.clone();
        let result = lock.attached(
            || Log::open(&dir).map(|(log, _)| log).map_err(log_io),
            |log: &mut Log| f(log).map_err(log_io),
        );
        if result.is_err() {
            lock.detach();
        }
        result
    }

    /// A checkpoint at the log's tail even when capture didn't ask for one (hibernation's
    /// full local flush). Writes nothing when the tail is already a checkpoint.
    pub(crate) fn flush(&mut self, lock: &SaveLock) -> io::Result<Position> {
        let (saved, checkpointed) =
            self.with_log(lock, |log| Ok((log.saved(), log.checkpointed())))?;
        if saved == checkpointed {
            return Ok(saved);
        }
        self.checkpoint(lock)
    }
}

impl SaveSink for LogSink {
    fn append(
        &mut self,
        lock: &SaveLock,
        path: &RepoPath,
        change: Change<'_>,
    ) -> io::Result<Position> {
        // The queue item exists before the first unsent record does: a kill in between
        // leaves an item over a log with nothing new, which the sender just removes.
        self.queue.ensure_layer_item(lock.file_lock(), self.layer)?;
        kill::point("save:queued");
        let position = match change {
            Change::Write {
                content,
                mode,
                bytes,
            } if bytes.len() as u64 > CHUNK_THRESHOLD => {
                let mut chunker = Chunker::new();
                let mut refs = chunker.update(bytes);
                refs.extend(chunker.finish().last);
                let chunks: Vec<NewChunk<'_>> = refs
                    .iter()
                    .map(|chunk| NewChunk {
                        id: chunk.id,
                        len: chunk.len,
                        bytes: Some(
                            &bytes
                                [chunk.offset as usize..chunk.offset as usize + chunk.len as usize],
                        ),
                    })
                    .collect();
                self.with_log(lock, |log| {
                    log.append(Append::Save(NewSave {
                        path,
                        mode,
                        content,
                        data: Data::Chunks(&chunks),
                    }))
                })?
            }
            Change::Write {
                content,
                mode,
                bytes,
            } => self.with_log(lock, |log| {
                log.append(Append::Save(NewSave {
                    path,
                    mode,
                    content,
                    data: Data::Inline(bytes),
                }))
            })?,
            Change::Mode { mode, .. } => {
                self.with_log(lock, |log| log.append(Append::ModeChange(path, mode)))?
            }
            Change::Delete => self.with_log(lock, |log| log.append(Append::Delete(path)))?,
        };
        kill::point("save:appended");
        Ok(position)
    }

    fn checkpoint(&mut self, lock: &SaveLock) -> io::Result<Position> {
        let base = self.base;
        kill::point("checkpoint:captured");
        let position = self.with_log(lock, |log| {
            let state = log.state()?;
            log.checkpoint(true, state_hash(base, &state))
        })?;
        kill::point("checkpoint:flushed");
        // The checkpoint asks the sender to send the log through it at once, outside the
        // window. Under the save lock, like every queue item change.
        self.queue
            .request_send_now(lock.file_lock(), self.layer, position)?;
        kill::point("checkpoint:requested");
        javelin_sender::wake_sender(&self.wake);
        self.checkpointed = Some(position);
        Ok(position)
    }

    fn tail(&self, lock: &SaveLock) -> Position {
        // A log that can't be opened has no records capture can rely on: its index entries are
        // dropped, and the next save reports the error.
        self.with_log(lock, |log| Ok(log.saved()))
            .unwrap_or(Position::ZERO)
    }
}
