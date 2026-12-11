//! The operating-system primitives every local-core crate shares. Each one exists because a
//! rule in docs/architecture/vcs.md depends on it:
//!
//! - [`full_flush`], [`flush_dir`]: "checkpointed" means a full local flush, F_FULLFSYNC on
//!   macOS and fsync on Linux (section 8).
//! - [`write_atomic`]: records are replaced whole, never edited in place.
//! - [`FileLock`]: the save lock, the sender lock, the budget lock. A lock dies with its
//!   process, so a killed holder never blocks anyone (section 3).
//! - [`booted_at`]: unclean-start recovery keeps a file modified after the restart (section 10).
//! - [`boot_id`], [`ProcessRef`]: an unclean start is a changed boot ID; a turn, a reservation
//!   or a slot is live only while its process, ID plus start time, is alive (sections 4, 7, 10).

mod flush;
mod lock;
mod process;

pub use flush::{flush_dir, full_flush, write_atomic};
pub use lock::FileLock;
pub use process::{ProcessRef, boot_id, booted_at};
