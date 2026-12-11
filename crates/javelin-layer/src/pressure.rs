//! The pressure order's steps that belong to the runtime (vcs.md section 4, "Under pressure").

use std::{path::Path, time::SystemTime};

use javelin_machine::{LayerState, Pressure, Trash};
use javelin_model::LayerId;

use crate::{ops::Hibernation, runtime::Runtime};

/// The runtime's answer to an admission that doesn't fit.
pub struct RuntimePressure<'a> {
    runtime: &'a Runtime,
    /// The Layer being admitted, never hibernated to make room for itself.
    exclude: Option<LayerId>,
}

impl<'a> RuntimePressure<'a> {
    pub fn new(runtime: &'a Runtime, exclude: Option<LayerId>) -> Self {
        Self { runtime, exclude }
    }
}

impl Trash for RuntimePressure<'_> {
    fn trash(&mut self, path: &Path, charge: Option<&str>) -> javelin_machine::Result<()> {
        let mut trash = self.runtime.trash.clone();
        Trash::trash(&mut trash, path, charge)
    }
}

fn other(error: crate::Error) -> javelin_machine::Error {
    match error {
        crate::Error::Machine(error) => error,
        crate::Error::Io(error) => javelin_machine::Error::Io(error),
        other => javelin_machine::Error::Io(std::io::Error::other(other.to_string())),
    }
}

impl Pressure for RuntimePressure<'_> {
    /// No dependency trees exist yet (section 5 comes later): nothing to evict.
    fn evict_unlinked_trees(&mut self, _needed: u64) -> javelin_machine::Result<()> {
        Ok(())
    }

    /// No warm build folders are tracked yet (section 5 comes later): nothing to drop.
    fn drop_warm_folders(&mut self, _needed: u64) -> javelin_machine::Result<()> {
        Ok(())
    }

    /// Hibernates live Layers, least recently written first, until `needed` entries are
    /// freed or none is eligible. An ineligible Layer is skipped, never forced.
    fn hibernate_least_recent(&mut self, needed: u64) -> javelin_machine::Result<()> {
        let mut candidates = Vec::new();
        for record in self.runtime.repo.layers()? {
            if record.state != LayerState::Live || Some(record.id) == self.exclude {
                continue;
            }
            let paths = self.runtime.paths(&record.id);
            let used = [paths.log_dir(), paths.control_dir().join("index.log")]
                .iter()
                .filter_map(|path| path.metadata().ok()?.modified().ok())
                .max()
                .unwrap_or(SystemTime::UNIX_EPOCH);
            candidates.push((used, record.id, record.entries));
        }
        candidates.sort();
        let mut freed = 0;
        for (_, id, entries) in candidates {
            if freed >= needed {
                break;
            }
            if let Hibernation::Hibernated { .. } = self
                .runtime
                .hibernate(&id, SystemTime::now())
                .map_err(other)?
            {
                freed += entries;
            }
        }
        Ok(())
    }

    /// Drains the trash queue now, crediting what it unlinks.
    fn wait_for_trash(&mut self, _needed: u64) -> javelin_machine::Result<()> {
        self.runtime.drain_trash().map_err(other).map(drop)
    }
}
