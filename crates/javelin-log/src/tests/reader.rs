use javelin_model::Position;

use super::*;
use crate::{Append, Body, ContentRead, Data, LogReader, NewChunk, NewSave, store::seg_name};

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

#[test]
fn a_reader_never_sees_a_save_promise_a_chunk_its_view_lacks() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    let shared = bytes(1, 400);
    let id = javelin_model::ContentId::of(&shared);
    chunked(&mut log, "x", &[shared.clone(), bytes(2, 400)]).unwrap();
    for i in 0..8 {
        save(&mut log, &format!("f{i}"), &bytes(10 + i, 300)).unwrap();
    }
    // y names x's first chunk, held in an earlier segment, without writing it again.
    let y = log
        .append(Append::Save(NewSave {
            path: &path("y"),
            mode: javelin_model::Mode::File,
            content: id,
            data: Data::Chunks(&[NewChunk {
                id,
                len: 400,
                bytes: None,
            }]),
        }))
        .unwrap();
    for i in 0..8 {
        save(&mut log, &format!("g{i}"), &bytes(20 + i, 300)).unwrap();
    }
    checkpoint(&mut log).unwrap();
    let mut reader = reader(&sim);
    // The reader reads y, so it holds y's segment, and has not read x's.
    assert!(matches!(
        reader.record(y).unwrap().save().unwrap().body,
        Body::Chunks(_)
    ));

    // Both saves are superseded and acknowledged; reclaim drops their bytes and the chunk.
    chunked(&mut log, "x", &[bytes(3, 400)]).unwrap();
    save(&mut log, "y", b"new").unwrap();
    crate::uploaded::set(&*sim.disk(), &dir(), log.saved()).unwrap();
    let report = log.reclaim(&[]).unwrap();
    assert_eq!(report.saves_reclaimed, 2);
    assert!(log.read_chunk(&id).unwrap().is_none());

    // Whatever the reader sees of y, its content read agrees with its record.
    let record = reader.record(y).unwrap();
    match &record.save().unwrap().body {
        Body::Chunks(chunks) => {
            assert!(chunks[0].local);
            assert_eq!(reader.read_chunk(&id).unwrap(), Some(shared.clone()));
            assert_eq!(reader.read_content(y).unwrap(), ContentRead::Bytes(shared));
        }
        Body::Reclaimed { .. } => {
            assert!(matches!(
                reader.read_content(y).unwrap(),
                ContentRead::NotLocal { .. }
            ));
        }
        body => panic!("{body:?}"),
    }
    let check = reader.verify().unwrap();
    assert!(check.is_clean(), "{:?}", check.problems);
}
