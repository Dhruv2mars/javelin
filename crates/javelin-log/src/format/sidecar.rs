//! The small files beside the segments: the tail hint, the uploaded position and the reclaim
//! intent.

use javelin_model::Position;

use super::crc;

const HINT_MAGIC: [u8; 8] = *b"JVLHINT1";
pub(crate) const HINT_LEN: usize = 52;
const UPLOADED_MAGIC: [u8; 8] = *b"JVLUPLD1";
pub(crate) const UPLOADED_LEN: usize = 28;
const INTENT_MAGIC: [u8; 8] = *b"JVLRCLM1";

/// Where the writer last checkpointed, so an open scans only what came after.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Hint {
    pub segment: Position,
    pub part: u16,
    pub offset: u64,
    pub position: Position,
    pub last_complete: Position,
    /// Chunk frames in the segment before `offset`.
    pub chunks_before: u32,
}

pub(crate) fn encode_hint(hint: &Hint) -> [u8; HINT_LEN] {
    let mut bytes = [0; HINT_LEN];
    bytes[..8].copy_from_slice(&HINT_MAGIC);
    bytes[8..16].copy_from_slice(&hint.segment.get().to_le_bytes());
    bytes[16..24].copy_from_slice(&hint.offset.to_le_bytes());
    bytes[24..32].copy_from_slice(&hint.position.get().to_le_bytes());
    bytes[32..40].copy_from_slice(&hint.last_complete.get().to_le_bytes());
    bytes[40..44].copy_from_slice(&hint.chunks_before.to_le_bytes());
    bytes[44..46].copy_from_slice(&hint.part.to_le_bytes());
    let sum = crc(&bytes[..48]);
    bytes[48..].copy_from_slice(&sum.to_le_bytes());
    bytes
}

pub(crate) fn decode_hint(bytes: &[u8]) -> Option<Hint> {
    let bytes = bytes.get(..HINT_LEN)?;
    if bytes[..8] != HINT_MAGIC
        || bytes[46..48] != [0, 0]
        || crc(&bytes[..48]).to_le_bytes() != bytes[48..52]
    {
        return None;
    }
    let u64_at = |i: usize| bytes[i..i + 8].try_into().map(u64::from_le_bytes);
    Some(Hint {
        segment: Position(u64_at(8).ok()?),
        part: u16::from_le_bytes(bytes[44..46].try_into().ok()?),
        offset: u64_at(16).ok()?,
        position: Position(u64_at(24).ok()?),
        last_complete: Position(u64_at(32).ok()?),
        chunks_before: u32::from_le_bytes(bytes[40..44].try_into().ok()?),
    })
}

/// The uploaded sidecar.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Uploaded {
    /// The position the node acknowledged.
    pub acked: Position,
    /// Set when power loss left the log shorter than `acked`: positions past this one were
    /// written again after the acknowledgement, so they count as acknowledged only once the
    /// caller has reconciled with the node.
    pub trusted_through: Option<Position>,
}

impl Uploaded {
    /// The acknowledged position the log may rely on.
    pub(crate) fn trusted(&self) -> Position {
        self.trusted_through
            .map_or(self.acked, |through| self.acked.min(through))
    }
}

pub(crate) fn encode_uploaded(uploaded: &Uploaded) -> [u8; UPLOADED_LEN] {
    let mut bytes = [0; UPLOADED_LEN];
    bytes[..8].copy_from_slice(&UPLOADED_MAGIC);
    bytes[8..16].copy_from_slice(&uploaded.acked.get().to_le_bytes());
    let through = uploaded.trusted_through.map_or(u64::MAX, Position::get);
    bytes[16..24].copy_from_slice(&through.to_le_bytes());
    let sum = crc(&bytes[..24]);
    bytes[24..].copy_from_slice(&sum.to_le_bytes());
    bytes
}

pub(crate) fn decode_uploaded(bytes: &[u8]) -> Option<Uploaded> {
    if bytes.len() != UPLOADED_LEN
        || bytes[..8] != UPLOADED_MAGIC
        || crc(&bytes[..24]).to_le_bytes() != bytes[24..]
    {
        return None;
    }
    let through = u64::from_le_bytes(bytes[16..24].try_into().ok()?);
    Some(Uploaded {
        acked: Position(u64::from_le_bytes(bytes[8..16].try_into().ok()?)),
        trusted_through: (through != u64::MAX).then_some(Position(through)),
    })
}

pub(crate) fn encode_intent(segments: &[Position]) -> Vec<u8> {
    let mut bytes = INTENT_MAGIC.to_vec();
    bytes.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    for first in segments {
        bytes.extend_from_slice(&first.get().to_le_bytes());
    }
    let sum = crc(&bytes);
    bytes.extend_from_slice(&sum.to_le_bytes());
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecars_round_trip_and_refuse_damage() {
        let hint = Hint {
            segment: Position(1),
            part: 3,
            offset: 99,
            position: Position(5),
            last_complete: Position(3),
            chunks_before: 2,
        };
        assert_eq!(decode_hint(&encode_hint(&hint)), Some(hint));
        for uploaded in [
            Uploaded {
                acked: Position(42),
                trusted_through: None,
            },
            Uploaded {
                acked: Position(42),
                trusted_through: Some(Position(40)),
            },
        ] {
            assert_eq!(decode_uploaded(&encode_uploaded(&uploaded)), Some(uploaded));
            let mut bad = encode_uploaded(&uploaded);
            bad[9] ^= 1;
            assert_eq!(decode_uploaded(&bad), None);
        }
    }
}
