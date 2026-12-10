//! Change lists (vcs.md section 9, "The change list"): what a Publish sends and what a version
//! records. Each entry is a path and its new state, or a delete. Entries are sorted by path
//! bytes and unique, and no file sits inside another file, so one list has one encoding.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{
    ContentId, Error, Mode, RepoPath, Result,
    tree::FileState,
    wire::{Reader, Writer},
};

/// One changed path: its new state, or None when it is deleted.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Change {
    pub path: RepoPath,
    pub state: Option<FileState>,
}

/// A canonical change list. See the module docs.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(try_from = "Vec<Change>", into = "Vec<Change>")]
pub struct ChangeList(Vec<Change>);

const DOMAIN: &[u8] = b"javelin-changes\0";
const FORMAT: u8 = 1;
const DELETE: u8 = 0;

impl ChangeList {
    /// Sorts the changes and checks them. Refuses a repeated path and a file and a folder at
    /// one path (a file set at `a` and another at `a/b`). A delete below a set file is
    /// allowed: that is a folder replaced by a file.
    pub fn new(changes: impl IntoIterator<Item = Change>) -> Result<Self> {
        let mut changes: Vec<Change> = changes.into_iter().collect();
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        Self::from_sorted(changes)
    }

    /// As `new`, for changes already sorted; refuses unsorted ones.
    pub fn from_sorted(changes: Vec<Change>) -> Result<Self> {
        if let Some(pair) = changes.windows(2).find(|w| w[0].path >= w[1].path) {
            return Err(Error::Invalid(if pair[0].path == pair[1].path {
                format!("{} is changed twice", pair[0].path)
            } else {
                format!("changes are not sorted at {}", pair[1].path)
            }));
        }
        let files: HashSet<&str> = changes
            .iter()
            .filter(|c| c.state.is_some())
            .map(|c| c.path.as_str())
            .collect();
        for change in changes.iter().filter(|c| c.state.is_some()) {
            if let Some(folder) = change.path.ancestors().find(|a| files.contains(a.as_str())) {
                return Err(Error::Invalid(format!(
                    "{folder} is set as a file and is a folder of {}",
                    change.path
                )));
            }
        }
        Ok(Self(changes))
    }

    pub fn changes(&self) -> &[Change] {
        &self.0
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The change at `path`, if any.
    pub fn get(&self, path: &RepoPath) -> Option<&Change> {
        self.0
            .binary_search_by(|c| c.path.cmp(path))
            .ok()
            .map(|i| &self.0[i])
    }

    /// Canonical bytes: domain tag, format, then the body (see `write_body`).
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(DOMAIN);
        w.u8(FORMAT);
        self.write_body(&mut w);
        w.finish()
    }

    /// Reads `encode` output and refuses anything else.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes, "change list");
        r.expect(DOMAIN)?;
        if r.u8()? != FORMAT {
            return Err(r.bad("unknown format"));
        }
        let list = Self::read_body(&mut r)?;
        r.end()?;
        Ok(list)
    }

    /// The body inside a version record: a u32 count, then per change a u16 path length, the
    /// path, and a kind byte: 0 deletes, a [`Mode`] byte sets the file, followed by its
    /// content ID and its size as u64.
    pub(crate) fn write_body(&self, w: &mut Writer) {
        // A u32 count bounds a list at 4G entries, far past any Publish.
        w.u32(self.0.len() as u32);
        for change in &self.0 {
            let path = change.path.as_str();
            // Paths are at most MAX_PATH bytes.
            w.u16(path.len() as u16);
            w.bytes(path.as_bytes());
            match &change.state {
                None => w.u8(DELETE),
                Some(state) => {
                    w.u8(state.mode.as_byte());
                    w.bytes(state.content.as_bytes());
                    w.u64(state.size);
                }
            }
        }
    }

    pub(crate) fn read_body(r: &mut Reader<'_>) -> Result<Self> {
        let count = r.u32()? as usize;
        // Every change takes at least 3 bytes; check before allocating for a claimed count.
        if count > r.remaining() / 3 {
            return Err(r.bad("change count exceeds the bytes"));
        }
        let mut changes = Vec::with_capacity(count);
        for _ in 0..count {
            let len = r.u16()? as usize;
            let path = RepoPath::parse(r.str(len)?)?;
            let state = match r.u8()? {
                DELETE => None,
                kind => Some(FileState {
                    mode: Mode::from_byte(kind)?,
                    content: ContentId::from_bytes(r.array()?),
                    size: r.u64()?,
                }),
            };
            changes.push(Change { path, state });
        }
        Self::from_sorted(changes)
    }
}

impl TryFrom<Vec<Change>> for ChangeList {
    type Error = Error;
    fn try_from(changes: Vec<Change>) -> Result<Self> {
        Self::from_sorted(changes)
    }
}

impl From<ChangeList> for Vec<Change> {
    fn from(list: ChangeList) -> Self {
        list.0
    }
}
