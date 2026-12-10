//! The shared base index, as capture sees it: for each path in the Layer's base version, its
//! content ID, size and mode, plus the stat data of the Layer's clone of it. Paths a Layer
//! never touched are answered here, so the per-Layer index stays proportional to changes.
//!
//! The real index (one per base version, memory-mapped, shared by every Layer on it) belongs to
//! the Layer runtime; capture takes it through this trait. [`MemoryBase`] is an in-memory one
//! for tests and probes.

use std::{
    collections::{BTreeMap, HashMap},
    fs, io,
    path::Path,
};

use javelin_model::{ContentId, Mode, RepoPath};

use crate::stat::{self, Kind, Stat};

/// One base path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BaseEntry {
    pub content: ContentId,
    pub size: u64,
    pub mode: Mode,
    /// The clone's stat as recorded when the Layer was materialized. `None` means unknown:
    /// the first scan hashes the file.
    pub stat: Option<Stat>,
}

/// The base version's paths. Shared across scan threads, so it must be `Sync`.
pub trait BaseIndex: Sync {
    fn get(&self, path: &RepoPath) -> Option<BaseEntry>;

    /// True when some base path lies strictly below `folder`. An ignored folder that holds
    /// one is still walked, since tracked paths are always captured.
    fn holds_under(&self, folder: &RepoPath) -> bool;

    /// Every base path at or below `folder` (`None`: every path), in any order.
    fn for_each_under(
        &self,
        folder: Option<&RepoPath>,
        visit: &mut dyn FnMut(&RepoPath, &BaseEntry),
    );

    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// When the clone stats were recorded, in nanoseconds since the epoch. A stat whose
    /// timestamps are within 2 s of this vouches for nothing (see [`Stat::settled_at`]).
    fn stats_recorded_at(&self) -> i64;
}

/// A base index held in memory.
#[derive(Clone, Debug, Default)]
pub struct MemoryBase {
    entries: HashMap<RepoPath, BaseEntry>,
    sorted: Vec<RepoPath>,
    recorded_at: i64,
}

impl MemoryBase {
    pub fn new(entries: impl IntoIterator<Item = (RepoPath, BaseEntry)>, recorded_at: i64) -> Self {
        let entries: HashMap<_, _> = entries.into_iter().collect();
        let mut sorted: Vec<_> = entries.keys().cloned().collect();
        sorted.sort();
        Self {
            entries,
            sorted,
            recorded_at,
        }
    }

    /// Takes a folder as the base: hashes every file and symlink and records its stat now.
    /// Also returns every file's bytes by content ID, which a test sink can serve.
    pub fn adopt(folder: &Path) -> io::Result<(Self, BTreeMap<ContentId, Vec<u8>>)> {
        let mut entries = Vec::new();
        let mut bytes = BTreeMap::new();
        let mut pending = vec![(folder.to_path_buf(), None::<RepoPath>)];
        while let Some((dir, prefix)) = pending.pop() {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let path = match &prefix {
                    Some(prefix) => prefix.join(&name),
                    None => RepoPath::parse(&name),
                };
                let Ok(path) = path else { continue };
                let (kind, stat) = stat::lstat(&entry.path())?;
                let (data, mode) = match kind {
                    Kind::Dir => {
                        pending.push((entry.path(), Some(path)));
                        continue;
                    }
                    Kind::Other => continue,
                    Kind::Symlink => (crate::snapshot::link_bytes(&entry.path())?, Mode::Symlink),
                    Kind::File if stat.executable() => (fs::read(entry.path())?, Mode::Executable),
                    Kind::File => (fs::read(entry.path())?, Mode::File),
                };
                let content = ContentId::of(&data);
                entries.push((
                    path,
                    BaseEntry {
                        content,
                        size: data.len() as u64,
                        mode,
                        stat: Some(stat),
                    },
                ));
                bytes.insert(content, data);
            }
        }
        Ok((Self::new(entries, stat::now_ns()), bytes))
    }

    /// Pretends the stats were recorded at `at`, for tests of the 2 s rule.
    pub fn set_recorded_at(&mut self, at: i64) {
        self.recorded_at = at;
    }

    fn range(&self, folder: &RepoPath) -> &[RepoPath] {
        let prefix = format!("{folder}/");
        let start = self
            .sorted
            .partition_point(|path| path.as_str() < prefix.as_str());
        let len = self.sorted[start..].partition_point(|path| path.as_str().starts_with(&prefix));
        &self.sorted[start..start + len]
    }
}

impl BaseIndex for MemoryBase {
    fn get(&self, path: &RepoPath) -> Option<BaseEntry> {
        self.entries.get(path).copied()
    }

    fn holds_under(&self, folder: &RepoPath) -> bool {
        !self.range(folder).is_empty()
    }

    fn for_each_under(
        &self,
        folder: Option<&RepoPath>,
        visit: &mut dyn FnMut(&RepoPath, &BaseEntry),
    ) {
        match folder {
            None => self
                .sorted
                .iter()
                .for_each(|path| visit(path, &self.entries[path])),
            Some(folder) => {
                if let Some(entry) = self.entries.get(folder) {
                    visit(folder, entry);
                }
                for path in self.range(folder) {
                    visit(path, &self.entries[path]);
                }
            }
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn stats_recorded_at(&self) -> i64 {
        self.recorded_at
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_queries_stop_at_name_boundaries() {
        let entry = BaseEntry {
            content: ContentId::of(b""),
            size: 0,
            mode: Mode::File,
            stat: None,
        };
        let p = |s: &str| RepoPath::parse(s).unwrap();
        let base = MemoryBase::new(
            ["a/b", "a/b/c", "a/bc", "a/b-x", "z"].map(|s| (p(s), entry)),
            0,
        );
        assert!(base.holds_under(&p("a/b")));
        assert!(!base.holds_under(&p("a/bc")));
        assert!(!base.holds_under(&p("z")));
        let mut seen = Vec::new();
        base.for_each_under(Some(&p("a/b")), &mut |path, _| seen.push(path.to_string()));
        assert_eq!(seen, ["a/b", "a/b/c"]);
        let mut all = 0;
        base.for_each_under(None, &mut |_, _| all += 1);
        assert_eq!(all, 5);
    }
}
