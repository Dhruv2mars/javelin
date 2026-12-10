//! Where tree nodes live: the store trait the tree reads and writes through, and an in-memory
//! store.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::{NodeId, Result};

/// Where tree nodes live. Implementations store and return raw bytes; the tree verifies every
/// node it reads against its ID, so a store needs no checks of its own.
pub trait NodeStore {
    /// The bytes stored under `id`, if any.
    fn get(&self, id: &NodeId) -> Result<Option<Vec<u8>>>;
    /// Stores a node whose hash is `id`. Storing an ID twice is harmless.
    fn put(&self, id: &NodeId, bytes: &[u8]) -> Result<()>;
}

impl<S: NodeStore + ?Sized> NodeStore for &S {
    fn get(&self, id: &NodeId) -> Result<Option<Vec<u8>>> {
        (**self).get(id)
    }
    fn put(&self, id: &NodeId, bytes: &[u8]) -> Result<()> {
        (**self).put(id, bytes)
    }
}

/// An in-memory node store. It counts reads and writes, so tests and probes can bound the
/// work an operation does.
#[derive(Default)]
pub struct MemoryStore {
    nodes: Mutex<HashMap<NodeId, Arc<[u8]>>>,
    reads: AtomicU64,
    writes: AtomicU64,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Distinct nodes held.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// `get` calls since the last reset.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// `put` calls since the last reset.
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    pub fn reset_counts(&self) {
        self.reads.store(0, Ordering::Relaxed);
        self.writes.store(0, Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<NodeId, Arc<[u8]>>> {
        // A panic while holding the map cannot leave it half-written: inserts are atomic.
        self.nodes
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl NodeStore for MemoryStore {
    fn get(&self, id: &NodeId) -> Result<Option<Vec<u8>>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.lock().get(id).map(|bytes| bytes.to_vec()))
    }
    fn put(&self, id: &NodeId, bytes: &[u8]) -> Result<()> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.lock().entry(*id).or_insert_with(|| bytes.into());
        Ok(())
    }
}
