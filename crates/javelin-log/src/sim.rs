//! A simulated disk for crash tests. Files are inodes, so a handle opened before a rename keeps
//! reading the old file, as on a real filesystem. Each inode keeps its bytes as written and as
//! last flushed; each folder keeps its entries as they are and as last flushed. Power loss
//! returns everything to the flushed state (optionally keeping some unflushed bytes, torn or
//! zeroed); a kill keeps everything. Any mutating call can be made the crash point, and a
//! write that crashes lands only its first bytes.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};

use crate::disk::{Disk, DiskFile, Guard};

/// What survives of the bytes written after a file's last flush.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Loss {
    /// None of them.
    Drop,
    /// The first n of them, as a disk that wrote some sectors in order.
    Prefix(usize),
    /// Their length, as zeros: the size reached the disk but the data did not.
    Zeros,
}

#[derive(Default)]
struct Inode {
    data: Vec<u8>,
    durable: Vec<u8>,
}

type Node = Arc<Mutex<Inode>>;

/// A kind of mutating call, to count it or crash on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Call {
    Write,
    SetLen,
    FullFlush,
    Create,
    Rename,
    Remove,
    FlushDir,
}

#[derive(Default)]
struct State {
    live: BTreeMap<PathBuf, Node>,
    durable: BTreeMap<PathBuf, Node>,
    dirs: Vec<PathBuf>,
    mutations: u64,
    crash_at: Option<(u64, usize)>,
    crash_on: Option<(Call, u64)>,
    calls: Vec<Call>,
    dead: bool,
    locks: BTreeMap<PathBuf, u64>,
    epoch: u64,
}

#[derive(Clone, Default)]
pub(crate) struct Sim(Arc<Mutex<State>>);

fn crashed() -> io::Error {
    io::Error::other("simulated crash")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl Sim {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn disk(&self) -> Arc<dyn Disk> {
        Arc::new(self.clone())
    }

    /// The mutating calls made so far.
    pub(crate) fn mutations(&self) -> u64 {
        lock(&self.0).mutations
    }

    /// Makes the n-th mutating call from now (0: the next one) the crash: a write lands only
    /// its first `cut` bytes, anything else does nothing, and every later call fails.
    pub(crate) fn crash_after(&self, n: u64, cut: usize) {
        let mut state = lock(&self.0);
        state.crash_at = Some((state.mutations + n, cut));
    }

    /// Makes the next `call` of this kind the crash (it does nothing), and every later call fail.
    pub(crate) fn crash_on(&self, call: Call) {
        self.crash_on_nth(call, 0);
    }

    /// Makes the n-th `call` of this kind from now (0: the next one) the crash.
    pub(crate) fn crash_on_nth(&self, call: Call, n: u64) {
        let mut state = lock(&self.0);
        let seen = state.calls.iter().filter(|&&c| c == call).count() as u64;
        state.crash_on = Some((call, seen + n));
    }

    /// How many calls of this kind were made so far.
    pub(crate) fn count(&self, call: Call) -> u64 {
        lock(&self.0).calls.iter().filter(|&&c| c == call).count() as u64
    }

    /// File and folder flushes made so far.
    pub(crate) fn flushes(&self) -> u64 {
        self.count(Call::FullFlush) + self.count(Call::FlushDir)
    }

    pub(crate) fn has_crashed(&self) -> bool {
        lock(&self.0).dead
    }

    /// The process died and a new one starts: every byte written stays, locks are released.
    pub(crate) fn restart_after_kill(&self) {
        let mut state = lock(&self.0);
        state.dead = false;
        state.crash_at = None;
        state.crash_on = None;
        state.locks.clear();
        state.epoch += 1;
    }

    /// The machine lost power and boots again.
    pub(crate) fn restart_after_power_loss(&self, loss: Loss) {
        let mut state = lock(&self.0);
        state.live = state.durable.clone();
        for node in state.live.values() {
            let mut inode = lock(node);
            let durable = inode.durable.clone();
            let extra = if inode.data.len() > durable.len() && inode.data.starts_with(&durable) {
                inode.data.len() - durable.len()
            } else {
                0
            };
            let mut data = durable.clone();
            match loss {
                Loss::Drop => {}
                Loss::Prefix(n) => {
                    let n = n.min(extra);
                    data.extend_from_slice(&inode.data[durable.len()..durable.len() + n]);
                }
                Loss::Zeros => data.resize(durable.len() + extra, 0),
            }
            inode.data = data.clone();
            // What survived is what the disk now holds.
            inode.durable = data;
        }
        // Inodes no name reaches are gone; open handles to them died with the process.
        state.dead = false;
        state.crash_at = None;
        state.crash_on = None;
        state.locks.clear();
        state.epoch += 1;
    }

    pub(crate) fn read_file(&self, path: &Path) -> Option<Vec<u8>> {
        let state = lock(&self.0);
        state.live.get(path).map(|node| lock(node).data.clone())
    }

    /// Replaces a file's bytes, flushed, as if the disk had always held them.
    pub(crate) fn put_file(&self, path: &Path, bytes: &[u8]) {
        let mut state = lock(&self.0);
        let node = Arc::new(Mutex::new(Inode {
            data: bytes.to_vec(),
            durable: bytes.to_vec(),
        }));
        state.live.insert(path.to_owned(), node.clone());
        state.durable.insert(path.to_owned(), node);
    }

    pub(crate) fn remove_file(&self, path: &Path) {
        let mut state = lock(&self.0);
        state.live.remove(path);
        state.durable.remove(path);
    }

    /// Every file and its bytes, for before-and-after comparisons.
    pub(crate) fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let state = lock(&self.0);
        state
            .live
            .iter()
            .map(|(path, node)| (path.clone(), lock(node).data.clone()))
            .collect()
    }

    pub(crate) fn names_in(&self, dir: &Path) -> Vec<String> {
        let state = lock(&self.0);
        state
            .live
            .keys()
            .filter(|path| path.parent() == Some(dir))
            .filter_map(|path| path.file_name()?.to_str().map(str::to_owned))
            .collect()
    }

    fn check(&self) -> io::Result<()> {
        if lock(&self.0).dead {
            Err(crashed())
        } else {
            Ok(())
        }
    }

    /// Counts one mutating call; `Some(cut)` when this call is the crash.
    fn mutate(&self, call: Call) -> io::Result<Option<usize>> {
        let mut state = lock(&self.0);
        if state.dead {
            return Err(crashed());
        }
        let this = state.mutations;
        state.mutations += 1;
        let nth = state.calls.iter().filter(|&&c| c == call).count() as u64;
        state.calls.push(call);
        if state.crash_on == Some((call, nth)) {
            state.dead = true;
            return Ok(Some(0));
        }
        match state.crash_at {
            Some((at, cut)) if at == this => {
                state.dead = true;
                Ok(Some(cut))
            }
            _ => Ok(None),
        }
    }
}

struct SimFile {
    sim: Sim,
    node: Node,
}

impl DiskFile for SimFile {
    fn len(&self) -> io::Result<u64> {
        self.sim.check()?;
        Ok(lock(&self.node).data.len() as u64)
    }

    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.sim.check()?;
        let inode = lock(&self.node);
        let start =
            usize::try_from(offset).map_err(|_| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        let end = start + buf.len();
        if end > inode.data.len() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.copy_from_slice(&inode.data[start..end]);
        Ok(())
    }

    fn write_all_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        let crash = self.sim.mutate(Call::Write)?;
        let bytes = match crash {
            Some(cut) => &buf[..cut.min(buf.len())],
            None => buf,
        };
        let mut inode = lock(&self.node);
        let start = offset as usize;
        if inode.data.len() < start + bytes.len() {
            inode.data.resize(start + bytes.len(), 0);
        }
        inode.data[start..start + bytes.len()].copy_from_slice(bytes);
        match crash {
            Some(_) => Err(crashed()),
            None => Ok(()),
        }
    }

    fn set_len(&self, len: u64) -> io::Result<()> {
        if self.sim.mutate(Call::SetLen)?.is_some() {
            return Err(crashed());
        }
        lock(&self.node).data.resize(len as usize, 0);
        Ok(())
    }

    fn full_flush(&self) -> io::Result<()> {
        if self.sim.mutate(Call::FullFlush)?.is_some() {
            return Err(crashed());
        }
        let mut inode = lock(&self.node);
        inode.durable = inode.data.clone();
        Ok(())
    }
}

impl Disk for Sim {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        self.check()?;
        let mut state = lock(&self.0);
        if !state.dirs.iter().any(|known| known == dir) {
            state.dirs.push(dir.to_owned());
        }
        Ok(())
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        self.check()?;
        let known =
            lock(&self.0).dirs.iter().any(|known| known == dir) || !self.names_in(dir).is_empty();
        if !known {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(self.names_in(dir))
    }

    fn open(&self, path: &Path, _write: bool) -> io::Result<Arc<dyn DiskFile>> {
        self.check()?;
        let node = lock(&self.0)
            .live
            .get(path)
            .cloned()
            .ok_or(io::ErrorKind::NotFound)?;
        Ok(Arc::new(SimFile {
            sim: self.clone(),
            node,
        }))
    }

    fn create_new(&self, path: &Path) -> io::Result<Arc<dyn DiskFile>> {
        if lock(&self.0).live.contains_key(path) {
            self.check()?;
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        if self.mutate(Call::Create)?.is_some() {
            return Err(crashed());
        }
        let node = Node::default();
        lock(&self.0).live.insert(path.to_owned(), node.clone());
        Ok(Arc::new(SimFile {
            sim: self.clone(),
            node,
        }))
    }

    fn open_or_create(&self, path: &Path) -> io::Result<Arc<dyn DiskFile>> {
        match self.open(path, true) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.create_new(path),
            other => other,
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if self.mutate(Call::Rename)?.is_some() {
            return Err(crashed());
        }
        let mut state = lock(&self.0);
        let node = state.live.remove(from).ok_or(io::ErrorKind::NotFound)?;
        state.live.insert(to.to_owned(), node);
        Ok(())
    }

    fn remove(&self, path: &Path) -> io::Result<()> {
        if self.mutate(Call::Remove)?.is_some() {
            return Err(crashed());
        }
        lock(&self.0)
            .live
            .remove(path)
            .map(|_| ())
            .ok_or_else(|| io::ErrorKind::NotFound.into())
    }

    fn flush_dir(&self, dir: &Path) -> io::Result<()> {
        if self.mutate(Call::FlushDir)?.is_some() {
            return Err(crashed());
        }
        let mut state = lock(&self.0);
        let in_dir = |path: &PathBuf| path.parent() == Some(dir);
        state.durable.retain(|path, _| !in_dir(path));
        let entries: Vec<_> = state
            .live
            .iter()
            .filter(|(path, _)| in_dir(path))
            .map(|(path, node)| (path.clone(), node.clone()))
            .collect();
        state.durable.extend(entries);
        Ok(())
    }

    fn try_lock(&self, path: &Path) -> io::Result<Option<Guard>> {
        self.check()?;
        let mut state = lock(&self.0);
        if state.locks.contains_key(path) {
            return Ok(None);
        }
        let epoch = state.epoch;
        state.locks.insert(path.to_owned(), epoch);
        Ok(Some(Box::new(SimLock {
            sim: self.clone(),
            path: path.to_owned(),
            epoch,
        })))
    }

    fn lock(&self, path: &Path) -> io::Result<Guard> {
        self.try_lock(path)?
            .ok_or_else(|| io::Error::other("simulated lock is held; tests never wait on one"))
    }
}

struct SimLock {
    sim: Sim,
    path: PathBuf,
    epoch: u64,
}

impl Drop for SimLock {
    fn drop(&mut self) {
        let mut state = lock(&self.sim.0);
        if state.locks.get(&self.path) == Some(&self.epoch) {
            state.locks.remove(&self.path);
        }
    }
}
