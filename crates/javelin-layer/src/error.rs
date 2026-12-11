use std::io;

use javelin_model::ErrorCode;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Machine(#[from] javelin_machine::Error),
    #[error(transparent)]
    Capture(#[from] javelin_capture::Error),
    #[error(transparent)]
    Log(#[from] javelin_log::Error),
    /// The Layer can't do this in its current shape (hibernated, lazy, recovering).
    #[error("{detail}")]
    Refused { code: ErrorCode, detail: String },
    /// A Publish the client's checks refused before any snapshot was taken, naming the paths
    /// (held paths, paths still being written, a conflict's list).
    #[error("{code}: {detail}")]
    Blocked {
        code: ErrorCode,
        detail: String,
        paths: Vec<javelin_model::RepoPath>,
    },
    /// The queue refused (`publish_in_flight`, a conflict to settle first, a damaged item).
    #[error(transparent)]
    Sender(javelin_sender::Error),
}

impl Error {
    /// The agent-interface code this error answers with (vcs.md section 11).
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Io(error) if error.kind() == io::ErrorKind::StorageFull => ErrorCode::DiskFull,
            Self::Io(error) if error.kind() == io::ErrorKind::NotFound => ErrorCode::NotFound,
            Self::Io(error) if error.kind() == io::ErrorKind::Unsupported => ErrorCode::Unsupported,
            Self::Io(_) => ErrorCode::Io,
            Self::Machine(error) => error.code(),
            Self::Capture(error) => error.code(),
            Self::Log(error) => error.code(),
            Self::Refused { code, .. } | Self::Blocked { code, .. } => *code,
            Self::Sender(error) => error.code(),
        }
    }

    pub(crate) fn refused(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self::Refused {
            code,
            detail: detail.into(),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// A log error as the I/O error capture's sink trait carries; an I/O error stays itself.
pub(crate) fn log_io(error: javelin_log::Error) -> io::Error {
    match error {
        javelin_log::Error::Io(error) => error,
        javelin_log::Error::NotFound(what) => io::Error::new(io::ErrorKind::NotFound, what),
        other => io::Error::other(other),
    }
}

/// A machine error as an I/O error, for the machine's callbacks.
pub(crate) fn machine_io(error: javelin_machine::Error) -> io::Error {
    match error {
        javelin_machine::Error::Io(error) => error,
        other => io::Error::other(other),
    }
}
