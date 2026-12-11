//! The queue folder (vcs.md section 8, "Pending items"; section 10, "The OS retry job"). It holds
//! one item per Layer with unsent log records and one per queued Publish, and only sendable
//! ones, because the OS starts `javelin sync` whenever it is non-empty. Conflicted, refused and
//! unsendable items (an expired sign-in, a diverged Layer) live in a sibling folder with a
//! record of why, so they never trigger the job; signing in again moves the unsendable back.
//!
//! A Layer item is an empty file, or holds a checkpoint's "send through this position now"
//! request. A Publish item is the frozen request itself.

use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use javelin_model::{ActionId, ContentId, LayerId, Position, RepoPath};
use javelin_os::{FileLock, ProcessRef};
use serde::{Deserialize, Serialize};

use crate::{
    error::Error,
    logs::LayerLogs,
    node::{FrozenRequest, PublishRequest, Tail},
};

const LAYER: &str = "layer-";
const PUBLISH: &str = "publish-";
const WHY: &str = ".why";
const MAGIC: &[u8; 8] = b"JVPUBQ1\n";

/// One queue item's name. One per Layer of each kind, so "one outstanding Publish per
/// Layer" is the folder's own shape.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum ItemName {
    Layer(LayerId),
    Publish(LayerId),
}

impl ItemName {
    pub fn file_name(&self) -> String {
        match self {
            Self::Layer(layer) => format!("{LAYER}{layer}"),
            Self::Publish(layer) => format!("{PUBLISH}{layer}"),
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        if let Some(id) = name.strip_prefix(LAYER) {
            return LayerId::parse(id).ok().map(Self::Layer);
        }
        name.strip_prefix(PUBLISH)
            .and_then(|id| LayerId::parse(id).ok())
            .map(Self::Publish)
    }

    pub fn layer(&self) -> LayerId {
        match self {
            Self::Layer(layer) | Self::Publish(layer) => *layer,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayerItem {
    pub layer: LayerId,
    /// A checkpoint asked for the log through here at once, outside the window.
    pub send_now: Option<Position>,
}

/// The sendable items, Layer logs first: logs drain before Publishes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Items {
    pub layers: Vec<LayerItem>,
    pub publishes: Vec<LayerId>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishItem {
    pub request: FrozenRequest,
    /// Set and flushed before the first network send; from then on the item is never edited
    /// or replaced, only resolved.
    pub sent: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct QueuedPublish {
    /// The action ID in effect: a replaced unsent request keeps the one it had.
    pub action: ActionId,
    pub replaced: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParkReason {
    /// The sign-in expired; moved back by `restore_unsendable`.
    Unauthorized,
    /// No node is known for the Layer; moved back by `restore_unsendable`.
    NoRoute,
    /// The node holds other records at the Layer's position (`layer_diverged`).
    LayerDiverged,
    /// A Publish came back with a conflict.
    Conflict,
    /// The node refused the item.
    Refused,
}

/// Why an item sits in the unsendable folder, for status.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Why {
    pub reason: ParkReason,
    pub code: String,
    pub detail: String,
    #[serde(default)]
    pub conflicts: Vec<RepoPath>,
    #[serde(default)]
    pub tail: Option<Tail>,
    /// A Publish parked because its Layer's log is parked: it carries the log's reason and
    /// goes back to the queue folder when the log does.
    #[serde(default)]
    pub waits_on_log: bool,
}

impl Why {
    pub fn new(reason: ParkReason, code: &str, detail: impl Into<String>) -> Self {
        Self {
            reason,
            code: code.into(),
            detail: detail.into(),
            conflicts: Vec::new(),
            tail: None,
            waits_on_log: false,
        }
    }

    /// The reason for a Publish whose Layer's log is parked for `log`.
    pub fn behind_parked_log(log: &Why) -> Self {
        let mut why = log.clone();
        why.detail = format!("waits on its Layer's log, which is parked: {}", log.detail);
        why.waits_on_log = true;
        why
    }
}

/// The queue folder and its unsendable sibling. Both are explicit: the machine layout decides
/// where they are.
#[derive(Clone, Debug)]
pub struct QueueFolder {
    queue: PathBuf,
    unsendable: PathBuf,
}

impl QueueFolder {
    pub fn new(queue: impl Into<PathBuf>, unsendable: impl Into<PathBuf>) -> Self {
        Self {
            queue: queue.into(),
            unsendable: unsendable.into(),
        }
    }

    pub fn queue_dir(&self) -> &Path {
        &self.queue
    }

    pub fn unsendable_dir(&self) -> &Path {
        &self.unsendable
    }

    pub(crate) fn item(&self, name: ItemName) -> PathBuf {
        self.queue.join(name.file_name())
    }

    pub(crate) fn parked_path(&self, name: ItemName) -> PathBuf {
        self.unsendable.join(name.file_name())
    }

    fn why_path(&self, name: ItemName) -> PathBuf {
        self.unsendable.join(format!("{}{WHY}", name.file_name()))
    }

    /// The save path's one cheap call: under the Layer's save lock, before appending a record,
    /// make sure the Layer has an item. Usually a single `open` that finds the item there.
    /// Never flushed: a checkpoint keeps its one flush, and an item lost in a power cut is
    /// recreated by `repair`. Returns whether it created the item.
    pub fn ensure_layer_item(&self, save_lock: &FileLock, layer: LayerId) -> io::Result<bool> {
        let name = ItemName::Layer(layer);
        // A parked Layer stays parked: new saves must not put it back where it would wake the
        // OS job only to be parked again. Checked first, so no marker is ever made for it;
        // park and unpark take the same lock, so the answer holds until this returns.
        if self.parked_path(name).exists() {
            hook("parked", save_lock);
            return Ok(false);
        }
        let path = self.item(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.create_queue_dir()?;
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Ok(_) => Ok(true),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Creates the queue folder, durable from the start: a sent mark flushed into it must not
    /// vanish with a folder entry that was never flushed.
    fn create_queue_dir(&self) -> io::Result<()> {
        create_durable_dir(&self.queue)
    }

    /// A checkpoint's request to send the Layer's log through `through` at once. Under the save
    /// lock; follow it with `wake_sender`.
    pub fn request_send_now(
        &self,
        _save_lock: &FileLock,
        layer: LayerId,
        through: Position,
    ) -> io::Result<()> {
        let name = ItemName::Layer(layer);
        if self.parked_path(name).exists() {
            return Ok(());
        }
        self.create_queue_dir()?;
        fs::write(self.item(name), through.get().to_string())
    }

    /// Queues a Publish snapshot, written and flushed before this returns (vcs.md section 10,
    /// "Queued Publish"). Under the Layer's save lock. An unsent request is replaced by the
    /// newer snapshot and keeps its action ID; a sent one refuses with `publish_in_flight`;
    /// a conflicted one refuses until the agent or owner acts.
    pub fn queue_publish(
        &self,
        _save_lock: &FileLock,
        request: &PublishRequest,
    ) -> Result<QueuedPublish, Error> {
        let name = ItemName::Publish(request.layer);
        if let Some(why) = self.parked_why(name)? {
            let item = read_item(&self.parked_path(name))?;
            let action = match item.as_ref().map(|item| item.request.request()) {
                Some(Ok(parked)) => parked.action,
                _ => request.action,
            };
            return Err(match why.reason {
                ParkReason::Conflict => Error::Conflicted { action },
                _ => Error::PublishInFlight {
                    action,
                    sent: item.is_some_and(|item| item.sent),
                },
            });
        }
        let mut request = request.clone();
        let mut replaced = false;
        if let Some(existing) = self.read_publish(request.layer)? {
            let existing_request = existing
                .request
                .request()
                .map_err(|error| Error::Corrupt(format!("queued Publish: {error}")))?;
            if existing.sent {
                return Err(Error::PublishInFlight {
                    action: existing_request.action,
                    sent: true,
                });
            }
            request.action = existing_request.action;
            replaced = true;
        }
        // The folder's own entry too, even if it exists: its creator may have died before
        // flushing it, and this acknowledgement promises the Publish survives a power loss.
        fs::create_dir_all(&self.queue)?;
        flush_parent(&self.queue)?;
        write_atomic(&self.item(name), &encode(&request.freeze(), false), true)?;
        Ok(QueuedPublish {
            action: request.action,
            replaced,
        })
    }

    pub fn read_publish(&self, layer: LayerId) -> io::Result<Option<PublishItem>> {
        read_item(&self.item(ItemName::Publish(layer)))
    }

    /// A parked Publish's request, for status.
    pub fn read_parked_publish(&self, layer: LayerId) -> io::Result<Option<PublishItem>> {
        read_item(&self.parked_path(ItemName::Publish(layer)))
    }

    /// Freezes a queued Publish before its first send: sets and flushes the "sent" mark. Under
    /// the save lock, so every drainer sends the same frozen request; `item` is the one the
    /// caller read under that same lock. A sent mark already visible may be one a killed
    /// drainer renamed into place before its folder flush, so it is flushed here before anyone
    /// trusts it. Returns the item and whether it was already sent before this call.
    pub(crate) fn mark_sent(
        &self,
        _save_lock: &FileLock,
        layer: LayerId,
        mut item: PublishItem,
    ) -> io::Result<(PublishItem, bool)> {
        let was_sent = item.sent;
        if was_sent {
            flush_dir(&self.queue)?;
        } else {
            write_atomic(
                &self.item(ItemName::Publish(layer)),
                &encode(&item.request, true),
                true,
            )?;
            item.sent = true;
        }
        Ok((item, was_sent))
    }

    /// Removes a Publish once its outcome is known, only if the queue still holds the exact
    /// frozen request that produced it: a late answer never removes a newer Publish.
    pub(crate) fn remove_publish_if(
        &self,
        _save_lock: &FileLock,
        layer: LayerId,
        frozen: &FrozenRequest,
    ) -> io::Result<bool> {
        if !self.holds_frozen(layer, frozen)? {
            return Ok(false);
        }
        self.remove(ItemName::Publish(layer))?;
        Ok(true)
    }

    /// Parks a Publish for the outcome of the exact frozen request it still holds.
    pub(crate) fn park_publish_if(
        &self,
        save_lock: &FileLock,
        layer: LayerId,
        frozen: &FrozenRequest,
        why: &Why,
    ) -> io::Result<bool> {
        if !self.holds_frozen(layer, frozen)? {
            return Ok(false);
        }
        self.park(save_lock, ItemName::Publish(layer), why)
    }

    pub(crate) fn holds_frozen(&self, layer: LayerId, frozen: &FrozenRequest) -> io::Result<bool> {
        Ok(self
            .read_publish(layer)?
            .is_some_and(|item| item.sent && item.request == *frozen))
    }

    pub fn contains(&self, name: ItemName) -> bool {
        self.item(name).exists()
    }

    /// The sendable items. Leftover temporary files of dead writers are removed on the way,
    /// so the folder can empty and the OS job can stop.
    pub fn list(&self) -> io::Result<Items> {
        let mut items = Items::default();
        let entries = match fs::read_dir(&self.queue) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(items),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            match ItemName::parse(name) {
                Some(ItemName::Layer(layer)) => {
                    let send_now = match entry.metadata() {
                        Ok(meta) if meta.len() > 0 => fs::read_to_string(entry.path())
                            .ok()
                            .and_then(|text| text.trim().parse().ok())
                            .map(Position),
                        _ => None,
                    };
                    items.layers.push(LayerItem { layer, send_now });
                }
                Some(ItemName::Publish(layer)) => items.publishes.push(layer),
                None => sweep_temporary(&entry.path(), name)?,
            }
        }
        items.layers.sort_by_key(|item| item.layer);
        items.publishes.sort();
        Ok(items)
    }

    /// True when the queue folder holds nothing at all, the condition the OS job waits for.
    pub fn is_empty(&self) -> io::Result<bool> {
        self.list()?;
        match fs::read_dir(&self.queue) {
            Ok(mut entries) => Ok(entries.next().is_none()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        }
    }

    pub fn remove(&self, name: ItemName) -> io::Result<()> {
        remove_if_present(&self.item(name))
    }

    /// Moves an item to the unsendable folder with its reason, under the Layer's save lock so
    /// it never interleaves with a save's item check. The reason is written first, so a parked
    /// item always has one. Returns false if the item was already gone.
    pub fn park(&self, _save_lock: &FileLock, name: ItemName, why: &Why) -> io::Result<bool> {
        create_durable_dir(&self.unsendable)?;
        let text = serde_json::to_vec(why).map_err(io::Error::other)?;
        write_atomic(&self.why_path(name), &text, false)?;
        match rename(self.item(name), self.parked_path(name)) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !self.parked_path(name).exists() {
                    remove_if_present(&self.why_path(name))?;
                }
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub fn parked_why(&self, name: ItemName) -> io::Result<Option<Why>> {
        if !self.parked_path(name).exists() {
            return Ok(None);
        }
        match fs::read(self.why_path(name)) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(Why::new(
                ParkReason::Refused,
                "unknown",
                "parked without a reason record",
            ))),
            Err(error) => Err(error),
        }
    }

    /// Every parked item and why, for status.
    pub fn parked(&self) -> io::Result<Vec<(ItemName, Why)>> {
        let entries = match fs::read_dir(&self.unsendable) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut parked = Vec::new();
        for entry in entries {
            let file_name = entry?.file_name();
            if let Some(name) = file_name.to_str().and_then(ItemName::parse)
                && let Some(why) = self.parked_why(name)?
            {
                parked.push((name, why));
            }
        }
        parked.sort_by_key(|(name, _)| *name);
        Ok(parked)
    }

    /// Signing in again: items parked for an expired sign-in or a missing route go back to
    /// the queue folder. Conflicts, refusals and diverged Layers stay. Returns the count.
    /// Each under its Layer's save lock, with its reason read again under that lock: the
    /// listing is only a candidate list, since another sign-in or a drainer may have moved or
    /// re-parked the item before the lock was taken.
    pub fn restore_unsendable(&self, logs: &dyn LayerLogs) -> io::Result<usize> {
        let restorable =
            |why: &Why| matches!(why.reason, ParkReason::Unauthorized | ParkReason::NoRoute);
        let mut restored = 0;
        for (name, why) in self.parked()? {
            if !restorable(&why) {
                continue;
            }
            let lock = FileLock::acquire(&logs.save_lock(name.layer()))?;
            hook("restoring", &lock);
            if self.parked_why(name)?.is_some_and(|why| restorable(&why)) {
                self.unpark(&lock, name)?;
                restored += 1;
            }
        }
        Ok(restored)
    }

    /// Moves one parked item back to the queue folder (after the agent or recovery settled
    /// what parked it). Under the Layer's save lock. A Layer's log brings back the Publish
    /// that was parked waiting on it.
    pub fn unpark(&self, _save_lock: &FileLock, name: ItemName) -> io::Result<()> {
        self.move_back(name)?;
        if let ItemName::Layer(layer) = name {
            let publish = ItemName::Publish(layer);
            if self
                .parked_why(publish)?
                .is_some_and(|why| why.waits_on_log)
            {
                self.move_back(publish)?;
            }
        }
        Ok(())
    }

    fn move_back(&self, name: ItemName) -> io::Result<()> {
        self.create_queue_dir()?;
        match rename(self.parked_path(name), self.item(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        remove_if_present(&self.why_path(name))
    }

    /// Drops a parked item for good (a conflicted Publish the agent gave up on).
    pub fn discard_parked(&self, name: ItemName) -> io::Result<()> {
        remove_if_present(&self.parked_path(name))?;
        remove_if_present(&self.why_path(name))
    }

    /// The login-time repair: recreates the item of every Layer whose log is ahead of its
    /// acknowledged position, which covers an item lost in a crash. Returns how many it made.
    pub fn repair(&self, logs: &dyn LayerLogs) -> io::Result<usize> {
        let mut created = 0;
        for layer in logs.unsent_layers()? {
            let lock = FileLock::acquire(&logs.save_lock(layer))?;
            if self.ensure_layer_item(&lock, layer)? {
                created += 1;
            }
        }
        Ok(created)
    }
}

/// Test hooks: a point inside an operation where a test runs another actor's step, and a
/// record of every folder flush, so ordering and durability are checked without timing.
#[cfg(test)]
pub(crate) mod probe {
    use std::{cell::RefCell, path::PathBuf};

    use javelin_os::FileLock;

    /// Runs with the point's name and the save lock the operation holds there.
    type Hook = Box<dyn FnMut(&'static str, &FileLock)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = RefCell::new(None);
        static FLUSHED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn set_hook(hook: impl FnMut(&'static str, &FileLock) + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn hook(point: &'static str, lock: &FileLock) {
        let taken = HOOK.with(|slot| slot.borrow_mut().take());
        if let Some(mut hook) = taken {
            hook(point, lock);
            HOOK.with(|slot| {
                slot.borrow_mut().get_or_insert(hook);
            });
        }
    }

    pub(crate) fn flushed(dir: &std::path::Path) {
        FLUSHED.with(|list| list.borrow_mut().push(dir.to_path_buf()));
    }

    pub(crate) fn take_flushed() -> Vec<PathBuf> {
        FLUSHED.with(|list| std::mem::take(&mut *list.borrow_mut()))
    }

    /// One step that decides what survives a power loss, or a request reaching the node.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) enum Op {
        /// `write_atomic`: durable on return when `durable`; otherwise its name may reach
        /// the disk before its bytes do.
        Write {
            path: PathBuf,
            bytes: Vec<u8>,
            durable: bool,
        },
        Remove {
            path: PathBuf,
        },
        Rename {
            from: PathBuf,
            to: PathBuf,
        },
        Flush {
            dir: PathBuf,
        },
        /// A Publish request arrived at the node, as these bytes.
        Received {
            bytes: Vec<u8>,
        },
    }

    thread_local! {
        static TRACE: RefCell<Option<Vec<Op>>> = const { RefCell::new(None) };
    }

    pub(crate) fn start_trace() {
        TRACE.with(|trace| *trace.borrow_mut() = Some(Vec::new()));
    }

    pub(crate) fn take_trace() -> Vec<Op> {
        TRACE.with(|trace| trace.borrow_mut().take().unwrap_or_default())
    }

    pub(crate) fn record(op: Op) {
        TRACE.with(|trace| {
            if let Some(trace) = trace.borrow_mut().as_mut() {
                trace.push(op);
            }
        });
    }
}

fn hook(_point: &'static str, _lock: &FileLock) {
    #[cfg(test)]
    probe::hook(_point, _lock);
}

/// Creates a folder and flushes its parent, so the folder's own entry survives a power loss.
fn create_durable_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    flush_parent(dir)
}

fn flush_parent(dir: &Path) -> io::Result<()> {
    match dir.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        Some(parent) => flush_dir(parent),
        None => Ok(()),
    }
}

fn flush_dir(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    {
        probe::flushed(dir);
        probe::record(probe::Op::Flush {
            dir: dir.to_path_buf(),
        });
    }
    javelin_os::flush_dir(dir)
}

/// `javelin_os::write_atomic`, seen by the power-loss model in tests.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], durable: bool) -> io::Result<()> {
    javelin_os::write_atomic(path, bytes, durable)?;
    #[cfg(test)]
    probe::record(probe::Op::Write {
        path: path.to_path_buf(),
        bytes: bytes.to_vec(),
        durable,
    });
    Ok(())
}

fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    fs::rename(from.as_ref(), to.as_ref())?;
    #[cfg(test)]
    probe::record(probe::Op::Rename {
        from: from.as_ref().to_path_buf(),
        to: to.as_ref().to_path_buf(),
    });
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    #[cfg(test)]
    if path.exists() {
        probe::record(probe::Op::Remove {
            path: path.to_path_buf(),
        });
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// `write_atomic` names its temporary `<name>.tmp.<pid>.<n>`. One left by a killed writer
/// would keep the folder non-empty for good, so it goes once its process is gone.
fn sweep_temporary(path: &Path, name: &str) -> io::Result<()> {
    let Some(pid) = name
        .split_once(".tmp.")
        .and_then(|(_, rest)| rest.split('.').next())
        .and_then(|pid| pid.parse::<u32>().ok())
    else {
        return Ok(());
    };
    // A start time that can't be read means "alive": nothing is removed without proof.
    if matches!(ProcessRef::of(pid), Ok(None)) {
        remove_if_present(path)?;
    }
    Ok(())
}

fn encode(request: &FrozenRequest, sent: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAGIC.len() + 9 + request.bytes.len() + 32);
    out.extend_from_slice(MAGIC);
    out.push(u8::from(sent));
    out.extend_from_slice(&(request.bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&request.bytes);
    let sum = ContentId::of(&out);
    out.extend_from_slice(sum.as_bytes());
    out
}

pub(crate) fn read_item(path: &Path) -> io::Result<Option<PublishItem>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let corrupt = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is corrupt", path.display()),
        )
    };
    let header = MAGIC.len() + 9;
    if bytes.len() < header + 32 || &bytes[..MAGIC.len()] != MAGIC {
        return Err(corrupt());
    }
    let (body, sum) = bytes.split_at(bytes.len() - 32);
    if ContentId::of(body).as_bytes() != sum {
        return Err(corrupt());
    }
    let sent = match body[MAGIC.len()] {
        0 => false,
        1 => true,
        _ => return Err(corrupt()),
    };
    let length = u64::from_le_bytes(
        body[MAGIC.len() + 1..header]
            .try_into()
            .map_err(|_| corrupt())?,
    );
    if length != (body.len() - header) as u64 {
        return Err(corrupt());
    }
    Ok(Some(PublishItem {
        request: FrozenRequest {
            bytes: body[header..].to_vec(),
        },
        sent,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::{FolderLogs, Record};

    fn setup() -> (tempfile::TempDir, QueueFolder, FolderLogs) {
        let dir = tempfile::tempdir().unwrap();
        let queue = QueueFolder::new(dir.path().join("queue"), dir.path().join("unsendable"));
        let logs = FolderLogs::new(dir.path().join("logs")).unwrap();
        (dir, queue, logs)
    }

    fn request(layer: LayerId, checkpoint: u64) -> PublishRequest {
        PublishRequest {
            action: ActionId::generate().unwrap(),
            layer,
            observed_base: 0,
            checkpoint: Position(checkpoint),
            changes: Vec::new(),
        }
    }

    #[test]
    fn a_layer_item_exists_before_its_first_unsent_record() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        assert!(queue.ensure_layer_item(&lock, layer).unwrap());
        assert!(queue.contains(ItemName::Layer(layer)));
        assert_eq!(logs.positions(layer).unwrap().unwrap().tail, Position::ZERO);
        logs.append(&lock, layer, &Record::payload(b"one")).unwrap();
        assert!(!queue.ensure_layer_item(&lock, layer).unwrap());
        let items = queue.list().unwrap();
        assert_eq!(items.layers.len(), 1);
        assert_eq!(items.layers[0].send_now, None);
        queue.request_send_now(&lock, layer, Position(1)).unwrap();
        assert_eq!(queue.list().unwrap().layers[0].send_now, Some(Position(1)));
    }

    #[test]
    fn parked_items_leave_the_queue_folder_and_new_saves_do_not_bring_them_back() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        queue.ensure_layer_item(&lock, layer).unwrap();
        let why = Why::new(ParkReason::Unauthorized, "unauthorized", "sign in");
        assert!(queue.park(&lock, ItemName::Layer(layer), &why).unwrap());
        assert!(queue.is_empty().unwrap());
        assert!(!queue.ensure_layer_item(&lock, layer).unwrap());
        assert!(queue.is_empty().unwrap());
        assert_eq!(queue.parked().unwrap(), vec![(ItemName::Layer(layer), why)]);

        // A conflicted Publish stays parked through a sign-in; the unsendable Layer goes back.
        let other = LayerId::generate().unwrap();
        queue.queue_publish(&lock, &request(other, 1)).unwrap();
        queue
            .park(
                &lock,
                ItemName::Publish(other),
                &Why::new(ParkReason::Conflict, "conflict", "src/a.rs"),
            )
            .unwrap();
        drop(lock);
        assert_eq!(queue.restore_unsendable(&logs).unwrap(), 1);
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        assert!(queue.contains(ItemName::Layer(layer)));
        assert!(!queue.contains(ItemName::Publish(other)));
        assert_eq!(queue.parked().unwrap().len(), 1);
        assert!(matches!(
            queue.queue_publish(&lock, &request(other, 2)),
            Err(Error::Conflicted { .. })
        ));
        queue.discard_parked(ItemName::Publish(other)).unwrap();
        assert!(queue.parked().unwrap().is_empty());
    }

    #[test]
    fn one_outstanding_publish_per_layer() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        let first = request(layer, 1);
        let queued = queue.queue_publish(&lock, &first).unwrap();
        assert_eq!(
            queued,
            QueuedPublish {
                action: first.action,
                replaced: false
            }
        );

        // Unsent: a newer snapshot replaces it and stays the same request.
        let newer = request(layer, 5);
        let replaced = queue.queue_publish(&lock, &newer).unwrap();
        assert_eq!(
            replaced,
            QueuedPublish {
                action: first.action,
                replaced: true
            }
        );
        let item = queue.read_publish(layer).unwrap().unwrap();
        assert!(!item.sent);
        let stored = item.request.request().unwrap();
        assert_eq!(
            (stored.action, stored.checkpoint),
            (first.action, Position(5))
        );

        // Sent: frozen; another request records nothing and says publish_in_flight.
        let read = queue.read_publish(layer).unwrap().unwrap();
        let (frozen, was_sent) = queue.mark_sent(&lock, layer, read).unwrap();
        assert!(!was_sent && frozen.sent);
        let refused = queue.queue_publish(&lock, &request(layer, 9)).unwrap_err();
        assert!(
            matches!(refused, Error::PublishInFlight { action, sent: true } if action == first.action)
        );
        assert_eq!(refused.code(), javelin_model::ErrorCode::PublishInFlight);
        assert_eq!(queue.read_publish(layer).unwrap().unwrap(), frozen);
        let read = queue.read_publish(layer).unwrap().unwrap();
        let (again, was_sent) = queue.mark_sent(&lock, layer, read).unwrap();
        assert!(was_sent);
        assert_eq!(again.request.bytes, frozen.request.bytes);
    }

    #[test]
    fn a_damaged_publish_item_is_reported_not_sent() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        queue.queue_publish(&lock, &request(layer, 1)).unwrap();
        let path = queue.queue_dir().join(ItemName::Publish(layer).file_name());
        let mut bytes = fs::read(&path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 1;
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            queue.read_publish(layer).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn repair_recreates_items_for_logs_ahead_of_their_acknowledgement() {
        let (_dir, queue, logs) = setup();
        let behind = LayerId::generate().unwrap();
        let sent = LayerId::generate().unwrap();
        for layer in [behind, sent] {
            logs.create(layer).unwrap();
            logs.save(&queue, layer, &Record::payload(b"x")).unwrap();
        }
        logs.record_acknowledged(sent, Position(1)).unwrap();
        // Both items lost, as in a power cut after a checkpoint flushed only the logs.
        fs::remove_dir_all(queue.queue_dir()).unwrap();
        assert_eq!(queue.repair(&logs).unwrap(), 1);
        let items = queue.list().unwrap();
        assert_eq!(
            items.layers.iter().map(|i| i.layer).collect::<Vec<_>>(),
            [behind]
        );
        assert_eq!(queue.repair(&logs).unwrap(), 0);
    }

    #[test]
    fn signing_in_during_a_save_never_strands_the_layers_item() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        queue.ensure_layer_item(&lock, layer).unwrap();
        let why = Why::new(ParkReason::Unauthorized, "unauthorized", "sign in");
        queue.park(&lock, ItemName::Layer(layer), &why).unwrap();
        // The sign-in's unpark lands where a save has seen the parked item.
        let other = queue.clone();
        probe::set_hook(move |_, held| other.unpark(held, ItemName::Layer(layer)).unwrap());
        queue.ensure_layer_item(&lock, layer).unwrap();
        probe::set_hook(|_, _| {});
        assert!(queue.contains(ItemName::Layer(layer)));
    }

    #[test]
    fn a_sign_in_never_unparks_what_was_parked_again_for_another_reason() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let name = ItemName::Publish(layer);
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        queue.queue_publish(&lock, &request(layer, 1)).unwrap();
        let expired = Why::new(ParkReason::Unauthorized, "unauthorized", "sign in");
        queue.park(&lock, name, &expired).unwrap();
        drop(lock);
        // Before this sign-in gets the lock, another sign-in restored the Publish and a
        // drainer parked it as conflicted.
        let other = queue.clone();
        probe::set_hook(move |_, held| {
            other.unpark(held, name).unwrap();
            let conflict = Why::new(ParkReason::Conflict, "conflict", "src/a.rs");
            other.park(held, name, &conflict).unwrap();
        });
        let restored = queue.restore_unsendable(&logs).unwrap();
        probe::set_hook(|_, _| {});
        assert_eq!(restored, 0);
        assert_eq!(
            queue.parked_why(name).unwrap().unwrap().reason,
            ParkReason::Conflict
        );
        assert!(!queue.contains(name));
    }

    #[test]
    fn the_queue_folder_is_durable_from_its_creation() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        probe::take_flushed();
        queue.ensure_layer_item(&lock, layer).unwrap();
        let parent = queue.queue_dir().parent().unwrap().to_path_buf();
        assert!(probe::take_flushed().contains(&parent));
    }

    #[test]
    fn a_queued_publish_flushes_the_queue_folders_entry_even_when_the_folder_exists() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        // A creator killed after mkdir, before it flushed the parent.
        fs::create_dir_all(queue.queue_dir()).unwrap();
        let parent = queue.queue_dir().parent().unwrap().to_path_buf();
        probe::take_flushed();
        // The checkpoint path stays flush-free on an existing folder.
        queue.ensure_layer_item(&lock, layer).unwrap();
        queue.request_send_now(&lock, layer, Position(1)).unwrap();
        assert!(probe::take_flushed().is_empty());
        // The durable Publish path flushes the folder's own entry before it acknowledges.
        queue.queue_publish(&lock, &request(layer, 1)).unwrap();
        assert!(probe::take_flushed().contains(&parent));
    }

    #[test]
    fn a_sent_mark_found_visible_is_made_durable_before_it_is_trusted() {
        let (_dir, queue, logs) = setup();
        let layer = LayerId::generate().unwrap();
        logs.create(layer).unwrap();
        let lock = FileLock::acquire(&logs.save_lock(layer)).unwrap();
        let frozen = request(layer, 1).freeze();
        // A drainer killed after renaming the sent mark into place, before the folder flush.
        fs::create_dir_all(queue.queue_dir()).unwrap();
        write_atomic(
            &queue.item(ItemName::Publish(layer)),
            &encode(&frozen, true),
            false,
        )
        .unwrap();
        probe::take_flushed();
        let read = queue.read_publish(layer).unwrap().unwrap();
        let (item, was_sent) = queue.mark_sent(&lock, layer, read).unwrap();
        assert!(was_sent && item.sent);
        assert!(probe::take_flushed().contains(&queue.queue_dir().to_path_buf()));
    }

    #[cfg(unix)]
    #[test]
    fn a_dead_writers_temporary_file_does_not_keep_the_queue_non_empty() {
        let (_dir, queue, _logs) = setup();
        fs::create_dir_all(queue.queue_dir()).unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let stale = queue.queue_dir().join(format!("publish-x.tmp.{dead}.0"));
        let live = queue
            .queue_dir()
            .join(format!("publish-y.tmp.{}.0", std::process::id()));
        fs::write(&stale, b"").unwrap();
        fs::write(&live, b"").unwrap();
        assert!(!queue.is_empty().unwrap());
        assert!(!stale.exists());
        fs::remove_file(&live).unwrap();
        assert!(queue.is_empty().unwrap());
    }
}
