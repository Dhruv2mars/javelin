//! Segment metadata: the header every segment starts with and the footer that seals it.

use javelin_model::{ContentId, Position};

use super::{FORMAT_VERSION, FRAME_OVERHEAD, Fields, crc};

pub(crate) const SEGMENT_MAGIC: [u8; 8] = *b"JVLOGSEG";
pub(crate) const SEGMENT_HEADER: usize = 24;
pub(crate) const SEAL_MAGIC: [u8; 8] = *b"JVLSEAL1";
pub(crate) const TRAILER: usize = 16;

/// A segment's header. §part§ tells apart segments that start at the same position: a large
/// save's chunk frames can fill segments that hold no record of their own.
pub(crate) fn segment_header(first: Position, part: u16) -> [u8; SEGMENT_HEADER] {
    let mut header = [0; SEGMENT_HEADER];
    header[..8].copy_from_slice(&SEGMENT_MAGIC);
    header[8..10].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    header[10..12].copy_from_slice(&part.to_le_bytes());
    header[12..20].copy_from_slice(&first.get().to_le_bytes());
    let sum = crc(&header[..20]);
    header[20..].copy_from_slice(&sum.to_le_bytes());
    header
}

/// The first position and part a segment header names, if it is whole and of this version.
pub(crate) fn parse_segment_header(bytes: &[u8]) -> Option<(Position, u16)> {
    let bytes = bytes.get(..SEGMENT_HEADER)?;
    if bytes[..8] != SEGMENT_MAGIC
        || bytes[8..10] != FORMAT_VERSION.to_le_bytes()
        || crc(&bytes[..20]).to_le_bytes() != bytes[20..24]
    {
        return None;
    }
    let part = u16::from_le_bytes(bytes[10..12].try_into().ok()?);
    Some((
        Position(u64::from_le_bytes(bytes[12..20].try_into().ok()?)),
        part,
    ))
}

/// A sealed segment's footer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Footer {
    pub first: Position,
    /// `first - 1` for a segment with no records.
    pub last: Position,
    /// The latest checkpoint in the log up to this segment's end, and the latest one with
    /// capture complete (0: none), so status never walks back more than one footer.
    pub last_checkpoint: Position,
    pub last_complete: Position,
    /// The byte offset of every record, in position order.
    pub offsets: Vec<u32>,
    /// The byte offset and ID of every chunk frame.
    pub chunks: Vec<(u32, ContentId)>,
    /// CRC32C of every byte before the footer.
    pub segment_crc: u32,
    /// Where the footer starts: the end of the frames.
    pub start: u64,
}

/// The fixed start of a footer body: first, last, last checkpoint, last complete checkpoint.
pub(crate) const FOOTER_SUMMARY: usize = 32;

pub(crate) const fn footer_len(records: usize, chunks: usize) -> usize {
    FOOTER_SUMMARY + 4 + 4 * records + 4 + 36 * chunks + 4 + TRAILER
}

pub(crate) fn encode_footer(footer: &Footer) -> Vec<u8> {
    let mut body = Vec::with_capacity(footer_len(footer.offsets.len(), footer.chunks.len()));
    for value in [
        footer.first.get(),
        footer.last.get(),
        footer.last_checkpoint.get(),
        footer.last_complete.get(),
    ] {
        body.extend_from_slice(&value.to_le_bytes());
    }
    body.extend_from_slice(&(footer.offsets.len() as u32).to_le_bytes());
    for offset in &footer.offsets {
        body.extend_from_slice(&offset.to_le_bytes());
    }
    body.extend_from_slice(&(footer.chunks.len() as u32).to_le_bytes());
    for (offset, id) in &footer.chunks {
        body.extend_from_slice(&offset.to_le_bytes());
        body.extend_from_slice(id.as_bytes());
    }
    body.extend_from_slice(&footer.segment_crc.to_le_bytes());
    let body_len = body.len() as u32;
    let body_crc = crc(&body);
    body.extend_from_slice(&body_len.to_le_bytes());
    body.extend_from_slice(&body_crc.to_le_bytes());
    body.extend_from_slice(&SEAL_MAGIC);
    body
}

/// Reads a trailer: where the footer body starts, its length and checksum.
pub(crate) fn parse_trailer(trailer: &[u8], file_len: u64) -> Option<(u64, usize, u32)> {
    if trailer.len() != TRAILER || trailer[8..] != SEAL_MAGIC {
        return None;
    }
    let body_len = u64::from(u32::from_le_bytes(trailer[..4].try_into().ok()?));
    let body_crc = u32::from_le_bytes(trailer[4..8].try_into().ok()?);
    let start = file_len.checked_sub(TRAILER as u64 + body_len)?;
    if start < SEGMENT_HEADER as u64 || body_len < (FOOTER_SUMMARY + 12) as u64 {
        return None;
    }
    Some((start, body_len as usize, body_crc))
}

pub(crate) fn decode_footer(body: &[u8], body_crc: u32, start: u64) -> Option<Footer> {
    if crc(body) != body_crc {
        return None;
    }
    let mut r = Fields { bytes: body };
    let first = Position(r.u64().ok()?);
    let last = Position(r.u64().ok()?);
    let last_checkpoint = Position(r.u64().ok()?);
    let last_complete = Position(r.u64().ok()?);
    let count = r.u32().ok()? as usize;
    if first == Position::ZERO
        || last.get().checked_add(1)? < first.get()
        || (last.get() + 1 - first.get()) != count as u64
        || count > r.bytes.len() / 4
    {
        return None;
    }
    let mut offsets = Vec::with_capacity(count);
    let mut floor = SEGMENT_HEADER as u64;
    for _ in 0..count {
        let offset = u64::from(r.u32().ok()?);
        if offset < floor || offset + FRAME_OVERHEAD as u64 > start {
            return None;
        }
        floor = offset + FRAME_OVERHEAD as u64;
        offsets.push(offset as u32);
    }
    let chunk_count = r.u32().ok()? as usize;
    if chunk_count > r.bytes.len() / 36 {
        return None;
    }
    let mut chunks = Vec::with_capacity(chunk_count);
    for _ in 0..chunk_count {
        let offset = u64::from(r.u32().ok()?);
        if offset < SEGMENT_HEADER as u64 || offset + FRAME_OVERHEAD as u64 > start {
            return None;
        }
        chunks.push((offset as u32, r.id().ok()?));
    }
    let segment_crc = r.u32().ok()?;
    r.done().ok()?;
    Some(Footer {
        first,
        last,
        last_checkpoint,
        last_complete,
        offsets,
        chunks,
        segment_crc,
        start,
    })
}

/// A footer's summary: (first, last, last checkpoint, last complete checkpoint).
pub(crate) fn decode_summary(bytes: &[u8]) -> Option<[Position; 4]> {
    let bytes = bytes.get(..FOOTER_SUMMARY)?;
    let mut out = [Position::ZERO; 4];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = Position(u64::from_le_bytes(bytes[i * 8..i * 8 + 8].try_into().ok()?));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn footers_and_headers_round_trip_and_refuse_damage() {
        let footer = Footer {
            first: Position(10),
            last: Position(12),
            last_checkpoint: Position(11),
            last_complete: Position(8),
            offsets: vec![24, 60, 100],
            chunks: vec![(42, ContentId::of(b"c"))],
            segment_crc: 0xDEAD_BEEF,
            start: 140,
        };
        let bytes = encode_footer(&footer);
        assert_eq!(bytes.len(), footer_len(3, 1));
        let file_len = footer.start + bytes.len() as u64;
        let (start, body_len, body_crc) =
            parse_trailer(&bytes[bytes.len() - TRAILER..], file_len).unwrap();
        assert_eq!(start, 140);
        let body = &bytes[..body_len];
        assert_eq!(decode_footer(body, body_crc, start), Some(footer.clone()));
        let mut bad = body.to_vec();
        bad[3] ^= 1;
        assert_eq!(decode_footer(&bad, body_crc, start), None);

        let header = segment_header(Position(77), 2);
        assert_eq!(parse_segment_header(&header), Some((Position(77), 2)));
        let mut bad = header;
        bad[13] ^= 1;
        assert_eq!(parse_segment_header(&bad), None);
    }
}
