//! The shared base index: one immutable file per base version, listing every path with its
//! content ID, size, mode and the stat data a fresh clone starts with. It is memory-mapped,
//! so a lookup touches only the pages it reads and every process on the machine shares one
//! copy of those pages.
//!
//! Format (little-endian), sorted by path bytes so a lookup is a binary search and a folder
//! is one contiguous range:
//!
//! ```text
//! header (128 bytes): magic "JVBIDX01", version, files, folders, names length,
//!                     SHA-256 of the body, FNV-1a of the header, zero padding
//! entries (64 bytes each): name offset u32, name length u16, mode u8, 0,
//!                          size u64, mtime ns i64, FNV-1a of the entry and its name,
//!                          content ID (32 bytes)
//! names: the paths' bytes, back to back
//! ```
//!
//! Damage is caught twice. Every entry a lookup reads is checked against its own checksum,
//! so a damaged entry is never returned and a damaged search path never answers "absent".
//! [`BaseIndex::verify`] hashes the whole body against the header (doctor, base swaps).

use std::{collections::HashSet, fs, ops::Range, path::Path};

use javelin_model::{ContentId, Mode, RepoPath};

use crate::{Error, Result};

const MAGIC: [u8; 8] = *b"JVBIDX01";
const HEADER: usize = 128;
const ENTRY: usize = 64;

/// One path of a base, as the index is built from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IndexEntry {
    pub path: RepoPath,
    pub content: ContentId,
    pub size: u64,
    pub mode: Mode,
    /// The modification time the base copy's file has, in nanoseconds since the epoch.
    /// Clones keep it, so a Layer's first scan matches unchanged files by stat.
    pub mtime_ns: i64,
}

/// One path as read from the mapping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry<'a> {
    pub path: &'a str,
    pub content: ContentId,
    pub size: u64,
    pub mode: Mode,
    pub mtime_ns: i64,
}

impl Entry<'_> {
    pub fn to_index_entry(&self) -> Result<IndexEntry> {
        Ok(IndexEntry {
            path: RepoPath::parse(self.path)?,
            content: self.content,
            size: self.size,
            mode: self.mode,
            mtime_ns: self.mtime_ns,
        })
    }
}

fn fnv(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or([0; 8]))
}

/// Ancestors of `path` as borrowed slices, nearest last.
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

/// Writes the index of one base version to `path`, durably and whole. Paths must be
/// distinct, and no path may be a file and a folder at once.
pub fn write_index(path: &Path, version: u64, mut entries: Vec<IndexEntry>) -> Result<()> {
    entries.sort_by(|a, b| a.path.as_str().as_bytes().cmp(b.path.as_str().as_bytes()));
    let mut folders: HashSet<&str> = HashSet::new();
    for pair in entries.windows(2) {
        let (a, b) = (pair[0].path.as_str(), pair[1].path.as_str());
        if a == b {
            return Err(Error::Invalid(format!("{a} appears twice in the base")));
        }
        if b.len() > a.len() && b.starts_with(a) && b.as_bytes()[a.len()] == b'/' {
            return Err(Error::Invalid(format!("{a} is both a file and a folder")));
        }
    }
    for entry in &entries {
        folders.extend(ancestors(entry.path.as_str()));
    }
    let names_len: usize = entries.iter().map(|e| e.path.as_str().len()).sum();
    if names_len > u32::MAX as usize {
        return Err(Error::Invalid("base paths exceed 4 GiB".into()));
    }
    let mut body = Vec::with_capacity(entries.len() * ENTRY + names_len);
    let mut offset = 0u32;
    for entry in &entries {
        let name = entry.path.as_str().as_bytes();
        let mut record = [0u8; ENTRY];
        record[0..4].copy_from_slice(&offset.to_le_bytes());
        record[4..6].copy_from_slice(&(name.len() as u16).to_le_bytes());
        record[6] = entry.mode.as_byte();
        record[8..16].copy_from_slice(&entry.size.to_le_bytes());
        record[16..24].copy_from_slice(&entry.mtime_ns.to_le_bytes());
        record[32..64].copy_from_slice(entry.content.as_bytes());
        let check = fnv(&[&record[0..24], &record[32..64], name]);
        record[24..32].copy_from_slice(&check.to_le_bytes());
        body.extend_from_slice(&record);
        offset += name.len() as u32;
    }
    for entry in &entries {
        body.extend_from_slice(entry.path.as_str().as_bytes());
    }
    let mut out = Vec::with_capacity(HEADER + body.len());
    out.extend_from_slice(&MAGIC);
    out.extend_from_slice(&version.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    out.extend_from_slice(&(folders.len() as u64).to_le_bytes());
    out.extend_from_slice(&(names_len as u64).to_le_bytes());
    out.extend_from_slice(ContentId::of(&body).as_bytes());
    let check = fnv(&[&out[..72]]);
    out.extend_from_slice(&check.to_le_bytes());
    out.resize(HEADER, 0);
    out.extend_from_slice(&body);
    javelin_os::write_atomic(path, &out, true)?;
    Ok(())
}

/// A mapped base index. Opening reads only the header.
#[derive(Debug)]
pub struct BaseIndex {
    map: memmap2::Mmap,
    version: u64,
    files: usize,
    folders: u64,
    names: usize,
}

impl BaseIndex {
    pub fn open(path: &Path) -> Result<Self> {
        let file = fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        let damaged = |what: &str| Error::Corrupt(format!("base index {}: {what}", path.display()));
        if len < HEADER {
            return Err(damaged("shorter than its header"));
        }
        // SAFETY: index files are written whole to a temporary name and renamed into place,
        // and never modified afterwards, so the mapped bytes can't change under the reader.
        let map = unsafe { memmap2::Mmap::map(&file)? };
        let header = &map[..HEADER];
        if header[..8] != MAGIC {
            return Err(damaged("bad magic"));
        }
        if fnv(&[&header[..72]]) != u64_at(header, 72) {
            return Err(damaged("header checksum mismatch"));
        }
        let files = u64_at(header, 16) as usize;
        let names_len = u64_at(header, 32) as usize;
        if files
            .checked_mul(ENTRY)
            .and_then(|n| n.checked_add(HEADER + names_len))
            != Some(len)
        {
            return Err(damaged("length does not match its header"));
        }
        Ok(Self {
            version: u64_at(header, 8),
            files,
            folders: u64_at(header, 24),
            names: HEADER + files * ENTRY,
            map,
        })
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// Tracked paths (files, executables and symlinks).
    pub fn files(&self) -> usize {
        self.files
    }

    /// Folders holding them, not counting the root.
    pub fn folders(&self) -> u64 {
        self.folders
    }

    /// Folder entries a full clone materializes: every path, every folder and the root.
    pub fn entries(&self) -> u64 {
        self.files as u64 + self.folders + 1
    }

    /// The `i`th entry in path order, checked against its checksum.
    pub fn entry(&self, i: usize) -> Result<Entry<'_>> {
        let at = HEADER + i * ENTRY;
        let record = self
            .map
            .get(at..at + ENTRY)
            .ok_or_else(|| Error::Invalid(format!("index entry {i} out of range")))?;
        let damaged = || Error::Corrupt(format!("base index entry {i} failed its checksum"));
        let offset = u32::from_le_bytes(record[0..4].try_into().unwrap_or([0; 4])) as usize;
        let len = u16::from_le_bytes(record[4..6].try_into().unwrap_or([0; 2])) as usize;
        let name = self
            .map
            .get(self.names + offset..self.names + offset + len)
            .ok_or_else(damaged)?;
        if fnv(&[&record[0..24], &record[32..64], name]) != u64_at(record, 24) {
            return Err(damaged());
        }
        let path = std::str::from_utf8(name).map_err(|_| damaged())?;
        Ok(Entry {
            path,
            content: ContentId::from_bytes(record[32..64].try_into().unwrap_or([0; 32])),
            size: u64_at(record, 8),
            mode: Mode::from_byte(record[6]).map_err(|_| damaged())?,
            mtime_ns: u64_at(record, 16) as i64,
        })
    }

    /// The first entry index whose path is not less than `key` (by `below`).
    fn partition(&self, below: impl Fn(&str) -> bool) -> Result<usize> {
        let (mut low, mut high) = (0, self.files);
        while low < high {
            let mid = low + (high - low) / 2;
            if below(self.entry(mid)?.path) {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        Ok(low)
    }

    /// The entry at exactly `path`. Reads about log2(files) entries, each checked.
    pub fn get(&self, path: &str) -> Result<Option<Entry<'_>>> {
        let at = self.partition(|p| p.as_bytes() < path.as_bytes())?;
        if at < self.files {
            let entry = self.entry(at)?;
            if entry.path == path {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    /// Entries at `prefix` or below it, as a range of entry indexes.
    pub fn under(&self, prefix: &RepoPath) -> Result<Range<usize>> {
        let exact = prefix.as_str();
        // A file at the prefix itself, or the paths inside the folder. They can't both exist,
        // and in byte order "a/b.x" sorts between "a/b" and "a/b/c", so they are looked up
        // apart: everything below "a/b/" is one contiguous range.
        let at = self.partition(|p| p.as_bytes() < exact.as_bytes())?;
        if at < self.files && self.entry(at)?.path == exact {
            return Ok(at..at + 1);
        }
        let folder = format!("{exact}/");
        let start = self.partition(|p| p.as_bytes() < folder.as_bytes())?;
        let end = self.partition(|p| p.as_bytes() < folder.as_bytes() || p.starts_with(&folder))?;
        Ok(start..end.max(start))
    }

    pub fn iter(&self) -> impl Iterator<Item = Result<Entry<'_>>> {
        (0..self.files).map(|i| self.entry(i))
    }

    /// Folder entries a sparse Layer of `scope` materializes: the paths under its prefixes,
    /// every folder above or among them, and the root.
    pub fn scope_entries(&self, scope: &[RepoPath]) -> Result<u64> {
        let mut files = 0u64;
        let mut seen = HashSet::new();
        let mut folders: HashSet<&str> = HashSet::new();
        for prefix in scope {
            for i in self.under(prefix)? {
                if seen.insert(i) {
                    files += 1;
                    folders.extend(ancestors(self.entry(i)?.path));
                }
            }
        }
        Ok(files + folders.len() as u64 + 1)
    }

    /// Hashes the whole body against the header and checks every entry and the order.
    pub fn verify(&self) -> Result<()> {
        if ContentId::of(&self.map[HEADER..]).as_bytes()[..] != self.map[40..72] {
            return Err(Error::Corrupt(format!(
                "base index of version {} failed its hash check",
                self.version
            )));
        }
        let mut previous: Option<&str> = None;
        let mut folders: HashSet<&str> = HashSet::new();
        for i in 0..self.files {
            let entry = self.entry(i)?;
            if previous.is_some_and(|p| p.as_bytes() >= entry.path.as_bytes()) {
                return Err(Error::Corrupt(format!(
                    "base index entry {i} is out of order"
                )));
            }
            folders.extend(ancestors(entry.path));
            previous = Some(entry.path);
        }
        if folders.len() as u64 != self.folders {
            return Err(Error::Corrupt("base index folder count is wrong".into()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn synthetic(count: usize) -> Vec<IndexEntry> {
        (0..count)
            .map(|i| IndexEntry {
                path: RepoPath::parse(&format!("d{}/s{}/file-{i}.rs", i % 97, i % 13)).unwrap(),
                content: ContentId::of(&i.to_le_bytes()),
                size: i as u64 * 3,
                mode: if i % 7 == 0 {
                    Mode::Executable
                } else {
                    Mode::File
                },
                mtime_ns: 1_700_000_000_000_000_000 + i as i64,
            })
            .collect()
    }

    #[test]
    fn lookups_return_exactly_what_was_built_for_100k_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.index");
        let entries = synthetic(100_000);
        write_index(&path, 1, entries.clone()).unwrap();
        let index = BaseIndex::open(&path).unwrap();
        index.verify().unwrap();
        assert_eq!(index.files(), 100_000);
        assert_eq!(index.folders(), 97 + 97 * 13);
        for entry in &entries {
            let found = index.get(entry.path.as_str()).unwrap().unwrap();
            assert_eq!(&found.to_index_entry().unwrap(), entry);
        }
        for absent in [
            "",
            "d0",
            "d0/s0",
            "d0/s0/file-1.rs",
            "zzz",
            "d96/s12/file-99999.rsx",
        ] {
            assert_eq!(index.get(absent).unwrap(), None, "{absent}");
        }
    }

    #[test]
    fn folder_ranges_and_scope_entry_counts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i");
        let entries: Vec<IndexEntry> = ["a/b/c", "a/b/d", "a/bc", "a/b.x", "b", "a/b/e/f"]
            .iter()
            .map(|p| IndexEntry {
                path: RepoPath::parse(p).unwrap(),
                content: ContentId::of(p.as_bytes()),
                size: 1,
                mode: Mode::File,
                mtime_ns: 0,
            })
            .collect();
        write_index(&path, 2, entries).unwrap();
        let index = BaseIndex::open(&path).unwrap();
        let ab = RepoPath::parse("a/b").unwrap();
        let names: Vec<&str> = index
            .under(&ab)
            .unwrap()
            .map(|i| index.entry(i).unwrap().path)
            .collect();
        assert_eq!(names, ["a/b/c", "a/b/d", "a/b/e/f"]);
        assert_eq!(
            index.under(&RepoPath::parse("b").unwrap()).unwrap().len(),
            1
        );
        assert_eq!(
            index.under(&RepoPath::parse("q").unwrap()).unwrap().len(),
            0
        );
        // Folders a, a/b, a/b/e; six files; the root.
        assert_eq!(index.entries(), 6 + 3 + 1);
        // a/b's three files, folders a, a/b, a/b/e, and the root.
        assert_eq!(index.scope_entries(&[ab.clone(), ab]).unwrap(), 3 + 3 + 1);
    }

    #[test]
    fn a_damaged_index_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("i");
        write_index(&path, 3, synthetic(2_000)).unwrap();
        let pristine = fs::read(&path).unwrap();
        // One flipped bit in an entry, in a name, and in the header.
        for at in [HEADER + 10 * ENTRY + 9, pristine.len() - 3, 20] {
            let mut bytes = pristine.clone();
            bytes[at] ^= 0x10;
            fs::write(&path, &bytes).unwrap();
            let opened = BaseIndex::open(&path);
            let Ok(index) = opened else {
                assert!(matches!(opened, Err(Error::Corrupt(_))));
                continue;
            };
            assert!(
                matches!(index.verify(), Err(Error::Corrupt(_))),
                "byte {at}"
            );
            // Every lookup either answers correctly or refuses: a damaged entry is never returned.
            let original = synthetic(2_000);
            let mut refused = 0;
            for entry in &original {
                match index.get(entry.path.as_str()) {
                    Ok(Some(found)) => assert_eq!(&found.to_index_entry().unwrap(), entry),
                    Ok(None) => panic!("{} vanished after damage at {at}", entry.path),
                    Err(Error::Corrupt(_)) => refused += 1,
                    Err(other) => panic!("{other}"),
                }
            }
            assert!(refused > 0, "byte {at}");
        }
        fs::write(&path, &pristine[..pristine.len() - 1]).unwrap();
        assert!(matches!(BaseIndex::open(&path), Err(Error::Corrupt(_))));
    }

    #[test]
    fn duplicate_and_file_folder_paths_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = synthetic(3);
        entries.push(entries[0].clone());
        assert!(write_index(&dir.path().join("i"), 1, entries).is_err());
        let mut entries = synthetic(1);
        let mut below = entries[0].clone();
        below.path = entries[0].path.join("x").unwrap();
        entries.push(below);
        assert!(write_index(&dir.path().join("i"), 1, entries).is_err());
    }
}
