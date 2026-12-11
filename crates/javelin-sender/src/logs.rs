use std::{io, path::PathBuf};

use javelin_model::{ContentId, LayerId, Position};

use crate::node::{Frame, PublishRequest, Settled};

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

    /// Records that the node holds the log through `through`. Never moves backwards: a
    /// lower position than the one recorded is ignored, so overlapping drainers are safe.
    fn record_acknowledged(&self, layer: LayerId, through: Position) -> io::Result<()>;

    /// The Layer's save lock file. Queue items are created and removed under it; it is
    /// never held across network I/O.
    fn save_lock(&self, layer: LayerId) -> PathBuf;

    /// The Layer restarted uncleanly while the node was unreachable (vcs.md section 10,
    /// "Offline-suffix resend"): its local log is the truth, and the next contact with the
    /// node resends its suffix after the last checkpoint both sides hold, as a rebase, instead
    /// of a plain upload. Default: never.
    fn resend_pending(&self, layer: LayerId) -> io::Result<bool> {
        let _ = layer;
        Ok(false)
    }

    /// The node's records after the shared checkpoint that the rebase is about to drop ("Local
    /// log wins"): never spliced into the Layer, kept as data and reported. Called, and durable,
    /// before the rebase is sent; called again with the same frames after a kill. Default: kept
    /// nowhere.
    fn keep_dropped(&self, layer: LayerId, frames: &[Frame]) -> io::Result<()> {
        let _ = (layer, frames);
        Ok(())
    }

    /// The rebase was applied: the node holds this log through `through`. Lifts the resend
    /// mark and sets the acknowledged position to exactly that (it may move backward).
    fn rebased(&self, layer: LayerId, through: Position) -> io::Result<()> {
        self.record_acknowledged(layer, through)
    }

    /// The node's answer to a Publish, recorded durably under the Layer's save lock before the
    /// queue item is removed or parked, so a kill in between is resolved again by action ID and
    /// recorded again, idempotently. Default: nothing recorded.
    fn publish_settled(
        &self,
        layer: LayerId,
        request: &PublishRequest,
        settled: &Settled,
    ) -> io::Result<()> {
        let _ = (layer, request, settled);
        Ok(())
    }
}
