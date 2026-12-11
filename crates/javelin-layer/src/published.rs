//! A Layer's own published versions (vcs.md section 9, "The change list"): what each Publish
//! from this Layer published, path by path, so a later change list uses the Layer's own last
//! published version of a path as that path's reference state when it is newer than the base.
//! Recorded durably when the node's answer arrives, before the queue item goes, and keyed by
//! action ID, so recording the same answer again changes nothing.

use std::{fs, io, path::Path};

use javelin_model::{ActionId, Position, RepoPath};
use javelin_sender::{Change, Entry};
use serde::{Deserialize, Serialize};

pub(crate) const PUBLISHED: &str = "published.json";

/// One version published from this Layer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublishedVersion {
    pub action: ActionId,
    pub version: u64,
    pub observed_base: u64,
    pub checkpoint: Position,
    pub changes: Vec<Change>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Published {
    pub versions: Vec<PublishedVersion>,
}

impl Published {
    pub(crate) fn read(control: &Path) -> io::Result<Self> {
        match fs::read(control.join(PUBLISHED)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    /// Adds a version unless its action is already recorded; durable when it returns.
    pub(crate) fn record(control: &Path, version: PublishedVersion) -> io::Result<bool> {
        let mut published = Self::read(control)?;
        if published
            .versions
            .iter()
            .any(|v| v.action == version.action)
        {
            return Ok(false);
        }
        published.versions.push(version);
        published.versions.sort_by_key(|v| v.version);
        let bytes = serde_json::to_vec_pretty(&published).map_err(io::Error::other)?;
        fs::create_dir_all(control)?;
        javelin_os::write_atomic(&control.join(PUBLISHED), &bytes, true)?;
        Ok(true)
    }

    pub(crate) fn by_action(&self, action: ActionId) -> Option<&PublishedVersion> {
        self.versions.iter().find(|v| v.action == action)
    }

    pub(crate) fn last(&self) -> Option<&PublishedVersion> {
        self.versions.last()
    }

    /// The path's state in the Layer's own last published version newer than `base` that
    /// changed it: `Some(None)` for a delete, `None` when no such version changed it.
    pub(crate) fn reference(&self, base: u64, path: &RepoPath) -> Option<Option<Entry>> {
        self.versions
            .iter()
            .rev()
            .filter(|v| v.version > base)
            .find_map(|v| v.changes.iter().find(|c| &c.path == path))
            .map(|change| change.new)
    }

    /// Every path some version newer than `base` published.
    pub(crate) fn paths_after(&self, base: u64) -> impl Iterator<Item = &RepoPath> {
        self.versions
            .iter()
            .filter(move |v| v.version > base)
            .flat_map(|v| v.changes.iter().map(|c| &c.path))
    }
}
