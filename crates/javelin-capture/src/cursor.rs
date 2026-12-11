//! Per-Layer journal cursors and the routing rule (vcs.md section 7, "Journal reader and
//! per-Layer cursors"). Portable: the FSEvents reader drives it on macOS, and a USN reader
//! could on Windows.
//!
//! One reader per volume serves every Layer on it. A read starts at the oldest cursor among
//! the volume's live Layers and routes each changed path to the Layers whose folder holds it.
//! The reading Layer gets its paths back; every other Layer gets them appended to its pending
//! file, and only then does its cursor move. The reading Layer's own cursor moves only at
//! commit, after it has processed its paths. So no read ever skips another Layer's change.
//!
//! The cursors of one volume live in one table file in that volume's reader state folder,
//! replaced atomically under a short lock: one read advances every cursor it covers in one
//! write, instead of rewriting a file per Layer on every hook. Each entry still carries its
//! own event ID, volume identity and boot.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use javelin_model::LayerId;
use javelin_os::FileLock;
use serde::{Deserialize, Serialize};

/// A Layer as the reader sees it. All folders are explicit; the machine layout decides them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LayerEntry {
    pub layer: LayerId,
    /// The Layer's folder, as callers name it.
    pub folder: PathBuf,
    /// Javelin's own files for the Layer. Changes under it are never reported as the Layer's
    /// changes; it may sit inside the folder.
    pub control: PathBuf,
    /// Where routed changes are appended for this Layer.
    pub pending: PathBuf,
}

/// One Layer's cursor and where to route its changes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Cursor {
    pub folder: PathBuf,
    /// The folder with symlinks resolved, as the journal names paths.
    pub watch: PathBuf,
    pub control: PathBuf,
    /// `control` with symlinks resolved.
    pub watch_control: PathBuf,
    pub pending: PathBuf,
    /// Every change with an ID up to this one has been handled for this Layer.
    pub position: u64,
    /// The identity of the volume's journal when `position` was written.
    pub volume: String,
    /// The boot `position` was written in. Pending appends and cursor writes are not flushed,
    /// so a cursor from an earlier boot (perhaps a power cut) is never trusted.
    pub boot: String,
    /// False once the Layer hibernated or closed: it no longer holds the oldest position back.
    pub live: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CursorTable {
    pub layers: BTreeMap<LayerId, Cursor>,
}

/// What the journal is now: its identity, this boot, and its newest event ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Identity {
    pub volume: String,
    pub boot: String,
    pub now: u64,
}

impl Cursor {
    /// Why this cursor can't be read from, if it can't (vcs.md section 7: a history gap, a
    /// changed volume identity, a wrapped or impossible event ID).
    pub fn broken(&self, identity: &Identity) -> Option<String> {
        if self.volume != identity.volume {
            Some(format!(
                "the volume's journal identity changed from {} to {}",
                self.volume, identity.volume
            ))
        } else if self.boot != identity.boot {
            Some("the machine restarted since this cursor was written".into())
        } else if self.position > identity.now {
            Some(format!(
                "saved event ID {} is newer than the journal's newest, {}",
                self.position, identity.now
            ))
        } else {
            None
        }
    }
}

impl CursorTable {
    /// Where a read must start: the oldest position among live Layers whose cursors can be
    /// read from. None when there is none.
    pub fn oldest_live(&self, identity: &Identity) -> Option<u64> {
        self.layers
            .values()
            .filter(|cursor| cursor.live && cursor.broken(identity).is_none())
            .map(|cursor| cursor.position)
            .min()
    }
}

/// A Layer's cursor moves forward only, unless the read found it broken: then it is set to
/// where the read ended, since an ID from another journal or boot means nothing.
pub fn advance(position: u64, end: u64, overwrite: bool) -> u64 {
    if overwrite { end } else { position.max(end) }
}

/// One change the journal reported, already classified.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JournalEvent {
    /// This path changed.
    Changed { id: u64, path: PathBuf },
    /// This folder's whole subtree must be reconciled.
    Rescan { id: u64, path: PathBuf },
    /// Changes were lost: everywhere (`path` None) or at and under `path`.
    Lost {
        id: u64,
        path: Option<PathBuf>,
        reason: String,
    },
}

/// What one read routed to one Layer.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Routed {
    pub paths: Vec<PathBuf>,
    pub rescan: Vec<PathBuf>,
    pub unbounded: Option<String>,
}

impl Routed {
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.rescan.is_empty() && self.unbounded.is_none()
    }

    /// The records a pending file gets for this.
    pub fn records(&self) -> Vec<crate::pending::Record> {
        use crate::pending::Record;
        let mut records: Vec<_> = self.paths.iter().cloned().map(Record::Path).collect();
        records.extend(self.rescan.iter().cloned().map(Record::Rescan));
        records.extend(self.unbounded.iter().cloned().map(Record::Unbounded));
        records
    }
}

/// Maps a journal path under `watch` to the same place under `folder`, so callers get paths in
/// the form they registered (the journal resolves symlinks, such as /var to /private/var).
fn relocate(path: &Path, watch: &Path, folder: &Path) -> PathBuf {
    match path.strip_prefix(watch) {
        Ok(rest) if rest.as_os_str().is_empty() => folder.to_path_buf(),
        Ok(rest) => folder.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

/// The routing rule for one Layer: the events after its position, under its folder and not
/// under its control folder. A rescan or a loss at a folder above the Layer covers all of it.
pub fn route(cursor: &Cursor, events: &[JournalEvent]) -> Routed {
    let mut routed = Routed::default();
    let mine =
        |path: &Path| path.starts_with(&cursor.watch) && !path.starts_with(&cursor.watch_control);
    for event in events {
        match event {
            JournalEvent::Changed { id, path } if *id > cursor.position && mine(path) => {
                routed
                    .paths
                    .push(relocate(path, &cursor.watch, &cursor.folder));
            }
            JournalEvent::Rescan { id, path } if *id > cursor.position => {
                if mine(path) {
                    routed
                        .rescan
                        .push(relocate(path, &cursor.watch, &cursor.folder));
                } else if cursor.watch.starts_with(path) {
                    routed.rescan.push(cursor.folder.clone());
                }
            }
            JournalEvent::Lost { id, path, reason } if *id > cursor.position || *id == 0 => {
                let covers = match path {
                    None => true,
                    Some(path) => mine(path) || cursor.watch.starts_with(path),
                };
                if covers && routed.unbounded.is_none() {
                    routed.unbounded = Some(reason.clone());
                }
            }
            _ => {}
        }
    }
    routed
}

/// The cursor table of one volume, in its reader state folder.
#[derive(Clone, Debug)]
pub struct CursorStore {
    table: PathBuf,
    lock: PathBuf,
}

impl CursorStore {
    /// The store in `state`, the volume's reader state folder (created if missing).
    pub fn open(state: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(state)?;
        Ok(Self {
            table: state.join("cursors.json"),
            lock: state.join("cursors.lock"),
        })
    }

    /// The current table. It is replaced whole, so this needs no lock. A missing table is
    /// empty.
    pub fn load(&self) -> io::Result<CursorTable> {
        match std::fs::read(&self.table) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: {error}", self.table.display()),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(CursorTable::default()),
            Err(error) => Err(error),
        }
    }

    /// Changes the table under its lock: load, apply `change`, replace. `Ok(None)` when the
    /// lock wasn't free by `deadline`.
    pub fn update<R>(
        &self,
        deadline: Instant,
        change: impl FnOnce(&mut CursorTable) -> R,
    ) -> io::Result<Option<R>> {
        let wait = deadline.saturating_duration_since(Instant::now());
        let Some(_lock) = FileLock::acquire_within(&self.lock, wait.max(Duration::from_millis(1)))?
        else {
            return Ok(None);
        };
        let mut table = self.load()?;
        let result = change(&mut table);
        let bytes = serde_json::to_vec(&table).map_err(io::Error::other)?;
        javelin_os::write_atomic(&self.table, &bytes, false)?;
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> Identity {
        Identity {
            volume: "v1".into(),
            boot: "b1".into(),
            now: 1000,
        }
    }

    fn cursor(name: &str, position: u64) -> Cursor {
        Cursor {
            folder: format!("/layers/{name}").into(),
            watch: format!("/private/layers/{name}").into(),
            control: format!("/layers/{name}/.javelin").into(),
            watch_control: format!("/private/layers/{name}/.javelin").into(),
            pending: format!("/state/{name}.pending").into(),
            position,
            volume: "v1".into(),
            boot: "b1".into(),
            live: true,
        }
    }

    fn changed(id: u64, path: &str) -> JournalEvent {
        JournalEvent::Changed {
            id,
            path: path.into(),
        }
    }

    #[test]
    fn each_layer_gets_only_its_own_paths_after_its_position_in_its_own_form() {
        let a = cursor("a", 10);
        let b = cursor("b", 20);
        let events = [
            changed(11, "/private/layers/a/x"),
            changed(12, "/private/layers/b/old"),
            changed(21, "/private/layers/b/y"),
            changed(22, "/private/layers/ab/not-a"),
            changed(23, "/private/layers/a/.javelin/pending"),
            changed(24, "/private/elsewhere/z"),
        ];
        assert_eq!(route(&a, &events).paths, [PathBuf::from("/layers/a/x")]);
        assert_eq!(route(&b, &events).paths, [PathBuf::from("/layers/b/y")]);
    }

    #[test]
    fn rescans_and_losses_above_a_layer_cover_the_whole_layer() {
        let a = cursor("a", 10);
        let events = [
            JournalEvent::Rescan {
                id: 11,
                path: "/private/layers/a/deep".into(),
            },
            JournalEvent::Rescan {
                id: 12,
                path: "/private".into(),
            },
            JournalEvent::Rescan {
                id: 13,
                path: "/private/layers/b".into(),
            },
        ];
        let routed = route(&a, &events);
        assert_eq!(
            routed.rescan,
            [PathBuf::from("/layers/a/deep"), PathBuf::from("/layers/a")]
        );
        assert_eq!(routed.unbounded, None);
        let lost = [JournalEvent::Lost {
            id: 0,
            path: None,
            reason: "dropped".into(),
        }];
        assert_eq!(route(&a, &lost).unbounded.as_deref(), Some("dropped"));
        let elsewhere = [JournalEvent::Lost {
            id: 30,
            path: Some("/private/layers/b".into()),
            reason: "moved".into(),
        }];
        assert_eq!(route(&a, &elsewhere).unbounded, None);
    }

    #[test]
    fn the_oldest_live_readable_cursor_sets_the_start() {
        let mut table = CursorTable::default();
        let ids: Vec<_> = (0..4).map(|_| LayerId::generate().unwrap()).collect();
        table.layers.insert(ids[0], cursor("a", 500));
        table.layers.insert(ids[1], cursor("b", 300));
        let mut parked = cursor("c", 100);
        parked.live = false;
        table.layers.insert(ids[2], parked);
        let mut other_boot = cursor("d", 50);
        other_boot.boot = "b0".into();
        table.layers.insert(ids[3], other_boot);
        assert_eq!(table.oldest_live(&identity()), Some(300));
        assert_eq!(CursorTable::default().oldest_live(&identity()), None);
    }

    #[test]
    fn a_cursor_from_another_journal_boot_or_the_future_is_broken() {
        let id = identity();
        assert_eq!(cursor("a", 1000).broken(&id), None);
        let mut c = cursor("a", 1001);
        assert!(c.broken(&id).is_some());
        c.position = 5;
        c.volume = "v0".into();
        assert!(c.broken(&id).is_some());
        c.volume = "v1".into();
        c.boot = "b0".into();
        assert!(c.broken(&id).is_some());
    }

    #[test]
    fn cursors_only_move_forward_unless_they_were_broken() {
        assert_eq!(advance(50, 40, false), 50);
        assert_eq!(advance(50, 60, false), 60);
        assert_eq!(advance(9_000, 40, true), 40);
    }

    #[test]
    fn the_table_survives_a_reopen_and_updates_are_atomic_and_locked() {
        let dir = tempfile::tempdir().unwrap();
        let store = CursorStore::open(&dir.path().join("state")).unwrap();
        assert_eq!(store.load().unwrap(), CursorTable::default());
        let layer = LayerId::generate().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        store
            .update(deadline, |t| t.layers.insert(layer, cursor("a", 7)))
            .unwrap()
            .unwrap();
        let reopened = CursorStore::open(&dir.path().join("state")).unwrap();
        assert_eq!(reopened.load().unwrap().layers[&layer].position, 7);
        // Held lock: an update gives up at its deadline instead of waiting.
        let _held = FileLock::acquire(&dir.path().join("state/cursors.lock")).unwrap();
        let soon = Instant::now() + Duration::from_millis(2);
        assert_eq!(store.update(soon, |_| ()).unwrap(), None);
    }
}
