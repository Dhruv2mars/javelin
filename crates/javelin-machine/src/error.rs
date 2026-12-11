use std::{fmt, io, path::PathBuf};

use javelin_model::{ErrorCode, LayerId};

pub type Result<T> = std::result::Result<T, Error>;

/// Every failure this crate returns. Each maps to one stable agent-interface code
/// ([`Error::code`]), so callers never parse messages.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An admission can't fit and the pressure order freed too little. `close` names the
    /// Layers whose closing would free enough, largest first.
    #[error("budget_exceeded: {needed} entries needed, {available} available; close {}", LayerList(.close))]
    BudgetExceeded {
        needed: u64,
        available: u64,
        close: Vec<LayerId>,
    },
    /// The Javelin volume is at its reserve.
    #[error("disk_full: {free} bytes free on the Javelin volume, reserve is {reserve}")]
    DiskFull { free: u64, reserve: u64 },
    /// The volume marker is missing or names another device: the Javelin volume is not
    /// mounted where it was, and writing would land on the bare folder underneath.
    #[error("the Javelin volume is not mounted at {}: {reason}; run `javelin doctor`", .root.display())]
    VolumeMissing { root: PathBuf, reason: String },
    /// This volume or platform can't do what was asked.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Stored bytes failed their check.
    #[error("corrupt: {0}")]
    Corrupt(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error("busy: {0}")]
    Busy(String),
    #[error("io_error: {0}")]
    Io(#[from] io::Error),
}

impl Error {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::BudgetExceeded { .. } => ErrorCode::BudgetExceeded,
            Self::DiskFull { .. } => ErrorCode::DiskFull,
            // No code names a missing mount; the volume is unusable, which is an I/O failure.
            Self::VolumeMissing { .. } | Self::Io(_) => ErrorCode::Io,
            Self::Unsupported(_) => ErrorCode::Unsupported,
            Self::Corrupt(_) => ErrorCode::Corrupt,
            Self::NotFound(_) => ErrorCode::NotFound,
            Self::Invalid(_) => ErrorCode::InvalidInput,
            Self::Busy(_) => ErrorCode::Busy,
        }
    }
}

impl From<javelin_model::Error> for Error {
    fn from(error: javelin_model::Error) -> Self {
        match error {
            javelin_model::Error::Invalid(message) => Self::Invalid(message),
            mismatch @ javelin_model::Error::HashMismatch { .. } => {
                Self::Corrupt(mismatch.to_string())
            }
            javelin_model::Error::NotFound(message) => Self::NotFound(message),
            javelin_model::Error::Corrupt(message) => Self::Corrupt(message),
            javelin_model::Error::Store(message) => Self::Io(io::Error::other(message)),
        }
    }
}

struct LayerList<'a>(&'a [LayerId]);

impl fmt::Display for LayerList<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            return f.write_str("nothing (no Layer holds enough)");
        }
        for (i, id) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{id}")?;
        }
        Ok(())
    }
}
