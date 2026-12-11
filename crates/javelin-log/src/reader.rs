//! A reader in another process (the sender): never writes, never truncates.

use std::{path::Path, sync::Arc};

use crate::{
    Result,
    disk::{Disk, RealDisk},
    read::read_api,
    store::{SegState, Store},
};

/// Reads a log while its writer may be appending. It sees records up to the last whole,
/// checksummed one, and [`LogReader::refresh`] picks up what was appended since.
pub struct LogReader {
    store: Store,
}

impl LogReader {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_on(RealDisk::shared(), dir.as_ref())
    }

    pub(crate) fn open_on(disk: Arc<dyn Disk>, dir: &Path) -> Result<Self> {
        let (store, _) = Store::load(disk, dir, false)?;
        Ok(Self { store })
    }

    read_api!();

    /// The tail as last read.
    pub fn saved(&self) -> javelin_model::Position {
        self.store.tail()
    }

    /// Looks again: new records, new segments, a writer's repairs.
    pub fn refresh(&mut self) -> Result<()> {
        let (mut fresh, _) = Store::load(self.store.disk.clone(), &self.store.dir.clone(), false)?;
        // Keep the handles to sealed segments already read, for a leading run only: a reclaim
        // may have replaced files since, and an old handle still reads the same records at the
        // offsets its footer names. Old handles below fresh ones keep the order a consistent
        // view needs (see `Store::load`); a fresh one below an old one would not.
        for (seg, old) in fresh.segs.iter_mut().zip(self.store.segs.iter_mut()) {
            let keep = matches!(seg.state, SegState::Sealed(_))
                && (old.first, old.part) == (seg.first, seg.part)
                && matches!(old.state, SegState::Sealed(Some(_)))
                && old.file.is_some();
            if !keep {
                break;
            }
            seg.file = old.file.take();
            seg.state = std::mem::replace(&mut old.state, SegState::Sealed(None));
        }
        self.store = fresh;
        Ok(())
    }
}

/// The three positions of the log in `dir`, read without opening it for writing.
pub fn positions(dir: impl AsRef<Path>) -> Result<crate::Positions> {
    LogReader::open(dir)?.positions()
}
