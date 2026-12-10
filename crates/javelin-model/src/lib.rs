//! Javelin's core model (docs/architecture/vcs.md, section 2): how content, folders, versions
//! and changes are named. Everything here is pure: no filesystem, clock or network, so the
//! machine and the node compute identical IDs from identical bytes.
//!
//! - [`ContentId`]: the SHA-256 of a file's bytes.
//! - [`RepoPath`], [`Mode`]: a path inside a repo and what kind of entry it names.
//! - [`LayerId`], [`ActionId`], [`DeviceId`]: random 128-bit IDs the client generates.
//! - [`Position`]: a record's place in a Layer's save log.
//! - [`ErrorCode`]: the stable codes every command answers with (section 11).
//! - [`Chunker`], [`ContentLayout`]: content-defined chunking of large files.
//! - [`Tree`], [`NodeStore`], [`Node`]: prolly-tree folders named by [`NodeId`].
//! - [`ChangeList`]: what a Publish sends and a version records (section 9).
//! - [`VersionRecord`]: a version, its hash ([`VersionHash`]) and chain checks.

mod change;
mod chunk;
mod code;
mod id;
mod path;
mod store;
mod tree;
mod version;
mod wire;

pub use change::{Change, ChangeList};
pub use chunk::{
    AVG_CHUNK, CHUNK_THRESHOLD, ChunkEntry, ChunkList, ChunkRef, Chunked, Chunker, ContentLayout,
    ContentVerifier, GEAR, GEAR_SEED, MAX_CHUNK, MIN_CHUNK,
};
pub use store::{MemoryStore, NodeStore};
pub use tree::{
    Entry, FileState, MAX_LEVEL, MAX_NODE, NODE_FORCE, NODE_TARGET, Node, Tree, empty_root,
};
pub use version::{CheckStatus, MAX_PUBLISHER, NewVersion, Publisher, VersionRecord, verify_chain};

pub use code::ErrorCode;
pub use id::{
    ActionId, ContentId, DeviceId, LayerId, NodeId, Position, SessionRecordId, VersionHash,
};
pub use path::{MAX_DEPTH, MAX_PATH, Mode, RepoPath};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error, Clone, Eq, PartialEq)]
pub enum Error {
    /// A value that cannot be what it claims to be: a malformed ID, path or record.
    #[error("invalid input: {0}")]
    Invalid(String),
    /// Bytes whose hash is not the ID they were read by.
    #[error("content {expected} failed its hash check: the bytes hash to {actual}")]
    HashMismatch {
        expected: ContentId,
        actual: ContentId,
    },
    /// A referenced node, chunk or record is not in the store that was asked.
    #[error("not found: {0}")]
    NotFound(String),
    /// Stored or received data is not what its ID or its predecessor says it is: a node whose
    /// bytes fail their hash, a tampered version chain, a root that does not derive.
    #[error("corrupt: {0}")]
    Corrupt(String),
    /// A store behind a model trait failed for a reason outside the model, such as I/O.
    #[error("store failed: {0}")]
    Store(String),
}

impl Error {
    /// The agent-interface code this error answers with.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Invalid(_) => ErrorCode::InvalidInput,
            Self::HashMismatch { .. } | Self::Corrupt(_) => ErrorCode::Corrupt,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Store(_) => ErrorCode::Io,
        }
    }
}
