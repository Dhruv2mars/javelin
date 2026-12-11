//! Publish from a Layer, the client's side (docs/architecture/vcs.md section 9, "Before sending",
//! "The change list", "One outstanding Publish per Layer", "The frozen request"; section 10,
//! "Queued Publish"). The node's checks are the node's.
//!
//! A Publish is one request whether it is sent at once or queued offline: [`Runtime::queue_publish`]
//! runs the checks the client owns, takes the checkpoint that names the state, computes the
//! change list from the base to it and writes the snapshot durably into the queue; then the
//! sender, `javelin sync` or the foreground wait of [`Runtime::publish`] freezes it (the
//! "sent" mark, flushed) and sends exactly those bytes, and the node's answer is recorded
//! before the item leaves the queue.

use std::{collections::BTreeSet, fs, io, path::Path, time::Duration};

use javelin_capture::{Checkpoint, holds, lock::SaveLock, turn};
use javelin_log::{LayerState, LogReader, PathState};
use javelin_machine::BaseIndex;
use javelin_model::{ActionId, ErrorCode, LayerId, Position, RepoPath};
use javelin_sender::{
    Change, Entry, Foreground, ItemName, ParkReason, Parts, PublishRequest,
    Settings as SenderSettings, publish_foreground, wake_sender,
};
use serde::Serialize;

use crate::{
    Error, Result, kill,
    published::{Published, PublishedVersion},
    runtime::{Ctx, Runtime},
};

/// Marks the queued action a foreground Publish left queued because the node was unreachable,
/// for status ("publish queued, offline"). A hint, removed when the answer is recorded.
pub(crate) const OFFLINE_MARK: &str = "publish.offline";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishOptions {
    /// The calling agent session: its own open turn is not a sibling's.
    pub session: Option<String>,
    /// Publish even while another session in the Layer has an open turn (`--force-open`).
    pub force_open: bool,
    /// How long a foreground Publish waits for its log and its answer.
    pub wait: Duration,
}

impl Default for PublishOptions {
    fn default() -> Self {
        Self {
            session: None,
            force_open: false,
            wait: Duration::from_secs(30),
        }
    }
}

/// The snapshot a Publish wrote: queued, durable, not yet sent.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Snapshot {
    pub action: ActionId,
    /// An unsent request moved to this newer checkpoint, keeping its action ID.
    pub replaced: bool,
    pub observed_base: u64,
    pub checkpoint: Position,
    pub changes: usize,
}

/// What a Publish came to.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "publish")]
pub enum Publication {
    Published {
        action: ActionId,
        version: u64,
        changes: usize,
    },
    /// `queued`: never sent (offline, or its log is not on the node yet). It goes unchanged
    /// when the node is back.
    Queued {
        action: ActionId,
        replaced: bool,
        changes: usize,
    },
    /// `publish_in_flight`: sent and unresolved; the sender asks again by action ID.
    InFlight { action: ActionId },
    /// The full conflict list, as data. The Layer stays unpublished and unchanged, and nothing
    /// else from it is published until the agent or owner acts (`dismiss_publish`).
    Conflict {
        action: ActionId,
        paths: Vec<RepoPath>,
    },
    /// The node refused it with its code; nothing changed.
    Refused {
        action: ActionId,
        code: String,
        detail: String,
    },
}

/// The Layer's outstanding Publish, as status and every response in the Layer show it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Outstanding {
    /// Queued, never sent. `offline` when the last foreground try found the node unreachable.
    Queued {
        action: ActionId,
        checkpoint: Position,
        offline: bool,
    },
    /// Frozen and sent (or about to be), unresolved.
    Sent {
        action: ActionId,
        checkpoint: Position,
    },
    /// Parked: a conflict, a refusal, a diverged Layer, or waiting on a sign-in or on its
    /// parked log.
    Parked {
        action: Option<ActionId>,
        reason: ParkReason,
        code: String,
        detail: String,
        conflicts: Vec<RepoPath>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct LastPublished {
    pub action: ActionId,
    pub version: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct PublishStatus {
    pub outstanding: Option<Outstanding>,
    pub last_published: Option<LastPublished>,
}

/// A queued or failed Publish anywhere on the machine (`javelin status` everywhere).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct MachinePublish {
    pub layer: LayerId,
    pub state: Outstanding,
}

/// The Layer's state through `through`: the log's records up to it, applied in order.
pub(crate) fn state_through(log_dir: &Path, through: Position) -> Result<LayerState> {
    let mut state = LayerState::default();
    if !log_dir.is_dir() {
        return Ok(state);
    }
    let mut reader = LogReader::open(log_dir)?;
    for item in reader.records(Position(1)) {
        let (position, record) = item?;
        if position > through {
            break;
        }
        state.apply(position, &record);
    }
    Ok(state)
}

fn base_entry(index: &BaseIndex, path: &RepoPath) -> Result<Option<Entry>> {
    Ok(index.get(path.as_str())?.map(|found| Entry {
        content: found.content,
        mode: found.mode,
    }))
}

/// The change list (vcs.md section 9): every path whose state at the checkpoint differs from
/// its reference state, each with its state at the checkpoint. The reference state of a path
/// is the observed base's, or the Layer's own last published version of that path when that
/// version is newer than the base.
pub(crate) fn change_list(
    index: &BaseIndex,
    base: u64,
    state: &LayerState,
    published: &Published,
) -> Result<Vec<Change>> {
    let mut paths: BTreeSet<&RepoPath> = state.paths.keys().collect();
    paths.extend(published.paths_after(base));
    let mut changes = Vec::new();
    for path in paths {
        let current = match state.paths.get(path) {
            Some(PathState::Saved { content, mode, .. }) => Some(Entry {
                content: *content,
                mode: *mode,
            }),
            Some(PathState::Deleted { .. }) => None,
            Some(PathState::ModeChanged { mode, .. }) => {
                base_entry(index, path)?.map(|entry| Entry {
                    mode: *mode,
                    ..entry
                })
            }
            None => base_entry(index, path)?,
        };
        let reference = match published.reference(base, path) {
            Some(reference) => reference,
            None => base_entry(index, path)?,
        };
        if current != reference {
            changes.push(Change {
                path: path.clone(),
                new: current,
            });
        }
    }
    Ok(changes)
}

fn blocked(code: ErrorCode, detail: impl Into<String>, paths: Vec<RepoPath>) -> Error {
    Error::Blocked {
        code,
        detail: detail.into(),
        paths,
    }
}

impl Runtime {
    /// The change list a Publish at `checkpoint` would send, for a dry run.
    pub fn change_list(&self, id: &LayerId, checkpoint: Position) -> Result<Vec<Change>> {
        let ctx = self.enter(id)?;
        self.change_list_at(&ctx, checkpoint)
    }

    fn change_list_at(&self, ctx: &Ctx, checkpoint: Position) -> Result<Vec<Change>> {
        let index = self.repo.bases().index(ctx.record.base)?;
        let state = state_through(&ctx.paths.log_dir(), checkpoint)?;
        let published = Published::read(&ctx.dirs.control)?;
        change_list(&index, ctx.record.base, &state, &published)
    }

    /// One outstanding Publish per Layer (vcs.md section 9): a sent, unresolved request
    /// refuses a new one with `publish_in_flight` and records no snapshot; a conflicted or
    /// refused one refuses until the agent or owner acts. An unsent one is replaced.
    fn outstanding_blocks(&self, id: &LayerId) -> Result<()> {
        if let Some(item) = self.queue.read_publish(*id)?
            && item.sent
        {
            let action = item.request.request().ok().map(|r| r.action);
            return Err(Error::Sender(javelin_sender::Error::PublishInFlight {
                action: action.unwrap_or_else(|| ActionId::from_bytes([0; 16])),
                sent: true,
            }));
        }
        if let Some(why) = self.queue.parked_why(ItemName::Publish(*id))? {
            let code = match why.reason {
                ParkReason::Conflict => ErrorCode::Conflict,
                _ => ErrorCode::PublishInFlight,
            };
            return Err(blocked(
                code,
                format!(
                    "the Layer's last Publish is parked ({}: {}); settle it first, or dismiss it",
                    why.code, why.detail
                ),
                why.conflicts,
            ));
        }
        Ok(())
    }

    /// Takes a Publish snapshot and queues it, durably, without the network (vcs.md section 9,
    /// "Before sending"; section 10, "Queued Publish"). In order:
    /// 1. the Layer recovers, and must be live;
    /// 2. one outstanding Publish per Layer;
    /// 3. no other session has an open turn (`sibling_turn_open`), unless `force_open`;
    /// 4. the Layer is scanned and checkpointed: a full scan, capture complete, the log fully
    ///    flushed through the checkpoint that names the state;
    /// 5. nothing the scan could not read (`pending_capture`, naming the paths) and nothing
    ///    held (the hold's code, naming every held path);
    /// 6. the change list from the reference states to that checkpoint; an empty one refuses;
    /// 7. under the save lock, the snapshot (action ID, observed base, change list) is written
    ///    and flushed into the queue before this returns. An unsent queued request is moved to
    ///    this snapshot and keeps its action ID.
    pub fn queue_publish(&self, id: &LayerId, options: &PublishOptions) -> Result<Snapshot> {
        let ctx = self.enter(id)?;
        self.require_live(&ctx)?;
        self.outstanding_blocks(id)?;
        let siblings: Vec<String> = turn::open_turns(&ctx.dirs.control)?
            .into_iter()
            .map(|turn| turn.session)
            .filter(|session| options.session.as_ref() != Some(session))
            .collect();
        if !siblings.is_empty() && !options.force_open {
            return Err(blocked(
                ErrorCode::SiblingTurnOpen,
                format!(
                    "sessions {} have an open turn in this Layer; publish with --force-open to go ahead",
                    siblings.join(", ")
                ),
                Vec::new(),
            ));
        }
        let (checkpoint, report) = match self.checkpoint(id, None)? {
            Checkpoint::Complete { position, report } => (position, report),
            Checkpoint::PendingCapture { .. } => {
                return Err(blocked(
                    ErrorCode::PendingCapture,
                    "another process is finishing this Layer's capture; publish again once it completes",
                    Vec::new(),
                ));
            }
        };
        // A complete checkpoint has nothing unread; this holds even if capture's rule changes.
        let unread = report.unread();
        if !unread.is_empty() {
            return Err(blocked(
                ErrorCode::PendingCapture,
                "these paths were still being written when they were read; publish again once they settle",
                unread,
            ));
        }
        let held = holds(&ctx.dirs.stash)?;
        if let Some(first) = held.first() {
            let code = first
                .codes
                .first()
                .copied()
                .unwrap_or(ErrorCode::AmbiguousPathHeld);
            return Err(blocked(
                code,
                "the folder holds work the log doesn't: release or remove the held paths first",
                held.into_iter().map(|hold| hold.path).collect(),
            ));
        }
        let positions = javelin_log::positions(ctx.paths.log_dir())?;
        if positions.checkpointed < checkpoint {
            return Err(blocked(
                ErrorCode::PendingCapture,
                "the checkpoint's flush has not completed",
                Vec::new(),
            ));
        }
        let changes = self.change_list_at(&ctx, checkpoint)?;
        if changes.is_empty() {
            return Err(blocked(
                ErrorCode::InvalidInput,
                "nothing to publish: the Layer matches its reference state at every path",
                Vec::new(),
            ));
        }
        let request = PublishRequest {
            action: ActionId::generate().map_err(io::Error::other)?,
            layer: *id,
            observed_base: ctx.record.base,
            checkpoint,
            changes,
        };
        let lock = SaveLock::acquire(&ctx.dirs.control)?;
        kill::point("publish:snapshot");
        let queued = self
            .queue
            .queue_publish(lock.file_lock(), &request)
            .map_err(Error::Sender)?;
        kill::point("publish:queued");
        drop(lock);
        wake_sender(&self.wake);
        Ok(Snapshot {
            action: queued.action,
            replaced: queued.replaced,
            observed_base: request.observed_base,
            checkpoint,
            changes: request.changes.len(),
        })
    }

    /// Publish from a Layer: [`Runtime::queue_publish`], then the foreground wait for this
    /// Layer's log through the checkpoint and this request's answer, bounded by
    /// `options.wait`. Offline it returns `queued` after one failed try; the sender, `javelin
    /// sync` or the OS retry job sends the same frozen request later.
    pub fn publish(
        &self,
        id: &LayerId,
        parts: &Parts,
        settings: &SenderSettings,
        options: &PublishOptions,
    ) -> Result<Publication> {
        let snapshot = self.queue_publish(id, options)?;
        let waited = publish_foreground(parts, settings, *id, snapshot.action, options.wait)?;
        let control = self.paths(id).control_dir();
        match waited {
            Foreground::Queued => {
                javelin_os::write_atomic(
                    &control.join(OFFLINE_MARK),
                    snapshot.action.to_string().as_bytes(),
                    false,
                )?;
                Ok(Publication::Queued {
                    action: snapshot.action,
                    replaced: snapshot.replaced,
                    changes: snapshot.changes,
                })
            }
            Foreground::InFlight => Ok(Publication::InFlight {
                action: snapshot.action,
            }),
            Foreground::Settled => self.answer(id, snapshot.action, snapshot.changes),
        }
    }

    /// What became of a settled action: its recorded version, or its parked reason.
    fn answer(&self, id: &LayerId, action: ActionId, changes: usize) -> Result<Publication> {
        let control = self.paths(id).control_dir();
        if let Some(version) = Published::read(&control)?.by_action(action) {
            return Ok(Publication::Published {
                action,
                version: version.version,
                changes,
            });
        }
        if let Some(why) = self.queue.parked_why(ItemName::Publish(*id))? {
            return Ok(match why.reason {
                ParkReason::Conflict => Publication::Conflict {
                    action,
                    paths: why.conflicts,
                },
                // A sign-in or a route will come back: the request stays as it is.
                ParkReason::Unauthorized | ParkReason::NoRoute => Publication::Queued {
                    action,
                    replaced: false,
                    changes,
                },
                _ => Publication::Refused {
                    action,
                    code: why.code,
                    detail: why.detail,
                },
            });
        }
        Ok(Publication::Refused {
            action,
            code: ErrorCode::NotFound.as_str().into(),
            detail: "the request left the queue without a recorded answer".into(),
        })
    }

    /// The Layer's outstanding Publish and its last published version, from local files only.
    /// Cheap enough for every response in the Layer, which is where a Publish that came back
    /// with a conflict is shown next (vcs.md section 10).
    pub fn publish_status(&self, id: &LayerId) -> Result<PublishStatus> {
        let control = self.paths(id).control_dir();
        let last_published = Published::read(&control)?.last().map(|v| LastPublished {
            action: v.action,
            version: v.version,
        });
        Ok(PublishStatus {
            outstanding: self.outstanding(id, &control)?,
            last_published,
        })
    }

    fn outstanding(&self, id: &LayerId, control: &Path) -> Result<Option<Outstanding>> {
        if let Some(item) = self.queue.read_publish(*id)? {
            let request = item
                .request
                .request()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if item.sent {
                return Ok(Some(Outstanding::Sent {
                    action: request.action,
                    checkpoint: request.checkpoint,
                }));
            }
            let offline = fs::read_to_string(control.join(OFFLINE_MARK))
                .is_ok_and(|text| text.trim() == request.action.to_string());
            return Ok(Some(Outstanding::Queued {
                action: request.action,
                checkpoint: request.checkpoint,
                offline,
            }));
        }
        let name = ItemName::Publish(*id);
        let Some(why) = self.queue.parked_why(name)? else {
            return Ok(None);
        };
        let action = self
            .queue
            .read_parked_publish(*id)?
            .and_then(|item| item.request.request().ok())
            .map(|request| request.action);
        Ok(Some(Outstanding::Parked {
            action,
            reason: why.reason,
            code: why.code,
            detail: why.detail,
            conflicts: why.conflicts,
        }))
    }

    /// Every queued and failed Publish on the machine, across repos (`javelin status`
    /// anywhere lists them).
    pub fn machine_publishes(&self) -> Result<Vec<MachinePublish>> {
        let logs = crate::MachineLogs::new(self.machine().layout().clone());
        let mut layers: BTreeSet<LayerId> = self.queue.list()?.publishes.into_iter().collect();
        for (name, _) in self.queue.parked()? {
            if let ItemName::Publish(layer) = name {
                layers.insert(layer);
            }
        }
        let mut out = Vec::new();
        for layer in layers {
            let control = logs.control_dir(layer)?;
            let control = control.unwrap_or_default();
            if let Some(state) = self.outstanding(&layer, &control)? {
                out.push(MachinePublish { layer, state });
            }
        }
        Ok(out)
    }

    /// The agent or owner acts on a conflicted or refused Publish: its parked request is
    /// dropped, so the Layer can publish again (after `layer update`, say). Returns whether
    /// there was one. A queued or sent request is never dropped here.
    pub fn dismiss_publish(&self, id: &LayerId) -> Result<bool> {
        let paths = self.paths(id);
        let _lock = SaveLock::acquire(&paths.control_dir())?;
        let name = ItemName::Publish(*id);
        let Some(why) = self.queue.parked_why(name)? else {
            return Ok(false);
        };
        if matches!(why.reason, ParkReason::Unauthorized | ParkReason::NoRoute) || why.waits_on_log
        {
            return Ok(false);
        }
        self.queue.discard_parked(name)?;
        Ok(true)
    }
}

/// Records the node's answer for a Layer, durably, under its save lock (the sender's
/// [`javelin_sender::LayerLogs::publish_settled`]).
pub(crate) fn record_settled(
    control: &Path,
    request: &PublishRequest,
    settled: &javelin_sender::Settled,
) -> io::Result<()> {
    if let javelin_sender::Settled::Published { version } = settled {
        Published::record(
            control,
            PublishedVersion {
                action: request.action,
                version: *version,
                observed_base: request.observed_base,
                checkpoint: request.checkpoint,
                changes: request.changes.clone(),
            },
        )?;
    }
    match fs::remove_file(control.join(OFFLINE_MARK)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
