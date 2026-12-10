//! A real kill: a child process appends in a loop and prints each position its append
//! returned; the parent kills it (SIGKILL on Unix) at varied points, reopens the log and finds
//! every printed position intact.

use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Stdio},
};

use javelin_log::{Append, ContentRead, Data, Log, NewSave, Options, Record, StateHash};
use javelin_model::{ContentId, Mode, Position, RepoPath};

const CHILD: &str = "JAVELIN_LOG_KILL_CHILD";

/// What the child writes at each position, so the parent can check it without being told.
fn expected(position: Position) -> Option<(RepoPath, Vec<u8>)> {
    let n = position.get();
    if n.is_multiple_of(25) {
        return None;
    }
    let path = RepoPath::parse(&format!("dir/file{}", n % 17)).unwrap();
    let len = (n * 7919 % 70_000) as usize + 1;
    let bytes = (0..len).map(|i| (n as usize * 31 + i * 7) as u8).collect();
    Some((path, bytes))
}

fn options() -> Options {
    // Small segments, so kills also land around segment roll-overs.
    Options {
        segment_bytes: 512 << 10,
    }
}

/// The child half of the kill test: with the variable set, it appends until it is killed.
/// Run as an ordinary test it returns at once.
#[test]
fn child_process_for_the_kill_test() {
    let Some(dir) = std::env::var_os(CHILD) else {
        return;
    };
    let (mut log, _) = Log::open_with(&dir, options()).unwrap();
    loop {
        let next = log.saved().next();
        let position = match expected(next) {
            Some((path, bytes)) => log
                .append(Append::Save(NewSave {
                    path: &path,
                    mode: Mode::File,
                    content: ContentId::of(&bytes),
                    data: Data::Inline(&bytes),
                }))
                .unwrap(),
            None => log.checkpoint(true, StateHash([1; 32])).unwrap(),
        };
        assert_eq!(position, next);
        println!("pos {position}");
    }
}

/// Starts the child, kills it after it has printed `after` positions, and returns every
/// position it printed in full.
fn run_and_kill(dir: &Path, after: usize) -> Vec<Position> {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "child_process_for_the_kill_test",
            "--exact",
            "--nocapture",
            "--test-threads",
            "1",
        ])
        .env(CHILD, dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut printed = Vec::new();
    let mut line = Vec::new();
    let mut killed = false;
    loop {
        line.clear();
        if out.read_until(b'\n', &mut line).unwrap() == 0 {
            break;
        }
        // A line cut off by the kill is not a returned append.
        if line.last() != Some(&b'\n') {
            break;
        }
        if let Some(position) = std::str::from_utf8(&line)
            .unwrap()
            .trim()
            .strip_prefix("pos ")
        {
            printed.push(Position(position.parse().unwrap()));
        }
        if printed.len() >= after && !killed {
            child.kill().unwrap();
            killed = true;
        }
    }
    let status = child.wait().unwrap();
    assert!(
        killed && !status.success(),
        "the child ended on its own: {status}"
    );
    printed
}

#[test]
fn a_killed_writer_loses_no_returned_append() {
    let dir = tempfile::tempdir().unwrap();
    let mut all = Vec::new();
    for after in [1, 40, 7, 150, 3, 300] {
        let printed = run_and_kill(dir.path(), after);
        assert!(printed.len() >= after);
        all.extend(printed);
        let (mut log, _) = Log::open_with(dir.path(), options()).unwrap();
        assert!(log.saved() >= *all.last().unwrap());
        for &position in &all {
            match (expected(position), log.record(position).unwrap()) {
                (Some((path, bytes)), Record::Save(save)) => {
                    assert_eq!(save.path, path, "{position}");
                    assert_eq!(
                        log.read_content(position).unwrap(),
                        ContentRead::Bytes(bytes),
                        "{position}"
                    );
                }
                (None, Record::Checkpoint(_)) => {}
                (want, got) => panic!("{position}: expected {want:?}, found {got:?}"),
            }
        }
        let report = log.verify().unwrap();
        assert!(report.is_clean(), "{:?}", report.problems);
    }
    assert!(all.len() > 500);
}
