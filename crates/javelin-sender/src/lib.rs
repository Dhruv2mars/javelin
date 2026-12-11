//! The process model and sync (docs/architecture/vcs.md sections 3, 8 and 10). One sender per
//! machine starts on demand, drains the local logs and queued Publishes to the node, and exits
//! after 30 s with nothing to do. Nothing runs when no one is working, no process holds state
//! that isn't on disk, and any process can be killed at any moment with no loss.
//!
//! The node is reached only through a trait defined here: the node design is still in review
//! (docs/architecture/node-draft.md), so this crate ships a mock node and no wire code.
//!
//! - [`Node`], [`Nodes`]: what the machine needs from a repo's node; [`mock::MockNode`] enforces
//!   the same rules in memory or in a folder several processes share.
//! - [`LayerLogs`]: how the sender reaches each Layer's save log (javelin-log implements it);
//!   [`fake::FolderLogs`] is a folder-backed stand-in for tests and probes.
//! - [`QueueFolder`]: the pending items the OS retry job watches, and their unsendable sibling.
//! - [`Sender`], [`run_sender`], [`ensure_running`]: the on-demand worker, its lock, start reasons
//!   and lifetime, as a state machine over a [`Clock`].
//! - [`sync_os_job`], [`sync_interactive`]: the drain `javelin sync` shares with the sender.
//! - [`os_job`]: the launchd agent and systemd units, as text, installed into a given folder.

mod clock;
mod drain;
mod error;
pub mod fake;
mod hex;
mod logs;
pub mod mock;
mod node;
pub mod os_job;
mod queue;
mod sender;
mod start;
mod suffix;
mod sync;

pub use clock::{Clock, ManualClock, SystemClock};
pub use error::Error;
pub use logs::{LayerLogs, LogPositions};
pub use node::{
    Appended, Batch, BatchResult, Change, CheckpointMark, Chunk, Entry, Frame, FrozenRequest,
    LayerFrames, LayerOutcome, Node, NodeError, Nodes, OneNode, PublishOutcome, PublishRequest,
    Registered, Route, Seal, SealOutcome, SuffixUpload, Tail,
};
pub use queue::{
    ItemName, Items, LayerItem, ParkReason, PublishItem, QueueFolder, QueuedPublish, Why,
};
pub use sender::{Job, JobContext, Parts, RunEnd, Sender, SenderPaths, Settings, Step, run_sender};
pub use start::{
    Ensured, HEARTBEAT_STALE, Launch, StartReason, ensure_running, touch_heartbeat, wake_sender,
};
pub use suffix::{SuffixOutcome, last_shared_checkpoint, resend_offline_suffix, suffix_hash};
pub use sync::{Interactive, backoff, sync_interactive, sync_os_job};
