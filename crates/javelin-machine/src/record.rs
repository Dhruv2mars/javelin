use std::{fs, io, path::Path};

use javelin_model::{LayerId, RepoPath};
use javelin_os::ProcessRef;
use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// What a Layer materializes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Scope {
    /// Every path of the base: a clone of the whole base copy.
    Full,
    /// Only these path prefixes. Reconcile infers deletions only inside them.
    Sparse { prefixes: Vec<RepoPath> },
}

/// Where a Layer is in its life.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerState {
    /// Registered and charged; its folder is being cloned.
    Materializing,
    /// Its folder exists and is complete.
    Live,
    /// Registered only: nothing is materialized until first use.
    Lazy,
    /// Its folder is a stub; base plus log rebuild it on reopen.
    Hibernated,
    /// Its folder is being rebuilt after an unclean stop.
    Recovering,
}

/// One process, named so a reused process ID can't pass for it, plus the boot it ran in.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Owner {
    pub pid: u32,
    pub start: u64,
    pub boot: String,
}

impl Owner {
    pub fn current() -> Result<Self> {
        let me = ProcessRef::current()?;
        Ok(Self {
            pid: me.pid,
            start: me.start,
            boot: current_boot(),
        })
    }

    /// True while this exact process runs in this boot. Unknown counts as alive, so nothing
    /// is reclaimed from an owner without proof that it is gone.
    pub fn is_alive(&self) -> bool {
        let boot = current_boot();
        if !boot.is_empty() && !self.boot.is_empty() && boot != self.boot {
            return false;
        }
        ProcessRef {
            pid: self.pid,
            start: self.start,
        }
        .is_alive()
    }
}

/// The boot ID, or empty where the platform has none (then boots never differ).
pub(crate) fn current_boot() -> String {
    javelin_os::boot_id().unwrap_or_default()
}

/// The Layer record (vcs.md section 4, "Per Layer"), written whole and durably.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LayerRecord {
    pub format: u32,
    pub id: LayerId,
    /// The base version the Layer's folder was cloned from (and its log starts at).
    pub base: u64,
    pub scope: Scope,
    /// The dependency key the Layer links, if any (section 5).
    pub dependency_key: Option<String>,
    pub state: LayerState,
    /// Folder entries charged to the Layer for its materialized scope.
    pub entries: u64,
    /// The process that created the Layer. Recovery finishes a materializing Layer only
    /// once its creator is gone, so a live creator is never raced.
    pub creator: Owner,
    /// Milliseconds since the epoch.
    pub created_ms: u64,
}

impl LayerRecord {
    pub const FORMAT: u32 = 1;

    pub fn read(path: &Path) -> Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let record: Self = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Corrupt(format!("Layer record {}: {e}", path.display())))?;
        if record.format != Self::FORMAT {
            return Err(Error::Unsupported(format!(
                "Layer record format {} at {}",
                record.format,
                path.display()
            )));
        }
        Ok(Some(record))
    }

    /// Replaces the record whole and flushes it: after this returns it survives power loss.
    pub fn write(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        javelin_os::write_atomic(path, &bytes, true)?;
        Ok(())
    }

    /// Writes a new Layer's first record whole and makes it survive power loss together
    /// with the folders leading to it, which are new too (the Layer's folder; `folders`
    /// names the ones above it). Each step is a plain fsync, and one full flush at the end
    /// empties the drive's cache for all of them: on macOS a full flush is the expensive
    /// part, and the create path pays it once.
    pub fn write_new(&self, path: &Path, folders: &[&Path]) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        #[cfg(unix)]
        {
            use std::{io::Write, os::fd::AsRawFd};
            let fsync = |file: &fs::File| {
                // SAFETY: the descriptor is open for the call.
                if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            };
            let temp = path.with_extension(format!("json.new.{}", std::process::id()));
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            file.write_all(&bytes)?;
            fsync(&file)?;
            drop(file);
            fs::rename(&temp, path)?;
            let parent = path.parent().unwrap_or(Path::new("."));
            let mut last = fs::File::open(parent)?;
            fsync(&last)?;
            for folder in folders {
                last = fs::File::open(folder)?;
                fsync(&last)?;
            }
            javelin_os::full_flush(&last)?;
        }
        #[cfg(not(unix))]
        {
            let _ = folders;
            javelin_os::write_atomic(path, &bytes, true)?;
        }
        Ok(())
    }

    /// Replaces the record whole without flushing. Only for a change that recovery redoes
    /// if a power loss drops it: materializing to live once the folder is in place (a
    /// materializing record whose folder exists is marked live again).
    pub fn write_unflushed(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        javelin_os::write_atomic(path, &bytes, false)?;
        Ok(())
    }
}

/// The intent record of a create in progress. While it exists and its owner is alive, the
/// half-made Layer is that owner's; once the owner is gone, recovery finishes or removes it.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CreateIntent {
    pub layer: LayerId,
    pub owner: Owner,
    /// The spare clone this create is claiming, so recovery can move its charge.
    pub spare: Option<String>,
}

impl CreateIntent {
    pub fn read(path: &Path) -> Result<Option<Self>> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| Error::Corrupt(format!("create intent {}: {e}", path.display()))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Written whole but not flushed. A kill keeps it (the OS holds the bytes); a power loss
    /// may drop it, and then a Layer folder with no record and no intent is half-made and
    /// recovery removes it anyway, so a flush here would buy nothing for its cost on the
    /// create path.
    pub fn write(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        javelin_os::write_atomic(path, &bytes, false)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_whole_and_damage_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer.json");
        assert_eq!(LayerRecord::read(&path).unwrap(), None);
        let record = LayerRecord {
            format: LayerRecord::FORMAT,
            id: LayerId::generate().unwrap(),
            base: 4,
            scope: Scope::Sparse {
                prefixes: vec![RepoPath::parse("src").unwrap()],
            },
            dependency_key: Some("k".into()),
            state: LayerState::Materializing,
            entries: 12,
            creator: Owner::current().unwrap(),
            created_ms: 1,
        };
        record.write(&path).unwrap();
        assert_eq!(LayerRecord::read(&path).unwrap(), Some(record));
        fs::write(&path, b"{\"format\":1,").unwrap();
        assert!(matches!(LayerRecord::read(&path), Err(Error::Corrupt(_))));
    }

    #[test]
    fn this_process_is_a_live_owner_and_another_boot_is_not() {
        let me = Owner::current().unwrap();
        assert!(me.is_alive());
        #[cfg(unix)]
        {
            let earlier = Owner {
                boot: format!("{}-earlier", me.boot),
                ..me.clone()
            };
            assert!(!earlier.is_alive());
        }
    }
}
