//! The FSEvents journal reader (macOS; vcs.md section 7, "Journal reader and per-Layer
//! cursors" and "Checkpoint capture"). FSEvents keeps each volume's history while no program
//! runs, so a read can start from a saved event ID in a short-lived process.
//!
//! The reader is not a process of its own. It runs inside whichever hook, checkpoint or
//! command is active, and concurrent readers in several processes cooperate only through the
//! volume's reader state folder: the cursor table (under a short lock), the Layers' pending
//! files (atomic appends) and a folder of boundary markers. A read never holds the lock while
//! it waits on fseventsd, so readers never queue behind each other.
//!
//! One read, for one Layer:
//! 1. Start a file-level event stream over every live Layer's folder (and the markers
//!    folder), from the oldest live cursor.
//! 2. Wait for history replay to finish, write a fresh marker file, and wait for its event:
//!    the boundary (see [ffi::read_events] for why a flush alone isn't). Flush the stream.
//! 3. Route every event to the Layers by path prefix. The reading Layer's paths are returned;
//!    every other Layer's are appended to its pending file, then its cursor moves to the
//!    boundary. The reading Layer's cursor moves at [ChangeSource::commit].
//!
//! Folder renames and removals come back as `rescan` folders: FSEvents names the folder, not
//! the files that moved with it. Coverage is `Unbounded` when the cursor can't be trusted
//! (another journal identity, another boot, an ID newer than the journal's), when events
//! were dropped or IDs wrapped, or when the read didn't finish within its budget.

pub mod ffi;

use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use javelin_model::LayerId;

use crate::{
    cursor::{Cursor, CursorStore, Identity, JournalEvent, LayerEntry, Routed, advance, route},
    journal::{ChangeSource, Coverage, JournalRead},
    pending,
};

/// A read budget at least this long is a checkpoint's (vcs.md: 200 ms). Only such a read may
/// give up on history replay for the whole volume (see [Reader::read]).
pub const CHECKPOINT_BUDGET: Duration = Duration::from_millis(200);

/// Where a new Layer's cursor starts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Start {
    /// After every change made before registering: the Layer was just created or scanned.
    /// Found with a marker boundary, because the journal's newest ID lags changes still on
    /// their way to fseventsd; without it a fresh clone's own writes would flood the Layer's
    /// first read.
    Now,
    /// A saved event ID, replayed from FSEvents history.
    At(u64),
}

/// The FSEvents reader of one volume.
#[derive(Clone, Debug)]
pub struct Reader {
    state: PathBuf,
    watch_markers: PathBuf,
    store: CursorStore,
    device: libc::dev_t,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn canonical(path: &Path) -> io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

impl Reader {
    /// The reader for the volume holding `state`, its reader state folder (created if
    /// missing). Every Layer it serves must be on the same volume.
    pub fn open(state: &Path) -> io::Result<Self> {
        let store = CursorStore::open(state)?;
        let markers = state.join("markers");
        std::fs::create_dir_all(&markers)?;
        remove_old_markers(&markers);
        Ok(Self {
            state: state.to_path_buf(),
            watch_markers: canonical(&markers)?,
            store,
            device: ffi::device_of(state)?,
        })
    }

    pub fn state_folder(&self) -> &Path {
        &self.state
    }

    /// The journal's identity now. A volume that keeps no FSEvents history has none.
    pub fn identity(&self) -> io::Result<Identity> {
        let now = ffi::current_event_id();
        let volume = ffi::history_uuid(self.device)
            .map(|uuid| hex(&uuid))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "this volume keeps no FSEvents history",
                )
            })?;
        Ok(Identity {
            volume,
            boot: javelin_os::boot_id()?,
            now,
        })
    }

    /// Adds a Layer, or restarts a hibernated one, with its cursor at `start`. The Layer's
    /// folders must exist and be on this reader's volume.
    pub fn register(&self, entry: &LayerEntry, start: Start) -> io::Result<()> {
        let identity = self.identity()?;
        if ffi::device_of(&entry.folder)? != self.device {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is not on the volume of {}",
                    entry.folder.display(),
                    self.state.display()
                ),
            ));
        }
        let cursor = Cursor {
            folder: entry.folder.clone(),
            watch: canonical(&entry.folder)?,
            control: entry.control.clone(),
            watch_control: canonical(&entry.control).unwrap_or_else(|_| entry.control.clone()),
            pending: entry.pending.clone(),
            position: match start {
                Start::Now => self.boundary_now()?,
                Start::At(id) => id,
            },
            volume: identity.volume,
            boot: identity.boot,
            live: true,
        };
        self.update(|table| {
            table.layers.insert(entry.layer, cursor);
        })
    }

    /// An event ID that every change made before this call is at or below.
    fn boundary_now(&self) -> io::Result<u64> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let since = ffi::current_event_id();
        match ffi::read_events(
            std::slice::from_ref(&self.watch_markers),
            since,
            &self.marker(),
            deadline,
        )? {
            ffi::Outcome::Done { boundary, .. } => Ok(boundary),
            _ => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "FSEvents did not return a boundary marker within 10 s",
            )),
        }
    }

    /// A hibernated or closed Layer stops holding the oldest position back. It is read again
    /// only after [Reader::register], which restarts its cursor.
    pub fn park(&self, layer: LayerId) -> io::Result<()> {
        self.update(|table| {
            if let Some(cursor) = table.layers.get_mut(&layer) {
                cursor.live = false;
            }
        })
    }

    /// Removes a closed Layer.
    pub fn forget(&self, layer: LayerId) -> io::Result<()> {
        self.update(|table| {
            table.layers.remove(&layer);
        })
    }

    /// The Layer's cursor as stored.
    pub fn cursor(&self, layer: LayerId) -> io::Result<Option<Cursor>> {
        Ok(self.store.load()?.layers.remove(&layer))
    }

    /// The change source for one Layer.
    pub fn source(&self, layer: LayerId) -> LayerSource {
        LayerSource {
            reader: self.clone(),
            layer,
            uncommitted: None,
        }
    }

    fn update(&self, change: impl FnOnce(&mut crate::cursor::CursorTable)) -> io::Result<()> {
        // Registration is never on a hook's path; it may wait.
        let deadline = Instant::now() + Duration::from_secs(10);
        self.store
            .update(deadline, change)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "cursor table busy"))
    }

    /// A fresh marker path, named as the journal will name it. Never reused, so any event on
    /// it is this read's.
    fn marker(&self) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let name = format!(
            "{}.{}.{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        self.watch_markers.join(name)
    }

    /// Reads for `layer` within `budget`, routing every other live Layer's changes to its
    /// pending file. Returns what to report and where the Layer's cursor goes at commit.
    ///
    /// When history replay from the oldest cursor doesn't finish within a checkpoint's budget
    /// (the volume was quiet for a long time, so every cursor is far behind), the read gives
    /// up on history for every Layer: each live Layer behind "now" gets an unbounded record
    /// in its pending file and its cursor moves to now. That costs each one scan and lets the
    /// next read start from now; without it no read would ever finish again. A hook's
    /// shorter read never does this.
    fn read(&self, layer: LayerId, budget: Duration) -> io::Result<(JournalRead, Uncommitted)> {
        let deadline = Instant::now() + budget;
        // The table first, then "now": every position in the table is an ID some read was
        // already delivered, so it can't be newer than an ID read after it.
        let table = self.store.load()?;
        let identity = self.identity()?;
        let Some(mine) = table.layers.get(&layer).cloned() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Layer {layer} is not registered with this reader"),
            ));
        };
        let own_problem = if mine.live {
            mine.broken(&identity)
        } else {
            Some("the Layer is parked (hibernated or closed)".to_owned())
        };

        // Other Layers' untrustworthy cursors are fixed by whichever read sees them first:
        // an unbounded record, and a cursor restarted at now.
        let mut others: Vec<Moved> = Vec::new();
        let mut readable: Vec<(LayerId, &Cursor)> = Vec::new();
        for (id, cursor) in table.layers.iter().filter(|(_, c)| c.live) {
            match cursor.broken(&identity) {
                Some(reason) if *id != layer => {
                    others.push(Moved::reset(*id, reason, identity.now))
                }
                Some(_) => {}
                None => readable.push((*id, cursor)),
            }
        }

        let outcome = match readable.iter().map(|(_, c)| c.position).min() {
            None => None,
            Some(since) => {
                let mut paths: Vec<PathBuf> =
                    readable.iter().map(|(_, c)| c.watch.clone()).collect();
                paths.push(self.watch_markers.clone());
                Some(ffi::read_events(&paths, since, &self.marker(), deadline)?)
            }
        };

        let unbounded = |reason: String| JournalRead {
            paths: Vec::new(),
            rescan: Vec::new(),
            coverage: Coverage::Unbounded { reason },
        };
        let (read, end) = match outcome {
            Some(ffi::Outcome::Done {
                events, boundary, ..
            }) => {
                let events: Vec<JournalEvent> = events
                    .into_iter()
                    .filter(|e| !e.path.starts_with(&self.watch_markers))
                    .map(classify)
                    .collect();
                for (id, cursor) in readable.iter().filter(|(id, _)| *id != layer) {
                    others.push(Moved {
                        layer: *id,
                        routed: route(cursor, &events),
                        end: boundary,
                        reset: false,
                    });
                }
                let read = match &own_problem {
                    Some(reason) => unbounded(reason.clone()),
                    None => {
                        let routed = route(&mine, &events);
                        let coverage = match routed.unbounded {
                            Some(reason) => Coverage::Unbounded { reason },
                            None if !routed.rescan.is_empty() => Coverage::Bounded,
                            None => Coverage::Clean,
                        };
                        JournalRead {
                            paths: routed.paths,
                            rescan: routed.rescan,
                            coverage,
                        }
                    }
                };
                (read, boundary)
            }
            Some(timeout) => {
                let history = matches!(timeout, ffi::Outcome::HistoryTimeout);
                if history && budget >= CHECKPOINT_BUDGET {
                    let reason =
                        "journal history replay did not finish within a checkpoint's budget";
                    for (id, cursor) in readable.iter().filter(|(id, _)| *id != layer) {
                        if cursor.position < identity.now {
                            others.push(Moved::reset(*id, reason.into(), identity.now));
                        }
                    }
                }
                let reason = own_problem.clone().unwrap_or_else(|| {
                    let phase = if history { "history replay" } else { "flush" };
                    format!("the journal's {phase} did not finish within {budget:?}")
                });
                (unbounded(reason), identity.now)
            }
            None => (
                unbounded(own_problem.clone().unwrap_or_default()),
                identity.now,
            ),
        };

        // Durably mark the other Layers dirty first, then move their cursors. A kill in
        // between only repeats those records on the next read.
        for moved in &others {
            if let Some(cursor) = table.layers.get(&moved.layer)
                && !moved.routed.is_empty()
            {
                pending::append(&cursor.pending, &moved.routed.records())?;
            }
        }
        if !others.is_empty() {
            // The lock is short. If it stays busy past the deadline, the next read repeats this.
            let lock_deadline = deadline.max(Instant::now() + Duration::from_millis(5));
            self.store.update(lock_deadline, |table| {
                for moved in &others {
                    if let Some(cursor) = table.layers.get_mut(&moved.layer) {
                        cursor.position = advance(cursor.position, moved.end, moved.reset);
                        if moved.reset {
                            cursor.volume = identity.volume.clone();
                            cursor.boot = identity.boot.clone();
                        }
                    }
                }
            })?;
        }

        Ok((
            read,
            Uncommitted {
                end,
                overwrite: own_problem.is_some(),
                volume: identity.volume,
                boot: identity.boot,
            },
        ))
    }

    fn commit(&self, layer: LayerId, uncommitted: &Uncommitted) -> io::Result<()> {
        self.update(|table| {
            if let Some(cursor) = table.layers.get_mut(&layer) {
                cursor.position = advance(cursor.position, uncommitted.end, uncommitted.overwrite);
                cursor.volume = uncommitted.volume.clone();
                cursor.boot = uncommitted.boot.clone();
            }
        })
    }
}

/// A marker lives for one read, well under a minute. One older than that was left by a
/// reader that was killed; removing it is housekeeping only.
fn remove_old_markers(markers: &Path) {
    let Ok(entries) = std::fs::read_dir(markers) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > Duration::from_secs(60));
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Another Layer's share of one read: what to append to its pending file, and where its
/// cursor moves once that is done.
struct Moved {
    layer: LayerId,
    routed: Routed,
    end: u64,
    reset: bool,
}

impl Moved {
    fn reset(layer: LayerId, reason: String, now: u64) -> Self {
        Self {
            layer,
            routed: Routed {
                unbounded: Some(reason),
                ..Routed::default()
            },
            end: now,
            reset: true,
        }
    }
}

/// Turns one FSEvents event into what routing needs.
fn classify(event: ffi::RawEvent) -> JournalEvent {
    use ffi::*;
    const ITEM_REMOVED: u32 = 0x200;
    const ITEM_RENAMED: u32 = 0x800;
    const ITEM_IS_DIR: u32 = 0x20000;
    let flags = event.flags;
    let id = event.id;
    if flags & (USER_DROPPED | KERNEL_DROPPED) != 0 {
        return JournalEvent::Lost {
            id,
            path: None,
            reason: "FSEvents dropped events".into(),
        };
    }
    if flags & IDS_WRAPPED != 0 {
        return JournalEvent::Lost {
            id,
            path: None,
            reason: "FSEvents event IDs wrapped".into(),
        };
    }
    if flags & ROOT_CHANGED != 0 {
        return JournalEvent::Lost {
            id,
            path: Some(event.path),
            reason: "a watched folder moved".into(),
        };
    }
    if flags & (MUST_SCAN_SUBDIRS | MOUNT | UNMOUNT) != 0
        || (flags & ITEM_IS_DIR != 0 && flags & (ITEM_RENAMED | ITEM_REMOVED) != 0)
    {
        return JournalEvent::Rescan {
            id,
            path: event.path,
        };
    }
    JournalEvent::Changed {
        id,
        path: event.path,
    }
}

/// A read whose cursor move waits for commit.
#[derive(Clone, Debug)]
struct Uncommitted {
    end: u64,
    overwrite: bool,
    volume: String,
    boot: String,
}

/// One Layer's view of its volume's FSEvents reader.
#[derive(Debug)]
pub struct LayerSource {
    reader: Reader,
    layer: LayerId,
    uncommitted: Option<Uncommitted>,
}

impl ChangeSource for LayerSource {
    fn read(&mut self, budget: Duration) -> io::Result<JournalRead> {
        let (read, uncommitted) = self.reader.read(self.layer, budget)?;
        self.uncommitted = Some(uncommitted);
        Ok(read)
    }

    fn commit(&mut self) -> io::Result<()> {
        match self.uncommitted.take() {
            Some(uncommitted) => self.reader.commit(self.layer, &uncommitted),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pending::Record;
    use std::{collections::HashSet, fs};

    const BUDGET: Duration = Duration::from_secs(5);

    struct Fixture {
        _dir: tempfile::TempDir,
        root: PathBuf,
        reader: Reader,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            // Deliberately not canonical (/var/folders, not /private/var/folders): reads must
            // name paths as the Layer was registered.
            let root = dir.path().to_path_buf();
            let reader = Reader::open(&root.join("state")).unwrap();
            Self {
                _dir: dir,
                root,
                reader,
            }
        }

        fn layer(&self, name: &str, start: Start) -> (LayerEntry, LayerSource) {
            let entry = entry_in(&self.root, name);
            self.reader.register(&entry, start).unwrap();
            let source = self.reader.source(entry.layer);
            (entry, source)
        }
    }

    fn entry_in(root: &Path, name: &str) -> LayerEntry {
        let folder = root.join(name);
        let control = folder.join(".javelin");
        fs::create_dir_all(&control).unwrap();
        LayerEntry {
            layer: LayerId::generate().unwrap(),
            pending: control.join("pending"),
            folder,
            control,
        }
    }

    fn paths(read: &JournalRead) -> HashSet<PathBuf> {
        read.paths.iter().cloned().collect()
    }

    fn pending_paths(entry: &LayerEntry) -> HashSet<PathBuf> {
        pending::read(&entry.pending)
            .unwrap()
            .into_iter()
            .filter_map(|r| match r {
                Record::Path(p) | Record::Rescan(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_kind_of_change_shows_up_in_the_next_read() {
        let fx = Fixture::new();
        let folder = fx.root.join("a");
        fs::create_dir_all(&folder).unwrap();
        for name in ["old", "doomed", "meta"] {
            fs::write(folder.join(name), b"before").unwrap();
        }
        fs::create_dir(folder.join("dir")).unwrap();
        let (a, mut source) = fx.layer("a", Start::Now);

        fs::write(a.folder.join("new"), b"created").unwrap();
        fs::write(a.folder.join("old"), b"written").unwrap();
        fs::rename(a.folder.join("old"), a.folder.join("renamed")).unwrap();
        fs::remove_file(a.folder.join("doomed")).unwrap();
        let meta = a.folder.join("meta");
        let mut perms = fs::metadata(&meta).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o600);
        fs::set_permissions(&meta, perms).unwrap();
        fs::rename(a.folder.join("dir"), a.folder.join("moved-dir")).unwrap();
        fs::write(a.control.join("own-file"), b"javelin's").unwrap();

        let read = source.read(BUDGET).unwrap();
        let got = paths(&read);
        for name in ["new", "old", "renamed", "doomed", "meta"] {
            assert!(
                got.contains(&a.folder.join(name)),
                "{name} missing from {got:?}"
            );
        }
        let rescan: HashSet<_> = read.rescan.iter().cloned().collect();
        assert!(rescan.contains(&a.folder.join("moved-dir")), "{rescan:?}");
        assert!(rescan.contains(&a.folder.join("dir")), "{rescan:?}");
        assert!(
            got.iter()
                .chain(&rescan)
                .all(|p| !p.starts_with(&a.control))
        );
        assert_eq!(read.coverage, Coverage::Bounded);
        source.commit().unwrap();

        let again = source.read(BUDGET).unwrap();
        assert!(
            again.paths.is_empty() && again.rescan.is_empty(),
            "{again:?}"
        );
        assert_eq!(again.coverage, Coverage::Clean);
    }

    #[test]
    fn two_layers_each_get_only_their_own_paths_from_one_read() {
        let fx = Fixture::new();
        let (a, mut source_a) = fx.layer("a", Start::Now);
        let (b, mut source_b) = fx.layer("b", Start::Now);
        fs::write(a.folder.join("x"), b"a").unwrap();
        fs::write(b.folder.join("y"), b"b").unwrap();

        let read = source_a.read(BUDGET).unwrap();
        assert_eq!(paths(&read), HashSet::from([a.folder.join("x")]));
        // The same read routed b's change to b's pending file and moved b's cursor past it.
        assert_eq!(pending_paths(&b), HashSet::from([b.folder.join("y")]));
        assert!(pending_paths(&a).is_empty());
        let read_b = source_b.read(BUDGET).unwrap();
        assert!(read_b.paths.is_empty(), "{read_b:?}");
        assert_eq!(read_b.coverage, Coverage::Clean);
    }

    #[test]
    fn a_cursor_moves_only_on_commit_and_an_uncommitted_read_comes_back() {
        let fx = Fixture::new();
        let (a, mut source) = fx.layer("a", Start::Now);
        let before = fx.reader.cursor(a.layer).unwrap().unwrap().position;
        fs::write(a.folder.join("x"), b"1").unwrap();
        let first = source.read(BUDGET).unwrap();
        assert!(paths(&first).contains(&a.folder.join("x")));
        assert_eq!(fx.reader.cursor(a.layer).unwrap().unwrap().position, before);

        let mut other = fx.reader.source(a.layer);
        let second = other.read(BUDGET).unwrap();
        assert!(paths(&second).contains(&a.folder.join("x")));
        other.commit().unwrap();
        assert!(fx.reader.cursor(a.layer).unwrap().unwrap().position > before);
        let third = source.read(BUDGET).unwrap();
        assert!(third.paths.is_empty(), "{third:?}");
    }

    #[test]
    fn history_replays_from_an_id_saved_before_the_reader_existed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("a");
        fs::create_dir_all(folder.join(".javelin")).unwrap();
        let saved = ffi::current_event_id();
        let written: Vec<_> = (0..20).map(|i| folder.join(format!("f{i}"))).collect();
        for path in &written {
            fs::write(path, b"while no reader ran").unwrap();
        }

        let reader = Reader::open(&dir.path().join("state")).unwrap();
        let entry = entry_in(dir.path(), "a");
        reader.register(&entry, Start::At(saved)).unwrap();
        let read = reader.source(entry.layer).read(BUDGET).unwrap();
        let got = paths(&read);
        for path in &written {
            assert!(got.contains(path), "{} not replayed", path.display());
        }
        assert_eq!(read.coverage, Coverage::Clean);
    }

    #[test]
    fn an_impossible_saved_id_is_unbounded_until_commit_restarts_the_cursor() {
        let fx = Fixture::new();
        let future = ffi::current_event_id() + 1_000_000_000_000;
        let (a, mut source) = fx.layer("a", Start::At(future));
        let read = source.read(BUDGET).unwrap();
        assert!(
            matches!(read.coverage, Coverage::Unbounded { .. }),
            "{read:?}"
        );
        source.commit().unwrap();
        let position = fx.reader.cursor(a.layer).unwrap().unwrap().position;
        assert!(position <= ffi::current_event_id());
        fs::write(a.folder.join("x"), b"1").unwrap();
        let read = source.read(BUDGET).unwrap();
        assert_eq!(read.coverage, Coverage::Clean);
        assert!(paths(&read).contains(&a.folder.join("x")));
    }

    #[test]
    fn a_changed_journal_identity_or_boot_is_unbounded_and_fixed_by_any_read() {
        let fx = Fixture::new();
        let (a, mut source_a) = fx.layer("a", Start::Now);
        let (b, mut source_b) = fx.layer("b", Start::Now);
        let (c, _) = fx.layer("c", Start::Now);
        let deadline = Instant::now() + BUDGET;
        fx.reader
            .store
            .update(deadline, |t| {
                t.layers.get_mut(&a.layer).unwrap().volume = "another-journal".into();
                t.layers.get_mut(&b.layer).unwrap().boot = "an-earlier-boot".into();
            })
            .unwrap()
            .unwrap();
        let read = source_a.read(BUDGET).unwrap();
        assert!(
            matches!(read.coverage, Coverage::Unbounded { .. }),
            "{read:?}"
        );
        // a's read found b's cursor untrustworthy: b gets an unbounded record and a fresh
        // cursor, so b's own next read is clean again.
        let records = pending::read(&b.pending).unwrap();
        assert!(
            records.iter().any(|r| matches!(r, Record::Unbounded(_))),
            "{records:?}"
        );
        assert!(pending::read(&c.pending).unwrap().is_empty());
        assert_eq!(source_b.read(BUDGET).unwrap().coverage, Coverage::Clean);
        source_a.commit().unwrap();
        assert_eq!(source_a.read(BUDGET).unwrap().coverage, Coverage::Clean);
    }

    #[test]
    fn a_parked_layer_stops_holding_back_and_reads_unbounded_until_registered() {
        let fx = Fixture::new();
        let (a, mut source_a) = fx.layer("a", Start::Now);
        let (b, mut source_b) = fx.layer("b", Start::At(1));
        fx.reader.park(b.layer).unwrap();
        // b's ancient cursor would make every read replay the volume's whole history.
        fs::write(a.folder.join("x"), b"1").unwrap();
        let read = source_a.read(Duration::from_secs(2)).unwrap();
        assert_eq!(read.coverage, Coverage::Clean, "{read:?}");
        let parked = source_b.read(BUDGET).unwrap();
        assert!(matches!(parked.coverage, Coverage::Unbounded { .. }));
        fx.reader.register(&b, Start::Now).unwrap();
        assert_eq!(source_b.read(BUDGET).unwrap().coverage, Coverage::Clean);
        fx.reader.forget(b.layer).unwrap();
        assert!(fx.reader.cursor(b.layer).unwrap().is_none());
        assert!(source_b.read(BUDGET).is_err());
    }

    #[test]
    fn a_read_that_cannot_finish_in_its_budget_is_unbounded() {
        let fx = Fixture::new();
        let (_a, mut source) = fx.layer("a", Start::Now);
        let read = source.read(Duration::ZERO).unwrap();
        assert!(
            matches!(read.coverage, Coverage::Unbounded { .. }),
            "{read:?}"
        );
    }

    #[test]
    fn write_then_read_a_thousand_times_misses_nothing() {
        let fx = Fixture::new();
        let threads: Vec<_> = (0..10)
            .map(|t| {
                let (entry, mut source) = fx.layer(&format!("l{t}"), Start::Now);
                std::thread::spawn(move || {
                    // Another thread's read may have routed this write to this Layer's
                    // pending file first; that is the Layer being durably marked dirty.
                    let (mut misses, mut unclean, mut offset) = (Vec::new(), Vec::new(), 0);
                    for i in 0..100 {
                        let path = entry.folder.join(format!("w{i}"));
                        fs::write(&path, b"x").unwrap();
                        let read = source.read(BUDGET).unwrap();
                        let (routed, next) = pending::read_from(&entry.pending, offset).unwrap();
                        offset = next;
                        let found = read.paths.contains(&path)
                            || routed.contains(&Record::Path(path.clone()));
                        if !found {
                            misses.push(path);
                        }
                        if read.coverage != Coverage::Clean {
                            unclean.push(read.coverage);
                        }
                        source.commit().unwrap();
                    }
                    (misses, unclean)
                })
            })
            .collect();
        let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let misses: Vec<_> = results.iter().flat_map(|r| &r.0).collect();
        let unclean: Vec<_> = results.iter().flat_map(|r| &r.1).collect();
        assert!(misses.is_empty(), "{} missed: {misses:?}", misses.len());
        assert!(unclean.is_empty(), "{unclean:?}");
    }

    const CHILD_ENV: &str = "JAVELIN_FSEVENTS_CHILD";

    /// The other process of the concurrency test: reads Layer b until told to stop, recording
    /// every path it was given. Does nothing unless started by that test.
    #[test]
    fn child_reader_process() {
        let Ok(spec) = std::env::var(CHILD_ENV) else {
            return;
        };
        let parts: Vec<&str> = spec.split('\n').collect();
        let reader = Reader::open(Path::new(parts[0])).unwrap();
        let layer = LayerId::parse(parts[1]).unwrap();
        let (out, stop) = (Path::new(parts[2]), Path::new(parts[3]));
        let mut source = reader.source(layer);
        let mut seen = Vec::new();
        loop {
            let stopping = stop.exists();
            let read = source.read(BUDGET).unwrap();
            assert_eq!(read.coverage, Coverage::Clean);
            seen.extend(read.paths);
            source.commit().unwrap();
            if stopping {
                break;
            }
        }
        let text: Vec<String> = seen.iter().map(|p| p.display().to_string()).collect();
        fs::write(out, text.join("\n")).unwrap();
    }

    #[test]
    fn a_second_process_reading_concurrently_loses_nothing() {
        let fx = Fixture::new();
        let (a, mut source_a) = fx.layer("a", Start::Now);
        let (b, _) = fx.layer("b", Start::Now);
        let out = fx.root.join("child-seen");
        let stop = fx.root.join("child-stop");
        let spec = format!(
            "{}\n{}\n{}\n{}",
            fx.reader.state_folder().display(),
            b.layer,
            out.display(),
            stop.display()
        );
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "fsevents::tests::child_reader_process",
                "--nocapture",
            ])
            .env(CHILD_ENV, spec)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();

        let mut seen_a = HashSet::new();
        let mut written_a = Vec::new();
        let mut written_b = Vec::new();
        for i in 0..60 {
            let pa = a.folder.join(format!("a{i}"));
            let pb = b.folder.join(format!("b{i}"));
            fs::write(&pa, b"a").unwrap();
            fs::write(&pb, b"b").unwrap();
            written_a.push(pa);
            written_b.push(pb);
            let read = source_a.read(BUDGET).unwrap();
            assert_eq!(read.coverage, Coverage::Clean);
            seen_a.extend(read.paths);
            source_a.commit().unwrap();
        }
        fs::write(&stop, b"").unwrap();
        assert!(child.wait().unwrap().success());

        seen_a.extend(source_a.read(BUDGET).unwrap().paths);
        seen_a.extend(pending_paths(&a));
        let mut seen_b: HashSet<PathBuf> = fs::read_to_string(&out)
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect();
        seen_b.extend(pending_paths(&b));
        for path in &written_a {
            assert!(seen_a.contains(path), "lost {}", path.display());
        }
        for path in &written_b {
            assert!(seen_b.contains(path), "lost {}", path.display());
        }
    }
}
