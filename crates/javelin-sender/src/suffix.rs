//! The offline-suffix resend (vcs.md section 10; node-draft.md section 6): after an unclean
//! start with the node unreachable, the local log wins. On reconnect the device finds the last
//! checkpoint both sides hold, sends its whole surviving suffix after it, and seals; the node
//! moves its own records after that checkpoint into a stash record, never into the Layer.

use std::io;

use javelin_model::{ActionId, ContentId, DeviceId, LayerId, Position};

use crate::{
    drain::SendError,
    logs::LayerLogs,
    node::{CheckpointMark, Node, NodeError, Seal, SealOutcome, SuffixUpload},
};

/// The latest checkpoint at the same position with the same state hash on both sides; zero
/// (the Layer's start) when they share none.
pub fn last_shared_checkpoint(local: &[CheckpointMark], node: &[CheckpointMark]) -> Position {
    local
        .iter()
        .filter(|mark| node.contains(mark))
        .map(|mark| mark.position)
        .max()
        .unwrap_or(Position::ZERO)
}

/// Names a whole suffix by its frame hashes, in order.
pub fn suffix_hash(frame_hashes: &[ContentId]) -> ContentId {
    let mut bytes = Vec::with_capacity(frame_hashes.len() * 32);
    frame_hashes
        .iter()
        .for_each(|hash| bytes.extend_from_slice(hash.as_bytes()));
    ContentId::of(&bytes)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SuffixOutcome {
    /// The local suffix is the Layer's tail on the node; `stashed` node records went to its
    /// stash record.
    Sealed {
        checkpoint: Position,
        tail: Position,
        stashed: u64,
    },
    /// `recovery_tail_moved`: the node's tail changed during the exchange; start it again.
    TailMoved,
}

/// Runs the exchange for one Layer. The caller has marked the Layer recovering, so nothing
/// else sends for it meanwhile.
pub fn resend_offline_suffix(
    node: &dyn Node,
    logs: &dyn LayerLogs,
    device: DeviceId,
    layer: LayerId,
    max_batch: usize,
) -> Result<SuffixOutcome, NodeError> {
    let io = |error: io::Error| NodeError::refused("io_error", error);
    let run = || -> Result<SuffixOutcome, SendError> {
        let checkpoint =
            last_shared_checkpoint(&logs.checkpoints(layer)?, &node.checkpoints(layer)?);
        let expected_tail = node.layer_tail(layer)?;
        let recovery = ActionId::generate().map_err(io::Error::other)?;
        let mut after = checkpoint;
        let mut hashes = Vec::new();
        loop {
            let frames = logs.read_frames(layer, after, max_batch.max(1))?;
            let Some(last) = frames.last() else {
                break;
            };
            after = last.position;
            hashes.extend(frames.iter().map(|frame| frame.hash));
            node.upload_suffix(&SuffixUpload {
                recovery,
                device,
                layer,
                checkpoint,
                frames,
            })?;
        }
        let seal = Seal {
            recovery,
            device,
            layer,
            checkpoint,
            expected_tail,
            last: after,
            suffix_hash: suffix_hash(&hashes),
        };
        match node.seal_suffix(&seal)? {
            SealOutcome::Sealed { tail, stashed } => {
                logs.record_acknowledged(layer, tail)?;
                Ok(SuffixOutcome::Sealed {
                    checkpoint,
                    tail,
                    stashed,
                })
            }
            SealOutcome::TailMoved { .. } => Ok(SuffixOutcome::TailMoved),
        }
    };
    run().map_err(|error| match error {
        SendError::Node(error) => error,
        SendError::Io(error) => io(error),
    })
}
