//! Capture (docs/architecture/vcs.md section 7): finding what changed in a Layer without an
//! always-on process. Hooks pass exact paths, one change-journal reader serves every Layer on
//! a volume (FSEvents on macOS, a fanotify watcher inside the sender on Linux), and stat scans
//! run only where a journal can't vouch for coverage. Hooks only speed things up; correctness
//! comes from the scans before Publish, Stack and Update.
//!
//! Also here: ignore rules and holds, the secret check, and the bulk and size guards.

pub mod cursor;
pub mod fanotify;
pub mod journal;
pub mod mapped;
pub mod pending;
pub mod watcher;

#[cfg(target_os = "macos")]
pub mod fsevents;
