use javelin_model::Position;

use super::*;
use crate::{ContentRead, LogReader, store::seg_name};

fn reader(sim: &Sim) -> LogReader {
    LogReader::open_on(sim.disk(), &dir()).unwrap()
}

fn read_all(reader: &mut LogReader) -> Vec<(Position, Record)> {
    reader.records(Position(1)).map(Result::unwrap).collect()
}

#[test]
fn a_reader_never_writes_even_with_a_torn_tail() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..30 {
        save(&mut log, &format!("f{}", i % 4), &bytes(i, 200)).unwrap();
    }
    chunked(&mut log, "big", &[bytes(50, 500), bytes(51, 500)]).unwrap();
    checkpoint(&mut log).unwrap();
    let records = all(&mut log);
    drop(log);
    // A writer died mid-append: half a frame at the end of the open segment.
    let last = segment_files(&sim).pop().unwrap();
    let mut torn = sim.read_file(&last).unwrap();
    let frame = Record::Delete { path: path("x") }
        .encode(Position(records.len() as u64 + 1))
        .unwrap();
    torn.extend_from_slice(&frame[..frame.len() / 2]);
    sim.put_file(&last, &torn);

    let before = (sim.snapshot(), sim.mutations());
    let mut reader = reader(&sim);
    assert_eq!(read_all(&mut reader), records);
    let tail = records.last().unwrap().0;
    assert_eq!(reader.positions().unwrap().saved, tail);
    reader.raw_frames(Position(1)..=tail, usize::MAX).unwrap();
    reader.state().unwrap();
    assert!(matches!(
        reader.read_content(Position(30)).unwrap(),
        ContentRead::Bytes(_)
    ));
    assert!(reader.read_content(Position(31)).is_ok());
    reader.verify().unwrap();
    reader.refresh().unwrap();
    assert_eq!(read_all(&mut reader), records);
    assert_eq!(
        crate::reader::LogReader::open_on(sim.disk(), &dir())
            .unwrap()
            .saved(),
        tail
    );
    assert_eq!((sim.snapshot(), sim.mutations()), before);

    // When the write completes, a refresh sees it.
    torn.truncate(torn.len() - frame.len() / 2);
    torn.extend_from_slice(&frame);
    sim.put_file(&last, &torn);
    reader.refresh().unwrap();
    assert_eq!(reader.saved(), tail.next());
    assert_eq!(
        reader.record(tail.next()).unwrap(),
        Record::Delete { path: path("x") }
    );
}

#[test]
fn a_reader_follows_a_live_writer_across_segments() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    save(&mut log, "a", b"first").unwrap();
    let mut reader = reader(&sim);
    for i in 0..80 {
        save(&mut log, &format!("f{}", i % 5), &bytes(i, 120)).unwrap();
        if i % 13 == 0 {
            checkpoint(&mut log).unwrap();
        }
        if i % 7 == 0 {
            reader.refresh().unwrap();
            assert_eq!(reader.saved(), log.saved());
            assert_eq!(reader.positions().unwrap().checkpointed, log.checkpointed());
        }
    }
    reader.refresh().unwrap();
    assert_eq!(read_all(&mut reader), all(&mut log));
    assert!(segment_files(&sim).len() > 4);
}

#[test]
fn a_reader_keeps_reading_whole_records_across_a_reclaim() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..40 {
        save(&mut log, ["a", "b"][i % 2], &bytes(i as u64, 300)).unwrap();
    }
    checkpoint(&mut log).unwrap();
    let before = all(&mut log);
    let mut early = reader(&sim);
    assert_eq!(read_all(&mut early), before);
    let mut late = reader(&sim);
    // The late reader has read nothing yet, so it opens whichever file is in place.

    crate::uploaded::set(&*sim.disk(), &dir(), log.saved()).unwrap();
    let report = log.reclaim(&[]).unwrap();
    assert_eq!(report.saves_reclaimed, 38);
    assert!(report.bytes_after * 2 < report.bytes_before);

    for reader in [&mut early, &mut late] {
        let records = read_all(reader);
        assert_eq!(records.len(), before.len());
        for ((p, a), (q, b)) in records.iter().zip(&before) {
            assert_eq!(p, q);
            assert!(same(a, b));
        }
        assert!(matches!(
            reader.read_content(Position(40)).unwrap(),
            ContentRead::Bytes(_)
        ));
        reader.refresh().unwrap();
        assert_eq!(read_all(reader).len(), before.len());
        assert_eq!(reader.positions().unwrap().uploaded, log.saved());
    }
    // The early reader's old handles still read the bytes it saw before.
    assert!(matches!(
        early.read_content(Position(1)).unwrap(),
        ContentRead::Bytes(_)
    ));
    let mut fresh = reader(&sim);
    assert!(matches!(
        fresh.read_content(Position(1)).unwrap(),
        ContentRead::NotLocal { .. }
    ));
    let _ = seg_name(Position(1), 0);
}
