//! The log on the real filesystem.

use javelin_log::{
    Append, ContentRead, Data, Error, Log, LogReader, NewSave, Options, StateHash, positions,
    set_uploaded, uploaded,
};
use javelin_model::{ContentId, Mode, Position, RepoPath};

fn save(log: &mut Log, path: &str, bytes: &[u8]) -> Position {
    log.append(Append::Save(NewSave {
        path: &RepoPath::parse(path).unwrap(),
        mode: Mode::File,
        content: ContentId::of(bytes),
        data: Data::Inline(bytes),
    }))
    .unwrap()
}

fn bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

#[test]
fn a_writer_and_a_reader_share_a_log_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let log_dir = dir.path().join("layer/log");
    let (mut log, report) = Log::open(&log_dir).unwrap();
    assert!(report.cut.is_none());
    assert!(matches!(Log::open(&log_dir), Err(Error::Busy(_))));
    let mut reader = LogReader::open(&log_dir).unwrap();
    for i in 0..50 {
        save(&mut log, &format!("src/f{}", i % 6), &bytes(i, 3000));
    }
    let checkpoint = log.checkpoint(true, StateHash([4; 32])).unwrap();
    reader.refresh().unwrap();
    assert_eq!(reader.saved(), checkpoint);
    assert_eq!(reader.positions().unwrap().checkpointed, checkpoint);
    assert_eq!(set_uploaded(&log_dir, Position(20)).unwrap(), Position(20));
    assert_eq!(set_uploaded(&log_dir, Position(10)).unwrap(), Position(20));
    assert_eq!(uploaded(&log_dir).unwrap(), Position(20));
    let status = positions(&log_dir).unwrap();
    assert_eq!(
        (status.saved, status.checkpointed, status.uploaded),
        (checkpoint, checkpoint, Position(20))
    );
    assert_eq!(
        reader.read_content(Position(50)).unwrap(),
        ContentRead::Bytes(bytes(49, 3000))
    );
    drop(log);
    let (mut log, report) = Log::open(&log_dir).unwrap();
    assert!(report.cut.is_none());
    assert_eq!(log.saved(), checkpoint);
    assert!(log.verify().unwrap().is_clean());
}

/// Reclaim's rewrite, flush and rename on a real filesystem. The 1,000-edit case runs on the
/// simulated disk, where it costs no physical writes.
#[test]
fn reclaim_rewrites_segments_on_disk_to_about_one_payload() {
    let dir = tempfile::tempdir().unwrap();
    let options = Options {
        segment_bytes: 2 << 20,
    };
    let (mut log, _) = Log::open_with(dir.path(), options).unwrap();
    let size = 100 << 10;
    let mut last = Vec::new();
    for i in 0..40 {
        last = bytes(i, size);
        save(&mut log, "assets/model.bin", &last);
    }
    let mut reader = LogReader::open(dir.path()).unwrap();
    set_uploaded(dir.path(), log.saved()).unwrap();
    let report = log.reclaim(&[]).unwrap();
    assert_eq!(report.saves_reclaimed, 39);
    assert!(report.segments_rewritten >= 2);
    assert!(report.bytes_before > 40 * size as u64);
    assert!(report.bytes_after < 2 * size as u64, "{report:?}");
    // A reader opened before the reclaim still reads every record.
    assert_eq!(
        reader.records(Position(1)).filter(Result::is_ok).count(),
        40
    );
    reader.refresh().unwrap();
    assert_eq!(
        reader.records(Position(1)).filter(Result::is_ok).count(),
        40
    );
    assert_eq!(log.disk_bytes().unwrap(), report.bytes_after);
    let current = log.state().unwrap().paths.values().next().cloned();
    let Some(javelin_log::PathState::Saved { saved_at, .. }) = current else {
        panic!("{current:?}")
    };
    assert_eq!(
        log.read_content(saved_at).unwrap(),
        ContentRead::Bytes(last)
    );
    assert_eq!(log.records(Position(1)).count(), 40);
    assert!(log.verify().unwrap().is_clean());
}
