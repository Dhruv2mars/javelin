use std::io;

use javelin_model::{ActionId, ErrorCode};

use crate::node::NodeError;

/// What the queue and sync APIs return. Each maps to one of the agent interface's stable codes.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] io::Error),
    /// A Publish from this Layer is sent and unresolved; nothing new was recorded.
    #[error("publish_in_flight: Publish {action} from this Layer is sent and unresolved{}", if *.sent { "" } else { " (frozen, not yet sent)" })]
    PublishInFlight { action: ActionId, sent: bool },
    /// The Layer's last Publish came back with a conflict; nothing else from it is published
    /// until the agent or owner acts.
    #[error("conflict: Publish {action} from this Layer has a conflict to settle first")]
    Conflicted { action: ActionId },
    /// A stored item failed its checksum.
    #[error("corrupt: {0}")]
    Corrupt(String),
    #[error("{0}")]
    Node(NodeError),
}

impl Error {
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::Io(_) => ErrorCode::Io,
            Self::PublishInFlight { .. } => ErrorCode::PublishInFlight,
            Self::Conflicted { .. } => ErrorCode::Conflict,
            Self::Corrupt(_) => ErrorCode::Corrupt,
            Self::Node(NodeError::Unreachable(_)) => ErrorCode::Offline,
            Self::Node(NodeError::Unauthorized(_)) => ErrorCode::Offline,
            Self::Node(NodeError::Refused { .. }) => ErrorCode::InvalidInput,
        }
    }
}
