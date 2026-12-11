//! Unclean-start recovery (docs/architecture/vcs.md section 10, "Unclean-start recovery",
//! "Offline-suffix resend", "Local log wins"; section 8, "Rebuilding from what survives").
//!
//! **Unclean start.** A live Layer carries an open mark holding the boot it was opened in,
//! written durably the first time an operation enters it in a boot and removed by a clean close
//! ([`Runtime::close`], hibernation). A mark from another boot means the machine restarted
//! while the Layer was open. Within one boot a killed process loses nothing the OS holds, and
//! each operation's own intent finishes it, so only a changed boot calls for this recovery.
//!
//! **One entry point.** [`recover_machine`] runs the whole pass, in the section's order:
//! 1. logs: each unclean Layer's writer open cuts a torn tail; with the node reachable, any
//!    tail of this device's log the node holds beyond the local log is appended and the
//!    uploaded sidecar set exactly to what the node holds; unreachable, the local log is the
//!    truth and the Layer is marked for an offline-suffix resend ("recovering");
//! 2. queue items against logs: an item for every log ahead of its acknowledgement, none for
//!    a Layer that is gone;
//! 3. frozen Publish requests against what the node says (resolved by action ID);
//! 4. Layer records and intents (the machine's and each Layer's own), then each unclean
//!    Layer's folder against its log;
//! 5. the pending file and save lock: a pending checkpoint nobody is finishing is finished;
//! 6. trash and budget.
//!
//! Every command reaches the same per-Layer steps through `Runtime::enter`, so a Layer is
//! never used before its recovery even when no full pass ran. The pass is idempotent, takes a
//! machine lock so two processes never run it at once (the second finds it done), keeps each
//! Layer's progress in an intent record, and costs one small file read when there is nothing
//! to do.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use javelin_capture::{
    Action, IgnoreRules, LayerIndex, checkpoint::needs_finisher, hold::Holds, ignore::FolderProbe,
    index::Known, lock::SaveLock, stat::lstat,
};
use javelin_log::{Append, Body, ContentRead, Data, Log, NewSave, PathState, Record, decode_frame};
use javelin_machine::{LayerPaths, LayerRecord, LayerState, Machine, RepoName, hibernate, scope};
use javelin_model::{ContentId, DeviceId, LayerId, Mode, Position, RepoPath};
use javelin_os::{FileLock, flush_dir, full_flush, write_atomic};
use javelin_sender::{
    Frame, LayerLogs, Node, NodeError, Parts, QueueFolder, Settings as SenderSettings,
    settle_sent_publishes,
};
use serde::{Deserialize, Serialize};

use crate::{
    MachineLogs, Result,
    error::log_io,
    kill, rebuild,
    runtime::{Ctx, Runtime, now_ms},
    tree::tree,
};

/// A live Layer's open mark in its control folder: the boot it was opened in. A mark from
/// another boot is an unclean start.
pub const OPEN_MARK: &str = "open";
const OPEN: &str = OPEN_MARK;
const INTENT: &str = "recovery.json";
const REPORT: &str = "recovery-report.json";
const RESEND: &str = "resend";
/// Beside the Layer's folder: the disk copies recovery moved aside, and what the node held that
/// the local log won over.
pub const RECOVERED: &str = "recovered";
const NODE_KEPT: &str = "node";
const TEMP_SUFFIX: &str = ".javelin-recover";
/// In the machine folder: the boot whose recovery pass has run.
pub const MACHINE_MARK: &str = "recovered";
const MACHINE_LOCK: &str = "recovery.lock";

fn boot() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| javelin_os::boot_id().unwrap_or_default())
}

fn ns(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

fn on_disk(root: &Path, path: &RepoPath) -> PathBuf {
    let mut out = root.to_path_buf();
    out.extend(path.components());
    out
}

/// The Layer waits for an offline-suffix resend.
pub(crate) fn resend_marked(paths: &LayerPaths) -> bool {
    paths.control_dir().join(RESEND).exists()
}

fn mark_resend(paths: &LayerPaths) -> io::Result<()> {
    write_atomic(&paths.control_dir().join(RESEND), b"", true)
}

pub(crate) fn clear_resend(paths: &LayerPaths) -> io::Result<()> {
    let path = paths.control_dir().join(RESEND);
    if path.exists() {
        remove_if_present(&path)?;
        flush_dir(&paths.control_dir())?;
    }
    Ok(())
}

/// True when the Layer needs unclean-start recovery: its open mark is from another boot, or a
/// recovery of it is under way. One small read otherwise.
pub(crate) fn unclean(paths: &LayerPaths) -> io::Result<bool> {
    let control = paths.control_dir();
    if control.join(INTENT).exists() {
        return Ok(true);
    }
    match fs::read_to_string(control.join(OPEN)) {
        Ok(text) => Ok(!boot().is_empty() && text.trim() != boot()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Marks the Layer open in this boot, durably, before anything in this boot writes to it
/// through Javelin. A no-op once marked.
pub(crate) fn mark_open(paths: &LayerPaths) -> io::Result<()> {
    let path = paths.control_dir().join(OPEN);
    match fs::read_to_string(&path) {
        Ok(text) if text.trim() == boot() => Ok(()),
        Ok(_) => {
            // Replacing an earlier boot's mark: whatever a power cut leaves of this write (the
            // old mark, or a torn new one) still reads as unclean, so no flush is needed.
            write_atomic(&path, boot().as_bytes(), false)
        }
        Err(_) => {
            fs::create_dir_all(paths.control_dir())?;
            write_atomic(&path, boot().as_bytes(), true)
        }
    }
}

/// A clean close: the Layer's folder holds nothing the log doesn't.
pub(crate) fn clear_open(paths: &LayerPaths) -> io::Result<()> {
    let path = paths.control_dir().join(OPEN);
    if path.exists() {
        remove_if_present(&path)?;
        flush_dir(&paths.control_dir())?;
    }
    Ok(())
}

/// A Layer's recovery in progress, so a killed recovery restarts where it was.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Intent {
    /// The boot the unclean start was found in.
    boot: String,
    /// When that boot began: a file modified after it was written after the restart.
    booted_at_ns: i64,
    /// Names this recovery's folder of disk copies.
    stamp: u64,
    log_done: bool,
    #[serde(default)]
    cut_at: Option<Position>,
    #[serde(default)]
    appended_from_node: u64,
    /// The folder was checked and the report written.
    #[serde(default)]
    folder_done: bool,
}

impl Intent {
    fn path(paths: &LayerPaths) -> PathBuf {
        paths.control_dir().join(INTENT)
    }

    fn read(paths: &LayerPaths) -> io::Result<Option<Self>> {
        match fs::read(Self::path(paths)) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Not flushed: it only has to outlive a killed process. A power cut during recovery
    /// starts a new boot, whose recovery starts again (with that boot's start time); a torn
    /// or stale intent is read as none.
    fn write(&self, paths: &LayerPaths) -> io::Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        write_atomic(&Self::path(paths), &bytes, false)
    }

    fn start() -> io::Result<Self> {
        Ok(Self {
            boot: boot().to_owned(),
            booted_at_ns: ns(javelin_os::booted_at()?),
            stamp: now_ms(),
            log_done: false,
            cut_at: None,
            appended_from_node: 0,
            folder_done: false,
        })
    }
}

/// How one path's disk copy was settled (the section's table).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Case {
    /// It equalled an earlier logged content: the latest was restored. This can undo a
    /// legitimate revert that was never checkpointed, so it is reported.
    EarlierContent,
    /// It matched nothing and was last modified before the restart (a torn or never-logged
    /// write): the logged or base content was restored.
    BeforeRestart,
    /// Its content was right and its mode was not, from before the restart.
    Mode,
    /// It was missing: the logged or base content was written again.
    Missing,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RestoredPath {
    pub path: RepoPath,
    pub case: Case,
    /// The disk copy, kept here before it was replaced.
    pub stashed: Option<PathBuf>,
}

/// What recovery did for one Layer. Kept beside the Layer for status and doctor.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayerRecovery {
    pub layer: Option<LayerId>,
    /// A torn tail was cut; the log kept its records through here.
    pub cut_at: Option<Position>,
    /// Records the node held beyond the local log, appended to it.
    pub appended_from_node: u64,
    /// The node could not settle the log now: the Layer is recovering, and its local suffix
    /// is resent when the node is back.
    pub resend: bool,
    /// Every path recovery restored, and why.
    pub restored: Vec<RestoredPath>,
    /// Paths that matched nothing and were modified after the restart, kept as new saves.
    pub kept: Vec<RepoPath>,
    /// Paths not checked because the log no longer holds their bytes here (fetch them from
    /// the node); left as they are.
    pub not_local: Vec<RepoPath>,
}

impl LayerRecovery {
    pub fn changed_anything(&self) -> bool {
        self.cut_at.is_some()
            || self.appended_from_node > 0
            || self.resend
            || !self.restored.is_empty()
            || !self.kept.is_empty()
    }
}

/// The last recovery a Layer had, if any.
pub fn last_recovery(paths: &LayerPaths) -> io::Result<Option<LayerRecovery>> {
    match fs::read(paths.control_dir().join(REPORT)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// What the node held after the shared checkpoint that the local log won over (vcs.md
/// section 10, "Local log wins"), kept as data: `recovered/node/manifest.json` lists every
/// record, and each save's bytes, where the record carried them, sit at the path under
/// `recovered/node/files/`. Durable before the rebase is sent; the same frames again change
/// nothing.
pub(crate) fn keep_node_tail(paths: &LayerPaths, frames: &[Frame]) -> io::Result<()> {
    if frames.is_empty() {
        return Ok(());
    }
    let root = paths.dir().join(RECOVERED).join(NODE_KEPT);
    let files = root.join("files");
    fs::create_dir_all(&files)?;
    let manifest_path = root.join("manifest.json");
    let mut manifest: BTreeMap<u64, KeptRecord> = match fs::read(&manifest_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => BTreeMap::new(),
    };
    for frame in frames {
        let Ok((_, record)) = decode_frame(&frame.bytes) else {
            continue;
        };
        let kept = match &record {
            Record::Save(save) | Record::Release(save) => {
                let bytes = match &save.body {
                    Body::Inline(bytes) => Some(bytes),
                    _ => None,
                };
                if let Some(bytes) = bytes {
                    let at = on_disk(&files, &save.path);
                    if let Some(parent) = at.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    write_atomic(&at, bytes, true)?;
                }
                KeptRecord {
                    path: Some(save.path.clone()),
                    kind: "save".into(),
                    content: Some(save.content),
                    mode: Some(save.mode),
                    bytes_kept: bytes.is_some(),
                }
            }
            Record::Delete { path } => KeptRecord {
                path: Some(path.clone()),
                kind: "delete".into(),
                content: None,
                mode: None,
                bytes_kept: false,
            },
            Record::ModeChange { path, mode } => KeptRecord {
                path: Some(path.clone()),
                kind: "mode".into(),
                content: None,
                mode: Some(*mode),
                bytes_kept: false,
            },
            _ => KeptRecord {
                path: None,
                kind: "other".into(),
                content: None,
                mode: None,
                bytes_kept: false,
            },
        };
        manifest.insert(frame.position.get(), kept);
    }
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?;
    write_atomic(&manifest_path, &bytes, true)
}

/// One record the node held that the Layer did not take.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KeptRecord {
    pub path: Option<RepoPath>,
    pub kind: String,
    pub content: Option<ContentId>,
    pub mode: Option<Mode>,
    pub bytes_kept: bool,
}

/// Where [`node_kept`] keeps the node's records and the bytes they carried.
pub fn node_kept_dir(paths: &LayerPaths) -> PathBuf {
    paths.dir().join(RECOVERED).join(NODE_KEPT)
}

/// What the node held that the local log won over, by position ("recovered from node: N
/// paths, see javelin stash").
pub fn node_kept(paths: &LayerPaths) -> io::Result<BTreeMap<u64, KeptRecord>> {
    let path = paths
        .dir()
        .join(RECOVERED)
        .join(NODE_KEPT)
        .join("manifest.json");
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

/// The local frame hashes after `after`, through the log's tail.
fn local_hashes(log: &mut Log, after: Position) -> Result<Vec<ContentId>> {
    let mut out = Vec::new();
    let mut at = after;
    while at < log.saved() {
        let raw = log.raw_frames(at.next()..=log.saved(), 8 << 20)?;
        if raw.frames.is_empty() {
            break;
        }
        for frame in &raw.frames {
            out.push(ContentId::of(
                &raw.bytes[frame.offset..frame.offset + frame.len],
            ));
            at = frame.position;
        }
    }
    Ok(out)
}

/// Appends one of this device's records the node holds and the local log lost, re-encoded at
/// the same position. False when it can't be reproduced byte for byte here (a chunk list whose
/// chunks this log lacks, reclaimed bytes): then nothing is appended.
fn append_node_frame(log: &mut Log, frame: &Frame) -> Result<bool> {
    if frame.position != log.saved().next() {
        return Ok(false);
    }
    let (_, record) = decode_frame(&frame.bytes)?;
    let position = match &record {
        Record::Save(save) | Record::Release(save) => {
            let data = match &save.body {
                Body::Inline(bytes) => Data::Inline(bytes),
                Body::Elsewhere => Data::Elsewhere { size: save.size },
                Body::Chunks(_) | Body::Reclaimed { .. } => return Ok(false),
            };
            let new = NewSave {
                path: &save.path,
                mode: save.mode,
                content: save.content,
                data,
            };
            if matches!(record, Record::Save(_)) {
                log.append(Append::Save(new))?
            } else {
                log.append(Append::Release(new))?
            }
        }
        Record::Delete { path } => log.append(Append::Delete(path))?,
        Record::ModeChange { path, mode } => log.append(Append::ModeChange(path, *mode))?,
        Record::Checkpoint(checkpoint) => {
            log.checkpoint(checkpoint.capture_complete, checkpoint.state_hash)?
        }
        Record::SessionChunk(chunk) => log.append(Append::SessionChunk {
            session: &chunk.session,
            seq: chunk.seq,
            saves: &chunk.saves,
            bytes: &chunk.bytes,
        })?,
        Record::Generation(generation) => log.append(Append::Generation(*generation))?,
        Record::Hold(_) => return Ok(false),
    };
    let raw = log.raw_frames(position..=position, usize::MAX)?;
    let ours = raw
        .frames
        .first()
        .map(|at| ContentId::of(&raw.bytes[at.offset..at.offset + at.len]));
    Ok(position == frame.position && ours == Some(frame.hash))
}

/// Step 1 for one Layer, under its save lock: cut the torn tail, then settle the log with the
/// node. Returns (cut, appended, resend).
fn recover_log(
    paths: &LayerPaths,
    node: Option<(&dyn Node, DeviceId)>,
) -> Result<(Option<Position>, u64, bool)> {
    let dir = paths.log_dir();
    if !dir.is_dir() {
        return Ok((None, 0, false));
    }
    let (mut log, opened) = Log::open(&dir)?;
    kill::point("recover:log-opened");
    let cut = opened.cut.map(|cut| cut.kept_through);
    let Some((node, device)) = node else {
        mark_resend(paths)?;
        return Ok((cut, 0, true));
    };
    // Everything through the last flushed checkpoint survived and is this device's; the node
    // can only differ after it.
    let start = log.checkpointed();
    let local = local_hashes(&mut log, start)?;
    let mut at = start;
    let mut appended = 0;
    let mut consistent = true;
    let mut node_tail;
    'read: loop {
        let read = match node.read_log(device, paths.layer, at, 8 << 20) {
            Ok(read) => read,
            // Unreachable, unsupported, signed out, refused: the local log is the truth until
            // the node can settle it.
            Err(
                NodeError::Unreachable(_) | NodeError::Unauthorized(_) | NodeError::Refused { .. },
            ) => {
                mark_resend(paths)?;
                return Ok((cut, appended, true));
            }
        };
        node_tail = read.tail.position;
        let Some(last) = read.frames.last().map(|frame| frame.position) else {
            break;
        };
        for frame in &read.frames {
            let i = (frame.position.get() - start.get() - 1) as usize;
            if let Some(hash) = local.get(i) {
                if *hash != frame.hash {
                    consistent = false;
                    break 'read;
                }
            } else if append_node_frame(&mut log, frame)? {
                appended += 1;
            } else {
                consistent = false;
                break 'read;
            }
        }
        at = last;
        if at >= node_tail {
            break;
        }
    }
    kill::point("recover:log-appended");
    if consistent {
        javelin_log::reconcile_uploaded(&dir, node_tail.min(log.saved()))?;
        Ok((cut, appended, false))
    } else {
        mark_resend(paths)?;
        Ok((cut, appended, true))
    }
}

/// The entry's mode on disk.
fn disk_mode(meta: &fs::Metadata) -> Mode {
    if meta.file_type().is_symlink() {
        return Mode::Symlink;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o100 != 0 {
            return Mode::Executable;
        }
    }
    Mode::File
}

fn symlink(target: &[u8], at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), at)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, at);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "recovering a symlink needs a Unix volume",
        ))
    }
}

/// Copies the disk entry at `from` to `to` and makes the copy survive power loss, so the
/// restore that follows can never lose it.
fn stash_copy(from: &Path, to: &Path) -> io::Result<()> {
    let parent = to.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    match fs::symlink_metadata(to) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(to)?,
        Ok(_) => fs::remove_file(to)?,
        Err(_) => {}
    }
    let meta = fs::symlink_metadata(from)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(from)?;
        symlink(target.as_os_str().as_encoded_bytes(), to)?;
    } else if meta.is_dir() {
        fs::rename(from, to)?;
    } else {
        fs::copy(from, to)?;
        full_flush(&fs::OpenOptions::new().write(true).open(to)?)?;
    }
    flush_dir(parent)
}

/// Replaces whatever is at `target` with `bytes` under `mode`, by rename, so a kill leaves the
/// old entry or the new one and never a half-written file recovery would later take for a new
/// edit.
fn restore_entry(root: &Path, target: &Path, bytes: &[u8], mode: Mode) -> io::Result<()> {
    let parent = target.parent().unwrap_or(Path::new("."));
    plain_folders(root, parent)?;
    let name = target
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut temp_name = name.to_os_string();
    temp_name.push(TEMP_SUFFIX);
    let temp = parent.join(temp_name);
    remove_if_present(&temp)?;
    match mode {
        Mode::Symlink => symlink(bytes, &temp)?,
        Mode::File | Mode::Executable => {
            fs::write(&temp, bytes)?;
            rebuild::set_mode(
                &temp,
                if mode == Mode::Executable {
                    0o755
                } else {
                    0o644
                },
            )?;
        }
    }
    if fs::symlink_metadata(target).is_ok_and(|meta| meta.is_dir()) {
        fs::remove_dir_all(target)?;
    }
    fs::rename(&temp, target)
}

/// Makes the folders from `root` down to `dir`, following no link: an entry that is not a
/// folder where one belongs is an error, never a way out of the Layer's folder.
fn plain_folders(root: &Path, dir: &Path) -> io::Result<()> {
    let Ok(below) = dir.strip_prefix(root) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is outside the Layer's folder", dir.display()),
        ));
    };
    let mut at = root.to_path_buf();
    for part in below.components() {
        at.push(part);
        match fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{} is not a folder", at.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => match fs::create_dir(&at) {
                Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
                _ => {}
            },
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_entry(path: &Path, meta: &fs::Metadata) -> io::Result<Vec<u8>> {
    if meta.file_type().is_symlink() {
        return Ok(fs::read_link(path)?.into_os_string().into_encoded_bytes());
    }
    fs::read(path)
}

/// One path the folder walk found wrong.
enum Fix {
    Restore(Case),
    Remove(Case),
    Keep,
}

impl Runtime {
    /// Begins a Layer's unclean-start recovery, or carries on with one: the intent record,
    /// then step 1 (the log) once. Under the save lock, so two processes never do it at once;
    /// the second finds it done.
    pub(crate) fn recover_unclean_log(&self, paths: &LayerPaths) -> Result<()> {
        let lock = SaveLock::acquire(&paths.control_dir())?;
        if !unclean(paths)? {
            return Ok(());
        }
        let mut intent = match Intent::read(paths)? {
            Some(intent) if intent.boot == boot() => intent,
            _ => {
                let intent = Intent::start()?;
                intent.write(paths)?;
                intent
            }
        };
        kill::point("recover:intent");
        if intent.log_done {
            return Ok(());
        }
        let route = match &self.nodes {
            Some((nodes, device)) => nodes.route(paths.layer)?.map(|route| (route, *device)),
            None => None,
        };
        let node = route
            .as_ref()
            .map(|(route, device)| (&*route.node as &dyn Node, *device));
        let (cut, appended, _resend) = recover_log(paths, node)?;
        drop(lock);
        intent.cut_at = cut.or(intent.cut_at);
        intent.appended_from_node += appended;
        intent.log_done = true;
        intent.write(paths)?;
        Ok(())
    }

    /// Ends a Layer's unclean-start recovery once its record and intents are settled: the
    /// folder is checked against the log (step 4's second half), paths modified after the
    /// restart are saved, and the Layer is marked open in this boot. Returns the report.
    pub(crate) fn finish_unclean(&self, ctx: &Ctx) -> Result<Option<LayerRecovery>> {
        let paths = &ctx.paths;
        let live = ctx.record.state == LayerState::Live
            && paths.folder.is_dir()
            && !paths.folder.join(hibernate::MARKER).exists();
        // The check, its report and the intent's "folder done" mark all happen under the save
        // lock, so a second process racing this one finds the work done and reuses the report
        // rather than checking again and reporting nothing.
        let lock = SaveLock::acquire(&paths.control_dir())?;
        let Some(mut intent) = Intent::read(paths)? else {
            return Ok(None);
        };
        let report = if intent.folder_done {
            last_recovery(paths)?.unwrap_or_default()
        } else {
            let mut report = LayerRecovery {
                layer: Some(paths.layer),
                cut_at: intent.cut_at,
                appended_from_node: intent.appended_from_node,
                resend: resend_marked(paths),
                ..LayerRecovery::default()
            };
            if live {
                self.check_folder(ctx, &lock, &intent, &mut report)?;
            }
            let bytes = serde_json::to_vec_pretty(&report).map_err(io::Error::other)?;
            write_atomic(&paths.control_dir().join(REPORT), &bytes, true)?;
            intent.folder_done = true;
            intent.write(paths)?;
            report
        };
        drop(lock);
        kill::point("recover:checked");
        if live {
            // Saved again after a kill here: capture finds nothing new and saves nothing.
            if !report.kept.is_empty() {
                let files: Vec<PathBuf> = report
                    .kept
                    .iter()
                    .map(|path| on_disk(&paths.folder, path))
                    .collect();
                self.capture_hook(ctx, &files)?;
            }
            mark_open(paths)?;
        }
        // Not flushed: an intent a power cut brings back only runs the (idempotent) recovery
        // again on the next boot.
        remove_if_present(&Intent::path(paths))?;
        Ok(Some(report))
    }

    /// Checks every path in the Layer's folder against its log (vcs.md section 10, "Then check
    /// every path in the Layer"), under the save lock. Logged paths are compared by content
    /// with the log's latest state, deletions and modes included; paths the log never named
    /// are checked by stat against the index's record of the clone, and by content against the
    /// base only on a mismatch. Ignored paths that neither base nor log names are left alone.
    fn check_folder(
        &self,
        ctx: &Ctx,
        _lock: &SaveLock,
        intent: &Intent,
        report: &mut LayerRecovery,
    ) -> Result<()> {
        let paths = &ctx.paths;
        let folder = &paths.folder;
        let base = self.base(ctx)?;
        let (reader, state) = rebuild::log_state(&paths.log_dir())?;
        let mut reader = reader;
        // Every content each path was ever saved with.
        let mut history: HashMap<RepoPath, HashSet<ContentId>> = HashMap::new();
        if let Some(reader) = reader.as_mut() {
            for item in reader.records(Position(1)) {
                let (_, record) = item?;
                if let Some(save) = record.save() {
                    history
                        .entry(save.path.clone())
                        .or_default()
                        .insert(save.content);
                }
            }
        }
        let prefixes: Option<Vec<RepoPath>> = ctx
            .record
            .scope
            .prefixes()
            .map(|set| set.iter().cloned().collect());
        let expected = tree(base.index(), &state, prefixes.as_deref(), None)?;
        let mut expected_dirs: HashSet<String> = HashSet::new();
        for path in expected.keys() {
            for ancestor in path.ancestors() {
                expected_dirs.insert(ancestor.as_str().to_owned());
            }
        }
        let holds = Holds::load(&ctx.dirs.stash)?;
        let rules = IgnoreRules::load(folder, &self.settings.warm)?;
        let probe = FolderProbe(folder);
        let index = LayerIndex::read(&ctx.dirs.control, state.through)?;
        let stash_root = paths.dir().join(RECOVERED).join(intent.stamp.to_string());
        let after_restart = |stat: &javelin_capture::Stat| {
            stat.mtime > intent.booted_at_ns || stat.ctime > intent.booted_at_ns
        };
        let lease = self.repo.bases().lease_version(ctx.record.base)?;
        let base_tree = lease.as_ref().map(|lease| lease.tree.clone());
        let mut seen: BTreeSet<RepoPath> = BTreeSet::new();
        let mut fixes: Vec<(RepoPath, Fix)> = Vec::new();
        let mut pending = vec![(folder.clone(), String::new())];
        while let Some((dir, prefix)) = pending.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            for entry in entries {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                if prefix.is_empty() && (name == ".javelin" || name == hibernate::MARKER) {
                    continue;
                }
                if name.ends_with(TEMP_SUFFIX) {
                    // A restore of an earlier, killed recovery that never got renamed.
                    remove_if_present(&entry.path())?;
                    continue;
                }
                let rel = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                let Ok(path) = RepoPath::parse(&rel) else {
                    continue;
                };
                let meta = fs::symlink_metadata(entry.path())?;
                if meta.is_dir() {
                    let tracked = expected_dirs.contains(path.as_str());
                    if tracked || rules.classify(&path, true, &probe).action != Action::Ignore {
                        pending.push((entry.path(), rel));
                    }
                    continue;
                }
                if !meta.is_file() && !meta.file_type().is_symlink() {
                    continue;
                }
                seen.insert(path.clone());
                let logged = state.paths.contains_key(&path);
                let (_, stat) = lstat(&entry.path())?;
                let mode = disk_mode(&meta);
                match expected.get(&path) {
                    Some(want) => {
                        if !logged
                            && let Some(found) = index.get(&path)
                            && found.known == Known::Base
                            && found.stat == Some(stat)
                            && mode == want.mode
                        {
                            continue;
                        }
                        let hash = ContentId::of(&read_entry(&entry.path(), &meta)?);
                        if hash == want.hash && mode == want.mode {
                            continue;
                        }
                        let fix = if hash == want.hash {
                            if after_restart(&stat) {
                                Fix::Keep
                            } else {
                                Fix::Restore(Case::Mode)
                            }
                        } else if history.get(&path).is_some_and(|seen| seen.contains(&hash)) {
                            Fix::Restore(Case::EarlierContent)
                        } else if after_restart(&stat) {
                            Fix::Keep
                        } else {
                            Fix::Restore(Case::BeforeRestart)
                        };
                        fixes.push((path, fix));
                    }
                    None => {
                        if holds.get(&path).is_some() {
                            continue;
                        }
                        if !logged && rules.classify(&path, false, &probe).action == Action::Ignore
                        {
                            continue;
                        }
                        let hash = ContentId::of(&read_entry(&entry.path(), &meta)?);
                        let fix = if history.get(&path).is_some_and(|seen| seen.contains(&hash)) {
                            Fix::Remove(Case::EarlierContent)
                        } else if after_restart(&stat) {
                            Fix::Keep
                        } else {
                            Fix::Remove(Case::BeforeRestart)
                        };
                        fixes.push((path, fix));
                    }
                }
            }
        }
        // A file or link that stays where a folder was (kept as a new save, held or ignored)
        // took the place of everything below it: those paths are not missing, and restoring
        // them would write through the link or fail on the file.
        let leaving: HashSet<RepoPath> = fixes
            .iter()
            .filter(|(_, fix)| matches!(fix, Fix::Remove(_)))
            .map(|(path, _)| path.clone())
            .collect();
        for path in expected.keys() {
            if seen.contains(path) || holds.get(path).is_some() {
                continue;
            }
            if path
                .ancestors()
                .any(|above| seen.contains(&above) && !leaving.contains(&above))
            {
                continue;
            }
            fixes.push((path.clone(), Fix::Restore(Case::Missing)));
        }
        for (path, fix) in fixes {
            let at = on_disk(folder, &path);
            match fix {
                Fix::Keep => report.kept.push(path),
                Fix::Remove(case) => {
                    let to = on_disk(&stash_root, &path);
                    stash_copy(&at, &to)?;
                    remove_if_present(&at)?;
                    report.restored.push(RestoredPath {
                        path,
                        case,
                        stashed: Some(to),
                    });
                }
                Fix::Restore(case) => {
                    let want = expected[&path];
                    let bytes = match state.paths.get(&path) {
                        Some(PathState::Saved { saved_at, .. }) => {
                            let Some(reader) = reader.as_mut() else {
                                continue;
                            };
                            match reader.read_content(*saved_at).map_err(log_io)? {
                                ContentRead::Bytes(bytes) => bytes,
                                ContentRead::NotLocal { .. } => {
                                    report.not_local.push(path);
                                    continue;
                                }
                            }
                        }
                        _ => {
                            let Some(base_tree) = &base_tree else {
                                report.not_local.push(path);
                                continue;
                            };
                            let from = on_disk(base_tree, &path);
                            let meta = fs::symlink_metadata(&from)?;
                            read_entry(&from, &meta)?
                        }
                    };
                    let stashed = if case == Case::Missing {
                        None
                    } else {
                        let to = on_disk(&stash_root, &path);
                        stash_copy(&at, &to)?;
                        Some(to)
                    };
                    kill::point("recover:stashed");
                    restore_entry(folder, &at, &bytes, want.mode)?;
                    report.restored.push(RestoredPath {
                        path,
                        case,
                        stashed,
                    });
                }
            }
        }
        // A sparse Layer's marker counts what is not on disk; it may have been torn too.
        if !ctx.record.scope.is_full() {
            let index = self.repo.bases().index(ctx.record.base)?;
            scope::write_marker(folder, index.entries().saturating_sub(ctx.record.entries))?;
        }
        Ok(())
    }

    /// A clean close (session end): a complete checkpoint, then the open mark goes, so the
    /// next boot finds nothing to recover in this Layer. Returns false, closing nothing, when
    /// the checkpoint is still pending or a turn is open.
    pub fn close(&self, id: &LayerId) -> Result<bool> {
        Ok(self.checkpoint_and_close(id)?.closed)
    }

    /// [`Runtime::close`] with what it did: the Layer is checkpointed (a turn end's
    /// checkpoint, so a hook that ends a turn takes one checkpoint, not two), and the open mark
    /// goes only when that checkpoint is complete and no session has an open turn. A Layer
    /// that is not live is closed already: a stub holds nothing the log doesn't.
    pub fn checkpoint_and_close(&self, id: &LayerId) -> Result<Closing> {
        let ctx = self.enter(id)?;
        if ctx.record.state != LayerState::Live {
            return Ok(Closing {
                checkpoint: None,
                closed: true,
                open_turns: Vec::new(),
            });
        }
        let checkpoint = self.checkpoint(id, None)?;
        let open_turns: Vec<String> = javelin_capture::turn::open_turns(&ctx.dirs.control)?
            .into_iter()
            .map(|turn| turn.session)
            .collect();
        let complete = matches!(checkpoint, javelin_capture::Checkpoint::Complete { .. });
        let closed = complete && open_turns.is_empty();
        if closed {
            clear_open(&ctx.paths)?;
        }
        Ok(Closing {
            checkpoint: Some(checkpoint),
            closed,
            open_turns,
        })
    }

    /// The Layer's last unclean-start recovery report.
    pub fn last_recovery(&self, id: &LayerId) -> Result<Option<LayerRecovery>> {
        Ok(last_recovery(&self.paths(id))?)
    }
}

/// Test hooks: what a restart leaves behind, without restarting. The tests run on Unix only.
#[cfg(all(test, unix))]
pub(crate) mod restart {
    use super::*;

    /// The Layer was open in an earlier boot. With `booted_at`, this boot began then: a file
    /// changed after it was changed after the restart.
    pub(crate) fn pretend(paths: &LayerPaths, booted_at: Option<SystemTime>) {
        fs::create_dir_all(paths.control_dir()).unwrap();
        write_atomic(&paths.control_dir().join(OPEN), b"an-earlier-boot", true).unwrap();
        if let Some(at) = booted_at {
            let mut intent = Intent::start().unwrap();
            intent.booted_at_ns = ns(at);
            intent.write(paths).unwrap();
        }
    }

    /// The machine's pass for this boot has not run.
    pub(crate) fn forget_machine(machine: &Machine) {
        let _ = fs::remove_file(machine.layout().machine_dir().join(MACHINE_MARK));
    }
}

/// What [`Runtime::checkpoint_and_close`] did.
#[derive(Debug)]
pub struct Closing {
    /// The checkpoint it took; none for a Layer that is not live.
    pub checkpoint: Option<javelin_capture::Checkpoint>,
    /// The open mark is gone: the next boot finds nothing to recover here.
    pub closed: bool,
    /// Sessions with an open turn, which kept the Layer open.
    pub open_turns: Vec<String>,
}

/// What the whole pass did.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct MachineRecovery {
    /// This boot was already recovered: one file read, nothing else.
    pub already_done: bool,
    /// Unclean Layers found, and what each recovery did.
    pub layers: Vec<LayerRecovery>,
    /// Queue items recreated for logs ahead of their acknowledgement, and removed for Layers
    /// that are gone.
    pub items_made: usize,
    pub items_removed: usize,
    /// Frozen Publish requests settled with the node, and left waiting (node unreachable).
    pub publishes_settled: usize,
    pub publishes_waiting: usize,
    /// Pending checkpoints nobody was finishing, finished.
    pub checkpoints_finished: usize,
    /// Trash items whose move was finished or rolled back.
    pub trash_recovered: bool,
    /// Layers whose recovery failed; the pass runs again next time.
    pub failed: Vec<(LayerId, String)>,
}

fn repos(machine: &Machine) -> io::Result<Vec<RepoName>> {
    let mut out = Vec::new();
    match fs::read_dir(machine.layout().repos_dir()) {
        Ok(entries) => {
            for entry in entries {
                if let Some(name) = entry?
                    .file_name()
                    .to_str()
                    .and_then(|n| RepoName::parse(n).ok())
                {
                    out.push(name);
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    out.sort_by(|a, b| a.as_str().cmp(b.as_str()));
    Ok(out)
}

/// Runs `f` on every item on a few threads, and returns the results in the items' order.
fn in_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, 8)
        .min(items.len());
    if workers <= 1 {
        return items.iter().map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = f(item);
                    done.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((i, result));
                }
            });
        }
    });
    let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
    done.sort_by_key(|(i, _)| *i);
    done.into_iter().map(|(_, result)| result).collect()
}

/// True when this boot's full recovery pass already ran: the cheap check a command or the
/// sender makes first.
pub fn recovered_this_boot(machine: &Machine) -> bool {
    fs::read_to_string(machine.layout().machine_dir().join(MACHINE_MARK))
        .is_ok_and(|text| !boot().is_empty() && text.trim() == boot())
}

/// The unclean-start recovery entry point a command, `javelin sync` or the sender runs first
/// (see the module docs for the order). `parts` reaches the node: with it, step 1 appends a
/// tail the node holds beyond a local log and step 3 resolves frozen Publishes; without it
/// (or with the node unreachable) the local log is the truth and the Layer is marked for an
/// offline-suffix resend. Idempotent, safe to run from two processes at once, and one file read
/// once this boot has been recovered.
pub fn recover_machine(
    machine: &Machine,
    parts: Option<&Parts>,
    settings: &SenderSettings,
) -> Result<MachineRecovery> {
    if recovered_this_boot(machine) {
        return Ok(MachineRecovery {
            already_done: true,
            ..MachineRecovery::default()
        });
    }
    let layout = machine.layout();
    let _lock = FileLock::acquire(&layout.machine_dir().join(MACHINE_LOCK))?;
    if recovered_this_boot(machine) {
        return Ok(MachineRecovery {
            already_done: true,
            ..MachineRecovery::default()
        });
    }
    let mut out = MachineRecovery::default();
    let mut runtimes = Vec::new();
    for name in repos(machine)? {
        let mut runtime = Runtime::new(machine, &name)?;
        if let Some(parts) = parts {
            runtime = runtime.with_nodes(parts.nodes.clone(), parts.device);
        }
        let records = runtime.repo.layers()?;
        runtimes.push((runtime, records));
    }
    // Each Layer's steps are its own (its own save lock, log and folder), so they run on a few
    // threads at once; the order between steps is kept.
    let all: Vec<(&Runtime, &LayerRecord)> = runtimes
        .iter()
        .flat_map(|(runtime, records)| records.iter().map(move |record| (runtime, record)))
        .collect();
    // 1. Logs.
    let logged = in_parallel(&all, |(runtime, record)| -> Result<Option<LayerId>> {
        let paths = runtime.paths(&record.id);
        if !unclean(&paths)? {
            return Ok(None);
        }
        runtime.recover_unclean_log(&paths)?;
        Ok(Some(record.id))
    });
    let mut unclean_layers = HashSet::new();
    for ((_, record), result) in all.iter().zip(logged) {
        match result {
            Ok(Some(id)) => {
                unclean_layers.insert(id);
            }
            Ok(None) => {}
            Err(error) => {
                unclean_layers.insert(record.id);
                out.failed.push((record.id, error.to_string()));
            }
        }
    }
    kill::point("recover:logs");
    // 2. Queue items against logs.
    let logs = MachineLogs::new(layout.clone());
    let queue: QueueFolder = crate::sender_paths(layout).queue_folder();
    out.items_made = queue.repair(&logs)?;
    for item in queue.list()?.layers {
        if logs.positions(item.layer)?.is_none() {
            queue.remove(javelin_sender::ItemName::Layer(item.layer))?;
            out.items_removed += 1;
        }
    }
    // 3. Frozen Publish requests against what the node says.
    if let Some(parts) = parts {
        let (settled, waiting) = settle_sent_publishes(parts, settings)?;
        out.publishes_settled = settled;
        out.publishes_waiting = waiting;
    }
    kill::point("recover:publishes");
    // 4 and 5. Records and intents, each unclean Layer's folder, then pending checkpoints.
    let entered = in_parallel(
        &all,
        |(runtime, record)| -> Result<(Option<LayerRecovery>, bool)> {
            let ctx = runtime.enter(&record.id)?;
            let report = if unclean_layers.contains(&record.id) {
                last_recovery(&ctx.paths)?
            } else {
                None
            };
            let finish = ctx.record.state == LayerState::Live && needs_finisher(&ctx.dirs.control)?;
            if finish {
                runtime.checkpoint(&record.id, None)?;
            }
            Ok((report, finish))
        },
    );
    for ((_, record), result) in all.iter().zip(entered) {
        match result {
            Ok((report, finished)) => {
                out.layers.extend(report);
                out.checkpoints_finished += usize::from(finished);
            }
            Err(error) => out.failed.push((record.id, error.to_string())),
        }
    }
    // 6. Trash and budget (the budget's recount after a restart runs in each repo's recover).
    if let Some((runtime, _)) = runtimes.first() {
        runtime.trash.recover()?;
        out.trash_recovered = true;
    }
    if out.failed.is_empty() {
        write_atomic(
            &layout.machine_dir().join(MACHINE_MARK),
            boot().as_bytes(),
            true,
        )?;
    }
    Ok(out)
}

/// For `LayerRecord` users: whether a record's Layer is waiting on its resend.
pub fn recovering(paths: &LayerPaths, _record: &LayerRecord) -> bool {
    resend_marked(paths) || paths.control_dir().join(INTENT).exists()
}
