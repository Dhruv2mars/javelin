//! Javelin's core model (docs/architecture/vcs.md, section 2): how content, folders, versions
//! and changes are named. Everything here is pure: no filesystem, clock or network, so the
//! machine and the node compute identical IDs from identical bytes.
//!
//! - [`ContentId`]: the SHA-256 of a file's bytes.
//! - [`RepoPath`], [`Mode`]: a path inside a repo and what kind of entry it names.
//! - [`LayerId`], [`ActionId`], [`DeviceId`]: random 128-bit IDs the client generates.
//! - [`Position`]: a record's place in a Layer's save log.
//! - [`ErrorCode`]: the stable codes every command answers with (section 11).

mod code;
mod id;
mod path;

pub use code::ErrorCode;
pub use id::{ActionId, ContentId, DeviceId, LayerId, Position};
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
}
