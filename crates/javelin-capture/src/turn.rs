//! Open turns (vcs.md section 7, "Hooks"): a turn counts as open only while its session's
//! process, ID plus start time, is alive. A crashed session never pins a Layer, because a
//! record whose process is gone (or is from an earlier boot) is not an open turn.

use std::{
    fs,
    io::{self, ErrorKind},
    path::{Path, PathBuf},
};

use javelin_os::{ProcessRef, boot_id, write_atomic};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::stat::now_ns;

const TURNS: &str = "turns";

#[derive(Serialize, Deserialize)]
struct Record {
    session: String,
    pid: u32,
    start: u64,
    boot: String,
    opened: i64,
}

/// One open turn.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Turn {
    pub session: String,
    pub process: ProcessRef,
    /// When it opened, nanoseconds since the epoch.
    pub opened: i64,
}

fn record_path(control: &Path, session: &str) -> PathBuf {
    let name: String = Sha256::digest(session.as_bytes())[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    control.join(TURNS).join(format!("{name}.json"))
}

/// Records that `session`'s turn is open, owned by `process` (the agent session's process).
pub fn open_turn(control: &Path, session: &str, process: ProcessRef) -> io::Result<()> {
    let path = record_path(control, session);
    fs::create_dir_all(path.parent().unwrap_or(control))?;
    let record = Record {
        session: session.to_owned(),
        pid: process.pid,
        start: process.start,
        boot: boot_id().unwrap_or_default(),
        opened: now_ns(),
    };
    // A power loss ends every process, so the record needs no flush.
    write_atomic(
        &path,
        &serde_json::to_vec(&record).map_err(io::Error::other)?,
        false,
    )
}

/// The turn ended.
pub fn close_turn(control: &Path, session: &str) -> io::Result<()> {
    match fs::remove_file(record_path(control, session)) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Turns whose process is alive. Records of dead processes are removed on the way.
pub fn open_turns(control: &Path) -> io::Result<Vec<Turn>> {
    let entries = match fs::read_dir(control.join(TURNS)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let boot = boot_id().ok();
    let mut turns = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(bytes) = fs::read(entry.path()) else {
            continue;
        };
        let Ok(record) = serde_json::from_slice::<Record>(&bytes) else {
            // A partial record can't come from write_atomic; whatever this is, it's no turn.
            continue;
        };
        let process = ProcessRef {
            pid: record.pid,
            start: record.start,
        };
        let same_boot = boot
            .as_deref()
            .is_none_or(|boot| record.boot.is_empty() || boot == record.boot);
        if same_boot && process.is_alive() {
            turns.push(Turn {
                session: record.session,
                process,
                opened: record.opened,
            });
        } else {
            let _ = fs::remove_file(entry.path());
        }
    }
    turns.sort_by(|a, b| a.session.cmp(&b.session));
    Ok(turns)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_turn_is_open_only_while_its_process_lives() {
        let dir = tempfile::tempdir().unwrap();
        let me = ProcessRef::current().unwrap();
        open_turn(dir.path(), "main", me).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_ref = ProcessRef::of(child.id()).unwrap().unwrap();
        open_turn(dir.path(), "subagent", child_ref).unwrap();
        let sessions = |dir: &Path| -> Vec<String> {
            open_turns(dir)
                .unwrap()
                .into_iter()
                .map(|turn| turn.session)
                .collect()
        };
        assert_eq!(sessions(dir.path()), ["main", "subagent"]);
        // The subagent's session crashes: its turn no longer counts.
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(sessions(dir.path()), ["main"]);
        close_turn(dir.path(), "main").unwrap();
        assert!(sessions(dir.path()).is_empty());
        // A reused process ID with another start time is not the session's process.
        open_turn(
            dir.path(),
            "reused",
            ProcessRef {
                pid: me.pid,
                start: me.start + 1,
            },
        )
        .unwrap();
        assert!(sessions(dir.path()).is_empty());
    }
}
