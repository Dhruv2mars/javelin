//! Capture (docs/architecture/vcs.md section 7): finding what changed in a Layer without an
//! always-on process. Hooks pass exact paths, one change-journal reader serves every Layer on
//! a volume (FSEvents on macOS, a fanotify watcher inside the sender on Linux), and stat scans
//! run only where a journal can't vouch for coverage. Hooks only speed things up; correctness
//! comes from the scans before Publish, Stack and Update.
//!
//! Also here: ignore rules and holds, the secret check, and the bulk and size guards.
//!
//! Entry points, all taking a [`Layer`] (its folders, base index, settings and scope) and a
//! [`SaveSink`] (its save log):
//! - [`hook::on_paths`], [`hook::on_command`]: the per-tool-call hooks.
//! - [`checkpoint::checkpoint`], [`checkpoint::finish_pending`]: turn ends and session ends.
//! - [`scan_layer`]: the stat scan before Publish, Stack and Update; [`scan_held`] runs it
//!   under a save lock the caller holds.
//! - [`release`], [`holds`]: holds for status and `javelin release`.

pub mod base;
pub mod checkpoint;
pub mod cursor;
pub mod fanotify;
pub mod hold;
pub mod hook;
pub mod ignore;
pub mod index;
pub mod journal;
pub mod lock;
pub mod mapped;
pub mod pending;
pub mod scan;
pub mod secret;
pub mod sink;
mod snapshot;
pub mod stat;
pub mod turn;
pub mod watcher;

#[cfg(target_os = "macos")]
pub mod fsevents;

use std::path::{Path, PathBuf};

pub use base::{BaseEntry, BaseIndex, MemoryBase};
pub use checkpoint::{Checkpoint, checkpoint, detach, finish_pending, needs_finisher, scan_held};
pub use hold::Hold;
pub use ignore::{Action, IgnoreRules, Origin, Verdict};
pub use index::LayerIndex;
use javelin_model::{ErrorCode, RepoPath};
pub use scan::{Guards, Layer, LayerDirs, Report, Settings, holds, release, scan_layer};
pub use secret::{Allowlist, Finding, Fingerprint};
pub use sink::{Change, MemorySink, SaveSink};
pub use snapshot::READ_WINDOW_NS;
pub use stat::Stat;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// A repo config file (`.javelinignore`, `.javelinsecrets`) that can't be used.
    #[error("{file} line {line}: {why}")]
    Config {
        file: String,
        line: usize,
        why: String,
    },
    /// Stored state that failed its check and can't be repaired here.
    #[error("{what} is corrupt: {why}")]
    Corrupt { what: String, why: String },
    #[error("nothing is held at {0}")]
    NotHeld(String),
}

impl Error {
    /// The agent-interface code this error answers with.
    pub fn code(&self) -> ErrorCode {
        match self {
            #[cfg(unix)]
            Self::Io(error) if error.raw_os_error() == Some(libc::ENOSPC) => ErrorCode::DiskFull,
            Self::Io(error) if error.kind() == std::io::ErrorKind::StorageFull => {
                ErrorCode::DiskFull
            }
            Self::Io(_) => ErrorCode::Io,
            Self::Config { .. } => ErrorCode::InvalidInput,
            Self::Corrupt { .. } => ErrorCode::Corrupt,
            Self::NotHeld(_) => ErrorCode::NotFound,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Where a repo path lives under a folder, built name by name so it is right on every OS.
pub(crate) fn on_disk(folder: &Path, path: &RepoPath) -> PathBuf {
    let mut full = folder.to_path_buf();
    full.extend(path.components());
    full
}
