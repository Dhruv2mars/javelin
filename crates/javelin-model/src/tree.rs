//! Prolly-tree folders (vcs.md section 2, "Identity and hashes").
//!
//! A folder is an immutable node named by the hash of its canonical bytes. A large folder is
//! split prolly-style: its entries, sorted by name, are cut into nodes at content-defined
//! boundaries, and each level above the entries lists its child nodes by their last name, up
//! to one root node. A boundary follows an item when a hash of its level and name falls below
//! a threshold that rises with the node's size (mean [`NODE_TARGET`] bytes), or when the node
//! reaches [`NODE_FORCE`] bytes. Boundaries depend only on the sorted items, so:
//!
//! - one set of entries has one tree whatever the edit history, and a root names a state;
//! - a content edit rewrites one node per level of each ancestor folder, which is the spec's
//!   "only its ancestors";
//! - an insert or delete re-cuts only the nodes around it;
//! - diff skips every node and folder whose ID is equal on both sides.
//!
//! Node bytes: the domain tag `javelin-node\0`, format 1, the level, then for each item a
//! kind byte, a big-endian u16 name length, the name, and a payload. At level 0 the kinds are
//! the [`Mode`] bytes 1 to 3 for a file (payload: content ID, then size as u64) and 4 for a
//! folder (payload: its root node ID). Above level 0 every item has kind 0 and names its child
//! node by that child's last name. Names are strictly ascending. The empty folder is the empty
//! level-0 node; only a repo root can be empty, and it needs no stored node.
//!
//! This builds on the design of `src/tree.rs` (same cut rule and update algorithm), with the
//! spec's file entries (content, mode, size) and no hidden items.

use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ContentId, Error, MAX_PATH, Mode, NodeId, RepoPath, Result,
    change::{Change, ChangeList},
    wire::{Reader, Writer},
};

/// Expected encoded node size in bytes: one storage page. A 1M-entry folder is four levels.
pub const NODE_TARGET: usize = 4096;
/// A node is cut once its items reach this many encoded bytes.
pub const NODE_FORCE: usize = 64 * 1024;
/// Highest node level. Each level needs names that are boundaries at every level below, so
/// real folders stay a few levels high.
pub const MAX_LEVEL: u8 = 32;

const DOMAIN: &[u8] = b"javelin-node\0";
const FORMAT: u8 = 1;
const HEADER: usize = DOMAIN.len() + 2;
const CHILD: u8 = 0;
const FOLDER: u8 = 4;
/// Upper bound on one encoded node, enforced by the decoder: one item, with the longest name,
/// may follow `NODE_FORCE` bytes.
pub const MAX_NODE: usize = HEADER + NODE_FORCE + 3 + MAX_PATH + 40;

/// What a file path holds: its content, its mode and its size in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct FileState {
    pub content: ContentId,
    pub mode: Mode,
    pub size: u64,
}

/// One folder entry: a file, or a subfolder by its root node.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Entry {
    File(FileState),
    Folder(NodeId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Value {
    Child(NodeId),
    File(FileState),
    Folder(NodeId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Item {
    name: String,
    value: Value,
}

impl Item {
    fn entry(name: &str, entry: Entry) -> Self {
        let value = match entry {
            Entry::File(file) => Value::File(file),
            Entry::Folder(id) => Value::Folder(id),
        };
        Self {
            name: name.into(),
            value,
        }
    }

    fn as_entry(&self) -> Option<Entry> {
        match self.value {
            Value::File(file) => Some(Entry::File(file)),
            Value::Folder(id) => Some(Entry::Folder(id)),
            Value::Child(_) => None,
        }
    }

    fn child(&self) -> Option<NodeId> {
        match self.value {
            Value::Child(id) => Some(id),
            _ => None,
        }
    }

    /// Encoded length. It depends on the name and the kind of entry only, never on a
    /// file's content, so a content edit never moves a boundary.
    fn len(&self) -> usize {
        3 + self.name.len()
            + match self.value {
                Value::File(_) => 40,
                Value::Child(_) | Value::Folder(_) => 32,
            }
    }
}

/// One decoded tree node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Node {
    level: u8,
    items: Vec<Item>,
}

fn valid_name(name: &str) -> bool {
    !name.contains('/') && RepoPath::parse(name).is_ok()
}

impl Node {
    pub fn level(&self) -> u8 {
        self.level
    }

    /// Number of items in this node.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Every node this one points at: child nodes above level 0, subfolder roots at level 0.
    /// A transfer that walks these from a root reaches every node of the tree.
    pub fn references(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.items.iter().filter_map(|item| match item.value {
            Value::Child(id) | Value::Folder(id) => Some(id),
            Value::File(_) => None,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(HEADER + self.items.iter().map(Item::len).sum::<usize>());
        w.bytes(DOMAIN);
        w.u8(FORMAT);
        w.u8(self.level);
        for item in &self.items {
            let kind = match item.value {
                Value::Child(_) => CHILD,
                Value::File(file) => file.mode.as_byte(),
                Value::Folder(_) => FOLDER,
            };
            w.u8(kind);
            // Names are valid path components, so at most MAX_PATH bytes.
            w.u16(item.name.len() as u16);
            w.bytes(item.name.as_bytes());
            match item.value {
                Value::Child(id) | Value::Folder(id) => w.bytes(id.as_bytes()),
                Value::File(file) => {
                    w.bytes(file.content.as_bytes());
                    w.u64(file.size);
                }
            }
        }
        w.finish()
    }

    /// Reads one node and refuses anything but the canonical encoding: bounded size and level,
    /// valid strictly ascending names, kinds valid for the level, no trailing bytes. Node
    /// boundaries are checked where trees are derived: a root that does not derive from its
    /// changes is caught by comparing IDs.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes, "tree node");
        if bytes.len() > MAX_NODE {
            return Err(r.bad("too large"));
        }
        r.expect(DOMAIN)?;
        if r.u8()? != FORMAT {
            return Err(r.bad("unknown format"));
        }
        let level = r.u8()?;
        if level > MAX_LEVEL {
            return Err(r.bad("level too high"));
        }
        let mut items: Vec<Item> = Vec::new();
        while !r.is_empty() {
            let kind = r.u8()?;
            let len = r.u16()? as usize;
            let name = r.str(len)?;
            if !valid_name(name) {
                return Err(r.bad("invalid name"));
            }
            if items.last().is_some_and(|last| last.name.as_str() >= name) {
                return Err(r.bad("names are not strictly ascending"));
            }
            let value = match (level, kind) {
                (1.., CHILD) => Value::Child(NodeId::from_bytes(r.array()?)),
                (0, FOLDER) => Value::Folder(NodeId::from_bytes(r.array()?)),
                (0, 1..=3) => Value::File(FileState {
                    mode: Mode::from_byte(kind)?,
                    content: ContentId::from_bytes(r.array()?),
                    size: r.u64()?,
                }),
                _ => return Err(r.bad("kind invalid for level")),
            };
            items.push(Item {
                name: name.into(),
                value,
            });
        }
        if level > 0 && items.is_empty() {
            return Err(r.bad("empty node above the entries"));
        }
        Ok(Self { level, items })
    }

    fn last(&self) -> &str {
        self.items.last().map_or("", |item| item.name.as_str())
    }

    fn empty() -> Self {
        Self {
            level: 0,
            items: Vec::new(),
        }
    }
}

/// The root of an empty repo: the empty folder node. It is never stored; every reader knows it.
pub fn empty_root() -> NodeId {
    NodeId::of(&Node::empty().encode())
}

/// Where tree nodes live. Implementations store and return raw bytes; the tree verifies every
/// node it reads against its ID, so a store needs no checks of its own.
pub trait NodeStore {
    /// The bytes stored under `id`, if any.
    fn get(&self, id: &NodeId) -> Result<Option<Vec<u8>>>;
    /// Stores a node whose hash is `id`. Storing an ID twice is harmless.
    fn put(&self, id: &NodeId, bytes: &[u8]) -> Result<()>;
}

impl<S: NodeStore + ?Sized> NodeStore for &S {
    fn get(&self, id: &NodeId) -> Result<Option<Vec<u8>>> {
        (**self).get(id)
    }
    fn put(&self, id: &NodeId, bytes: &[u8]) -> Result<()> {
        (**self).put(id, bytes)
    }
}

/// An in-memory node store. It counts reads and writes, so tests and probes can bound the
/// work an operation does.
#[derive(Default)]
pub struct MemoryStore {
    nodes: Mutex<HashMap<NodeId, Arc<[u8]>>>,
    reads: AtomicU64,
    writes: AtomicU64,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Distinct nodes held.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// `get` calls since the last reset.
    pub fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// `put` calls since the last reset.
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Relaxed)
    }

    pub fn reset_counts(&self) {
        self.reads.store(0, Ordering::Relaxed);
        self.writes.store(0, Ordering::Relaxed);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<NodeId, Arc<[u8]>>> {
        // A panic while holding the map cannot leave it half-written: inserts are atomic.
        self.nodes.lock().unwrap_or_else(|poison| poison.into_inner())
    }
}

impl NodeStore for MemoryStore {
    fn get(&self, id: &NodeId) -> Result<Option<Vec<u8>>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.lock().get(id).map(|bytes| bytes.to_vec()))
    }
    fn put(&self, id: &NodeId, bytes: &[u8]) -> Result<()> {
        self.writes.fetch_add(1, Ordering::Relaxed);
        self.lock().entry(*id).or_insert_with(|| bytes.into());
        Ok(())
    }
}

/// Tree operations over one store. Each call keeps its own cache of the nodes it has read or
/// written, so a node is read at most once per call and nothing is held between calls.
pub struct Tree<'s, S: NodeStore + ?Sized> {
    store: &'s S,
}

impl<'s, S: NodeStore + ?Sized> Tree<'s, S> {
    pub fn new(store: &'s S) -> Self {
        Self { store }
    }

    fn ctx(&self) -> Ctx<'s, S> {
        Ctx {
            store: self.store,
            cache: RefCell::default(),
            empty: empty_root(),
        }
    }

    /// The tree of a complete state, from its files in any order. Refuses a repeated path and
    /// a file inside a file. Equal to applying the same files to the empty root.
    pub fn build(&self, files: impl IntoIterator<Item = (RepoPath, FileState)>) -> Result<NodeId> {
        let list = ChangeList::new(files.into_iter().map(|(path, state)| Change {
            path,
            state: Some(state),
        }))?;
        self.apply(empty_root(), &list)
    }

    /// The entry at `path`, if any. Reads one node per level of each folder on the way.
    pub fn lookup(&self, root: NodeId, path: &RepoPath) -> Result<Option<Entry>> {
        let ctx = self.ctx();
        let mut folder = root;
        let mut names = path.components().peekable();
        while let Some(name) = names.next() {
            match ctx.find(folder, name)? {
                Some(entry) if names.peek().is_none() => return Ok(Some(entry)),
                Some(Entry::Folder(id)) => folder = id,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The entries of one folder, by name.
    pub fn list(&self, folder: NodeId) -> Result<Vec<(String, Entry)>> {
        let ctx = self.ctx();
        let mut items = Vec::new();
        ctx.leaves(&*ctx.get(folder)?, &mut items)?;
        Ok(items
            .into_iter()
            .filter_map(|item| item.as_entry().map(|entry| (item.name, entry)))
            .collect())
    }

    /// The root after applying `changes` to `root`, sharing every untouched node. Work is
    /// about one node per level of each changed path's ancestor folders. Setting a path to
    /// what it holds and deleting a missing path change nothing. Refused, with nothing
    /// written that a root points at: deleting a folder by name (a change list names files),
    /// and a result with a file and a folder at one path.
    pub fn apply(&self, root: NodeId, changes: &ChangeList) -> Result<NodeId> {
        let changes: Vec<Edit<'_>> = changes
            .changes()
            .iter()
            .map(|c| (c.path.as_str(), c.state.as_ref()))
            .collect();
        let ctx = self.ctx();
        match ctx.apply_dir(Some(root), &changes)? {
            Some(root) => Ok(root),
            None => Ok(ctx.empty),
        }
    }

    /// The change list that turns `from` into `to`. Equal folders and equal nodes are skipped
    /// by ID, so work follows the difference, not the tree size.
    pub fn diff(&self, from: NodeId, to: NodeId) -> Result<ChangeList> {
        let ctx = self.ctx();
        let mut out = BTreeMap::new();
        ctx.diff_dir(Some(from), Some(to), "", &mut out)?;
        ChangeList::from_sorted(
            out.into_iter()
                .map(|(path, state)| Change { path, state })
                .collect(),
        )
    }

    /// Calls `f` for every file under `root`, folder by folder with names ascending (so not
    /// in path byte order: `a/x` comes before `a-b`). Each node is read once.
    pub fn walk(
        &self,
        root: NodeId,
        mut f: impl FnMut(&RepoPath, &FileState) -> Result<()>,
    ) -> Result<()> {
        let ctx = self.ctx();
        ctx.walk(root, "", &mut f)
    }

    /// Every file under `root`, in path order.
    pub fn files(&self, root: NodeId) -> Result<BTreeMap<RepoPath, FileState>> {
        let mut out = BTreeMap::new();
        self.walk(root, |path, file| {
            out.insert(path.clone(), *file);
            Ok(())
        })?;
        Ok(out)
    }

    /// The reference state of section 9 as a tree: per path, the Layer's own last published
    /// state when that Publish is newer than the base, else the base. `own` holds the
    /// Layer's own Publishes as (version number, change list), in any order; those at or
    /// below the base number are already in the base and are skipped.
    pub fn reference(
        &self,
        base_root: NodeId,
        base_number: u64,
        own: &[(u64, &ChangeList)],
    ) -> Result<NodeId> {
        let mut newer: Vec<_> = own.iter().filter(|(n, _)| *n > base_number).collect();
        newer.sort_by_key(|(n, _)| *n);
        if newer.windows(2).any(|w| w[0].0 == w[1].0) {
            return Err(Error::Invalid("two own Publishes share a version number".into()));
        }
        let mut root = base_root;
        for (_, changes) in newer {
            root = self.apply(root, changes)?;
        }
        Ok(root)
    }

    /// The change list a Publish sends (section 9): every path whose state in `current`
    /// differs from its reference state (see `reference`), with its current state.
    pub fn change_list(
        &self,
        base_root: NodeId,
        base_number: u64,
        own: &[(u64, &ChangeList)],
        current: NodeId,
    ) -> Result<ChangeList> {
        let reference = self.reference(base_root, base_number, own)?;
        self.diff(reference, current)
    }
}

/// A path relative to the folder being edited, and its new state (None deletes it).
type Edit<'a> = (&'a str, Option<&'a FileState>);
/// A name and its entry before and after.
type ItemDiff = (String, Option<Entry>, Option<Entry>);

struct Ctx<'s, S: NodeStore + ?Sized> {
    store: &'s S,
    cache: RefCell<HashMap<NodeId, Arc<Node>>>,
    empty: NodeId,
}

impl<S: NodeStore + ?Sized> Ctx<'_, S> {
    /// One node, read once per call and verified against its ID.
    fn get(&self, id: NodeId) -> Result<Arc<Node>> {
        if let Some(node) = self.cache.borrow().get(&id) {
            return Ok(node.clone());
        }
        let node = if id == self.empty {
            Node::empty()
        } else {
            let bytes = self
                .store
                .get(&id)?
                .ok_or_else(|| Error::NotFound(format!("tree node {id}")))?;
            let actual = NodeId::of(&bytes);
            if actual != id {
                return Err(Error::Corrupt(format!(
                    "tree node {id} failed its hash check: the bytes hash to {actual}"
                )));
            }
            Node::decode(&bytes)
                .map_err(|error| Error::Corrupt(format!("tree node {id}: {error}")))?
        };
        let node = Arc::new(node);
        self.cache.borrow_mut().insert(id, node.clone());
        Ok(node)
    }

    /// A subfolder's root: never empty, since folders exist only as parents of files.
    fn folder(&self, id: NodeId) -> Result<Arc<Node>> {
        let node = self.get(id)?;
        if node.items.is_empty() {
            return Err(Error::Corrupt(format!("subfolder {id} is empty")));
        }
        Ok(node)
    }

    /// The child node of an item above level 0, checked against what its parent says of it.
    fn child(&self, parent: &Node, item: &Item) -> Result<Arc<Node>> {
        let id = item.child().ok_or_else(|| {
            Error::Corrupt(format!("item {} above level 0 is an entry", item.name))
        })?;
        let child = self.get(id)?;
        if child.level + 1 != parent.level || child.items.is_empty() || child.last() != item.name
        {
            return Err(Error::Corrupt(format!(
                "tree node {id} does not match its parent"
            )));
        }
        Ok(child)
    }

    fn put(&self, node: Node) -> Result<NodeId> {
        let bytes = node.encode();
        let id = NodeId::of(&bytes);
        if id != self.empty && !self.cache.borrow().contains_key(&id) {
            self.store.put(&id, &bytes)?;
            self.cache.borrow_mut().insert(id, Arc::new(node));
        }
        Ok(id)
    }

    fn apply_dir(&self, dir: Option<NodeId>, changes: &[Edit<'_>]) -> Result<Option<NodeId>> {
        type Group<'a> = (Option<Option<&'a FileState>>, Vec<Edit<'a>>);
        let mut groups: BTreeMap<&str, Group<'_>> = BTreeMap::new();
        for &(path, state) in changes {
            match path.split_once('/') {
                None => groups.entry(path).or_default().0 = Some(state),
                Some((name, rest)) => groups.entry(name).or_default().1.push((rest, state)),
            }
        }
        let mut edits = Vec::new();
        for (name, (exact, deeper)) in groups {
            let current = match dir {
                Some(dir) => self.find(dir, name)?,
                None => None,
            };
            let (file, sub) = match current {
                Some(Entry::File(file)) => (Some(file), None),
                Some(Entry::Folder(id)) => (None, Some(id)),
                None => (None, None),
            };
            if exact == Some(None) && file.is_none() && sub.is_some() {
                return Err(Error::Invalid(format!(
                    "{name} is a folder: a change list deletes the files inside it, not the folder"
                )));
            }
            let file = exact.map_or(file, |state| state.copied());
            let sub = if deeper.is_empty() {
                sub
            } else {
                self.apply_dir(sub, &deeper)?
            };
            let next = match (file, sub) {
                (Some(_), Some(_)) => {
                    return Err(Error::Invalid(format!(
                        "{name} would be both a file and a folder"
                    )));
                }
                (Some(file), None) => Some(Entry::File(file)),
                (None, Some(dir)) => Some(Entry::Folder(dir)),
                (None, None) => None,
            };
            if next != current {
                edits.push((name.to_owned(), next.map(|e| Item::entry(name, e))));
            }
        }
        if edits.is_empty() {
            return Ok(dir.filter(|id| *id != self.empty));
        }
        self.update(dir, edits)
    }

    /// Applies sorted name edits to one folder's prolly tree, re-cutting only the nodes around
    /// each edit. None means the folder is now empty.
    fn update(
        &self,
        dir: Option<NodeId>,
        edits: Vec<(String, Option<Item>)>,
    ) -> Result<Option<NodeId>> {
        let root = match dir {
            Some(root) if !self.get(root)?.items.is_empty() => root,
            _ => return self.build_level(0, edits.into_iter().filter_map(|(_, i)| i)),
        };
        let top = self.get(root)?.level;
        let mut edits = edits;
        for level in 0..top {
            edits = self
                .update_level(root, level, &edits)?
                .into_iter()
                .collect();
        }
        // The root is the only node at the top level: re-cut it whole, then grow or shrink
        // the tree to the first level with one node.
        let node = self.get(root)?;
        let mut items = Vec::with_capacity(node.items.len() + edits.len());
        let mut edits = edits.into_iter().peekable();
        for item in &node.items {
            while let Some((_, edit)) = edits.next_if(|(name, _)| *name < item.name) {
                items.extend(edit);
            }
            match edits.next_if(|(name, _)| *name == item.name) {
                Some((_, edit)) => items.extend(edit),
                None => items.push(item.clone()),
            }
        }
        items.extend(edits.filter_map(|(_, edit)| edit));
        self.build_level(top, items)
    }

    /// Re-cuts the nodes at `level` that `edits` touch, continuing past each edit until a new
    /// boundary meets an old one. Returns the matching edits one level up.
    fn update_level(
        &self,
        root: NodeId,
        level: u8,
        edits: &[(String, Option<Item>)],
    ) -> Result<BTreeMap<String, Option<Item>>> {
        let corrupt = || Error::Corrupt(format!("tree node {root} is missing a level"));
        let mut out = BTreeMap::new();
        let mut next = 0;
        while next < edits.len() {
            let (mut node, mut rightmost) = self
                .seek(root, level, &edits[next].0, false)?
                .ok_or_else(corrupt)?;
            let mut cut = Cutter::new(level);
            let mut added = Vec::new();
            loop {
                out.insert(node.last().to_owned(), None);
                let end = (!rightmost).then(|| node.last());
                let mut items = node.items.iter().peekable();
                loop {
                    let edit = edits
                        .get(next)
                        .filter(|(name, _)| end.is_none_or(|end| name.as_str() <= end));
                    let item = match (items.peek(), edit) {
                        (None, None) => break,
                        (Some(item), Some((name, edit))) if *name <= item.name => {
                            if *name == item.name {
                                items.next();
                            }
                            next += 1;
                            edit.clone()
                        }
                        (Some(_), _) => items.next().cloned(),
                        (None, Some((_, edit))) => {
                            next += 1;
                            edit.clone()
                        }
                    };
                    if let Some(done) = item.and_then(|item| cut.push(item)) {
                        added.push(self.summary(done)?);
                    }
                }
                if rightmost || cut.is_empty() {
                    break;
                }
                let following = self.seek(root, level, node.last(), true)?;
                (node, rightmost) = following.ok_or_else(corrupt)?;
            }
            if let Some(done) = cut.finish() {
                added.push(self.summary(done)?);
            }
            for item in added {
                out.insert(item.name.clone(), Some(item));
            }
        }
        Ok(out)
    }

    /// The node at `level` holding `name`: the first whose last name is at least `name`
    /// (greater when `after`); otherwise, unless `after`, the rightmost. Also reports whether
    /// it is the rightmost node at its level.
    fn seek(
        &self,
        root: NodeId,
        level: u8,
        name: &str,
        after: bool,
    ) -> Result<Option<(Arc<Node>, bool)>> {
        let mut node = self.get(root)?;
        let mut rightmost = true;
        while node.level > level {
            let index = node.items.partition_point(|item| {
                if after {
                    item.name.as_str() <= name
                } else {
                    item.name.as_str() < name
                }
            });
            let index = match index {
                i if i < node.items.len() => i,
                _ if after => return Ok(None),
                _ => node.items.len() - 1,
            };
            rightmost &= index + 1 == node.items.len();
            node = self.child(&node, &node.items[index])?;
        }
        if node.level != level || (after && node.last() <= name) {
            return Ok(None);
        }
        Ok(Some((node, rightmost)))
    }

    fn summary(&self, node: Node) -> Result<Item> {
        let name = node.last().to_owned();
        Ok(Item {
            name,
            value: Value::Child(self.put(node)?),
        })
    }

    /// Cuts a complete level and builds upward until one node remains.
    fn build_level(
        &self,
        level: u8,
        items: impl IntoIterator<Item = Item>,
    ) -> Result<Option<NodeId>> {
        if level > MAX_LEVEL {
            return Err(Error::Invalid("folder tree too high".into()));
        }
        let mut cut = Cutter::new(level);
        let mut nodes: Vec<Node> = items.into_iter().filter_map(|i| cut.push(i)).collect();
        nodes.extend(cut.finish());
        if nodes.len() > 1 {
            let summaries = nodes
                .into_iter()
                .map(|node| self.summary(node))
                .collect::<Result<Vec<_>>>()?;
            return self.build_level(level + 1, summaries);
        }
        let Some(node) = nodes.pop() else {
            return Ok(None);
        };
        // A shrunken top level can hold one child; the first level with more than one item,
        // or level 0, is the canonical root.
        let mut root = match node.items.as_slice() {
            [only] if node.level > 0 => only.child().expect("items above level 0 are children"),
            _ => return self.put(node).map(Some),
        };
        loop {
            let node = self.get(root)?;
            if node.level == 0 || node.items.len() > 1 {
                return Ok(Some(root));
            }
            self.child(&node, &node.items[0])?;
            root = node.items[0].child().expect("checked by child()");
        }
    }

    /// The entry named `name` directly inside folder `dir`.
    fn find(&self, dir: NodeId, name: &str) -> Result<Option<Entry>> {
        let Some((leaf, _)) = self.seek(dir, 0, name, false)? else {
            return Ok(None);
        };
        Ok(leaf
            .items
            .binary_search_by(|item| item.name.as_str().cmp(name))
            .ok()
            .and_then(|index| leaf.items[index].as_entry()))
    }

    /// All items of one folder in order.
    fn leaves(&self, node: &Node, out: &mut Vec<Item>) -> Result<()> {
        if node.level == 0 {
            out.extend(node.items.iter().cloned());
            return Ok(());
        }
        for item in &node.items {
            self.leaves(&*self.child(node, item)?, out)?;
        }
        Ok(())
    }

    fn walk(
        &self,
        dir: NodeId,
        prefix: &str,
        f: &mut impl FnMut(&RepoPath, &FileState) -> Result<()>,
    ) -> Result<()> {
        let mut items = Vec::new();
        let node = if prefix.is_empty() {
            self.get(dir)?
        } else {
            self.folder(dir)?
        };
        self.leaves(&node, &mut items)?;
        for item in items {
            let path = joined(prefix, &item.name)?;
            match item.value {
                Value::File(file) => f(&path, &file)?,
                Value::Folder(id) => self.walk(id, &format!("{path}/"), f)?,
                Value::Child(_) => unreachable!("leaves returns level-0 items"),
            }
        }
        Ok(())
    }

    fn diff_dir(
        &self,
        from: Option<NodeId>,
        to: Option<NodeId>,
        prefix: &str,
        out: &mut BTreeMap<RepoPath, Option<FileState>>,
    ) -> Result<()> {
        if from == to {
            return Ok(());
        }
        for (name, before, after) in self.diff_items(from, to)? {
            let path = joined(prefix, &name)?;
            let file = |e: &Option<Entry>| match e {
                Some(Entry::File(file)) => Some(*file),
                _ => None,
            };
            let folder = |e: &Option<Entry>| match e {
                Some(Entry::Folder(id)) => Some(*id),
                _ => None,
            };
            if file(&before) != file(&after) {
                out.insert(path.clone(), file(&after));
            }
            let (from, to) = (folder(&before), folder(&after));
            if from != to {
                // A folder on one side only must not be empty, or the diff would miss it.
                for id in [from, to].into_iter().flatten() {
                    self.folder(id)?;
                }
                self.diff_dir(from, to, &format!("{path}/"), out)?;
            }
        }
        Ok(())
    }

    /// Items that differ between two folders. Nodes present on both sides cover identical
    /// runs of items, so they are dropped before expanding the highest remaining level, and a
    /// child is read only when its ID, which its parent holds, is not on the other side.
    fn diff_items(&self, from: Option<NodeId>, to: Option<NodeId>) -> Result<Vec<ItemDiff>> {
        type Side = Vec<(NodeId, Arc<Node>)>;
        enum Slot {
            Read(NodeId, Arc<Node>),
            Unread(NodeId, Arc<Node>, usize),
        }
        let slot_id = |slot: &Slot| match slot {
            Slot::Read(id, _) | Slot::Unread(id, _, _) => *id,
        };
        let load = |id: Option<NodeId>| -> Result<Side> {
            id.map(|id| Ok((id, self.get(id)?))).into_iter().collect()
        };
        let (mut a, mut b) = (load(from)?, load(to)?);
        loop {
            drop_shared(&mut a, &mut b, |(id, _)| *id);
            let level = a.iter().chain(&b).map(|(_, n)| n.level).max().unwrap_or(0);
            if level == 0 {
                break;
            }
            let expand = |side: Side| -> Result<Vec<Slot>> {
                let mut out = Vec::new();
                for (id, node) in side {
                    if node.level < level {
                        out.push(Slot::Read(id, node));
                        continue;
                    }
                    for (index, item) in node.items.iter().enumerate() {
                        let child = item.child().ok_or_else(|| {
                            Error::Corrupt(format!("tree node {id} mixes entries and children"))
                        })?;
                        out.push(Slot::Unread(child, node.clone(), index));
                    }
                }
                Ok(out)
            };
            let (mut sa, mut sb) = (expand(a)?, expand(b)?);
            drop_shared(&mut sa, &mut sb, slot_id);
            let read = |slots: Vec<Slot>| -> Result<Side> {
                slots
                    .into_iter()
                    .map(|slot| match slot {
                        Slot::Read(id, node) => Ok((id, node)),
                        Slot::Unread(id, parent, index) => {
                            Ok((id, self.child(&parent, &parent.items[index])?))
                        }
                    })
                    .collect()
            };
            (a, b) = (read(sa)?, read(sb)?);
        }
        let mut left = a.iter().flat_map(|(_, n)| n.items.iter()).peekable();
        let mut right = b.iter().flat_map(|(_, n)| n.items.iter()).peekable();
        let mut out = Vec::new();
        loop {
            let (l, r) = match (left.peek(), right.peek()) {
                (None, None) => break,
                (Some(l), Some(r)) if l.name == r.name => (left.next(), right.next()),
                (Some(l), Some(r)) if l.name < r.name => (left.next(), None),
                (Some(_), None) => (left.next(), None),
                _ => (None, right.next()),
            };
            if l != r {
                let name = l.or(r).map(|i| i.name.clone()).unwrap_or_default();
                out.push((
                    name,
                    l.and_then(Item::as_entry),
                    r.and_then(Item::as_entry),
                ));
            }
        }
        Ok(out)
    }
}

/// Drops the elements whose node ID is on both sides.
fn drop_shared<T>(a: &mut Vec<T>, b: &mut Vec<T>, id: impl Fn(&T) -> NodeId) {
    let left: HashSet<NodeId> = a.iter().map(&id).collect();
    let shared: HashSet<NodeId> = b.iter().map(&id).filter(|i| left.contains(i)).collect();
    if !shared.is_empty() {
        a.retain(|x| !shared.contains(&id(x)));
        b.retain(|x| !shared.contains(&id(x)));
    }
}

/// `prefix + name` as a path. A stored tree deeper or longer than the path limits is
/// refused here, which also bounds recursion.
fn joined(prefix: &str, name: &str) -> Result<RepoPath> {
    RepoPath::parse(&format!("{prefix}{name}"))
        .map_err(|_| Error::Corrupt(format!("tree path {prefix}{name} exceeds the path limits")))
}

/// Cuts one level's items into nodes.
struct Cutter {
    level: u8,
    items: Vec<Item>,
    size: usize,
}

impl Cutter {
    fn new(level: u8) -> Self {
        Self {
            level,
            items: Vec::new(),
            size: 0,
        }
    }
    fn push(&mut self, item: Item) -> Option<Node> {
        let len = item.len();
        self.size += len;
        // A node holds at least two items, so every level with two or more items shrinks and
        // the tree converges, even when each item is past the target.
        let cut = !self.items.is_empty()
            && (self.size >= NODE_FORCE || boundary(self.level, &item.name, len, self.size));
        self.items.push(item);
        cut.then(|| self.take())
    }
    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
    fn take(&mut self) -> Node {
        self.size = 0;
        Node {
            level: self.level,
            items: std::mem::take(&mut self.items),
        }
    }
    fn finish(mut self) -> Option<Node> {
        (!self.items.is_empty()).then(|| self.take())
    }
}

/// `TARGET² · 2/π`: with a boundary hazard of `size / SPREAD` per byte, node sizes follow a
/// Rayleigh distribution with mean `NODE_TARGET`.
const SPREAD: u64 = (NODE_TARGET * NODE_TARGET) as u64 * 7 / 11;

/// A content-defined boundary follows an item with probability `len · size / SPREAD`, decided
/// by a hash of its level and name, where `size` is the node's bytes including the item. The
/// rising hazard keeps node sizes close to the target, so an edit rarely lands in an outsized
/// node.
fn boundary(level: u8, name: &str, len: usize, size: usize) -> bool {
    let hash = Sha256::new()
        .chain_update(b"javelin-node-cut\0")
        .chain_update([level])
        .chain_update(name.as_bytes())
        .finalize();
    let h = u32::from_be_bytes(hash[..4].try_into().expect("4 bytes"));
    u128::from(h) * u128::from(SPREAD) < ((len * size) as u128) << 32
}
