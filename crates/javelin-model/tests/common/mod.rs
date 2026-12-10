//! Shared helpers: a seeded generator, so every randomized test is reproducible from its seed.

#![allow(dead_code)]

use javelin_model::{ContentId, FileState, Mode, RepoPath};

/// SplitMix64: tiny, fast, and good enough to drive property tests.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// A value in `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len + 8);
        while out.len() < len {
            out.extend_from_slice(&self.next().to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

pub fn path(text: &str) -> RepoPath {
    RepoPath::parse(text).unwrap()
}

/// A file whose content is named by `seed`.
pub fn file(seed: u64) -> FileState {
    let bytes = seed.to_be_bytes();
    FileState {
        content: ContentId::of(&bytes),
        mode: if seed.is_multiple_of(7) {
            Mode::Executable
        } else {
            Mode::File
        },
        size: seed % 10_000,
    }
}
