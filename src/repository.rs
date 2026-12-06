#[cfg(feature = "fs")]
use std::{fs, path::Path, time::Duration};

#[cfg(feature = "fs")]
use rusqlite::OpenFlags;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use sha2::Digest;

use crate::{
    Audience, Error, FileEntry, Manifest, ObjectId, OperationId, Policy, Reader, RepoPath, Result,
    SparseChanges, VersionNumber,
    domain::{ObjectKind, WorldIndex, normalize, version_id},
    seal::{Opener, Opening, Openings, SealedKind, Sealer, policy_at, reachable},
    tree::{self, Node, Trees},
};

const FORMAT: i64 = 11;
const APPLICATION: i64 = 0x4a41564c;
#[cfg(feature = "fs")]
const DATABASE: &str = "repository.sqlite3";
// A World version's primary record is its changeset: one `changes` row per changed
// path, NULL kind for deletion. Its derived tree root is stored with the version,
// computed from the parent root plus the changeset (`src/tree.rs`).
const SCHEMA: &str = "
CREATE TABLE objects (
    id TEXT PRIMARY KEY CHECK(length(id)=64),
    kind INTEGER NOT NULL CHECK(kind IN (1,2,3,4)),
    bytes BLOB NOT NULL
) STRICT;
CREATE TABLE attempts (
    id TEXT PRIMARY KEY,
    expected INTEGER NOT NULL REFERENCES versions(number),
    -- A received committed tree, or a plain snapshot's tree (a view).
    tree TEXT CHECK(length(tree)=64),
    accepted INTEGER NOT NULL CHECK(accepted IN (0,1)),
    result INTEGER NOT NULL REFERENCES versions(number) DEFERRABLE INITIALLY DEFERRED,
    CHECK(accepted=0 OR result=expected+1),
    CHECK(tree IS NOT NULL OR accepted=1)
) STRICT;
CREATE TABLE versions (
    number INTEGER PRIMARY KEY CHECK(number>=0),
    id TEXT NOT NULL CHECK(length(id)=64),
    tree TEXT NOT NULL REFERENCES objects(id),
    operation TEXT UNIQUE REFERENCES attempts(id),
    CHECK((number=0 AND operation IS NULL) OR (number>0 AND operation IS NOT NULL))
) STRICT;
-- Kind 5 is a hidden entry: its commitment and audience instead of a content ID.
CREATE TABLE changes (
    version INTEGER NOT NULL REFERENCES versions(number),
    path TEXT NOT NULL,
    kind INTEGER CHECK(kind IN (1,2,3,5)),
    content TEXT REFERENCES objects(id),
    commitment TEXT CHECK(length(commitment)=64),
    audience TEXT,
    PRIMARY KEY(version,path),
    CHECK((kind IS NULL AND content IS NULL AND commitment IS NULL AND audience IS NULL)
       OR (kind IN (1,2,3) AND content IS NOT NULL AND commitment IS NULL AND audience IS NULL)
       OR (kind=5 AND content IS NULL AND commitment IS NOT NULL AND audience IS NOT NULL))
) STRICT, WITHOUT ROWID;
-- Everything below holds what a hidden entry hides, so it stays outside the committed
-- trees and changesets and is served only to the entry's audience.
-- The openings this store holds: commitment = SHA-256(seal tag, salt, content, kind).
-- `since` is the first version whose view may use the opening: the version it was
-- stored for, or the next one when it arrived after its version. A view opens exactly
-- the openings held when it was stored, so a later opening never changes old history.
CREATE TABLE seals (
    commitment TEXT PRIMARY KEY CHECK(length(commitment)=64),
    salt BLOB NOT NULL CHECK(length(salt)=32),
    kind INTEGER NOT NULL CHECK(kind IN (1,2,3,4)),
    content TEXT NOT NULL REFERENCES objects(id),
    audience TEXT NOT NULL,
    since INTEGER NOT NULL CHECK(since>=1)
) STRICT, WITHOUT ROWID;
-- Who uploaded each object over the wire. An uploader already holds the bytes, so it may
-- read them whatever their audience.
CREATE TABLE uploads (
    id TEXT NOT NULL,
    principal TEXT NOT NULL,
    PRIMARY KEY(id,principal)
) STRICT, WITHOUT ROWID;
-- The versions that change the policy, so the policies that governed a span of
-- versions are found without scanning history.
CREATE INDEX policy_changes ON changes(version) WHERE path='.javelinpolicy';
-- Each version's view: its committed tree with every hidden entry this store can open
-- replaced by what it hides. Equal to versions.tree when nothing is hidden.
CREATE TABLE views (
    version INTEGER PRIMARY KEY REFERENCES versions(number),
    root TEXT NOT NULL CHECK(length(root)=64)
) STRICT;
-- View chunks that are not committed chunks. They name hidden content and are never served.
CREATE TABLE view_chunks (
    id TEXT PRIMARY KEY CHECK(length(id)=64),
    bytes BLOB NOT NULL
) STRICT;
-- Who may read each object a version reaches: `public` through a committed tree, or the
-- audience of the hidden entry it is inside. `since` is the first version that reached it
-- for that audience, so a reader held at a frontier below it treats it as absent.
-- Derived, and rebuilt by check().
CREATE TABLE object_access (
    id TEXT NOT NULL REFERENCES objects(id),
    audience TEXT NOT NULL,
    since INTEGER NOT NULL CHECK(since>=0),
    PRIMARY KEY(id,audience)
) STRICT, WITHOUT ROWID;
CREATE TRIGGER versions_order BEFORE INSERT ON versions
WHEN NEW.number != (SELECT COALESCE(MAX(number)+1,0) FROM versions)
BEGIN SELECT RAISE(ABORT, 'World versions must be contiguous'); END;
-- Inserting a version resolves the deferred attempts.result reference; without
-- this index SQLite scans every attempt inside the Publish write transaction.
CREATE INDEX attempts_result ON attempts(result);
PRAGMA application_id=1245795916;
PRAGMA user_version=11;
";

/// One World version. `tree` is the root of its derived snapshot tree; `id` is its
/// hash-chain identity over every root and changeset so far.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct WorldVersion {
    pub number: VersionNumber,
    pub id: ObjectId,
    pub tree: ObjectId,
    pub operation: Option<OperationId>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AdvanceOutcome {
    Accepted { version: WorldVersion },
    Stale { actual: VersionNumber },
}

#[derive(Debug, Serialize)]
pub struct IntegrityReport {
    pub versions: usize,
    pub objects: usize,
    pub attempts: usize,
    pub layers: usize,
}

/// What one SQLite database takes, for a node's budget (`crates/javelin-node/src/budget.rs`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DatabaseUse {
    /// Bytes its pages take: the page count times the page size.
    pub bytes: u64,
    pub page_size: u64,
}

/// The size of the database on `conn`.
pub fn database_use(conn: &Connection) -> Result<DatabaseUse> {
    let pages: i64 = conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
    let page_size: i64 = conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
    let (pages, page_size) = (pages.max(0) as u64, page_size.max(0) as u64);
    Ok(DatabaseUse {
        bytes: pages * page_size,
        page_size,
    })
}

/// Pages the connection wrote to storage since the previous call, or since it opened. A
/// Durable Object keeps each page as one row (`crates/javelin-node-cloudflare`).
pub fn take_pages_written(conn: &Connection) -> Result<u64> {
    let (mut written, mut highest) = (0, 0);
    // SAFETY: `handle` is this open connection's database, used on this thread only, and
    // both outputs are valid for writes. The status is read and reset, nothing else.
    let rc = unsafe {
        rusqlite::ffi::sqlite3_db_status(
            conn.handle(),
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_WRITE,
            &mut written,
            &mut highest,
            1,
        )
    };
    if rc != rusqlite::ffi::SQLITE_OK {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rc),
            Some("database status".into()),
        )
        .into());
    }
    Ok(u64::try_from(written).unwrap_or(0))
}

/// One handle per caller. Independent processes use independent SQLite connections.
/// The project root must exist. No parent-directory search or working-file ingestion.
pub struct Repository {
    pub(crate) conn: Connection,
    /// Recorded in every checkpoint this handle captures or stacks.
    pub(crate) provenance: Option<crate::Provenance>,
    /// Told about each capture that advances a Layer. See [`CheckpointSink`].
    pub(crate) sink: Option<Box<dyn CheckpointSink + Send>>,
}

/// Receives each local capture that advanced a Layer, right after it is recorded.
/// `source` holds the captured blobs, and `before` is the head the changes were captured
/// against. A sink that cannot upload returns `Err`; the capture stays recorded locally.
pub trait CheckpointSink {
    fn upload(
        &mut self,
        source: &Repository,
        operation: &OperationId,
        before: &crate::LayerHead,
        changes: &SparseChanges,
    ) -> std::result::Result<(), String>;

    /// Told about a capture that found the directory at `head` and recorded nothing, so
    /// uploads that are still queued can go out. `None` when the sink has nothing to report.
    fn unchanged(
        &mut self,
        _source: &Repository,
        _head: &crate::LayerHead,
    ) -> Option<std::result::Result<(), String>> {
        None
    }
}

impl Repository {
    /// Sets the sink that uploads captures. Replaces any previous sink.
    pub fn set_checkpoint_sink(&mut self, sink: Box<dyn CheckpointSink + Send>) {
        self.sink = Some(sink);
    }

    /// Creates empty immutable World 0 in `conn`, or validates the store it already holds.
    /// The caller opened `conn` and chose its storage and journal; this touches no
    /// filesystem. An interrupted empty initialization can be retried; a database that holds
    /// anything else is refused.
    pub fn init_on(mut conn: Connection) -> Result<Self> {
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        create_in(&mut conn, None, || Ok(()))?;
        Ok(Self {
            conn,
            provenance: None,
            sink: None,
        })
    }

    /// Creates empty immutable World 0, or validates and reopens an existing store.
    /// An interrupted empty initialization can be retried; foreign data is never replaced.
    #[cfg(feature = "fs")]
    pub fn init(root: impl AsRef<Path>) -> Result<Self> {
        Self::initialize(root, None)
    }

    /// Like [`Repository::init`], and creates `adoption` on World 0 in the same transaction,
    /// so no store exists with World 0 but without the adoption Layer.
    #[cfg(feature = "fs")]
    pub(crate) fn init_adopting(root: impl AsRef<Path>, adoption: &crate::LayerId) -> Result<Self> {
        Self::initialize(root, Some(adoption))
    }

    #[cfg(feature = "fs")]
    fn initialize(root: impl AsRef<Path>, adoption: Option<&crate::LayerId>) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        if !root.is_dir() {
            return Err(Error::InvalidInput(
                "project root must be a directory".into(),
            ));
        }
        let directory = root.join(".javelin");
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
        validate_directory(&directory)?;
        let path = directory.join(DATABASE);
        validate_database_path(&path)?;
        let mut conn = connect(&path, true)?;
        create_in(&mut conn, adoption, || {
            for entry in fs::read_dir(&directory)? {
                let entry = entry?;
                if entry.file_name() != DATABASE
                    && entry.file_name() != "repository.sqlite3-journal"
                    && entry.file_name() != ".DS_Store"
                {
                    return Err(Error::CorruptRepository(
                        "unexpected files in uninitialized repository directory".into(),
                    ));
                }
            }
            Ok(())
        })?;
        sync_directory(&directory)?;
        sync_directory(&root)?;
        #[cfg(test)]
        test_boundary("init_after_commit");
        Ok(Self {
            conn,
            provenance: None,
            sink: None,
        })
    }

    #[cfg(feature = "fs")]
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = fs::canonicalize(root)?;
        let directory = root.join(".javelin");
        let path = directory.join(DATABASE);
        if !path.try_exists()? {
            return Err(Error::NotInitialized(root));
        }
        validate_directory(&directory)?;
        validate_database_path(&path)?;
        let conn = connect(&path, false)?;
        let tx = conn.unchecked_transaction()?;
        let format: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let application: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
        if format == 0
            && application == 0
            && tx.query_row("SELECT count(*) FROM sqlite_master", [], |r| {
                r.get::<_, i64>(0)
            })? == 0
        {
            return Err(Error::NotInitialized(root));
        }
        validate_format(&tx)?;
        tx.commit()?;
        Ok(Self {
            conn,
            provenance: None,
            sink: None,
        })
    }

    /// Declares who and what this handle acts for. Later captures and Stacks
    /// record it in their checkpoints; None leaves them unattributed.
    pub fn set_provenance(&mut self, provenance: Option<crate::Provenance>) {
        self.provenance = provenance;
    }

    /// What the store's database takes (`database_use`).
    pub fn database_use(&self) -> Result<DatabaseUse> {
        database_use(&self.conn)
    }

    /// Pages the store wrote since the previous call (`take_pages_written`).
    pub fn take_pages_written(&self) -> Result<u64> {
        take_pages_written(&self.conn)
    }

    pub fn put_blob(&mut self, bytes: &[u8]) -> Result<ObjectId> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = insert_object(&tx, ObjectKind::Blob, bytes)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn read_blob(&self, id: ObjectId) -> Result<Vec<u8>> {
        read_object(&self.conn, id, ObjectKind::Blob)
    }

    /// Streams and verifies the stored blob's kind and hash with fixed working memory.
    /// Missing objects return false; damaged or wrong-kind objects return errors.
    /// Work is linear in stored bytes. This does not validate any content graph.
    pub fn has_blob(&self, id: ObjectId) -> Result<bool> {
        self.has_object(id, ObjectKind::Blob)
    }

    /// Verifies stored manifest kind and hash only, using fixed working memory.
    /// Does not check canonical encoding, references or symlink targets. A true
    /// result is object-byte availability, not permission or readiness to publish.
    pub fn has_manifest(&self, id: ObjectId) -> Result<bool> {
        self.has_object(id, ObjectKind::Manifest)
    }

    fn has_object(&self, id: ObjectId, expected_kind: ObjectKind) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let found = match verify_object_streamed(&tx, id, expected_kind) {
            Ok(()) => true,
            Err(Error::MissingObject(missing)) if missing == id => false,
            Err(e) => return Err(e),
        };
        tx.commit()?;
        Ok(found)
    }

    /// Verifies blob kind and hash. Refuses over-limit bytes before allocating
    /// the output; an oversized refusal does not certify content integrity.
    pub fn read_blob_bounded(&self, id: ObjectId, max_bytes: usize) -> Result<Vec<u8>> {
        let tx = self.conn.unchecked_transaction()?;
        let bytes = read_object_bounded(&tx, id, ObjectKind::Blob, max_bytes)?;
        tx.commit()?;
        Ok(bytes)
    }

    /// Verifies manifest kind, hash and its own canonical encoding, without
    /// reading referenced blobs. The limit caps encoded bytes, not parser heap.
    /// Full graph validation remains in read_manifest and publication.
    pub fn manifest_bytes_bounded(&self, id: ObjectId, max_bytes: usize) -> Result<Vec<u8>> {
        let tx = self.conn.unchecked_transaction()?;
        let bytes = read_object_bounded(&tx, id, ObjectKind::Manifest, max_bytes)?;
        Manifest::decode(&bytes).map_err(|_| Error::CorruptObject(id))?;
        tx.commit()?;
        Ok(bytes)
    }

    pub fn put_manifest(&mut self, manifest: &Manifest) -> Result<ObjectId> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for entry in manifest.entries().values() {
            validate_entry(&tx, entry)?;
        }
        let id = insert_object(&tx, ObjectKind::Manifest, &manifest.canonical_bytes())?;
        tx.commit()?;
        Ok(id)
    }

    pub fn manifest_bytes(&self, id: ObjectId) -> Result<Vec<u8>> {
        let tx = self.conn.unchecked_transaction()?;
        manifest_in(&tx, id)?;
        let bytes = read_object(&tx, id, ObjectKind::Manifest)?;
        tx.commit()?;
        Ok(bytes)
    }

    pub fn read_manifest(&self, id: ObjectId) -> Result<Manifest> {
        let tx = self.conn.unchecked_transaction()?;
        let manifest = manifest_in(&tx, id)?;
        tx.commit()?;
        Ok(manifest)
    }

    /// The complete snapshot of a World version as this store sees it: its view, in
    /// which hidden entries the store cannot open stay `FileEntry::Hidden`.
    /// Work is O(snapshot), independent of history length.
    pub fn manifest_at(&self, version: VersionNumber) -> Result<Manifest> {
        let tx = self.conn.unchecked_transaction()?;
        version_in(&tx, version)?;
        let root = view_in(&tx, version)?;
        let manifest = Manifest::new(Trees::new(Sql::read(&tx).view()).entries(root)?)?;
        tx.commit()?;
        Ok(manifest)
    }

    /// The committed snapshot of a World version: what every reader receives, with each
    /// hidden entry as its commitment and audience. O(snapshot).
    pub fn committed_at(&self, version: VersionNumber) -> Result<Manifest> {
        let tx = self.conn.unchecked_transaction()?;
        let root = version_in(&tx, version)?.tree;
        let manifest = Manifest::new(Trees::new(Sql::read(&tx)).entries(root)?)?;
        tx.commit()?;
        Ok(manifest)
    }

    /// The audience policy of a World version, from its `.javelinpolicy`.
    pub fn policy(&self, version: VersionNumber) -> Result<Policy> {
        let tx = self.conn.unchecked_transaction()?;
        let root = version_in(&tx, version)?.tree;
        let policy = policy_in(&tx, &Trees::new(Sql::read(&tx)), root)?;
        tx.commit()?;
        Ok(policy)
    }

    /// The openings of `commitments` that `reader` may read, each with its audience.
    /// Commitments this store cannot open, or whose audience excludes the reader, are
    /// left out, so the reply says nothing about them.
    pub fn openings(
        &self,
        commitments: &[ObjectId],
        reader: &Reader,
    ) -> Result<Vec<(ObjectId, Opening, Audience)>> {
        let tx = self.conn.unchecked_transaction()?;
        validate_format(&tx)?;
        let seals = Seals::all(&tx);
        let mut out = Vec::new();
        for commitment in commitments {
            if let Some((opening, audience)) = seals.opening(*commitment)?
                && reader.can_read(&audience)
            {
                out.push((*commitment, opening, audience));
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// Stores an opening received from a node, after checking it against its commitment.
    /// Its content must already be stored: the blob, or for a directory the whole
    /// committed tree. Views of versions already stored do not change.
    pub fn put_opening(&mut self, opening: &Opening, audience: &Audience) -> Result<ObjectId> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_format(&tx)?;
        let commitment = insert_opening_in(&tx, opening, audience)?;
        tx.commit()?;
        Ok(commitment)
    }

    /// Whether `reader` may receive object `id` of `kind`. An object some version reaches
    /// publicly is readable by everyone, and one inside hidden entries only by their
    /// audiences. A Layer upload that no version reaches yet is readable as before.
    ///
    /// An object is readable when a version reaches it publicly or inside an audience the
    /// reader belongs to, when the reader uploaded it, or when a live Layer names it at a
    /// path visible to the reader under every policy so far. Anything else is treated as
    /// absent, so no reply confirms that a guessed ID exists.
    pub fn readable(&self, id: ObjectId, reader: &Reader) -> Result<bool> {
        readable_in(&self.conn, id, reader)
    }

    /// Records that `principal` uploaded object `id`, so it may read it back.
    pub fn record_upload(&mut self, id: ObjectId, principal: &str) -> Result<()> {
        insert_upload(&self.conn, id, principal)
    }

    /// Whether `reader`'s principal uploaded object `id`.
    pub fn uploaded(&self, id: ObjectId, reader: &Reader) -> Result<bool> {
        uploaded_in(&self.conn, id, reader)
    }

    /// Whether every path in `paths` is visible to `reader` under every policy that
    /// governed a version from `from` through the head: not at or below a hidden entry
    /// whose audience excludes the reader. Policies change only at versions that write
    /// `.javelinpolicy`, found through an index, so work is O(paths x depth x policies).
    pub fn visible<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a RepoPath>,
        from: VersionNumber,
        reader: &Reader,
    ) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        validate_format(&tx)?;
        let visible = visible_in(&tx, paths, from, reader)?;
        tx.commit()?;
        Ok(visible)
    }

    /// Whether checkpoint `id`'s bytes may go to `reader`. A checkpoint is plain: it names
    /// paths and content IDs. It is served only when every path it changes is visible under
    /// every policy from its base through the head, which covers the version that published
    /// it and any version its content reached through Stack. A reader held at a frontier
    /// reads no checkpoint: a Layer's work is above every version.
    pub fn checkpoint_visible(&self, id: crate::CheckpointId, reader: &Reader) -> Result<bool> {
        if reader.reads_all() {
            return Ok(true);
        }
        if reader.frontier().is_some() {
            return Ok(false);
        }
        let checkpoint = {
            let tx = self.conn.unchecked_transaction()?;
            let checkpoint = crate::layer::checkpoint_in(&tx, id.object())?;
            tx.commit()?;
            checkpoint
        };
        self.visible(
            checkpoint.changes().entries().keys(),
            checkpoint.base().version(),
            reader,
        )
    }

    /// Refuses a Layer change that `writer` may not make: one at or below a path hidden
    /// from the writer under the policy of its base or of the current head, or a change
    /// to the policy file by anyone but a maintainer. `hidden_path` otherwise.
    pub fn check_writer(
        &self,
        changes: &SparseChanges,
        base: VersionNumber,
        writer: &Reader,
    ) -> Result<()> {
        if !writer.reads_all() && changes.entries().contains_key(crate::audience::POLICY_PATH) {
            return Err(Error::HiddenPath(RepoPath(
                crate::audience::POLICY_PATH.into(),
            )));
        }
        for version in [base, self.head()?.number] {
            let policy = self.policy(version)?;
            for path in changes.entries().keys() {
                if policy
                    .hidden_along(path.as_str())
                    .iter()
                    .any(|(_, audience)| !writer.can_read(audience))
                {
                    return Err(Error::HiddenPath(path.clone()));
                }
            }
        }
        Ok(())
    }

    /// The exact changeset a World version applied to its parent.
    pub fn changeset(&self, version: VersionNumber) -> Result<SparseChanges> {
        let tx = self.conn.unchecked_transaction()?;
        version_in(&tx, version)?;
        let changes = changeset_in(&tx, version)?;
        tx.commit()?;
        Ok(changes)
    }

    /// Reads the complete ordered sequence and validates all reachable content.
    pub fn history(&self) -> Result<Vec<WorldVersion>> {
        let tx = self.conn.unchecked_transaction()?;
        let history =
            validate_state_with_checkpoints(&mut crate::layer::CheckpointReader::new(&tx))?;
        tx.commit()?;
        Ok(history)
    }

    /// The current World version, read from its single row.
    pub fn head(&self) -> Result<WorldVersion> {
        let tx = self.conn.unchecked_transaction()?;
        validate_format(&tx)?;
        let head = head_in(&tx)?;
        tx.commit()?;
        Ok(head)
    }

    pub fn version(&self, number: VersionNumber) -> Result<WorldVersion> {
        let tx = self.conn.unchecked_transaction()?;
        validate_format(&tx)?;
        let version = version_in(&tx, number)?;
        tx.commit()?;
        Ok(version)
    }

    /// Publishes metadata only. The caller will later supply Layer, permission and
    /// policy validation. Keep the same operation ID and input after any uncertain error.
    /// Accepted and stale outcomes are durable and returned unchanged on retry.
    /// The manifest's tree is built in O(manifest); its changeset is the tree diff
    /// against the head, which skips shared subtrees.
    pub fn compare_and_advance(
        &mut self,
        operation: &OperationId,
        expected: VersionNumber,
        manifest: ObjectId,
    ) -> Result<AdvanceOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_format(&tx)?;
        if crate::publish::operation_exists_in(&tx, operation)? {
            return Err(Error::OperationIdReused(operation.clone()));
        }
        // Revalidate the entire candidate graph inside the publication transaction.
        let candidate = manifest_in(&tx, manifest)?;
        let view = Trees::new(Sql::write(&tx).view()).build(candidate.entries())?;
        let outcome = advance_in(&tx, operation, expected, Candidate::Plain(view))?;
        #[cfg(test)]
        test_boundary("before_commit");
        tx.commit()?;
        #[cfg(test)]
        test_boundary("after_commit");
        Ok(outcome)
    }

    /// `compare_and_advance` to a received tree. The tree must be stored, its
    /// changed file contents valid, and it must be canonical: the root derived from
    /// `expected`'s tree plus the tree diff must equal `tree`. Work is O(change x
    /// depth); unchanged subtrees are never read.
    pub fn advance_to_tree(
        &mut self,
        operation: &OperationId,
        expected: VersionNumber,
        tree: ObjectId,
    ) -> Result<AdvanceOutcome> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        validate_format(&tx)?;
        let outcome = advance_in(&tx, operation, expected, Candidate::Received(tree))?;
        tx.commit()?;
        Ok(outcome)
    }

    /// Validates a snapshot's contents and stores its tree; returns the root. This
    /// is how a client turns a full snapshot into a tree to push. O(snapshot).
    pub fn put_snapshot(&mut self, manifest: &Manifest) -> Result<ObjectId> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for entry in manifest.entries().values() {
            validate_entry(&tx, entry)?;
        }
        let root = Trees::new(Sql::write(&tx)).build(manifest.entries())?;
        tx.commit()?;
        Ok(root)
    }

    pub fn has_tree(&self, id: ObjectId) -> Result<bool> {
        self.has_object(id, ObjectKind::Tree)
    }

    /// Verified, canonical bytes of one tree chunk, refused over `max_bytes`.
    pub fn tree_bytes_bounded(&self, id: ObjectId, max_bytes: usize) -> Result<Vec<u8>> {
        let tx = self.conn.unchecked_transaction()?;
        let bytes = read_object_bounded(&tx, id, ObjectKind::Tree, max_bytes)?;
        tree::Chunk::decode(&bytes).map_err(|_| Error::CorruptObject(id))?;
        tx.commit()?;
        Ok(bytes)
    }

    /// Stores one received tree chunk. Its encoding must be canonical, and every
    /// child chunk, subdirectory and file content it names must already be stored
    /// with the right kind, so a stored tree always has its whole closure and a
    /// receiver that has a chunk needs nothing below it.
    pub fn put_tree(&mut self, bytes: &[u8]) -> Result<ObjectId> {
        self.put_tree_as(bytes, None)
    }

    /// `put_tree` for an uploader: a reference the uploader may not read is refused exactly
    /// as a reference to an object that was never stored, so an upload cannot confirm that
    /// a guessed hidden ID exists.
    pub fn put_tree_as(&mut self, bytes: &[u8], uploader: Option<&Reader>) -> Result<ObjectId> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = insert_tree(&tx, bytes, uploader)?;
        tx.commit()?;
        Ok(id)
    }

    /// Stores a received batch of blobs and tree chunks in order, with the outcome of
    /// `put_blob` and `put_tree_as` called one by one, in one durable transaction: a tree
    /// chunk may name objects earlier in the batch, and when one is refused the objects before
    /// it stay stored and its error is returned. An uploader with a principal is recorded as
    /// uploading each stored object, so it may read them back. A storage failure or a corrupt
    /// stored object rolls the whole batch back; only a refused input keeps the prefix.
    pub fn put_objects_as(
        &mut self,
        objects: &[ReceivedObject<'_>],
        uploader: &Reader,
    ) -> Result<Vec<ObjectId>> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut ids = Vec::with_capacity(objects.len());
        for object in objects {
            let stored = match object {
                ReceivedObject::Blob(bytes) => insert_object(&tx, ObjectKind::Blob, bytes),
                ReceivedObject::Tree(bytes) => insert_tree(&tx, bytes, Some(uploader)),
            };
            let id = match stored {
                Ok(id) => id,
                // A refused input keeps the objects before it: insert_tree checks before it
                // writes, so the prefix is all the transaction holds.
                Err(
                    refused @ (Error::InvalidInput(_)
                    | Error::MissingObject(_)
                    | Error::WrongObjectKind(_)),
                ) => {
                    tx.commit()?;
                    return Err(refused);
                }
                // Anything else (storage failure, corrupt stored object) rolls the whole batch
                // back: the transaction is dropped.
                Err(failed) => return Err(failed),
            };
            if let Some(principal) = uploader.principal() {
                insert_upload(&tx, id, principal)?;
            }
            ids.push(id);
        }
        tx.commit()?;
        Ok(ids)
    }

    /// Checks physical SQLite integrity plus every stored object's native graph,
    /// the World hash chain and every changeset, and every accepted/stale operation
    /// outcome, within one consistent read snapshot. Commands validate only what
    /// they touch; this is the full-graph check.
    pub fn check(&self) -> Result<IntegrityReport> {
        let tx = self.conn.unchecked_transaction()?;
        validate_format(&tx)?;
        let integrity: String = tx.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            return Err(Error::CorruptRepository(integrity));
        }
        let foreign_key_failure = tx.prepare("PRAGMA foreign_key_check")?.exists([])?;
        if foreign_key_failure {
            return Err(Error::CorruptRepository(
                "invalid foreign-key references".into(),
            ));
        }
        let mut checkpoints = crate::layer::CheckpointReader::new(&tx);
        let history = validate_state_with_checkpoints(&mut checkpoints)?;
        let objects = tx
            .prepare("SELECT id,kind FROM objects ORDER BY id")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (id, kind) in &objects {
            let id = decode_id(id)?;
            match ObjectKind::decode(*kind)? {
                ObjectKind::Blob => {
                    read_object(&tx, id, ObjectKind::Blob)?;
                }
                ObjectKind::Manifest => {
                    manifest_in(&tx, id)?;
                }
                ObjectKind::Checkpoint => {
                    checkpoints.read(id)?;
                }
                ObjectKind::Tree => {
                    tree::Chunk::decode(&read_object(&tx, id, ObjectKind::Tree)?)
                        .map_err(|_| Error::CorruptObject(id))?;
                }
            }
        }
        for (id, bytes) in tx
            .prepare("SELECT id,bytes FROM view_chunks ORDER BY id")?
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?
        {
            let id = decode_id(&id)?;
            if ObjectId::for_tree(&bytes) != id || tree::Chunk::decode(&bytes).is_err() {
                return Err(Error::CorruptObject(id));
            }
        }
        check_access_in(&tx, &history)?;
        let attempts: i64 = tx.query_row("SELECT count(*) FROM attempts", [], |r| r.get(0))?;
        let layers = crate::layer::check_layers(&mut checkpoints)?;
        let report = IntegrityReport {
            layers,
            versions: history.len(),
            objects: objects.len(),
            attempts: usize::try_from(attempts).map_err(|_| {
                Error::CorruptRepository("operation count exceeds memory range".into())
            })?,
        };
        tx.commit()?;
        Ok(report)
    }
}

/// One object of a received batch (`Repository::put_objects_as`).
#[derive(Clone, Copy, Debug)]
pub enum ReceivedObject<'a> {
    Blob(&'a [u8]),
    Tree(&'a [u8]),
}

/// Stores one tree chunk inside `conn`'s open transaction (`Repository::put_tree_as`).
fn insert_upload(conn: &Connection, id: ObjectId, principal: &str) -> Result<()> {
    conn.prepare_cached("INSERT INTO uploads(id,principal) VALUES(?1,?2) ON CONFLICT DO NOTHING")?
        .execute(params![id.to_string(), principal])?;
    Ok(())
}

fn insert_tree(conn: &Connection, bytes: &[u8], uploader: Option<&Reader>) -> Result<ObjectId> {
    let chunk = tree::Chunk::decode(bytes)?;
    // A hidden entry names no object: its content is not part of the tree.
    let refs = chunk
        .children()
        .map(|id| (id, ObjectKind::Tree))
        .chain(chunk.entries().filter_map(|(_, node)| match node {
            Node::File(entry) => entry.content().map(|id| (id, ObjectKind::Blob)),
            Node::Dir(id) => Some((id, ObjectKind::Tree)),
        }));
    for (id, expected) in refs {
        if !uploader.map_or(Ok(true), |uploader| readable_in(conn, id, uploader))? {
            return Err(Error::MissingObject(id));
        }
        let kind: Option<i64> = conn
            .prepare_cached("SELECT kind FROM objects WHERE id=?1")?
            .query_row([id.to_string()], |r| r.get(0))
            .optional()?;
        match kind.map(ObjectKind::decode).transpose()? {
            None => return Err(Error::MissingObject(id)),
            Some(kind) if kind != expected => return Err(Error::WrongObjectKind(id)),
            _ => {}
        }
    }
    insert_object(conn, ObjectKind::Tree, bytes)
}

pub(crate) fn readable_in(conn: &Connection, id: ObjectId, reader: &Reader) -> Result<bool> {
    if reader.reads_all() {
        return Ok(true);
    }
    let audiences = conn
        .prepare_cached("SELECT audience,since FROM object_access WHERE id=?1")?
        .query_map([id.to_string()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (audience, since) in audiences {
        if reader.can_read(&decode_audience(&audience)?)
            && reader.sees(VersionNumber::decode(since)?)
        {
            return Ok(true);
        }
    }
    if uploaded_in(conn, id, reader)? {
        return Ok(true);
    }
    // A Layer is above every version, so a reader held at a frontier never reads its work.
    if reader.frontier().is_some() {
        return Ok(false);
    }
    let paths = conn
        .prepare_cached("SELECT DISTINCT path FROM layer_paths WHERE content=?1")?
        .query_map([id.to_string()], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for path in paths {
        let path = decode_path(&path)?;
        if visible_in(conn, [&path], VersionNumber::new(0)?, reader)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn uploaded_in(conn: &Connection, id: ObjectId, reader: &Reader) -> Result<bool> {
    let Some(principal) = reader.principal() else {
        return Ok(false);
    };
    Ok(conn
        .prepare_cached("SELECT 1 FROM uploads WHERE id=?1 AND principal=?2")?
        .exists(params![id.to_string(), principal])?)
}

pub(crate) fn visible_in<'a>(
    conn: &Connection,
    paths: impl IntoIterator<Item = &'a RepoPath>,
    from: VersionNumber,
    reader: &Reader,
) -> Result<bool> {
    if reader.reads_all() {
        return Ok(true);
    }
    let head = head_in(conn)?.number;
    let mut versions = vec![from.min(head)];
    versions.extend(
        conn.prepare_cached(
            "SELECT version FROM changes WHERE path='.javelinpolicy' AND version>?1 \
             AND version<=?2 ORDER BY version",
        )?
        .query_map(params![from.sql(), head.sql()], |r| r.get::<_, i64>(0))?
        .map(|v| VersionNumber::decode(v?))
        .collect::<Result<Vec<_>>>()?,
    );
    let trees = Trees::new(Sql::read(conn));
    let policies = versions
        .into_iter()
        .map(|version| policy_in(conn, &trees, tree_in(conn, version)?))
        .collect::<Result<Vec<_>>>()?;
    Ok(paths.into_iter().all(|path| {
        policies.iter().all(|policy| {
            policy
                .hidden_along(path.as_str())
                .iter()
                .all(|(_, audience)| reader.can_read(audience))
        })
    }))
}

/// Full state validation for explicit integrity reads: World chain, Layers, Stacks,
/// Publications. Per-command paths never call this.
fn validate_state_with_checkpoints(
    checkpoints: &mut crate::layer::CheckpointReader<'_>,
) -> Result<Vec<WorldVersion>> {
    let conn = checkpoints.conn;
    validate_format(conn)?;
    let history = history_in(conn)?;
    crate::layer::check_layers(checkpoints)?;
    crate::stack::check_stacks(conn)?;
    crate::publish::check_publications(conn)?;
    crate::radar::check_radar(checkpoints)?;
    crate::blame::check_blame(checkpoints)?;
    Ok(history)
}

#[cfg(feature = "fs")]
fn validate_directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(Error::InvalidInput(
            "repository directory must be a real directory".into(),
        ));
    }
    Ok(())
}

#[cfg(feature = "fs")]
fn validate_database_path(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() || meta.file_type().is_symlink() => Err(Error::InvalidInput(
            "repository database must be a regular file".into(),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Creates World 0 in an empty database, or validates an existing store, in one
/// transaction. `fresh` runs first on an empty database and may refuse it, as a directory
/// holding unexpected files is refused.
fn create_in(
    conn: &mut Connection,
    adoption: Option<&crate::LayerId>,
    fresh: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let format: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let application: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if format == 0 && application == 0 {
        fresh()?;
        let tables: i64 = tx.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
        if tables != 0 {
            return Err(Error::CorruptRepository(
                "unrecognized database; refusing initialization".into(),
            ));
        }
        tx.execute_batch(SCHEMA)?;
        tx.execute_batch(crate::layer::SCHEMA)?;
        tx.execute_batch(crate::publish::SCHEMA)?;
        tx.execute_batch(crate::stack::SCHEMA)?;
        tx.execute_batch(crate::radar::SCHEMA)?;
        tx.execute_batch(crate::blame::SCHEMA)?;
        for table in [
            "objects",
            "versions",
            "changes",
            "attempts",
            "repository_identity",
            "layer_heads",
            "layer_attempts",
            "publications",
            "stacks",
            "blame",
            "seals",
            "views",
            "view_chunks",
            "object_access",
            "uploads",
        ] {
            for action in ["UPDATE", "DELETE"] {
                tx.execute_batch(&format!("CREATE TRIGGER {table}_no_{action} BEFORE {action} ON {table} BEGIN SELECT RAISE(ABORT, 'immutable repository data'); END;"))?;
            }
        }
        let empty = insert_object(&tx, ObjectKind::Tree, &[0])?;
        tx.execute(
            "INSERT INTO versions(number,id,tree) VALUES(0,?1,?2)",
            params![
                version_id(None, empty, &SparseChanges::default()).to_string(),
                empty.to_string()
            ],
        )?;
        tx.execute(
            "INSERT INTO views(version,root) VALUES(0,?1)",
            [empty.to_string()],
        )?;
        index_public_in(
            &tx,
            empty,
            &SparseChanges::default(),
            VersionNumber::new(0)?,
        )?;
        if let Some(layer) = adoption {
            crate::layer::create_on_version_in(&tx, layer, VersionNumber::new(0)?)?;
        }
    } else {
        validate_state_with_checkpoints(&mut crate::layer::CheckpointReader::new(&tx))?;
    }
    #[cfg(test)]
    test_boundary("init_before_commit");
    tx.commit()?;
    Ok(())
}

#[cfg(feature = "fs")]
fn connect(path: &Path, create: bool) -> Result<Connection> {
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=EXTRA; PRAGMA fullfsync=ON;")?;
    let journal: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if journal != "delete" {
        return Err(Error::CorruptRepository(
            "repository requires DELETE journal mode".into(),
        ));
    }
    Ok(conn)
}

#[cfg(feature = "fs")]
pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path; // SQLite sync remains enabled; parent directory durability needs platform verification.
    Ok(())
}

pub(crate) fn validate_format(conn: &Connection) -> Result<()> {
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != FORMAT {
        return Err(Error::UnsupportedFormat(version));
    }
    let application: i64 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    if application != APPLICATION {
        return Err(Error::CorruptRepository(
            "unrecognized database identity".into(),
        ));
    }
    Ok(())
}

pub(crate) fn insert_object(conn: &Connection, kind: ObjectKind, bytes: &[u8]) -> Result<ObjectId> {
    let id = ObjectId::hash(kind, bytes);
    conn.execute(
        "INSERT INTO objects(id,kind,bytes) VALUES(?1,?2,?3) ON CONFLICT(id) DO NOTHING",
        params![id.to_string(), kind as i64, bytes],
    )?;
    if read_object(conn, id, kind)? != bytes {
        return Err(Error::CorruptObject(id));
    }
    Ok(id)
}

pub(crate) fn read_object(
    conn: &Connection,
    id: ObjectId,
    expected_kind: ObjectKind,
) -> Result<Vec<u8>> {
    let (kind, bytes): (i64, Vec<u8>) = conn
        .query_row(
            "SELECT kind,bytes FROM objects WHERE id=?1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(Error::MissingObject(id))?;
    let kind = ObjectKind::decode(kind)?;
    if ObjectId::hash(kind, &bytes) != id {
        return Err(Error::CorruptObject(id));
    }
    if kind != expected_kind {
        return Err(Error::WrongObjectKind(id));
    }
    Ok(bytes)
}

fn object_blob(conn: &Connection, id: ObjectId) -> Result<(ObjectKind, rusqlite::blob::Blob<'_>)> {
    let (rowid, kind): (i64, i64) = conn
        .query_row(
            "SELECT rowid,kind FROM objects WHERE id=?1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(Error::MissingObject(id))?;
    let kind = ObjectKind::decode(kind)?;
    let blob = conn.blob_open(rusqlite::MAIN_DB, c"objects", c"bytes", rowid, true)?;
    Ok((kind, blob))
}

fn verify_object_streamed(
    conn: &Connection,
    id: ObjectId,
    expected_kind: ObjectKind,
) -> Result<()> {
    let (kind, blob) = object_blob(conn, id)?;
    let mut hash = ObjectId::hasher(kind);
    let mut buffer = [0; 64 * 1024];
    let mut offset = 0;
    while offset < blob.len() {
        let len = buffer.len().min(blob.len() - offset);
        blob.read_at_exact(&mut buffer[..len], offset)?;
        hash.update(&buffer[..len]);
        offset += len;
    }
    if ObjectId::from_bytes(hash.finalize().into()) != id {
        return Err(Error::CorruptObject(id));
    }
    if kind != expected_kind {
        return Err(Error::WrongObjectKind(id));
    }
    Ok(())
}

fn read_object_bounded(
    conn: &Connection,
    id: ObjectId,
    expected_kind: ObjectKind,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let (kind, blob) = object_blob(conn, id)?;
    let size = blob.len();
    if size > max_bytes {
        return Err(Error::ObjectTooLarge {
            id,
            size,
            limit: max_bytes,
        });
    }
    let mut bytes = vec![0; size];
    blob.read_at_exact(&mut bytes, 0)?;
    if ObjectId::hash(kind, &bytes) != id {
        return Err(Error::CorruptObject(id));
    }
    if kind != expected_kind {
        return Err(Error::WrongObjectKind(id));
    }
    Ok(bytes)
}

pub(crate) fn manifest_in(conn: &Connection, id: ObjectId) -> Result<Manifest> {
    let bytes = read_object(conn, id, ObjectKind::Manifest)?;
    let manifest = Manifest::decode(&bytes).map_err(|_| Error::CorruptObject(id))?;
    for entry in manifest.entries().values() {
        validate_entry(conn, entry)?;
    }
    Ok(manifest)
}

/// Checks a plain entry's blob. A hidden entry names no object, so there is nothing
/// to check here; its opening is checked where it is opened.
pub(crate) fn validate_entry(conn: &Connection, entry: &crate::FileEntry) -> Result<()> {
    let Some(content) = entry.content() else {
        return Ok(());
    };
    let bytes = read_object(conn, content, ObjectKind::Blob)?;
    if matches!(entry, crate::FileEntry::Symlink { .. }) && (bytes.is_empty() || bytes.contains(&0))
    {
        return Err(Error::InvalidInput(
            "symlink target must be nonempty and contain no NUL".into(),
        ));
    }
    Ok(())
}

pub(crate) fn decode_id(value: &str) -> Result<ObjectId> {
    ObjectId::parse(value).map_err(|_| Error::CorruptRepository("invalid stored object ID".into()))
}

fn decode_operation(value: &str) -> Result<OperationId> {
    OperationId::parse(value)
        .map_err(|_| Error::CorruptRepository("invalid stored operation ID".into()))
}

pub(crate) fn next_number(number: VersionNumber) -> Result<VersionNumber> {
    VersionNumber::new(
        number
            .get()
            .checked_add(1)
            .ok_or_else(|| Error::InvalidInput("World version overflow".into()))?,
    )
}

type VersionRow = (i64, String, String, Option<String>);

fn version_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<VersionRow> {
    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
}

fn decode_version((number, id, tree, operation): VersionRow) -> Result<WorldVersion> {
    let number = VersionNumber::decode(number)?;
    let operation = operation.as_deref().map(decode_operation).transpose()?;
    if (number.get() == 0) != operation.is_none() {
        return Err(Error::CorruptRepository("invalid version operation".into()));
    }
    Ok(WorldVersion {
        number,
        id: decode_id(&id)?,
        tree: decode_id(&tree)?,
        operation,
    })
}

/// One version row and its accepted-attempt binding, without walking history.
/// Its hash-chain link is verified by `history_in`.
pub(crate) fn version_in(conn: &Connection, number: VersionNumber) -> Result<WorldVersion> {
    let version = conn
        .prepare_cached("SELECT number,id,tree,operation FROM versions WHERE number=?1")?
        .query_row([number.sql()], version_row)
        .optional()?
        .map(decode_version)
        .transpose()?
        .ok_or(Error::MissingVersion(number))?;
    bind_attempt(conn, &version)?;
    Ok(version)
}

/// The latest World, found by primary key. Contiguity is enforced on insert.
pub(crate) fn head_in(conn: &Connection) -> Result<WorldVersion> {
    let version = conn
        .prepare_cached(
            "SELECT number,id,tree,operation FROM versions ORDER BY number DESC LIMIT 1",
        )?
        .query_row([], version_row)
        .optional()?
        .map(decode_version)
        .transpose()?
        .ok_or_else(|| Error::CorruptRepository("missing initial World".into()))?;
    bind_attempt(conn, &version)?;
    Ok(version)
}

fn bind_attempt(conn: &Connection, version: &WorldVersion) -> Result<()> {
    if let Some(op) = &version.operation {
        let attempt = attempt_in(conn, op)?
            .ok_or_else(|| Error::CorruptRepository("missing accepted attempt".into()))?;
        if !attempt.accepted
            || attempt.result != version.number
            || attempt.expected.get() != version.number.get() - 1
        {
            return Err(Error::CorruptRepository(
                "version and operation disagree".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn encode_entry(entry: &Option<FileEntry>) -> (Option<i64>, Option<String>) {
    match entry {
        None => (None, None),
        Some(FileEntry::Regular {
            content,
            executable,
        }) => (Some(1 + i64::from(*executable)), Some(content.to_string())),
        Some(FileEntry::Symlink { target }) => (Some(3), Some(target.to_string())),
        // Layer rows hold plain entries only: normalize refuses a hidden one.
        Some(FileEntry::Hidden { .. }) => unreachable!("a Layer never holds a hidden entry"),
    }
}

pub(crate) fn decode_entry(
    kind: Option<i64>,
    content: Option<String>,
) -> Result<Option<FileEntry>> {
    let content = content.as_deref().map(decode_id).transpose()?;
    match (kind, content) {
        (None, None) => Ok(None),
        (Some(kind @ (1 | 2)), Some(content)) => Ok(Some(FileEntry::Regular {
            content,
            executable: kind == 2,
        })),
        (Some(3), Some(target)) => Ok(Some(FileEntry::Symlink { target })),
        _ => Err(Error::CorruptRepository("invalid World change".into())),
    }
}

/// A World change row: kind, content, commitment and audience.
type ChangeColumns = (Option<i64>, Option<String>, Option<String>, Option<String>);

fn encode_change(entry: &Option<FileEntry>) -> ChangeColumns {
    match entry {
        Some(FileEntry::Hidden {
            commitment,
            audience,
        }) => (
            Some(5),
            None,
            Some(commitment.to_string()),
            Some(audience.to_string()),
        ),
        other => {
            let (kind, content) = encode_entry(other);
            (kind, content, None, None)
        }
    }
}

pub(crate) fn decode_change(
    (kind, content, commitment, audience): ChangeColumns,
) -> Result<Option<FileEntry>> {
    match (kind, commitment, audience) {
        (Some(5), Some(commitment), Some(audience)) if content.is_none() => {
            Ok(Some(FileEntry::Hidden {
                commitment: decode_id(&commitment)?,
                audience: match decode_audience(&audience)? {
                    Audience::Public => {
                        return Err(Error::CorruptRepository("public hidden entry".into()));
                    }
                    audience => audience,
                },
            }))
        }
        (_, None, None) => decode_entry(kind, content),
        _ => Err(Error::CorruptRepository("invalid World change".into())),
    }
}

pub(crate) fn decode_audience(value: &str) -> Result<Audience> {
    Audience::parse(value).map_err(|_| Error::CorruptRepository("invalid stored audience".into()))
}

pub(crate) fn decode_path(path: &str) -> Result<RepoPath> {
    RepoPath::parse(path).map_err(|_| Error::CorruptRepository("invalid World change path".into()))
}

/// The committed changeset of a World version.
pub(crate) fn changeset_in(conn: &Connection, version: VersionNumber) -> Result<SparseChanges> {
    let rows = conn
        .prepare_cached(
            "SELECT path,kind,content,commitment,audience FROM changes WHERE version=?1 ORDER BY path",
        )?
        .query_map([version.sql()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    SparseChanges::new(
        rows.into_iter()
            .map(|(path, columns)| Ok((decode_path(&path)?, decode_change(columns)?)))
            .collect::<Result<Vec<_>>>()?,
    )
}

/// What a World version changed in this store's view: the plain changes, for a
/// store that opens every hidden entry they touch. O(change).
pub(crate) fn plain_changes_in(conn: &Connection, version: VersionNumber) -> Result<SparseChanges> {
    let parent = VersionNumber::new(
        version
            .get()
            .checked_sub(1)
            .ok_or_else(|| Error::InvalidInput("World 0 has no parent".into()))?,
    )?;
    Trees::new(Sql::read(conn).view()).diff(view_in(conn, parent)?, view_in(conn, version)?)
}

/// The view root of a World version: its committed root with every hidden entry this
/// store opens replaced by what it hides.
pub(crate) fn view_in(conn: &Connection, version: VersionNumber) -> Result<ObjectId> {
    let root: Option<String> = conn
        .prepare_cached("SELECT root FROM views WHERE version=?1")?
        .query_row([version.sql()], |r| r.get(0))
        .optional()?;
    match root {
        Some(root) => decode_id(&root),
        // Every stored version has a view, so a version without one is damage.
        None => {
            tree_in(conn, version)?;
            Err(Error::CorruptRepository(format!(
                "World version {version} has no view"
            )))
        }
    }
}

/// The openings stored in `seals`: all of them, or only those a view of one version used.
pub(crate) struct Seals<'a> {
    conn: &'a Connection,
    upto: i64,
}

impl<'a> Seals<'a> {
    pub(crate) fn all(conn: &'a Connection) -> Self {
        Self {
            conn,
            upto: i64::MAX,
        }
    }
    /// The openings held when `version`'s view was stored.
    pub(crate) fn for_version(conn: &'a Connection, version: VersionNumber) -> Self {
        Self {
            conn,
            upto: version.sql(),
        }
    }
}

impl Openings for Seals<'_> {
    fn opening(&self, commitment: ObjectId) -> Result<Option<(Opening, Audience)>> {
        let row = self
            .conn
            .prepare_cached(
                "SELECT salt,kind,content,audience FROM seals WHERE commitment=?1 AND since<=?2",
            )?
            .query_row(params![commitment.to_string(), self.upto], |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .optional()?;
        let Some((salt, kind, content, audience)) = row else {
            return Ok(None);
        };
        let corrupt = || Error::CorruptRepository(format!("opening of {commitment} is damaged"));
        let opening = Opening {
            salt: salt.try_into().map_err(|_| corrupt())?,
            kind: SealedKind::decode(kind).map_err(|_| corrupt())?,
            content: decode_id(&content)?,
        };
        if opening.commitment() != commitment {
            return Err(corrupt());
        }
        Ok(Some((opening, decode_audience(&audience)?)))
    }
}

/// Stores an opening and indexes what it makes readable to its audience. Its content
/// must be stored with its kind: a blob, or a committed tree for a directory.
pub(crate) fn insert_opening_in(
    conn: &Connection,
    opening: &Opening,
    audience: &Audience,
) -> Result<ObjectId> {
    if *audience == Audience::Public {
        return Err(Error::InvalidInput("a hidden entry is never public".into()));
    }
    let commitment = opening.commitment();
    match opening.file() {
        Some(entry) => validate_entry(conn, &entry)?,
        None => {
            read_object(conn, opening.content, ObjectKind::Tree)?;
        }
    }
    // Openings stored now are first used by the next version's view.
    let since = next_number(head_in(conn)?.number)?;
    conn.prepare_cached(
        "INSERT INTO seals(commitment,salt,kind,content,audience,since) VALUES(?1,?2,?3,?4,?5,?6) \
         ON CONFLICT(commitment) DO NOTHING",
    )?
    .execute(params![
        commitment.to_string(),
        opening.salt.as_slice(),
        opening.kind as i64,
        opening.content.to_string(),
        audience.to_string(),
        since.sql()
    ])?;
    if Seals::all(conn)
        .opening(commitment)?
        .as_ref()
        .map(|(_, a)| a)
        != Some(audience)
    {
        return Err(Error::CorruptRepository(format!(
            "opening of {commitment} is stored with another audience"
        )));
    }
    index_sealed_in(conn, opening, audience, since)?;
    Ok(commitment)
}

/// Marks an object that `version` publishes outside its tree, such as an agent trace, public.
pub(crate) fn grant_public_in(
    conn: &Connection,
    id: ObjectId,
    version: VersionNumber,
) -> Result<()> {
    grant_in(conn, id, &Audience::Public, version)
}

/// Grants are made in version order, so an existing grant already holds the earliest
/// `since` and is kept.
fn grant_in(
    conn: &Connection,
    id: ObjectId,
    audience: &Audience,
    since: VersionNumber,
) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO object_access(id,audience,since) VALUES(?1,?2,?3) ON CONFLICT DO NOTHING",
    )?
    .execute(params![id.to_string(), audience.to_string(), since.sql()])?;
    Ok(())
}

fn granted_in(conn: &Connection, id: ObjectId, audience: &Audience) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM object_access WHERE id=?1 AND audience=?2")?
        .exists(params![id.to_string(), audience.to_string()])?)
}

/// Marks what new version `version` makes public: the committed chunks first reached from
/// its root, and the blobs of its plain changes. Work is O(new chunks + change).
fn index_public_in(
    conn: &Connection,
    root: ObjectId,
    changes: &SparseChanges,
    version: VersionNumber,
) -> Result<()> {
    let public = Audience::Public;
    let trees = Trees::new(Sql::read(conn));
    for id in reachable(&trees, root, false, &mut |id| granted_in(conn, id, &public))? {
        grant_in(conn, id, &public, version)?;
    }
    for entry in changes.entries().values().flatten() {
        if let Some(blob) = entry.content() {
            grant_in(conn, blob, &public, version)?;
        }
    }
    Ok(())
}

/// Marks what an opening first used by version `since` makes readable to its audience: the
/// blob, or the directory's committed chunks and plain blobs, not following nested hidden
/// entries.
fn index_sealed_in(
    conn: &Connection,
    opening: &Opening,
    audience: &Audience,
    since: VersionNumber,
) -> Result<()> {
    if opening.kind != SealedKind::Directory {
        return grant_in(conn, opening.content, audience, since);
    }
    let trees = Trees::new(Sql::read(conn));
    let found = reachable(&trees, opening.content, true, &mut |id| {
        granted_in(conn, id, audience)
    })?;
    for id in found {
        grant_in(conn, id, audience, since)?;
    }
    Ok(())
}

/// Rebuilds `object_access` from every version and opening and compares it with the
/// stored table. O(stored trees).
fn check_access_in(conn: &Connection, history: &[WorldVersion]) -> Result<()> {
    use std::collections::BTreeMap;
    // Each grant keeps the earliest version that made it: versions are walked in order,
    // traces at their version, and openings by `since`.
    let mut expected = BTreeMap::<(ObjectId, String), u64>::new();
    let trees = Trees::new(Sql::read(conn));
    let public = Audience::Public.to_string();
    for version in history {
        let since = version.number.get();
        let mut known = |id: ObjectId| Ok(expected.contains_key(&(id, public.clone())));
        let found = reachable(&trees, version.tree, false, &mut known)?;
        for id in found {
            expected.entry((id, public.clone())).or_insert(since);
        }
        if since > 0 {
            for entry in changeset_in(conn, version.number)?
                .entries()
                .values()
                .flatten()
            {
                if let Some(blob) = entry.content() {
                    expected.entry((blob, public.clone())).or_insert(since);
                }
            }
        }
        trees.forget();
    }
    for (trace, version) in conn
        .prepare("SELECT context,result FROM publications WHERE outcome=1 AND context IS NOT NULL")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?
    {
        let since = VersionNumber::decode(version)?.get();
        expected
            .entry((decode_id(&trace)?, public.clone()))
            .and_modify(|at| *at = (*at).min(since))
            .or_insert(since);
    }
    let seals = conn
        .prepare("SELECT commitment,since FROM seals ORDER BY since,commitment")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for (commitment, since) in seals {
        let since = VersionNumber::decode(since)?.get();
        let (opening, audience) = Seals::all(conn)
            .opening(decode_id(&commitment)?)?
            .ok_or_else(|| Error::CorruptRepository("opening vanished".into()))?;
        let audience = audience.to_string();
        if let Some(file) = opening.file() {
            validate_entry(conn, &file)?;
        }
        if opening.kind == SealedKind::Directory {
            let mut known = |id: ObjectId| Ok(expected.contains_key(&(id, audience.clone())));
            let found = reachable(&trees, opening.content, true, &mut known)?;
            for id in found {
                expected.entry((id, audience.clone())).or_insert(since);
            }
            trees.forget();
        } else {
            expected.entry((opening.content, audience)).or_insert(since);
        }
    }
    let stored = conn
        .prepare("SELECT id,audience,since FROM object_access")?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .map(|row| {
            let (id, audience, since) = row?;
            Ok((
                (decode_id(&id)?, audience),
                VersionNumber::decode(since)?.get(),
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    if stored != expected {
        return Err(Error::CorruptRepository(
            "object access index disagrees with the World".into(),
        ));
    }
    Ok(())
}

/// The policy of the version whose committed root is `root`.
pub(crate) fn policy_in<S: tree::Store>(
    conn: &Connection,
    trees: &Trees<S>,
    root: ObjectId,
) -> Result<Policy> {
    policy_at(trees, root, |blob| {
        read_object_bounded(
            conn,
            blob,
            ObjectKind::Blob,
            crate::audience::MAX_POLICY_BYTES,
        )
    })
}

/// Appends version `head + 1` with its committed changeset rows, its committed root and
/// its view root, whose chunks and openings are already stored. O(change).
pub(crate) fn append_version_in(
    conn: &Connection,
    head: &WorldVersion,
    operation: &OperationId,
    changes: &SparseChanges,
    tree: ObjectId,
    view: ObjectId,
) -> Result<WorldVersion> {
    let version = WorldVersion {
        number: next_number(head.number)?,
        id: version_id(Some(head.id), tree, changes),
        tree,
        operation: Some(operation.clone()),
    };
    conn.prepare_cached("INSERT INTO versions(number,id,tree,operation) VALUES(?1,?2,?3,?4)")?
        .execute(params![
            version.number.sql(),
            version.id.to_string(),
            tree.to_string(),
            operation.as_str()
        ])?;
    let mut insert = conn.prepare_cached(
        "INSERT INTO changes(path,version,kind,content,commitment,audience) VALUES(?1,?2,?3,?4,?5,?6)",
    )?;
    for (path, entry) in changes.entries() {
        let (kind, content, commitment, audience) = encode_change(entry);
        insert.execute(params![
            path.as_str(),
            version.number.sql(),
            kind,
            content,
            commitment,
            audience
        ])?;
    }
    conn.prepare_cached("INSERT INTO views(version,root) VALUES(?1,?2)")?
        .execute(params![version.number.sql(), view.to_string()])?;
    index_public_in(conn, tree, changes, version.number)?;
    Ok(version)
}

/// Where derived tree chunks go: written in the current transaction, buffered for
/// a later write transaction (Publish prepares outside the lock), or only checked
/// for presence (`check` recomputes every root without writing).
enum Sink {
    Write,
    Buffer(std::cell::RefCell<Vec<(ObjectId, Vec<u8>)>>),
    Verify,
}

/// Tree objects in the `objects` table. A view store also reads and writes
/// `view_chunks`, which hold the chunks of views that are not committed chunks; a
/// committed store never reads them.
pub(crate) struct Sql<'a> {
    conn: &'a Connection,
    sink: Sink,
    view: bool,
}

impl<'a> Sql<'a> {
    pub(crate) fn write(conn: &'a Connection) -> Self {
        Self {
            conn,
            sink: Sink::Write,
            view: false,
        }
    }
    pub(crate) fn buffer(conn: &'a Connection) -> Self {
        Self {
            conn,
            sink: Sink::Buffer(Default::default()),
            view: false,
        }
    }
    /// Reads only; a derived chunk must already be stored.
    pub(crate) fn read(conn: &'a Connection) -> Self {
        Self {
            conn,
            sink: Sink::Verify,
            view: false,
        }
    }
    /// The same store over view chunks.
    pub(crate) fn view(self) -> Self {
        Self { view: true, ..self }
    }
    /// Chunks recorded by a buffering store, in creation order.
    pub(crate) fn buffered(self) -> Vec<(ObjectId, Vec<u8>)> {
        match self.sink {
            Sink::Buffer(chunks) => chunks.into_inner(),
            _ => Vec::new(),
        }
    }
}

impl tree::Store for Sql<'_> {
    fn load(&self, id: ObjectId) -> Result<Vec<u8>> {
        match read_object(self.conn, id, ObjectKind::Tree) {
            Err(Error::MissingObject(_)) if self.view => read_view_chunk(self.conn, id),
            other => other,
        }
    }
    fn save(&self, id: ObjectId, bytes: &[u8]) -> Result<()> {
        match &self.sink {
            Sink::Write if self.view => insert_view_chunk(self.conn, id, bytes),
            Sink::Write => insert_object(self.conn, ObjectKind::Tree, bytes).map(drop),
            Sink::Buffer(chunks) => {
                chunks.borrow_mut().push((id, bytes.to_vec()));
                Ok(())
            }
            // Reading verifies the stored chunk's hash and kind.
            Sink::Verify => match self.load(id) {
                Ok(stored) if stored == bytes => Ok(()),
                Ok(_) | Err(Error::MissingObject(_)) => Err(Error::CorruptRepository(format!(
                    "derived tree chunk {id} is not stored"
                ))),
                Err(e) => Err(e),
            },
        }
    }
}

fn read_view_chunk(conn: &Connection, id: ObjectId) -> Result<Vec<u8>> {
    let bytes: Vec<u8> = conn
        .prepare_cached("SELECT bytes FROM view_chunks WHERE id=?1")?
        .query_row([id.to_string()], |r| r.get(0))
        .optional()?
        .ok_or(Error::MissingObject(id))?;
    if ObjectId::for_tree(&bytes) != id {
        return Err(Error::CorruptObject(id));
    }
    Ok(bytes)
}

/// Stores a view chunk unless the same chunk is already a committed object.
pub(crate) fn insert_view_chunk(conn: &Connection, id: ObjectId, bytes: &[u8]) -> Result<()> {
    if conn
        .prepare_cached("SELECT 1 FROM objects WHERE id=?1")?
        .exists([id.to_string()])?
    {
        return Ok(());
    }
    conn.prepare_cached("INSERT INTO view_chunks(id,bytes) VALUES(?1,?2) ON CONFLICT DO NOTHING")?
        .execute(params![id.to_string(), bytes])?;
    if read_view_chunk(conn, id)? != bytes {
        return Err(Error::CorruptObject(id));
    }
    Ok(())
}

/// The stored root of a World version, by primary key.
pub(crate) fn tree_in(conn: &Connection, version: VersionNumber) -> Result<ObjectId> {
    let tree: String = conn
        .prepare_cached("SELECT tree FROM versions WHERE number=?1")?
        .query_row([version.sql()], |r| r.get(0))
        .optional()?
        .ok_or(Error::MissingVersion(version))?;
    decode_id(&tree)
}

/// Point reads over World snapshots through their derived trees: O(depth) chunk
/// reads per lookup, independent of history length. Layers, compose and workspaces
/// read views; history verification reads committed trees.
pub(crate) struct Index<'a> {
    pub(crate) trees: Trees<Sql<'a>>,
    roots: std::cell::RefCell<std::collections::HashMap<VersionNumber, ObjectId>>,
    /// A writer whose new entries may name only objects it may read; any other is
    /// refused as missing, exactly as an object that was never stored.
    writer: Option<Reader>,
}

impl<'a> Index<'a> {
    /// Over this store's views.
    pub(crate) fn new(conn: &'a Connection) -> Self {
        Self::over(Sql::read(conn).view())
    }
    /// Over committed trees.
    pub(crate) fn committed(conn: &'a Connection) -> Self {
        Self::over(Sql::read(conn))
    }
    pub(crate) fn over(store: Sql<'a>) -> Self {
        Self {
            trees: Trees::new(store),
            roots: Default::default(),
            writer: None,
        }
    }
    /// The same index, checking new entries against `writer`'s access.
    pub(crate) fn writing_as(self, writer: Option<&Reader>) -> Self {
        Self {
            writer: writer.cloned(),
            ..self
        }
    }
    pub(crate) fn root(&self, version: VersionNumber) -> Result<ObjectId> {
        if let Some(root) = self.roots.borrow().get(&version) {
            return Ok(*root);
        }
        let store = self.trees.store();
        let root = if store.view {
            view_in(store.conn, version)?
        } else {
            tree_in(store.conn, version)?
        };
        self.roots.borrow_mut().insert(version, root);
        Ok(root)
    }
    /// Uses `root` for `version` instead of the stored root.
    fn pin(&self, version: VersionNumber, root: ObjectId) {
        self.roots.borrow_mut().insert(version, root);
    }
    pub(crate) fn node(&self, path: &RepoPath, version: VersionNumber) -> Result<Option<Node>> {
        self.trees.lookup(self.root(version)?, path)
    }
}

impl WorldIndex for Index<'_> {
    fn entry_at(&self, path: &RepoPath, version: VersionNumber) -> Result<Option<FileEntry>> {
        Ok(match self.node(path, version)? {
            Some(Node::File(entry)) => Some(entry),
            _ => None,
        })
    }

    fn is_dir(&self, path: &RepoPath, version: VersionNumber) -> Result<bool> {
        Ok(matches!(self.node(path, version)?, Some(Node::Dir(_))))
    }

    fn files_under(&self, dir: &RepoPath, version: VersionNumber) -> Result<Vec<RepoPath>> {
        self.trees.files_under(self.root(version)?, dir)
    }

    fn check_entry(&self, entry: &FileEntry) -> Result<()> {
        if entry.is_hidden() && self.trees.store().view {
            return Err(Error::InvalidInput(
                "a Layer cannot write a hidden entry".into(),
            ));
        }
        let conn = self.trees.store().conn;
        if let (Some(writer), Some(content)) = (&self.writer, entry.content())
            && !readable_in(conn, content, writer)?
        {
            return Err(Error::MissingObject(content));
        }
        validate_entry(conn, entry)
    }

    fn committed(&self) -> bool {
        !self.trees.store().view
    }
}

/// What `advance_in` advances to.
enum Candidate {
    /// A plain snapshot's tree, already stored as a view. It is sealed under its own
    /// policy, so its hidden entries get fresh commitments.
    Plain(ObjectId),
    /// A committed tree received from a peer, already stored. Its changed entries must
    /// agree with its policy; this store opens what it holds openings for.
    Received(ObjectId),
}

/// The committed root, committed changeset and view root for a candidate over the
/// committed head `head`. Received trees are verified: changed contents must be valid,
/// the root canonical, and every changed entry must agree with the version's policy.
fn derive_in(
    tx: &Connection,
    base: VersionNumber,
    candidate: &Candidate,
) -> Result<(ObjectId, SparseChanges, ObjectId)> {
    let committed = Trees::new(Sql::write(tx));
    let view = Trees::new(Sql::write(tx).view());
    let from = tree_in(tx, base)?;
    let from_view = view_in(tx, base)?;
    match candidate {
        Candidate::Plain(plain) => {
            let policy = policy_in(tx, &view, *plain)?;
            let mut sealer = Sealer {
                committed: &committed,
                view: &view,
                openings: &Seals::all(tx),
                policy: &policy,
                created: Vec::new(),
            };
            let all = SparseChanges::new(
                view.entries(*plain)?
                    .into_iter()
                    .map(|(path, entry)| (path, Some(entry))),
            )?;
            let sealed = sealer.seal(None, *plain, &all)?;
            for (opening, audience) in &sealer.created {
                insert_opening_in(tx, opening, audience)?;
            }
            let root = committed.apply(tree::empty(), &sealed)?;
            let changes = committed.diff(from, root)?;
            Ok((root, changes, *plain))
        }
        Candidate::Received(root) => {
            let changes = committed.diff(from, *root)?;
            for entry in changes.entries().values().flatten() {
                validate_entry(tx, entry)?;
            }
            if committed.apply(from, &changes)? != *root {
                return Err(Error::InvalidInput("tree is not in canonical form".into()));
            }
            let version = next_number(base)?;
            let view = open_in(tx, version, from, from_view, *root, &changes, false)?;
            Ok((*root, changes, view))
        }
    }
}

/// The view root of a version with committed root `root` and committed changes
/// `changes` from its parent's roots `from` and `from_view`. A version that changes the
/// policy is opened whole, so every entry is checked against the new policy.
/// With `verify`, nothing is written: every derived view chunk must already be stored.
pub(crate) fn open_in(
    tx: &Connection,
    version: VersionNumber,
    from: ObjectId,
    from_view: ObjectId,
    root: ObjectId,
    changes: &SparseChanges,
    verify: bool,
) -> Result<ObjectId> {
    let store = || {
        if verify {
            Sql::read(tx)
        } else {
            Sql::write(tx)
        }
    };
    let committed = Trees::new(store());
    let view = Trees::new(store().view());
    let policy = policy_in(tx, &committed, root)?;
    let opener = Opener {
        committed: &committed,
        view: &view,
        openings: &Seals::for_version(tx, version),
        policy: &policy,
    };
    if changes.entries().contains_key(crate::audience::POLICY_PATH) {
        let all = committed.diff(tree::empty(), root)?;
        return opener.open(tree::empty(), tree::empty(), &all);
    }
    opener.open(from, from_view, changes)
}

/// Records a World attempt for `candidate`, verified and sealed by `derive_in`.
fn advance_in(
    tx: &Connection,
    operation: &OperationId,
    expected: VersionNumber,
    candidate: Candidate,
) -> Result<AdvanceOutcome> {
    let head = head_in(tx)?;
    if crate::publish::operation_exists_in(tx, operation)? {
        return Err(Error::OperationIdReused(operation.clone()));
    }
    // The attempt records the candidate as given: a plain tree for a snapshot, which
    // `derive_in` seals afresh, and the committed tree for a received one.
    let root = match candidate {
        Candidate::Plain(root) | Candidate::Received(root) => root,
    };
    if let Some(attempt) = attempt_in(tx, operation)? {
        if attempt.expected != expected || attempt.tree != Some(root) {
            return Err(Error::OperationIdReused(operation.clone()));
        }
        return attempt.outcome(tx);
    }
    if expected > head.number {
        return Err(Error::MissingVersion(expected));
    }
    let derived = match candidate {
        Candidate::Received(_) => Some(derive_in(tx, expected, &candidate)?),
        Candidate::Plain(_) => None,
    };
    let accepted = expected == head.number;
    let result = if accepted {
        next_number(head.number)?
    } else {
        head.number
    };
    tx.execute(
        "INSERT INTO attempts(id,expected,tree,accepted,result) VALUES(?1,?2,?3,?4,?5)",
        params![
            operation.as_str(),
            expected.sql(),
            root.to_string(),
            accepted,
            result.sql()
        ],
    )?;
    if !accepted {
        return Ok(AdvanceOutcome::Stale { actual: result });
    }
    let (tree, changes, view) = match derived {
        Some(derived) => derived,
        None => derive_in(tx, head.number, &candidate)?,
    };
    Ok(AdvanceOutcome::Accepted {
        version: append_version_in(tx, &head, operation, &changes, tree, view)?,
    })
}

/// Verifies every version row, its changeset against the parent tree, its derived
/// root recomputed from the parent root plus the changeset (every chunk must be
/// stored), and its hash-chain link; then every World attempt. Work is O(total
/// change x depth) plus each stale candidate tree; no full snapshot is held.
pub(crate) fn history_in(conn: &Connection) -> Result<Vec<WorldVersion>> {
    let rows = conn
        .prepare("SELECT number,id,tree,operation FROM versions ORDER BY number")?
        .query_map([], version_row)?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.is_empty() {
        return Err(Error::CorruptRepository("missing initial World".into()));
    }
    let orphans = conn
        .prepare("SELECT 1 FROM changes WHERE version NOT IN (SELECT number FROM versions)")?
        .exists([])?;
    if orphans {
        return Err(Error::CorruptRepository("orphan World change".into()));
    }
    let index = Index::committed(conn);
    let mut history: Vec<WorldVersion> = Vec::new();
    let mut view = tree::empty();
    for (index_number, row) in rows.into_iter().enumerate() {
        let version = decode_version(row)?;
        if version.number.get() != index_number as u64 {
            return Err(Error::CorruptRepository(
                "World history is not contiguous".into(),
            ));
        }
        let changes = changeset_in(conn, version.number)?;
        let root = match history.last() {
            None if changes.entries().is_empty() => index.trees.apply(tree::empty(), &changes)?,
            None => return Err(Error::CorruptRepository("invalid initial World".into())),
            Some(parent) => {
                match normalize(&index, parent.number, &changes) {
                    Ok(normalized) if normalized == changes => {}
                    Ok(_) | Err(Error::InvalidInput(_)) => {
                        return Err(Error::CorruptRepository(
                            "World changeset is not canonical against its parent".into(),
                        ));
                    }
                    Err(e) => return Err(e),
                }
                index.trees.apply(parent.tree, &changes)?
            }
        };
        if root != version.tree {
            return Err(Error::CorruptRepository(
                "World tree disagrees with its derivation".into(),
            ));
        }
        index.pin(version.number, root);
        index.trees.forget();
        if version.id != version_id(history.last().map(|v| v.id), root, &changes) {
            return Err(Error::CorruptRepository(
                "World version identity disagrees with its changeset".into(),
            ));
        }
        // The view must be the committed tree opened with this store's openings, and
        // every entry must agree with the version's policy.
        let from = history.last().map_or(tree::empty(), |parent| parent.tree);
        view = match open_in(conn, version.number, from, view, root, &changes, true) {
            Ok(view) => view,
            Err(Error::InvalidInput(why)) => return Err(Error::CorruptRepository(why)),
            Err(e) => return Err(e),
        };
        if view != view_in(conn, version.number)? {
            return Err(Error::CorruptRepository(
                "World view disagrees with its committed tree and openings".into(),
            ));
        }
        if let Some(op) = &version.operation {
            let attempt = attempt_in(conn, op)?
                .ok_or_else(|| Error::CorruptRepository("missing accepted attempt".into()))?;
            if !attempt.accepted
                || attempt.result != version.number
                || attempt.expected.get() != version.number.get() - 1
            {
                return Err(Error::CorruptRepository(
                    "version and operation disagree".into(),
                ));
            }
            if attempt
                .tree
                .is_some_and(|tree| tree != root && tree != view)
            {
                return Err(Error::CorruptRepository(
                    "accepted tree disagrees with derived World".into(),
                ));
            }
        } else if index_number != 0 {
            return Err(Error::CorruptRepository("invalid initial World".into()));
        }
        history.push(version);
    }
    let operations = conn
        .prepare("SELECT id FROM attempts ORDER BY id")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    for id in operations {
        let operation = decode_operation(&id)?;
        let attempt = attempt_in(conn, &operation)?
            .ok_or_else(|| Error::CorruptRepository("missing attempt".into()))?;
        match attempt.tree {
            // Accepted candidates equal a verified World root.
            Some(_) if attempt.accepted => {}
            Some(tree) => {
                for entry in Trees::new(Sql::read(conn).view()).entries(tree)?.values() {
                    validate_entry(conn, entry)?;
                }
            }
            // Layer publications record their candidate through the publication row.
            None if crate::publish::operation_exists_in(conn, &operation)? => {}
            None => {
                return Err(Error::CorruptRepository(
                    "World attempt has no candidate".into(),
                ));
            }
        }
        attempt.outcome(conn)?;
    }
    Ok(history)
}

struct Attempt {
    operation: OperationId,
    expected: VersionNumber,
    tree: Option<ObjectId>,
    accepted: bool,
    result: VersionNumber,
}

impl Attempt {
    fn outcome(&self, conn: &Connection) -> Result<AdvanceOutcome> {
        let actual = version_in(conn, self.result).map_err(|_| {
            Error::CorruptRepository("attempt refers to missing result version".into())
        })?;
        if self.accepted {
            if self.result.get() != self.expected.get() + 1
                || actual.operation.as_ref() != Some(&self.operation)
            {
                return Err(Error::CorruptRepository(
                    "accepted attempt disagrees with World".into(),
                ));
            }
            Ok(AdvanceOutcome::Accepted { version: actual })
        } else {
            if self.result <= self.expected {
                return Err(Error::CorruptRepository("invalid stale outcome".into()));
            }
            Ok(AdvanceOutcome::Stale {
                actual: self.result,
            })
        }
    }
}

fn attempt_in(conn: &Connection, operation: &OperationId) -> Result<Option<Attempt>> {
    let row = conn
        .prepare_cached("SELECT expected,tree,accepted,result FROM attempts WHERE id=?1")?
        .query_row([operation.as_str()], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .optional()?;
    row.map(|(expected, tree, accepted, result)| {
        if accepted != 0 && accepted != 1 {
            return Err(Error::CorruptRepository("invalid attempt outcome".into()));
        }
        Ok(Attempt {
            operation: operation.clone(),
            expected: VersionNumber::decode(expected)?,
            tree: tree.as_deref().map(decode_id).transpose()?,
            accepted: accepted == 1,
            result: VersionNumber::decode(result)?,
        })
    })
    .transpose()
}

#[cfg(test)]
thread_local! {
    /// Runs once after a Publish commits, before its reclaim, so a test can take the
    /// database lock at exactly that point.
    pub(crate) static BEFORE_RECLAIM: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn test_boundary(phase: &str) {
    use std::io::{Read, Write};
    if std::env::var("JAVELIN_TEST_BOUNDARY").as_deref() == Ok(phase) {
        println!("BOUNDARY {phase}");
        std::io::stdout().flush().unwrap();
        let mut byte = [0];
        std::io::stdin().read_exact(&mut byte).unwrap();
    }
}

/// Simulated power loss at a named point, for process-level recovery tests.
/// Debug builds only: `JAVELIN_FAILPOINT=<name>` exits with status 86 at that point,
/// without unwinding, dropping connections or finishing the operation. Release
/// builds compile this to nothing (docs/robustness.md).
#[cfg(debug_assertions)]
pub(crate) fn failpoint(name: &str) {
    const EXIT_STATUS: i32 = 86;
    if std::env::var_os("JAVELIN_FAILPOINT").is_some_and(|set| set == name) {
        std::process::exit(EXIT_STATUS);
    }
}

#[cfg(not(debug_assertions))]
pub(crate) fn failpoint(_: &str) {}

#[cfg(test)]
#[path = "../tests/support/process.rs"]
mod process_tests;
