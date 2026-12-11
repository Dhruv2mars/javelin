//! The Layer runtime (docs/architecture/vcs.md sections 2, 3, 4, 7, 8 and 10): capture saving
//! into each Layer's real save log, the machine's Layers, base index, budget and trash queue,
//! and the sender reading every Layer's log.
//!
//! - [`Runtime`]: one repo's Layers. Every operation is a short call that leaves no process
//!   behind and recovers first: [`Runtime::create`], [`Runtime::materialize`],
//!   [`Runtime::hook`], [`Runtime::hook_command`], [`Runtime::checkpoint`],
//!   [`Runtime::status`], [`Runtime::hibernate`], [`Runtime::reopen`], [`Runtime::rebuild`],
//!   [`Runtime::widen`], [`Runtime::narrow`], [`Runtime::release`], [`Runtime::drain_trash`].
//! - [`LogSink`]: capture's save sink over the real log. A file over 4 MiB goes in as
//!   content-defined chunks; a checkpoint carries the Layer's state hash; the Layer's queue
//!   item exists before its first unsent record.
//! - [`MachineLogs`]: the sender's view of every Layer log on the machine.
//! - [`MappedBase`]: capture's base index over the machine's mapped one.
//! - [`RuntimePressure`]: the pressure order's runtime steps.
//!
//! Publish, unclean-start recovery and the command line build on this; none is here. The node
//! stays behind the sender's `Node` trait.

mod base;
mod error;
mod kill;
mod logs;
mod ops;
mod outside;
mod pressure;
pub mod rebuild;
mod runtime;
mod sink;
mod status;
pub mod tree;

// The runtime refuses Windows before changing anything (`at::require`), so its tests run on
// Unix only.
#[cfg(all(test, unix))]
mod tests;

pub use base::MappedBase;
pub use error::{Error, Result};
pub use logs::{MachineLogs, frame_of};
pub use ops::{Hibernation, Narrowed, Reopen};
pub use pressure::RuntimePressure;
pub use runtime::{Runtime, item_key, sender_paths, stash_key};
pub use sink::LogSink;
pub use status::{BudgetStatus, HeldPath, QueueStatus, Shape, Status, TrashStatus};
