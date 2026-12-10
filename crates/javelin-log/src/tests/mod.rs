//! Tests on the simulated disk: crash points, power loss, torn tails, readers and reclaim.

mod crash;
mod durable;
mod reader;
mod reclaim;
mod roundtrip;
mod torn;

use std::path::{Path, PathBuf};

use javelin_model::{ContentId, Mode, Position, RepoPath};

use crate::{
    Append, Body, Data, Log, NewChunk, NewSave, OpenReport, Options, Record, Result, StateHash,
    sim::Sim,
};

pub(crate) fn dir() -> PathBuf {
    PathBuf::from("/machine/layers/l1/log")
}

pub(crate) fn path(text: &str) -> RepoPath {
    RepoPath::parse(text).unwrap()
}

/// Deterministic bytes that differ by seed.
pub(crate) fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

pub(crate) fn small() -> Options {
    Options {
        segment_bytes: 2048,
    }
}

pub(crate) fn open(sim: &Sim, options: Options) -> (Log, OpenReport) {
    Log::open_on(sim.disk(), &dir(), options).unwrap()
}

pub(crate) fn try_open(sim: &Sim, options: Options) -> Result<(Log, OpenReport)> {
    Log::open_on(sim.disk(), &dir(), options)
}

pub(crate) fn save(log: &mut Log, at: &str, data: &[u8]) -> Result<Position> {
    log.append(Append::Save(NewSave {
        path: &path(at),
        mode: Mode::File,
        content: ContentId::of(data),
        data: Data::Inline(data),
    }))
}

pub(crate) fn chunked(log: &mut Log, at: &str, chunks: &[Vec<u8>]) -> Result<Position> {
    let whole: Vec<u8> = chunks.concat();
    let new: Vec<NewChunk<'_>> = chunks
        .iter()
        .map(|chunk| NewChunk {
            id: ContentId::of(chunk),
            len: chunk.len() as u32,
            bytes: Some(chunk),
        })
        .collect();
    log.append(Append::Save(NewSave {
        path: &path(at),
        mode: Mode::File,
        content: ContentId::of(&whole),
        data: Data::Chunks(&new),
    }))
}

pub(crate) fn checkpoint(log: &mut Log) -> Result<Position> {
    log.checkpoint(true, StateHash([3; 32]))
}

pub(crate) fn all(log: &mut Log) -> Vec<(Position, Record)> {
    log.records(Position(1)).map(Result::unwrap).collect()
}

pub(crate) fn segment_files(sim: &Sim) -> Vec<PathBuf> {
    let mut names: Vec<_> = sim
        .names_in(&dir())
        .into_iter()
        .filter(|name| crate::store::parse_seg_name(name).is_some())
        .map(|name| dir().join(name))
        .collect();
    names.sort();
    names
}

/// The same record, allowing reclaim to have dropped a save's bytes.
pub(crate) fn same(a: &Record, b: &Record) -> bool {
    match (a.save(), b.save()) {
        (Some(x), Some(y)) if a.kind() == b.kind() => {
            let reclaimed = matches!(x.body, Body::Reclaimed { .. })
                || matches!(y.body, Body::Reclaimed { .. });
            x.path == y.path
                && x.mode == y.mode
                && x.content == y.content
                && x.size == y.size
                && (x.body == y.body
                    || (reclaimed
                        && x.body.chunks().iter().map(|c| c.id).eq(y
                            .body
                            .chunks()
                            .iter()
                            .map(|c| c.id))))
        }
        _ => a == b,
    }
}

/// Asserts the Layer can be rebuilt offline from this log: every path's current content is
/// here, unless it was saved as held elsewhere.
pub(crate) fn rebuildable(log: &mut Log) {
    let state = log.state().unwrap();
    for (path, state) in &state.paths {
        if let crate::PathState::Saved { saved_at, .. } = state {
            let record = log.record(*saved_at).unwrap();
            if matches!(record.save().map(|save| &save.body), Some(Body::Elsewhere)) {
                continue;
            }
            assert!(
                matches!(
                    log.read_content(*saved_at),
                    Ok(crate::ContentRead::Bytes(_))
                ),
                "{path} at {saved_at}: {:?}",
                log.read_content(*saved_at)
            );
        }
    }
}

pub(crate) fn exists(sim: &Sim, file: &Path) -> bool {
    sim.read_file(file).is_some()
}
