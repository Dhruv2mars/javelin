//! What a change journal tells a checkpoint. This is the one contract between the change
//! sources (FSEvents on macOS, the fanotify watcher on Linux) and the capture logic that
//! consumes them; neither side depends on the other's internals.

use std::path::PathBuf;

/// How much a journal read can vouch for (vcs.md section 7, "Checkpoint capture").
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Coverage {
    /// No gap and no dropped-event flag: the named paths are everything that changed.
    Clean,
    /// The read completed and only flagged specific folders (`rescan`) whose subtrees must be
    /// reconciled; everything else is as `Clean`.
    Bounded,
    /// The affected area is unknown: a gap, dropped events, a flush that didn't complete in
    /// time, or no journal covering this Layer. Only a full scan of the Layer completes the
    /// checkpoint.
    Unbounded { reason: String },
}

/// One read of a journal for one Layer, from that Layer's cursor to "now".
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JournalRead {
    /// Absolute paths inside the Layer's folder that changed (created, written, renamed,
    /// removed, or had metadata changed). May repeat and may name paths that no longer exist.
    pub paths: Vec<PathBuf>,
    /// Absolute folders whose whole subtree must be rescanned (FSEvents must-scan-subfolders).
    pub rescan: Vec<PathBuf>,
    pub coverage: Coverage,
}

/// A source of changes for one Layer. `read` returns what changed since the last
/// `commit`-ed read. The cursor moves only at `commit`, which the caller makes once it has
/// processed the paths or durably marked them dirty, so no change is ever skipped.
pub trait ChangeSource {
    /// Reads from this Layer's cursor to now, waiting at most `budget` for the journal to
    /// catch up. A source that can't answer in time returns `Coverage::Unbounded`.
    fn read(&mut self, budget: std::time::Duration) -> std::io::Result<JournalRead>;

    /// Moves this Layer's cursor past the last `read`.
    fn commit(&mut self) -> std::io::Result<()>;
}
