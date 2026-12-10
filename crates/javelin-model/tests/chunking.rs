//! Content-defined chunking: deterministic, split-independent, local to edits, within bounds,
//! and checkable by a verifier that accepts only the canonical chunk list.

mod common;

use std::collections::HashSet;

use common::Rng;
use javelin_model::{
    AVG_CHUNK, CHUNK_THRESHOLD, ChunkEntry, ChunkList, ChunkRef, Chunker, ContentId, ContentLayout,
    Error, GEAR, MAX_CHUNK, MIN_CHUNK,
};

const MIB: usize = 1024 * 1024;

/// Chunks `bytes` fed in pieces of the given sizes (cycled), checking that the reported refs
/// tile the file and agree with the final layout.
fn chunk_in_pieces(bytes: &[u8], sizes: &[usize]) -> ContentLayout {
    let mut chunker = Chunker::new();
    let mut refs: Vec<ChunkRef> = Vec::new();
    let mut at = 0;
    for &size in sizes.iter().cycle() {
        if at == bytes.len() {
            break;
        }
        let end = (at + size).min(bytes.len());
        refs.extend(chunker.update(&bytes[at..end]));
        at = end;
    }
    let done = chunker.finish();
    refs.extend(done.last);
    if let ContentLayout::Chunked(list) = &done.layout {
        let listed: Vec<ChunkEntry> = refs
            .iter()
            .map(|r| ChunkEntry {
                id: r.id,
                len: r.len,
            })
            .collect();
        assert_eq!(listed, list.chunks());
        let mut offset = 0;
        for r in &refs {
            assert_eq!(r.offset, offset);
            let start = r.offset as usize;
            assert_eq!(ContentId::of(&bytes[start..start + r.len as usize]), r.id);
            offset += u64::from(r.len);
        }
        assert_eq!(offset, bytes.len() as u64);
    } else {
        assert!(refs.is_empty(), "a file stored whole reports no chunks");
    }
    assert_eq!(done.layout.id(), ContentId::of(bytes));
    assert_eq!(done.layout.size(), bytes.len() as u64);
    done.layout
}

fn chunk(bytes: &[u8]) -> ContentLayout {
    chunk_in_pieces(bytes, &[bytes.len().max(1)])
}

fn chunks(layout: &ContentLayout) -> &[ChunkEntry] {
    match layout {
        ContentLayout::Chunked(list) => list.chunks(),
        ContentLayout::Whole { .. } => panic!("expected a chunked layout"),
    }
}

#[test]
fn the_gear_table_is_the_documented_splitmix64_sequence() {
    // SplitMix64 from the seed "javelin\0": regenerated here independently of the crate.
    let mut state = u64::from_be_bytes(*b"javelin\0");
    for (i, &value) in GEAR.iter().enumerate() {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        assert_eq!(value, z ^ (z >> 31), "GEAR[{i}]");
    }
    assert_eq!(GEAR.iter().collect::<HashSet<_>>().len(), 256);
}

#[test]
fn boundaries_do_not_depend_on_how_the_stream_is_split() {
    let bytes = Rng::new(1).bytes(12 * MIB + 12_345);
    let whole = chunk(&bytes);
    assert!(chunks(&whole).len() >= 6);
    for sizes in [
        &[1, 63, 64, 65, 4096, 1][..],
        &[MIB - 1, 7],
        &[3 * MIB + 17],
        &[MIN_CHUNK as usize - 64, 1, 63],
    ] {
        assert_eq!(chunk_in_pieces(&bytes, sizes), whole, "pieces {sizes:?}");
    }
    let mut rng = Rng::new(2);
    let random: Vec<usize> = (0..64).map(|_| 1 + rng.below(700_000) as usize).collect();
    assert_eq!(chunk_in_pieces(&bytes, &random), whole);
}

#[test]
fn an_edit_near_the_start_changes_only_the_chunks_around_it() {
    let original = Rng::new(3).bytes(32 * MIB);
    let before: HashSet<ContentId> = chunks(&chunk(&original)).iter().map(|c| c.id).collect();
    assert!(before.len() >= 16);
    let mut edits: Vec<(&str, Vec<u8>)> = Vec::new();
    let mut insert_one = original.clone();
    insert_one.insert(1_000, 0x5a);
    edits.push(("insert 1 byte", insert_one));
    let mut insert_many = original.clone();
    insert_many.splice(300_000..300_000, Rng::new(4).bytes(4_000));
    edits.push(("insert 4000 bytes", insert_many));
    let mut delete_one = original.clone();
    delete_one.remove(500_000);
    edits.push(("delete 1 byte", delete_one));
    let mut delete_many = original.clone();
    delete_many.drain(100..70_000);
    edits.push(("delete 69900 bytes", delete_many));
    for (what, edited) in edits {
        let after = chunk(&edited);
        let new = chunks(&after)
            .iter()
            .filter(|c| !before.contains(&c.id))
            .count();
        assert!(new <= 3, "{what}: {new} new chunks");
        assert!(new >= 1, "{what}: the edited chunk is new");
    }
}

#[test]
fn chunk_sizes_respect_the_minimum_and_the_maximum() {
    let random = Rng::new(5).bytes(32 * MIB);
    let list = chunks(&chunk(&random)).to_vec();
    let (last, rest) = list.split_last().unwrap();
    assert!(
        rest.iter()
            .all(|c| (MIN_CHUNK..=MAX_CHUNK).contains(&c.len))
    );
    assert!(last.len >= 1 && last.len <= MAX_CHUNK);
    let mean = random.len() / list.len();
    assert!(
        (AVG_CHUNK as usize / 2..=AVG_CHUNK as usize * 2).contains(&mean),
        "mean chunk {mean}"
    );
    // Bytes with no content boundaries are cut at the maximum.
    let zeros = vec![0; 13 * MIB];
    let list = chunks(&chunk(&zeros)).to_vec();
    assert_eq!(list.len(), 4);
    assert!(list[..3].iter().all(|c| c.len == MAX_CHUNK));
    assert_eq!(list[3].len as usize, MIB);
    // Equal chunks get equal IDs: the store keeps one.
    assert_eq!(list[0].id, list[1].id);
}

#[test]
fn files_up_to_the_threshold_are_whole_and_larger_ones_chunked() {
    assert_eq!(
        chunk(b""),
        ContentLayout::Whole {
            id: ContentId::of(b""),
            size: 0
        }
    );
    let at = Rng::new(6).bytes(CHUNK_THRESHOLD as usize + 1);
    let whole = chunk(&at[..CHUNK_THRESHOLD as usize]);
    assert!(matches!(whole, ContentLayout::Whole { size, .. } if size == CHUNK_THRESHOLD));
    assert!(chunks(&chunk(&at)).len() >= 2);
}

#[test]
fn layouts_round_trip_and_only_canonical_bytes_decode() {
    let bytes = Rng::new(7).bytes(9 * MIB);
    let chunked = chunk(&bytes);
    let whole = chunk(&bytes[..1000]);
    for layout in [&chunked, &whole] {
        assert_eq!(&ContentLayout::decode(&layout.encode()).unwrap(), layout);
        let mut trailing = layout.encode();
        trailing.push(0);
        assert!(ContentLayout::decode(&trailing).is_err());
        let encoded = layout.encode();
        for cut in 0..encoded.len() {
            assert!(
                ContentLayout::decode(&encoded[..cut]).is_err(),
                "cut at {cut}"
            );
        }
    }
    // A whole layout over the threshold is not canonical.
    let mut big = whole.encode();
    let size_at = big.len() - 8;
    big[size_at..].copy_from_slice(&(CHUNK_THRESHOLD + 1).to_be_bytes());
    assert!(ContentLayout::decode(&big).is_err());
    let mut kind = whole.encode();
    kind[16] = 2;
    assert!(ContentLayout::decode(&kind).is_err());
}

#[test]
fn chunk_lists_of_the_wrong_shape_are_refused() {
    let id = ContentId::of(b"x");
    let entry = |len| ChunkEntry { id, len };
    assert!(ChunkList::new(id, vec![]).is_err());
    assert!(
        ChunkList::new(id, vec![entry(MAX_CHUNK)]).is_err(),
        "at the threshold"
    );
    assert!(ChunkList::new(id, vec![entry(MAX_CHUNK + 1), entry(1)]).is_err());
    assert!(ChunkList::new(id, vec![entry(MIN_CHUNK - 1), entry(MAX_CHUNK)]).is_err());
    assert!(ChunkList::new(id, vec![entry(MAX_CHUNK), entry(0)]).is_err());
    assert!(ChunkList::new(id, vec![entry(MAX_CHUNK), entry(1)]).is_ok());
}

#[test]
fn the_verifier_accepts_only_the_bytes_and_chunks_stated() {
    let bytes = Rng::new(8).bytes(10 * MIB + 3);
    let layout = chunk(&bytes);
    let verify = |layout: &ContentLayout, bytes: &[u8], piece: usize| {
        let mut verifier = layout.verifier();
        for part in bytes.chunks(piece) {
            verifier.update(part);
        }
        verifier.finish()
    };
    assert_eq!(verify(&layout, &bytes, 77_777), Ok(()));
    assert_eq!(verify(&layout, &bytes, 4 * MIB), Ok(()));
    // Chunk by chunk, as a reader fetching chunks would feed it.
    let mut verifier = layout.verifier();
    let mut at = 0;
    for c in chunks(&layout) {
        verifier.update(&bytes[at..at + c.len as usize]);
        at += c.len as usize;
    }
    assert_eq!(verifier.finish(), Ok(()));

    let mut flipped = bytes.clone();
    flipped[6 * MIB] ^= 1;
    assert!(verify(&layout, &flipped, MIB).is_err());
    assert!(verify(&layout, &bytes[..bytes.len() - 1], MIB).is_err());
    let mut longer = bytes.clone();
    longer.push(0);
    assert!(verify(&layout, &longer, MIB).is_err());

    // The same bytes under a list of the right shape but other boundaries: refused, so one
    // file has one chunk list.
    let list = chunks(&layout);
    let first = list[0].len as usize + 1;
    let rest = bytes.len() - first;
    let mut other = vec![ChunkEntry {
        id: ContentId::of(&bytes[..first]),
        len: first as u32,
    }];
    let mut at = first;
    for len in [
        MAX_CHUNK as usize,
        MAX_CHUNK as usize,
        rest - 2 * MAX_CHUNK as usize,
    ] {
        other.push(ChunkEntry {
            id: ContentId::of(&bytes[at..at + len]),
            len: len as u32,
        });
        at += len;
    }
    let other = ContentLayout::Chunked(ChunkList::new(layout.id(), other).unwrap());
    assert!(matches!(
        verify(&other, &bytes, MIB),
        Err(Error::Corrupt(_))
    ));

    // Whole content.
    let small = &bytes[..5000];
    let whole = chunk(small);
    assert_eq!(verify(&whole, small, 999), Ok(()));
    assert!(matches!(
        verify(&whole, &bytes[1..5001], 999),
        Err(Error::HashMismatch { .. })
    ));
}
