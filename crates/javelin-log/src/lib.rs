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
//!
//! - [`Log`]: the writer. [`Log::append`], [`Log::checkpoint`], [`Log::reclaim`].
//! - [`LogReader`]: a reader in another process (the sender), which never writes.
//! - [`set_uploaded`], [`uploaded`], [`reconcile_uploaded`], [`positions`]: the uploaded
//!   sidecar and cheap status.
//! - [`Record`], [`decode_frame`]: the frame codec, shared with the node.
//!
//! # The folder
//!
//! | Name | What |
//! |---|---|
//! | `seg-<first position, 20 digits>.jlog` | a segment: records from that position on |
//! | `writer.lock` | the writer's lock; never deleted |
//! | `tail.hint` | the last flushed checkpoint, so an open scans only what follows it |
//! | `uploaded`, `uploaded.lock` | the position the node acknowledged, and how far it is trusted |
//! | `reclaim.intent`, `*.jlog.new` | an unfinished reclaim (removed by the next writer open) |
//! | `cut/` | bytes a writer cut from a torn tail, and segments set aside, kept for doctor |
//!
//! # Format version 1
//!
//! All integers are little-endian. CRC32C is the Castagnoli CRC.
//!
//! **Frame** (every record, and every chunk of a large file):
//!
//! | Offset | Size | Field |
//! |---|---|---|
//! | 0 | 1 | magic `0xA1` (the byte also names format version 1) |
//! | 1 | 1 | type |
//! | 2 | 4 | payload length *n* (at most 8 MiB minus 18, so a frame fits in a batch) |
//! | 6 | 8 | position |
//! | 14 | *n* | payload |
//! | 14 + *n* | 4 | CRC32C of bytes 0 to 14 + *n* |
//!
//! **Types and payloads.** A path is `u16 length` + UTF-8; a content ID is 32 bytes.
//!
//! | Type | Name | Payload |
//! |---|---|---|
//! | `0x01` | save | path, `u8` mode, content ID, `u64` size, `u8` body kind, body |
//! | `0x02` | delete | path |
//! | `0x03` | mode change | path, `u8` mode |
//! | `0x04` | checkpoint | `u8` capture complete (0 or 1), 32-byte Layer state hash |
//! | `0x05` | session-record chunk | `u16` length + session name, `u64` sequence, `u32` count + `u64` linked save positions, transcript bytes |
//! | `0x06` | hold | path, `u8` mode, content ID, `u64` size (decoded, never written; see below) |
//! | `0x07` | release | as save |
//! | `0x08` | Layer generation | `u64` |
//! | `0x10` | chunk | content ID of the chunk, its bytes |
//!
//! Save body kinds: `0` inline (the remaining bytes, exactly *size* of them); `1` elsewhere (a
//! pointer: the content is held elsewhere on the machine, named by the content ID); `2` chunk
//! list (`u32` count, then per chunk its content ID, `u32` length and `u8` flag, 1 when the
//! chunk's bytes are in this log); `0x80` inline, reclaimed (no bytes); `0x82` chunk list,
//! reclaimed (the list stays, its chunk frames may be gone).
//!
//! **Positions** start at 1 and rise by one per record, across segments. A chunk frame is not
//! a record: it carries the position of the save that follows it and is written before that
//! save, so content always lands before anything points to it. A large file's new chunks
//! live in the Layer's own log this way (the spec: "a log segment holding its save records
//! and new bytes"), so the Layer can be rebuilt offline; each chunk is stored once per log,
//! and a later save that reuses it names it without writing it again. The sender reads
//! record frames for batches and chunk bytes separately, since chunks go to the node per hash.
//!
//! **Segment** (up to 64 MiB): a 24-byte header (`"JVLOGSEG"`, `u16` format version, `u16`
//! zero, `u64` first position, CRC32C of the 20 bytes before it), then frames, then, once
//! sealed, a footer:
//!
//! | Field | |
//! |---|---|
//! | `u64` ×4 | first and last position; the log's last checkpoint and last capture-complete checkpoint up to here (0: none) |
//! | `u32` count, `u32` × count | byte offset of every record |
//! | `u32` count, (`u32` offset, content ID) × count | every chunk frame |
//! | `u32` | CRC32C of every byte of the segment before the footer |
//! | `u32`, `u32`, 8 bytes | trailer: footer body length, CRC32C of the body, `"JVLSEAL1"` |
//!
//! # Durability
//!
//! - An append is one positional write; once it returns, the record survives a process kill.
//! - A checkpoint appends its record and fully flushes the open segment (`F_FULLFSYNC` on
//!   macOS, `fsync` elsewhere): every record through it survives power loss. It counts as
//!   checkpointed only once that flush has returned; the tail hint, written after it, is how a
//!   later open or a reader knows. A checkpoint an open finds past the hint (its writer may
//!   have died inside the flush) reads as saved until the next flush of the segment covers it.
//! - Sealing a segment flushes it, and starting the next flushes the folder, once per
//!   segment. So every segment but the last is durable: damage there is reported as
//!   corruption, never cut. A segment a killed writer made may lack a durable folder entry, so
//!   the first checkpoint in a segment with no flushed checkpoint also flushes the folder.
//!   An open never flushes; a steady-state checkpoint is one flush.
//! - Only the last segment can have a torn tail, and only after its last flushed checkpoint:
//!   damage at or before it, or a damaged header on a segment holding records, is corruption.
//!   A writer's open cuts the tail at the last whole record, keeping the cut bytes in `cut/`.
//!   A reader's open never changes anything; it reads up to the last whole record, opening
//!   every segment oldest first so a concurrent reclaim can't split a save from its chunks.
//! - The uploaded sidecar can outlive records power loss took. A writer's open caps the
//!   trusted acknowledgement at the surviving tail until [`reconcile_uploaded`].
//! - Reclaim flushes the tail before it drops a payload a later record supersedes.
//!
//! # Holds
//!
//! The locked spec gives a held save no log position: its bytes go to the Layer's stash, and
//! release appends the save at a new position. So [`Append`] has no hold, and
//! [`Append::Release`] writes a release record, which is a save in every respect. The codec
//! still knows the draft's hold type so the wire vocabulary stays whole.

mod disk;
mod format;
mod log;
mod read;
mod reader;
mod reclaim;
#[cfg(test)]
mod sim;
mod store;
#[cfg(test)]
mod tests;
mod uploaded;

use std::{io, path::PathBuf};

use javelin_model::{ErrorCode, Position};

pub use format::{
    Body, Checkpoint, ChunkRef, FORMAT_VERSION, FRAME_MAGIC, FRAME_OVERHEAD, Hold, Kind, MAX_FRAME,
    MAX_PAYLOAD, Record, Save, SessionChunk, StateHash, decode_frame,
};
pub use log::{Append, Data, Log, NewChunk, NewSave, Options};
pub use read::{ContentRead, LayerState, PathState, Positions, RawFrame, RawFrames, VerifyReport};
pub use reader::{LogReader, positions};
pub use reclaim::ReclaimReport;
pub use store::Records;
pub use uploaded::{reconcile_uploaded, set_uploaded, uploaded};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Another writer holds this log's folder.
    #[error("another writer has the log at {}", .0.display())]
    Busy(PathBuf),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// Bytes that failed a checksum or hash where they cannot be a torn tail.
    #[error("corrupt log: {0}")]
    Corrupt(String),
    /// A write failed earlier; this writer may no longer match the disk. Reopen the log.
    #[error("the log writer stopped after a failed write; reopen the log")]
    Broken,
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl Error {
    /// The agent-interface code for this error (vcs.md section 11).
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Busy(_) => ErrorCode::Busy,
            Self::Invalid(_) => ErrorCode::InvalidInput,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Corrupt(_) => ErrorCode::Corrupt,
            Self::Io(error) if error.kind() == io::ErrorKind::StorageFull => ErrorCode::DiskFull,
            Self::Broken | Self::Io(_) => ErrorCode::Io,
        }
    }
}

/// What a writer's open repaired.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OpenReport {
    /// A torn tail that was cut.
    pub cut: Option<Cut>,
    /// Last segments whose header never landed, removed (when empty) or moved to `cut/`.
    pub set_aside: Vec<PathBuf>,
    /// A reclaim was interrupted; its unfinished copies were removed. Each segment is whole,
    /// as it was before the reclaim or as rewritten.
    pub interrupted_reclaim: bool,
    /// The node acknowledged the log through this position, past what survived here (power
    /// loss took records the node had acknowledged). Positions after the surviving tail count
    /// as unacknowledged, for reclaim and status, until the caller reconciles with the node
    /// and calls [`reconcile_uploaded`]. Reported by every open until then.
    pub uploaded_beyond_tail: Option<Position>,
}

/// A torn tail cut from the last segment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cut {
    /// The last record kept.
    pub kept_through: Position,
    pub segment: PathBuf,
    /// Where the cut started in that segment, and how many bytes it removed.
    pub offset: u64,
    pub bytes: u64,
    pub reason: String,
    /// The removed bytes, kept for doctor.
    pub saved_to: PathBuf,
}
