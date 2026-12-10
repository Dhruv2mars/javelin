//! The process model and sync (docs/architecture/vcs.md sections 3, 8 and 10). One sender per
//! machine starts on demand, drains the local logs and queued Publishes to the node, and exits
//! after 30 s with nothing to do. Nothing runs when no one is working, no process holds state
//! that isn't on disk, and any process can be killed at any moment with no loss.
//!
//! The node is reached only through a trait defined here: the node design is still in review
//! (docs/architecture/node-draft.md), so this crate ships a mock node and no wire code.
