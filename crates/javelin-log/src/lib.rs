//! The local save log of one Layer (docs/architecture/vcs.md sections 2 and 8;
//! docs/architecture/node-draft.md section 10 for the on-disk format).
//!
//! A Layer's truth is its base version plus this append-only log. The log is a folder of
//! segment files; each record is a checksummed frame, and a batch sent to the node carries the
//! same frames. Saves append without flushing (they survive a process crash); a checkpoint
//! does one full flush (it survives power loss). A torn tail found on open is cut at the last
//! good checksum. Reclaim drops superseded payload bytes, never records or hashes.
//!
//! This crate knows nothing of the machine layout, capture or the network: callers pass the
//! log's folder.
