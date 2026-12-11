//! A Layer's status, read from local files only: no lock waited on, no scan, no network.

use std::{fs, io};

use javelin_capture::{checkpoint::pending_since, holds, lock::dirty_since, pending::PENDING};
use javelin_machine::{LayerState, hibernate};
use javelin_model::{ErrorCode, LayerId, Position, RepoPath};
use javelin_sender::{ItemName, Why};
use serde::Serialize;

use crate::{
    Result,
    runtime::{Runtime, capture_dirs, stash_key},
};

/// What a Layer's folder is.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "shape")]
pub enum Shape {
    Full,
    /// `not_on_disk` paths of the base are outside the Layer's scope.
    Sparse {
        not_on_disk: u64,
    },
    /// Registered; nothing is materialized until first use.
    Lazy,
    /// Being cloned for the first time.
    Materializing,
    /// A stub: base plus log rebuild it on reopen.
    Hibernated,
    /// An operation was interrupted, or the folder is being rebuilt; the next call finishes it.
    Recovering,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct HeldPath {
    pub path: RepoPath,
    pub codes: Vec<ErrorCode>,
}

/// The Layer's queue item, if it has one.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct QueueStatus {
    /// Its log has records the node may not hold yet.
    pub item: bool,
    /// A checkpoint asked for the log through here at once.
    pub send_now: Option<Position>,
    /// Why the item sits in the unsendable folder, if it does.
    pub parked: Option<String>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct TrashStatus {
    pub items: usize,
    pub entries: u64,
    /// Items of this Layer (a hibernation's folder, a narrow's files).
    pub layer_items: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct BudgetStatus {
    pub total: u64,
    pub used: u64,
    pub available: u64,
    /// Entries charged to this Layer: its folder, or its stash while hibernated.
    pub layer: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Status {
    pub layer: LayerId,
    pub base: u64,
    /// The log's tail: every save through it survives a process crash.
    pub saved: Position,
    /// The last complete checkpoint: everything through it survives power loss.
    pub checkpointed: Position,
    /// What the node acknowledged.
    pub uploaded: Position,
    /// Changes the log doesn't hold yet: the Layer is marked dirty, or paths wait in its
    /// pending file.
    pub unsaved: bool,
    /// Nanoseconds since the epoch when the Layer was first marked dirty, if it is.
    pub dirty_since: Option<i64>,
    /// A checkpoint whose capture is still finishing, since (nanoseconds since the epoch).
    pub pending_checkpoint: Option<i64>,
    pub holds: Vec<HeldPath>,
    pub shape: Shape,
    pub queue: QueueStatus,
    pub trash: TrashStatus,
    pub budget: BudgetStatus,
}

impl Runtime {
    /// The Layer's status. Reads only local files; changes nothing, so it never recovers
    /// either: an interrupted operation shows as `recovering`.
    pub fn status(&self, id: &LayerId) -> Result<Status> {
        let paths = self.paths(id);
        let record = self.repo.layer(id)?;
        let dirs = capture_dirs(&paths, &paths.folder);
        let positions = if paths.log_dir().is_dir() {
            javelin_log::positions(paths.log_dir())?
        } else {
            javelin_log::Positions::default()
        };
        let dirty = dirty_since(&dirs.control)?;
        let queued = match fs::metadata(dirs.control.join(PENDING)) {
            Ok(meta) => meta.len() > 0,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        let interrupted = paths.intent.exists() || paths.scope_intent().exists();
        let shape = match record.state {
            _ if interrupted => Shape::Recovering,
            LayerState::Recovering => Shape::Recovering,
            LayerState::Lazy => Shape::Lazy,
            LayerState::Materializing => Shape::Materializing,
            LayerState::Hibernated => Shape::Hibernated,
            LayerState::Live if paths.folder.join(hibernate::MARKER).exists() => Shape::Recovering,
            LayerState::Live => match record.scope.prefixes() {
                None => Shape::Full,
                Some(_) => Shape::Sparse {
                    not_on_disk: self
                        .repo
                        .bases()
                        .index(record.base)?
                        .entries()
                        .saturating_sub(record.entries),
                },
            },
        };
        let items = self.queue.list()?;
        let item = items.layers.iter().find(|item| item.layer == *id);
        let parked = self
            .queue
            .parked_why(ItemName::Layer(*id))?
            .map(|why: Why| format!("{}: {}", why.code, why.detail));
        let mut trash = TrashStatus::default();
        for item in self.trash.list()?.records {
            trash.items += 1;
            trash.entries += item.entries;
            trash.layer_items += usize::from(item.layer == Some(*id));
        }
        let budget = self.machine().budget().record()?;
        let layer_charge = [javelin_machine::layer_key(id), stash_key(id)]
            .iter()
            .filter_map(|key| budget.charges.get(key))
            .map(|charge| charge.entries)
            .sum();
        Ok(Status {
            layer: *id,
            base: record.base,
            saved: positions.saved,
            checkpointed: positions.checkpointed,
            uploaded: positions.uploaded,
            unsaved: dirty.is_some() || queued,
            dirty_since: dirty,
            pending_checkpoint: pending_since(&dirs.control)?,
            holds: holds(&dirs.stash)?
                .into_iter()
                .map(|hold| HeldPath {
                    path: hold.path,
                    codes: hold.codes,
                })
                .collect(),
            shape,
            queue: QueueStatus {
                item: item.is_some() || parked.is_some(),
                send_now: item.and_then(|item| item.send_now),
                parked,
            },
            trash,
            budget: BudgetStatus {
                total: budget.total,
                used: budget.used(),
                available: budget.available(),
                layer: layer_charge,
            },
        })
    }
}
