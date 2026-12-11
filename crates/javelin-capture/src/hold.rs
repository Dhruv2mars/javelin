//! Holds (vcs.md section 7, "How a hold works"): a held save gets no log position. Its bytes
//! go to the Layer's local stash with a full flush, later ordinary saves proceed, and a release
//! appends it to the log at a new position. An ignore entry or removing the file settles it.
//!
//! The stash keeps `held/<content ID>` files and one record, `holds.json`, replaced whole and
//! flushed after the bytes it points to.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use javelin_model::{ContentId, ErrorCode, Mode, Position, RepoPath};
use javelin_os::{flush_dir, full_flush, write_atomic};
use serde::{Deserialize, Serialize};

use crate::{
    Error,
    secret::{Finding, Fingerprint},
    snapshot::Data,
    stat::Stat,
};

pub const HOLDS: &str = "holds.json";
const HELD: &str = "held";

/// One held save.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Hold {
    pub path: RepoPath,
    /// Why, sorted: any of `ambiguous_path_held`, `secret_suspected`, `bulk_add_suspected`,
    /// `large_file_held`.
    pub codes: Vec<ErrorCode>,
    pub content: ContentId,
    pub mode: Mode,
    pub size: u64,
    /// What the secret check found, for `secret_suspected`.
    #[serde(default)]
    pub findings: Vec<Finding>,
    /// When it was first held, nanoseconds since the epoch.
    pub since: i64,
    /// The file's stat when its bytes were taken, so a scan can skip it while unchanged.
    pub stat: Option<Stat>,
    pub trusted: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Record {
    holds: BTreeMap<RepoPath, Hold>,
    /// Codes released for a path or folder: later saves there are not held for them again.
    allowed: BTreeMap<RepoPath, BTreeSet<ErrorCode>>,
    /// Findings released in this Layer.
    fingerprints: BTreeSet<Fingerprint>,
    /// Released bytes, kept until a checkpoint at or past their position has flushed the log.
    released: Vec<(ContentId, Position)>,
}

/// The Layer's holds, loaded from its stash.
#[derive(Debug)]
pub struct Holds {
    stash: PathBuf,
    record: Record,
    changed: bool,
    /// Bytes written to the stash since the last save, to flush before the record.
    unflushed: Vec<PathBuf>,
}

impl Holds {
    pub fn load(stash: &Path) -> Result<Self, Error> {
        let record = match fs::read(stash.join(HOLDS)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| Error::Corrupt {
                what: stash.join(HOLDS).display().to_string(),
                why: error.to_string(),
            })?,
            Err(error) if error.kind() == ErrorKind::NotFound => Record::default(),
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            stash: stash.to_path_buf(),
            record,
            changed: false,
            unflushed: Vec::new(),
        })
    }

    /// Every hold, by path, for status.
    pub fn list(&self) -> impl Iterator<Item = &Hold> {
        self.record.holds.values()
    }

    pub fn len(&self) -> usize {
        self.record.holds.len()
    }

    pub fn is_empty(&self) -> bool {
        self.record.holds.is_empty()
    }

    pub fn get(&self, path: &RepoPath) -> Option<&Hold> {
        self.record.holds.get(path)
    }

    /// Holds at `target` and below it.
    pub fn under(&self, target: &RepoPath) -> Vec<Hold> {
        self.record
            .holds
            .values()
            .filter(|hold| target.contains(&hold.path))
            .cloned()
            .collect()
    }

    /// Where a held content's bytes live.
    pub fn bytes_path(&self, content: &ContentId) -> PathBuf {
        self.stash.join(HELD).join(content.to_string())
    }

    /// The held bytes, checked against their ID.
    pub fn read_bytes(&self, content: &ContentId) -> Result<Vec<u8>, Error> {
        let bytes = fs::read(self.bytes_path(content))?;
        content.verify(&bytes).map_err(|error| Error::Corrupt {
            what: self.bytes_path(content).display().to_string(),
            why: error.to_string(),
        })?;
        Ok(bytes)
    }

    /// True when a release allowed `code` at `path` or a folder above it.
    pub fn allowed(&self, path: &RepoPath, code: ErrorCode) -> bool {
        std::iter::once(path.clone())
            .chain(path.ancestors())
            .any(|at| {
                self.record
                    .allowed
                    .get(&at)
                    .is_some_and(|codes| codes.contains(&code))
            })
    }

    pub fn allows_fingerprint(&self, fingerprint: &Fingerprint) -> bool {
        self.record.fingerprints.contains(fingerprint)
    }

    /// Holds a save: its bytes go to the stash (flushed by [`Holds::save`]), then the record.
    pub(crate) fn hold(&mut self, hold: Hold, data: Data) -> io::Result<()> {
        let target = self.bytes_path(&hold.content);
        if fs::symlink_metadata(&target).is_err() {
            fs::create_dir_all(target.parent().unwrap_or(&self.stash))?;
            match data {
                Data::Bytes(bytes) => {
                    let temp = target.with_extension("tmp");
                    fs::write(&temp, bytes).map_err(|error| in_stash(error, "writing", &temp))?;
                    fs::rename(&temp, &target)
                        .map_err(|error| in_stash(error, "renaming into", &target))?;
                }
                Data::File(scratch) => {
                    let source = scratch.keep();
                    if let Err(error) = fs::rename(&source, &target) {
                        // Another volume: copy, then drop the scratch file.
                        if fs::copy(&source, &target).is_err() {
                            let _ = fs::remove_file(&source);
                            return Err(error);
                        }
                        let _ = fs::remove_file(&source);
                    }
                }
            }
            self.unflushed.push(target);
        }
        let since = self
            .record
            .holds
            .get(&hold.path)
            .map_or(hold.since, |old| old.since);
        self.record
            .holds
            .insert(hold.path.clone(), Hold { since, ..hold });
        self.changed = true;
        Ok(())
    }

    /// A newer stat for a held file whose content is unchanged.
    pub(crate) fn refresh(&mut self, path: &RepoPath, stat: Stat, trusted: bool) {
        if let Some(hold) = self.record.holds.get_mut(path) {
            hold.stat = Some(stat);
            hold.trusted = trusted;
            self.changed = true;
        }
    }

    /// Drops a hold without saving it (ignored now, removed, or superseded).
    pub(crate) fn settle(&mut self, path: &RepoPath) -> Option<Hold> {
        let hold = self.record.holds.remove(path)?;
        self.changed = true;
        Some(hold)
    }

    /// Marks a hold released at `position` and allows its codes at `target` from now on.
    pub(crate) fn released(&mut self, path: &RepoPath, target: &RepoPath, position: Position) {
        if let Some(hold) = self.record.holds.remove(path) {
            for code in &hold.codes {
                if *code == ErrorCode::SecretSuspected {
                    self.record
                        .fingerprints
                        .extend(hold.findings.iter().map(|f| f.fingerprint));
                } else {
                    self.record
                        .allowed
                        .entry(target.clone())
                        .or_default()
                        .insert(*code);
                }
            }
            self.record.released.push((hold.content, position));
            self.changed = true;
        }
    }

    /// Makes the stash durable: every new bytes file is flushed, then the folder, then the
    /// record that points to them is replaced and flushed.
    pub(crate) fn save(&mut self) -> io::Result<()> {
        if !self.unflushed.is_empty() {
            // fsync each, then one full flush: on macOS F_FULLFSYNC empties the whole drive
            // cache, so it covers the files fsync already handed to the drive.
            let last = self.unflushed.len() - 1;
            for (n, path) in self.unflushed.iter().enumerate() {
                let flushed = open_to_flush(path).and_then(|file| {
                    if n == last {
                        full_flush(&file)
                    } else {
                        file.sync_all()
                    }
                });
                flushed.map_err(|error| in_stash(error, "flushing", path))?;
            }
            let held = self.stash.join(HELD);
            flush_dir(&held).map_err(|error| in_stash(error, "flushing", &held))?;
            self.unflushed.clear();
        }
        if self.changed {
            fs::create_dir_all(&self.stash)?;
            let bytes = serde_json::to_vec(&self.record).map_err(io::Error::other)?;
            let record = self.stash.join(HOLDS);
            write_atomic(&record, &bytes, true)
                .map_err(|error| in_stash(error, "replacing", &record))?;
            self.changed = false;
        }
        Ok(())
    }

    /// After a checkpoint through `position`: forgets released bytes the log now holds durably
    /// and deletes stash files no hold needs (settled holds, leftovers of a crash).
    pub(crate) fn collect(&mut self, position: Position) -> io::Result<()> {
        let before = self.record.released.len();
        self.record.released.retain(|(_, at)| *at > position);
        self.changed |= self.record.released.len() != before;
        self.save()?;
        let needed: BTreeSet<String> = self
            .record
            .holds
            .values()
            .map(|hold| hold.content)
            .chain(self.record.released.iter().map(|(content, _)| *content))
            .map(|content| content.to_string())
            .collect();
        let entries = match fs::read_dir(self.stash.join(HELD)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            if !entry
                .file_name()
                .to_str()
                .is_some_and(|name| needed.contains(name))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
    }
}

/// Opens a stash file for a flush. Windows flushes only through a handle with write access
/// (FlushFileBuffers refuses a read-only one with "Access is denied"); Unix flushes any
/// descriptor, and a stashed clone may keep its source's read-only mode, so it is opened
/// read-only there.
fn open_to_flush(path: &Path) -> io::Result<File> {
    if cfg!(windows) {
        fs::OpenOptions::new().write(true).open(path)
    } else {
        File::open(path)
    }
}

/// Names the stash file and the step in an I/O error, so a failure says where it happened.
fn in_stash(error: io::Error, doing: &str, path: &Path) -> io::Error {
    io::Error::new(error.kind(), format!("{doing} {}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(path: &str, bytes: &[u8], code: ErrorCode) -> Hold {
        Hold {
            path: RepoPath::parse(path).unwrap(),
            codes: vec![code],
            content: ContentId::of(bytes),
            mode: Mode::File,
            size: bytes.len() as u64,
            findings: Vec::new(),
            since: 1,
            stat: None,
            trusted: false,
        }
    }

    #[test]
    fn held_bytes_and_records_survive_a_reload_and_are_collected_once_released() {
        let dir = tempfile::tempdir().unwrap();
        let mut holds = Holds::load(dir.path()).unwrap();
        holds
            .hold(
                hold("dist/a.js", b"aaa", ErrorCode::AmbiguousPathHeld),
                Data::Bytes(b"aaa".to_vec()),
            )
            .unwrap();
        holds.save().unwrap();
        drop(holds);
        let mut holds = Holds::load(dir.path()).unwrap();
        let a = RepoPath::parse("dist/a.js").unwrap();
        assert_eq!(holds.get(&a).unwrap().codes, [ErrorCode::AmbiguousPathHeld]);
        assert_eq!(holds.read_bytes(&ContentId::of(b"aaa")).unwrap(), b"aaa");
        let dist = RepoPath::parse("dist").unwrap();
        holds.released(&a, &dist, Position(7));
        assert!(holds.allowed(
            &RepoPath::parse("dist/b.js").unwrap(),
            ErrorCode::AmbiguousPathHeld
        ));
        assert!(!holds.allowed(
            &RepoPath::parse("dist/b.js").unwrap(),
            ErrorCode::LargeFileHeld
        ));
        // Not yet flushed through position 7: the bytes stay.
        holds.collect(Position(6)).unwrap();
        assert!(holds.read_bytes(&ContentId::of(b"aaa")).is_ok());
        holds.collect(Position(7)).unwrap();
        assert!(holds.read_bytes(&ContentId::of(b"aaa")).is_err());
    }

    #[test]
    fn a_corrupt_record_is_an_error_not_an_empty_stash() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(HOLDS), b"{nope").unwrap();
        assert!(matches!(
            Holds::load(dir.path()),
            Err(Error::Corrupt { .. })
        ));
    }
}
