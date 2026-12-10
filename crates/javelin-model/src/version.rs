//! Version records and the version hash (vcs.md section 2, "World and versions").
//!
//! The World is an ordered line of versions. Before the first record the World is version 0:
//! empty, with the empty root and no record. Record 1 has no previous hash; every later record
//! names its predecessor's hash and number + 1.
//!
//! The hash covers exactly the previous hash, the number, the publisher, the source Layer, the
//! action ID, the change list with its content hashes and the session-record hashes. It does
//! not cover the root tree, which is derived from the previous root plus the change list and
//! may be built after ordering, nor the check status, which CI fills in later. So a version is
//! valid the moment it is ordered, and a node that rewrites history is caught.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    ActionId, Error, LayerId, NodeId, Result, SessionRecordId, VersionHash,
    change::ChangeList,
    store::NodeStore,
    tree::Tree,
    wire::{Reader, Writer},
};

const DOMAIN: &[u8] = b"javelin-version\0";
const HASH_DOMAIN: &[u8] = b"javelin-version-hash\0";
const FORMAT: u8 = 1;
/// Longest publisher name in bytes.
pub const MAX_PUBLISHER: usize = 255;

/// Who published a version: the principal the node authenticated, as text. The model only
/// checks that it is short, non-empty and free of control characters.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(transparent)]
pub struct Publisher(String);

impl Publisher {
    pub fn parse(value: &str) -> Result<Self> {
        if value.is_empty() || value.len() > MAX_PUBLISHER || value.chars().any(char::is_control) {
            return Err(Error::Invalid(format!(
                "a publisher is 1 to {MAX_PUBLISHER} bytes of text without control characters"
            )));
        }
        Ok(Self(value.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Publisher {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        Self::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

/// The check-status field: reserved until CI is designed (section 15), so it holds nothing.
/// It is encoded as one zero byte; any other byte is refused until a format defines it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    #[default]
    Empty,
}

/// One version of the World. Fields are private so every record holds the chain invariants:
/// a number from 1, a previous hash exactly when the number is above 1, and session records
/// as a sorted set.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct VersionRecord {
    number: u64,
    root: Option<NodeId>,
    previous: Option<VersionHash>,
    layer: LayerId,
    publisher: Publisher,
    sessions: Vec<SessionRecordId>,
    changes: ChangeList,
    action: ActionId,
    check_status: CheckStatus,
}

/// The fields a new record is made from.
#[derive(Clone, Debug)]
pub struct NewVersion {
    pub number: u64,
    pub previous: Option<VersionHash>,
    pub layer: LayerId,
    pub publisher: Publisher,
    /// In any order; repeats are dropped, since a record links each session once.
    pub sessions: Vec<SessionRecordId>,
    pub changes: ChangeList,
    pub action: ActionId,
}

impl VersionRecord {
    /// A record with no root built yet and an empty check status.
    pub fn new(fields: NewVersion) -> Result<Self> {
        check_chain(fields.number, fields.previous.is_some())?;
        let mut sessions = fields.sessions;
        sessions.sort();
        sessions.dedup();
        Ok(Self {
            number: fields.number,
            root: None,
            previous: fields.previous,
            layer: fields.layer,
            publisher: fields.publisher,
            sessions,
            changes: fields.changes,
            action: fields.action,
            check_status: CheckStatus::Empty,
        })
    }

    pub fn number(&self) -> u64 {
        self.number
    }
    pub fn root(&self) -> Option<NodeId> {
        self.root
    }
    pub fn previous(&self) -> Option<VersionHash> {
        self.previous
    }
    pub fn layer(&self) -> LayerId {
        self.layer
    }
    pub fn publisher(&self) -> &Publisher {
        &self.publisher
    }
    pub fn sessions(&self) -> &[SessionRecordId] {
        &self.sessions
    }
    pub fn changes(&self) -> &ChangeList {
        &self.changes
    }
    pub fn action(&self) -> ActionId {
        self.action
    }
    pub fn check_status(&self) -> CheckStatus {
        self.check_status
    }

    /// Records the root tree once it is built. The hash does not change.
    pub fn set_root(&mut self, root: NodeId) {
        self.root = Some(root);
    }

    /// The covered fields in their canonical order. Both the hash and the record encoding
    /// start with exactly these bytes.
    fn write_covered(&self, w: &mut Writer) {
        w.u64(self.number);
        match &self.previous {
            None => w.u8(0),
            Some(hash) => {
                w.u8(1);
                w.bytes(hash.as_bytes());
            }
        }
        // A publisher is at most 255 bytes.
        w.u8(self.publisher.0.len() as u8);
        w.bytes(self.publisher.0.as_bytes());
        w.bytes(self.layer.as_bytes());
        w.bytes(self.action.as_bytes());
        w.u32(self.sessions.len() as u32);
        for session in &self.sessions {
            w.bytes(session.as_bytes());
        }
        self.changes.write_body(w);
    }

    /// The version hash: SHA-256 of `javelin-version-hash\0`, the format byte and the
    /// covered fields.
    pub fn hash(&self) -> VersionHash {
        let mut w = Writer::default();
        self.write_covered(&mut w);
        let digest = Sha256::new()
            .chain_update(HASH_DOMAIN)
            .chain_update([FORMAT])
            .chain_update(w.finish())
            .finalize();
        VersionHash::from_bytes(digest.into())
    }

    /// Canonical bytes: `javelin-version\0`, the format byte, the covered fields, then the
    /// root (a presence byte and the ID) and the check status (one zero byte).
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.bytes(DOMAIN);
        w.u8(FORMAT);
        self.write_covered(&mut w);
        match &self.root {
            None => w.u8(0),
            Some(root) => {
                w.u8(1);
                w.bytes(root.as_bytes());
            }
        }
        w.u8(0);
        w.finish()
    }

    /// Reads `encode` output and refuses any other bytes: a wrong tag or format, a flag other
    /// than 0 or 1, a previous hash that does not match the number, an invalid publisher,
    /// unsorted or repeated sessions, a non-canonical change list, an unknown check status, or
    /// trailing bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut r = Reader::new(bytes, "version record");
        r.expect(DOMAIN)?;
        if r.u8()? != FORMAT {
            return Err(r.bad("unknown format"));
        }
        let number = r.u64()?;
        let previous = r
            .flag()?
            .then(|| r.array().map(VersionHash::from_bytes))
            .transpose()?;
        check_chain(number, previous.is_some())?;
        let len = r.u8()? as usize;
        let publisher = Publisher::parse(r.str(len)?)?;
        let layer = LayerId::from_bytes(r.array()?);
        let action = ActionId::from_bytes(r.array()?);
        let count = r.u32()? as usize;
        if count > r.remaining() / 32 {
            return Err(r.bad("session count exceeds the bytes"));
        }
        let mut sessions = Vec::with_capacity(count);
        for _ in 0..count {
            sessions.push(SessionRecordId::from_bytes(r.array()?));
        }
        if sessions.windows(2).any(|w| w[0] >= w[1]) {
            return Err(r.bad("session records are not sorted and unique"));
        }
        let changes = ChangeList::read_body(&mut r)?;
        let root = r
            .flag()?
            .then(|| r.array().map(NodeId::from_bytes))
            .transpose()?;
        if r.u8()? != 0 {
            return Err(r.bad("unknown check status"));
        }
        r.end()?;
        Ok(Self {
            number,
            root,
            previous,
            layer,
            publisher,
            sessions,
            changes,
            action,
            check_status: CheckStatus::Empty,
        })
    }

    /// Checks this record against its predecessor's number and hash; None means this is the
    /// first record.
    pub fn verify_follows(&self, previous: Option<(u64, VersionHash)>) -> Result<()> {
        let expected = match previous {
            None => Some((1, None)),
            // A predecessor at u64::MAX has no successor.
            Some((number, hash)) => number.checked_add(1).map(|next| (next, Some(hash))),
        };
        if expected != Some((self.number, self.previous)) {
            return Err(Error::Corrupt(format!(
                "version {} does not follow {}",
                self.number,
                match previous {
                    None => "the empty World".to_owned(),
                    Some((number, hash)) => format!("version {number} ({hash})"),
                }
            )));
        }
        Ok(())
    }

    /// Derives this version's root from the previous version's root plus the change list
    /// (the empty root before version 1), and checks it against the stated root, if one is
    /// set. Returns the derived root. The derived nodes are written to the store.
    pub fn verify_root<S: NodeStore + ?Sized>(
        &self,
        tree: &Tree<'_, S>,
        previous_root: NodeId,
    ) -> Result<NodeId> {
        let derived = tree.apply(previous_root, &self.changes)?;
        if let Some(stated) = self.root
            && stated != derived
        {
            return Err(Error::Corrupt(format!(
                "version {} states root {stated}, but its changes derive {derived}",
                self.number
            )));
        }
        Ok(derived)
    }
}

/// Checks a chain of records in order, starting after `start` (None: from version 1). Returns
/// the last record's number and hash, or `start` for an empty chain.
pub fn verify_chain<'a>(
    records: impl IntoIterator<Item = &'a VersionRecord>,
    start: Option<(u64, VersionHash)>,
) -> Result<Option<(u64, VersionHash)>> {
    let mut tip = start;
    for record in records {
        record.verify_follows(tip)?;
        tip = Some((record.number, record.hash()));
    }
    Ok(tip)
}

fn check_chain(number: u64, has_previous: bool) -> Result<()> {
    if number == 0 {
        return Err(Error::Invalid(
            "version numbers start at 1; version 0 is the empty World".into(),
        ));
    }
    if (number == 1) == has_previous {
        return Err(Error::Invalid(format!(
            "version {number} {} a previous hash",
            if has_previous { "cannot have" } else { "needs" }
        )));
    }
    Ok(())
}
