//! The per-Layer index (vcs.md section 4): only the Layer's changed paths plus the stat data
//! of its clone, so its size follows the Layer's changes, not the repo's size. Every other
//! path is answered by the shared base index.
//!
//! On disk it is a snapshot plus an append-only log of entry records in the Layer's control
//! folder. Saves append records without flushing; a checkpoint compacts the two into a new
//! snapshot whenever the log has grown past the snapshot (the total doubled).
//!
//! An entry is a claim "a file with this stat holds this content", written only after the save
//! it describes was appended to the save log (bytes before pointer). Each entry carries that
//! save's log position, and on open every entry past the log's tail is dropped: after a power
//! loss the index may have kept a record whose save did not survive, and trusting it would let
//! a scan skip a file whose change is not in the log.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Write},
    ops::Bound,
    path::{Path, PathBuf},
};

use javelin_model::{ContentId, Mode, Position, RepoPath};
use javelin_os::write_atomic;
use sha2::{Digest, Sha256};

use crate::stat::Stat;

pub const SNAPSHOT: &str = "index";
pub const LOG: &str = "index.log";
const SNAPSHOT_MAGIC: &[u8; 8] = b"JVLIDX\x00\x01";
const LOG_MAGIC: &[u8; 8] = b"JVLLOG\x00\x01";
/// Below this the log is never worth compacting.
const COMPACT_FLOOR: u64 = 16 * 1024;

/// What the Layer holds at a path, as far as this index knows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Known {
    /// The base version's content: the entry only refreshes the clone's stat.
    Base,
    Present {
        content: ContentId,
        mode: Mode,
        size: u64,
    },
    Deleted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IndexEntry {
    pub known: Known,
    /// The stat the file had when its content was last read.
    pub stat: Option<Stat>,
    /// False when the stat's timestamps were within 2 s of the moment it was recorded: then it
    /// vouches for nothing and the file is hashed on every scan until it settles.
    pub trusted: bool,
    /// The save's log position; `None` for a stat refresh of unchanged content.
    pub position: Option<Position>,
}

/// One Layer's index, loaded.
#[derive(Debug)]
pub struct LayerIndex {
    entries: BTreeMap<RepoPath, IndexEntry>,
    control: PathBuf,
    generation: u64,
    unwritten: Vec<u8>,
    log_len: u64,
    snapshot_len: u64,
    rebuilt: bool,
}

impl LayerIndex {
    /// Loads the index for a holder of the Layer's save lock, and repairs it on disk when it
    /// dropped anything (a torn log tail, entries past the save log's `tail`, a corrupt
    /// snapshot).
    pub fn open(control: &Path, tail: Position) -> io::Result<Self> {
        let (mut index, damaged) = Self::load(control, tail)?;
        if damaged {
            index.compact()?;
        }
        Ok(index)
    }

    /// Loads the index without writing anything, for readers that don't hold the lock.
    pub fn read(control: &Path, tail: Position) -> io::Result<Self> {
        Ok(Self::load(control, tail)?.0)
    }

    fn load(control: &Path, tail: Position) -> io::Result<(Self, bool)> {
        let mut index = Self {
            entries: BTreeMap::new(),
            control: control.to_path_buf(),
            generation: 0,
            unwritten: Vec::new(),
            log_len: 0,
            snapshot_len: 0,
            rebuilt: false,
        };
        let mut damaged = false;
        let mut snapshot_generation = None;
        match fs::read(control.join(SNAPSHOT)) {
            Ok(bytes) => match decode_snapshot(&bytes) {
                Some((generation, entries)) => {
                    index.snapshot_len = bytes.len() as u64;
                    index.generation = generation;
                    snapshot_generation = Some(generation);
                    let kept = entries.len();
                    // The snapshot is written in path order, so the map is built in one pass
                    // instead of an insert (and its comparisons) per entry.
                    index.entries = entries
                        .into_iter()
                        .filter(|(_, entry)| entry.position.is_none_or(|at| at <= tail))
                        .collect();
                    damaged |= index.entries.len() != kept;
                }
                None => {
                    index.rebuilt = true;
                    damaged = true;
                }
            },
            Err(error) if error.kind() == ErrorKind::NotFound => snapshot_generation = Some(0),
            Err(error) => return Err(error),
        }
        match fs::read(control.join(LOG)) {
            Ok(bytes) => {
                index.log_len = bytes.len() as u64;
                let header = bytes
                    .strip_prefix(LOG_MAGIC.as_slice())
                    .and_then(|rest| rest.get(..8))
                    .map(|g| u64::from_le_bytes(g.try_into().unwrap_or_default()));
                // A log from before the snapshot was compacted into it; a corrupt snapshot has no
                // generation, and then any log's records are still true claims.
                let current = match (header, snapshot_generation) {
                    (Some(log), Some(snapshot)) => log == snapshot,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                if header.is_none() && !bytes.is_empty() {
                    damaged = true;
                }
                if current {
                    let mut rest = &bytes[16..];
                    while !rest.is_empty() {
                        match decode_frame(rest) {
                            Some((path, entry, used)) => {
                                rest = &rest[used..];
                                if entry.position.is_some_and(|at| at > tail) {
                                    damaged = true;
                                } else {
                                    index.entries.insert(path, entry);
                                }
                            }
                            None => {
                                damaged = true;
                                break;
                            }
                        }
                    }
                } else if header.is_some() {
                    damaged = true;
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok((index, damaged))
    }

    /// True when the snapshot was missing its checksum or unreadable, so its entries were lost.
    pub fn rebuilt(&self) -> bool {
        self.rebuilt
    }

    pub fn get(&self, path: &RepoPath) -> Option<&IndexEntry> {
        self.entries.get(path)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&RepoPath, &IndexEntry)> {
        self.entries.iter()
    }

    /// Entries at `folder` and below it.
    pub fn under<'a>(
        &'a self,
        folder: &'a RepoPath,
    ) -> impl Iterator<Item = (&'a RepoPath, &'a IndexEntry)> + 'a {
        let prefix = format!("{folder}/");
        let below = self
            .entries
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .take_while(move |(path, _)| path.as_str().starts_with(&prefix));
        self.entries.get_key_value(folder).into_iter().chain(below)
    }

    /// Records an entry in memory; [`LayerIndex::write`] appends it to the log.
    pub fn record(&mut self, path: RepoPath, entry: IndexEntry) {
        let mut payload = Vec::with_capacity(96);
        encode_entry(&mut payload, &path, &entry);
        self.unwritten
            .extend_from_slice(&(payload.len() as u32).to_le_bytes());
        self.unwritten
            .extend_from_slice(&Sha256::digest(&payload)[..8]);
        self.unwritten.extend_from_slice(&payload);
        self.entries.insert(path, entry);
    }

    /// Appends the recorded entries to the log in one write. Not flushed: a crash keeps them,
    /// a power loss may not, and either way the save log stays the truth.
    pub fn write(&mut self) -> io::Result<()> {
        if self.unwritten.is_empty() {
            return Ok(());
        }
        let path = self.control.join(LOG);
        let mut log = OpenOptions::new().create(true).append(true).open(&path)?;
        if log.metadata()?.len() == 0 {
            let mut header = LOG_MAGIC.to_vec();
            header.extend_from_slice(&self.generation.to_le_bytes());
            log.write_all(&header)?;
            self.log_len = header.len() as u64;
        }
        log.write_all(&self.unwritten)?;
        self.log_len += self.unwritten.len() as u64;
        self.unwritten.clear();
        Ok(())
    }

    /// True once the log has outgrown the snapshot.
    pub fn grown(&self) -> bool {
        self.log_len > self.snapshot_len.max(COMPACT_FLOOR)
    }

    /// Writes every entry into a new snapshot (fully flushed) and starts an empty log. Run it
    /// only when the save log is flushed through every entry's position, as at a checkpoint.
    pub fn compact(&mut self) -> io::Result<()> {
        self.generation += 1;
        let mut out = Vec::with_capacity(32 + self.entries.len() * 96);
        out.extend_from_slice(SNAPSHOT_MAGIC);
        out.extend_from_slice(&self.generation.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for (path, entry) in &self.entries {
            encode_entry(&mut out, path, entry);
        }
        let sum = Sha256::digest(&out);
        out.extend_from_slice(&sum);
        write_atomic(&self.control.join(SNAPSHOT), &out, true)?;
        // A crash before this line leaves the old log, whose generation no longer matches.
        let mut header = LOG_MAGIC.to_vec();
        header.extend_from_slice(&self.generation.to_le_bytes());
        write_atomic(&self.control.join(LOG), &header, false)?;
        self.snapshot_len = out.len() as u64;
        self.log_len = header.len() as u64;
        self.unwritten.clear();
        Ok(())
    }

    /// Bytes on disk: the snapshot plus the log.
    pub fn disk_bytes(&self) -> u64 {
        self.snapshot_len + self.log_len
    }
}

fn encode_entry(out: &mut Vec<u8>, path: &RepoPath, entry: &IndexEntry) {
    let name = path.as_str().as_bytes();
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(name);
    match entry.known {
        Known::Base => out.push(0),
        Known::Present {
            content,
            mode,
            size,
        } => {
            out.push(1);
            out.extend_from_slice(content.as_bytes());
            out.push(mode.as_byte());
            out.extend_from_slice(&size.to_le_bytes());
        }
        Known::Deleted => out.push(2),
    }
    match entry.stat {
        None => out.push(0),
        Some(stat) => {
            out.push(1 | (entry.trusted as u8) << 1);
            out.extend_from_slice(&stat.size.to_le_bytes());
            out.extend_from_slice(&stat.mtime.to_le_bytes());
            out.extend_from_slice(&stat.ctime.to_le_bytes());
            out.extend_from_slice(&stat.ino.to_le_bytes());
            out.extend_from_slice(&stat.mode.to_le_bytes());
        }
    }
    out.extend_from_slice(&entry.position.map_or(0, Position::get).to_le_bytes());
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
}

fn decode_entry(reader: &mut Reader<'_>) -> Option<(RepoPath, IndexEntry)> {
    let len = u16::from_le_bytes(reader.take(2)?.try_into().ok()?) as usize;
    let path = RepoPath::parse(std::str::from_utf8(reader.take(len)?).ok()?).ok()?;
    let known = match reader.u8()? {
        0 => Known::Base,
        1 => Known::Present {
            content: ContentId::from_bytes(reader.take(32)?.try_into().ok()?),
            mode: Mode::from_byte(reader.u8()?).ok()?,
            size: reader.u64()?,
        },
        2 => Known::Deleted,
        _ => return None,
    };
    let flags = reader.u8()?;
    let (stat, trusted) = match flags {
        0 => (None, false),
        1 | 3 => (
            Some(Stat {
                size: reader.u64()?,
                mtime: reader.i64()?,
                ctime: reader.i64()?,
                ino: reader.u64()?,
                mode: u32::from_le_bytes(reader.take(4)?.try_into().ok()?),
            }),
            flags == 3,
        ),
        _ => return None,
    };
    let position = match reader.u64()? {
        0 => None,
        at => Some(Position(at)),
    };
    Some((
        path,
        IndexEntry {
            known,
            stat,
            trusted,
            position,
        },
    ))
}

fn decode_frame(bytes: &[u8]) -> Option<(RepoPath, IndexEntry, usize)> {
    let mut reader = Reader(bytes);
    let len = u32::from_le_bytes(reader.take(4)?.try_into().ok()?) as usize;
    let sum = reader.take(8)?;
    let payload = reader.take(len)?;
    if &Sha256::digest(payload)[..8] != sum {
        return None;
    }
    let mut inner = Reader(payload);
    let (path, entry) = decode_entry(&mut inner)?;
    inner.0.is_empty().then_some((path, entry, 12 + len))
}

fn decode_snapshot(bytes: &[u8]) -> Option<(u64, Vec<(RepoPath, IndexEntry)>)> {
    let (body, sum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    if Sha256::digest(body).as_slice() != sum {
        return None;
    }
    let mut reader = Reader(body.strip_prefix(SNAPSHOT_MAGIC.as_slice())?);
    let generation = reader.u64()?;
    let count = reader.u64()?;
    let mut entries = Vec::with_capacity(count.min(1 << 20) as usize);
    for _ in 0..count {
        entries.push(decode_entry(&mut reader)?);
    }
    reader.0.is_empty().then_some((generation, entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> RepoPath {
        RepoPath::parse(s).unwrap()
    }

    fn present(n: u8, at: u64) -> IndexEntry {
        IndexEntry {
            known: Known::Present {
                content: ContentId::of(&[n]),
                mode: Mode::File,
                size: 1,
            },
            stat: Some(Stat {
                size: 1,
                mtime: n as i64,
                ctime: 7,
                ino: 9,
                mode: 0o100644,
            }),
            trusted: true,
            position: Some(Position(at)),
        }
    }

    #[test]
    fn entries_survive_reopen_through_log_and_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        index.record(p("a"), present(1, 1));
        index.record(p("b/c"), present(2, 2));
        index.record(
            p("d"),
            IndexEntry {
                known: Known::Deleted,
                stat: None,
                trusted: false,
                position: Some(Position(3)),
            },
        );
        index.write().unwrap();
        let again = LayerIndex::open(dir.path(), Position(10)).unwrap();
        assert_eq!(again.get(&p("b/c")), Some(&present(2, 2)));
        assert_eq!(again.get(&p("d")).unwrap().known, Known::Deleted);
        let mut again = again;
        again.compact().unwrap();
        again.record(p("a"), present(5, 4));
        again.write().unwrap();
        let last = LayerIndex::open(dir.path(), Position(10)).unwrap();
        assert_eq!(last.len(), 3);
        assert_eq!(last.get(&p("a")), Some(&present(5, 4)));
    }

    #[test]
    fn entries_past_the_save_logs_tail_are_dropped_and_the_older_state_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        index.record(p("a"), present(1, 4));
        index.record(p("a"), present(2, 9));
        index.record(p("b"), present(3, 8));
        index.write().unwrap();
        // The save log lost everything after position 5 in a power cut.
        let index = LayerIndex::open(dir.path(), Position(5)).unwrap();
        assert_eq!(index.get(&p("a")), Some(&present(1, 4)));
        assert_eq!(index.get(&p("b")), None);
        // Repaired on disk: new saves at positions 6.. can't revive the dropped records.
        let mut index = index;
        index.record(p("c"), present(4, 6));
        index.write().unwrap();
        let index = LayerIndex::open(dir.path(), Position(9)).unwrap();
        assert_eq!(index.get(&p("a")), Some(&present(1, 4)));
        assert_eq!(index.get(&p("b")), None);
    }

    #[test]
    fn a_torn_log_tail_is_cut_and_a_corrupt_snapshot_rebuilds() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        index.record(p("a"), present(1, 1));
        index.record(p("b"), present(2, 2));
        index.write().unwrap();
        let log = dir.path().join(LOG);
        let len = fs::metadata(&log).unwrap().len();
        OpenOptions::new()
            .write(true)
            .open(&log)
            .unwrap()
            .set_len(len - 3)
            .unwrap();
        let index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        assert!(index.get(&p("a")).is_some());
        assert!(index.get(&p("b")).is_none());
        let mut index = index;
        index.compact().unwrap();
        let snapshot = dir.path().join(SNAPSHOT);
        let mut bytes = fs::read(&snapshot).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 1;
        fs::write(&snapshot, bytes).unwrap();
        let index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        assert!(index.rebuilt() || index.is_empty());
        assert!(index.get(&p("a")).is_none());
    }

    #[test]
    fn a_stale_log_from_before_a_compaction_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        index.record(p("a"), present(1, 1));
        index.write().unwrap();
        let old_log = fs::read(dir.path().join(LOG)).unwrap();
        index.record(p("a"), present(2, 2));
        index.compact().unwrap();
        // A crash between the snapshot and the new log left the old log in place.
        fs::write(dir.path().join(LOG), old_log).unwrap();
        let index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        assert_eq!(index.get(&p("a")), Some(&present(2, 2)));
    }

    #[test]
    fn under_lists_a_folder_and_nothing_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LayerIndex::open(dir.path(), Position(10)).unwrap();
        for (n, path) in ["a/b", "a/b/c", "a/b-x", "a/bc", "a/b/d/e"]
            .iter()
            .enumerate()
        {
            index.record(p(path), present(n as u8, 1));
        }
        let under: Vec<_> = index
            .under(&p("a/b"))
            .map(|(path, _)| path.to_string())
            .collect();
        assert_eq!(under, ["a/b", "a/b/c", "a/b/d/e"]);
    }

    #[test]
    fn compaction_follows_growth() {
        let dir = tempfile::tempdir().unwrap();
        let mut index = LayerIndex::open(dir.path(), Position(u64::MAX)).unwrap();
        let mut n = 0u64;
        while !index.grown() {
            index.record(p(&format!("f{}", n % 50)), present(n as u8, n + 1));
            index.write().unwrap();
            n += 1;
        }
        index.compact().unwrap();
        assert!(!index.grown());
        assert_eq!(index.len(), 50);
        assert!(index.disk_bytes() < COMPACT_FLOOR);
    }
}
