//! Where saves go: the Layer's save log, which another crate owns (javelin-log). Capture
//! only needs to append a save and to make a checkpoint, so it takes the log through this
//! trait, and tests use [`MemorySink`].

use std::{collections::BTreeMap, io};

use javelin_model::{ContentId, Mode, Position, RepoPath};

use crate::lock::SaveLock;

/// One change to one path.
#[derive(Clone, Copy, Debug)]
pub enum Change<'a> {
    /// New content. The bytes are written before the record that points to them.
    Write {
        content: ContentId,
        mode: Mode,
        bytes: &'a [u8],
    },
    /// The same content under a new mode (the executable bit, or a link that became a file
    /// with identical bytes): no bytes to store.
    Mode {
        content: ContentId,
        mode: Mode,
    },
    Delete,
}

/// A Layer's save log, as capture uses it. Every call is made holding the Layer's save lock,
/// which each takes as proof (and as the place a log writer may live while it is held).
pub trait SaveSink {
    /// Appends one save and returns its position. Survives a process crash once this returns;
    /// survives power loss only after the next [`SaveSink::checkpoint`].
    fn append(
        &mut self,
        lock: &SaveLock,
        path: &RepoPath,
        change: Change<'_>,
    ) -> io::Result<Position>;

    /// Makes a checkpoint at the current tail and fully flushes the log, so everything up to
    /// it survives power loss. Returns the checkpoint's position.
    fn checkpoint(&mut self, lock: &SaveLock) -> io::Result<Position>;

    /// The last position in the log as it stands (after any torn tail was cut on open).
    /// Index entries that point past it describe saves that didn't survive, and are dropped.
    fn tail(&self, lock: &SaveLock) -> Position;
}

/// What a [`MemorySink`] recorded for one path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Recorded {
    Write { content: ContentId, mode: Mode },
    Delete,
}

/// An in-memory save log for tests and probes.
#[derive(Clone, Debug, Default)]
pub struct MemorySink {
    pub records: Vec<(Position, RepoPath, Recorded)>,
    pub bytes: BTreeMap<ContentId, Vec<u8>>,
    pub checkpoints: Vec<Position>,
    /// Fails the next append with this message, to test error paths.
    pub fail_next: Option<String>,
}

impl MemorySink {
    pub fn new() -> Self {
        Self::default()
    }

    /// Every path's last recorded change.
    pub fn latest(&self) -> BTreeMap<RepoPath, Recorded> {
        let mut latest = BTreeMap::new();
        for (_, path, recorded) in &self.records {
            latest.insert(path.clone(), recorded.clone());
        }
        latest
    }

    /// A path's last recorded change.
    pub fn last(&self, path: &RepoPath) -> Option<&Recorded> {
        // Newest first: the last change is usually near the end, so this stays cheap in long runs.
        self.records
            .iter()
            .rev()
            .find(|(_, at, _)| at == path)
            .map(|(_, _, recorded)| recorded)
    }

    /// The bytes of a path's last write, if its last change was one.
    pub fn content_of(&self, path: &RepoPath) -> Option<&[u8]> {
        match self.last(path)? {
            Recorded::Write { content, .. } => self.bytes.get(content).map(Vec::as_slice),
            Recorded::Delete => None,
        }
    }

    /// The last recorded position.
    pub fn tail(&self) -> Position {
        self.records
            .last()
            .map_or(Position::ZERO, |(position, _, _)| *position)
    }

    /// Drops every record after the last checkpoint, as a power loss would.
    pub fn lose_unflushed(&mut self) {
        let keep = self.checkpoints.last().copied().unwrap_or_default();
        self.records.retain(|(position, _, _)| *position <= keep);
    }
}

impl SaveSink for MemorySink {
    fn append(
        &mut self,
        _lock: &SaveLock,
        path: &RepoPath,
        change: Change<'_>,
    ) -> io::Result<Position> {
        if let Some(message) = self.fail_next.take() {
            return Err(io::Error::other(message));
        }
        let position = MemorySink::tail(self).next();
        let recorded = match change {
            Change::Write {
                content,
                mode,
                bytes,
            } => {
                content.verify(bytes).map_err(|error| {
                    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
                })?;
                self.bytes.entry(content).or_insert_with(|| bytes.to_vec());
                Recorded::Write { content, mode }
            }
            Change::Mode { content, mode } => Recorded::Write { content, mode },
            Change::Delete => Recorded::Delete,
        };
        self.records.push((position, path.clone(), recorded));
        Ok(position)
    }

    fn checkpoint(&mut self, _lock: &SaveLock) -> io::Result<Position> {
        let position = MemorySink::tail(self);
        self.checkpoints.push(position);
        Ok(position)
    }

    fn tail(&self, _lock: &SaveLock) -> Position {
        MemorySink::tail(self)
    }
}
