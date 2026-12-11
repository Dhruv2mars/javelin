//! Capture's [`javelin_capture::BaseIndex`] over the machine's mapped base index: one read-only
//! mapping per base version, shared by every Layer on it, so the per-Layer index stays
//! proportional to the Layer's changes.

use javelin_capture::{BaseEntry, BaseIndex};
use javelin_machine::Entry;
use javelin_model::RepoPath;

/// The base version a Layer was cloned from, as capture reads it.
#[derive(Debug)]
pub struct MappedBase {
    index: javelin_machine::BaseIndex,
}

impl MappedBase {
    pub fn new(index: javelin_machine::BaseIndex) -> Self {
        Self { index }
    }

    pub fn index(&self) -> &javelin_machine::BaseIndex {
        &self.index
    }
}

/// The machine index records no stat of the Layer's clone (a clone's ctime is new anyway, so a
/// stat taken at clone time would vouch for nothing for 2 s): the first scan hashes a base file
/// and records its stat in the Layer's own index.
fn entry(found: Entry<'_>) -> BaseEntry {
    BaseEntry {
        content: found.content,
        size: found.size,
        mode: found.mode,
        stat: None,
    }
}

impl BaseIndex for MappedBase {
    fn get(&self, path: &RepoPath) -> Option<BaseEntry> {
        // A damaged index entry reads as absent; the index's own checks report it.
        self.index.get(path.as_str()).ok().flatten().map(entry)
    }

    fn holds_under(&self, folder: &RepoPath) -> bool {
        let Ok(range) = self.index.under(folder) else {
            return false;
        };
        // `under` includes a file at the folder's own path; only paths below count.
        range
            .clone()
            .any(|i| self.index.entry(i).is_ok_and(|e| e.path != folder.as_str()))
    }

    fn for_each_under(
        &self,
        folder: Option<&RepoPath>,
        visit: &mut dyn FnMut(&RepoPath, &BaseEntry),
    ) {
        let range = match folder {
            Some(folder) => match self.index.under(folder) {
                Ok(range) => range,
                Err(_) => return,
            },
            None => 0..self.index.files(),
        };
        for i in range {
            let Ok(found) = self.index.entry(i) else {
                continue;
            };
            if let Ok(path) = RepoPath::parse(found.path) {
                visit(&path, &entry(found));
            }
        }
    }

    fn len(&self) -> usize {
        self.index.files()
    }

    fn stats_recorded_at(&self) -> i64 {
        0
    }
}
