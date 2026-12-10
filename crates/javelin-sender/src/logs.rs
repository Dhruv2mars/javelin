use std::{io, path::PathBuf};

use javelin_model::{ContentId, LayerId, Position};

use crate::node::{CheckpointMark, Frame};

/// A Layer log's two positions the sender works between.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LogPositions {
    /// The last record appended.
    pub tail: Position,
    /// The last record the node acknowledged.
    pub acknowledged: Position,
}

/// How the sender and sync reach the machine's Layer logs. The save log crate implements it;
/// the logs themselves are the queue, so the sender keeps nothing of its own.
pub trait LayerLogs: Send + Sync {
    /// Every Layer whose log is ahead of its acknowledged position (the login-time repair).
    fn unsent_layers(&self) -> io::Result<Vec<LayerId>>;

    /// `None` once the Layer is gone.
    fn positions(&self, layer: LayerId) -> io::Result<Option<LogPositions>>;

    /// Raw record frames after `after`, in order, totalling at most `max_bytes`, except that
    /// a first frame larger than that is still returned alone.
    fn read_frames(
        &self,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> io::Result<Vec<Frame>>;

    /// A chunk a record names, from the machine's content store.
    fn chunk(&self, id: ContentId) -> io::Result<Vec<u8>>;

    /// The checkpoints in the local log, oldest first.
    fn checkpoints(&self, layer: LayerId) -> io::Result<Vec<CheckpointMark>>;

    /// Records that the node holds the log through `through`. Never moves backwards: a
    /// lower position than the one recorded is ignored, so overlapping drainers are safe.
    fn record_acknowledged(&self, layer: LayerId, through: Position) -> io::Result<()>;

    /// The Layer's save lock file. Queue items are created and removed under it; it is
    /// never held across network I/O.
    fn save_lock(&self, layer: LayerId) -> PathBuf;
}
