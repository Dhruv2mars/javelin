//! What survives a crash: checkpoints count only once flushed, reclaim never relies on what
//! power loss can take, and the uploaded position never runs past what survived.

use javelin_model::Position;

use super::*;
use crate::{
    Error, LogReader,
    sim::{Call, Loss},
    store::seg_name,
};

fn set_uploaded(sim: &Sim, position: Position) -> Position {
    crate::uploaded::set(&*sim.disk(), &dir(), position).unwrap()
}

fn reader(sim: &Sim) -> Result<LogReader> {
    LogReader::open_on(sim.disk(), &dir())
}

#[test]
fn a_checkpoint_counts_only_once_its_flush_returned() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    save(&mut log, "a", b"one").unwrap();
    let first = checkpoint(&mut log).unwrap();
    save(&mut log, "b", b"two").unwrap();
    // The writer dies inside the checkpoint's flush: the frame is written, never flushed.
    sim.crash_on(Call::FullFlush);
    assert!(checkpoint(&mut log).is_err());
    drop(log);
    sim.restart_after_kill();
    let unflushed = Position(4);

    // A reader sees the record, but not as checkpointed; nor does the next writer.
    let positions = reader(&sim).unwrap().positions().unwrap();
    assert_eq!(
        (positions.saved, positions.checkpointed),
        (unflushed, first)
    );
    let (log, _) = open(&sim, Options::default());
    assert_eq!((log.saved(), log.checkpointed()), (unflushed, first));
    assert_eq!(log.positions().unwrap().checkpointed, first);
    drop(log);
    // Rightly: power loss now takes it.
    sim.restart_after_power_loss(Loss::Drop);
    let (mut log, _) = open(&sim, Options::default());
    assert_eq!(log.saved(), first);

    // Once a later flush covers it, it counts.
    save(&mut log, "b", b"two").unwrap();
    sim.crash_on(Call::FullFlush);
    assert!(checkpoint(&mut log).is_err());
    drop(log);
    sim.restart_after_kill();
    // Power loss took the tail hint too, so no checkpoint is known flushed until a flush.
    let (mut log, _) = open(&sim, Options::default());
    assert_eq!(log.checkpointed(), Position::ZERO);
    save(&mut log, "c", b"three").unwrap();
    let incomplete = log.checkpoint(false, StateHash([1; 32])).unwrap();
    assert_eq!(
        log.checkpointed(),
        unflushed,
        "the recovered checkpoint is now flushed"
    );
    let positions = reader(&sim).unwrap().positions().unwrap();
    assert_eq!(
        (positions.saved, positions.checkpointed),
        (incomplete, unflushed)
    );
}

/// Saves until the log starts a segment, with a crash on that segment's folder flush.
fn die_creating_a_segment(sim: &Sim) -> Position {
    let (mut log, _) = open(sim, small());
    save(&mut log, "a", b"one").unwrap();
    checkpoint(&mut log).unwrap();
    sim.crash_on(Call::FlushDir);
    let mut i = 0;
    while save(&mut log, "f", &bytes(i, 300)).is_ok() {
        i += 1;
    }
    let tail = log.saved();
    drop(log);
    sim.restart_after_kill();
    tail
}

#[test]
fn a_checkpoint_waits_for_its_segments_folder_entry() {
    let sim = Sim::new();
    let tail = die_creating_a_segment(&sim);
    let segments = segment_files(&sim);
    assert_eq!(segments.last(), Some(&dir().join(seg_name(tail.next(), 0))));

    // The next writer takes the half-made segment as its open one.
    let flushes = sim.flushes();
    let (mut log, report) = open(&sim, small());
    assert_eq!(report, OpenReport::default());
    assert_eq!(sim.flushes(), flushes, "an open never flushes");
    save(&mut log, "x", b"x").unwrap();
    let acked = checkpoint(&mut log).unwrap();
    // Power loss after the checkpoint returned keeps it.
    drop(log);
    sim.restart_after_power_loss(Loss::Drop);
    let (mut log, _) = open(&sim, small());
    assert!(
        log.saved() >= acked,
        "tail {} lost checkpoint {acked}",
        log.saved()
    );
    let next = checkpoint(&mut log).unwrap();
    assert_eq!(log.checkpointed(), next);
}

#[test]
fn a_steady_state_checkpoint_is_one_flush_and_an_open_none() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    save(&mut log, "a", b"one").unwrap();
    checkpoint(&mut log).unwrap();
    drop(log);
    for i in 0..5 {
        let before = sim.flushes();
        let (mut log, _) = open(&sim, small());
        assert_eq!(sim.flushes(), before, "an open never flushes");
        save(&mut log, "a", &bytes(i, 20)).unwrap();
        assert_eq!(sim.flushes(), before, "an append never flushes");
        checkpoint(&mut log).unwrap();
        assert_eq!(sim.flushes(), before + 1, "a checkpoint is one flush");
    }
}

#[test]
fn reclaim_never_drops_bytes_only_the_unflushed_tail_supersedes() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    save(&mut log, "a", &bytes(1, 300)).unwrap();
    for i in 0..10 {
        save(&mut log, &format!("f{i}"), &bytes(10 + i, 300)).unwrap();
    }
    checkpoint(&mut log).unwrap();
    set_uploaded(&sim, log.saved());
    // a's new content is saved, not yet checkpointed, in a segment reclaim leaves alone.
    save(&mut log, "a", &bytes(2, 300)).unwrap();
    log.reclaim(&[]).unwrap();
    drop(log);
    sim.restart_after_power_loss(Loss::Drop);
    let (mut log, _) = open(&sim, small());
    rebuildable(&mut log);
}

#[test]
fn damage_at_or_before_the_flushed_checkpoint_is_corruption_not_a_torn_tail() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    for i in 0..5 {
        save(&mut log, &format!("f{i}"), &bytes(i, 100)).unwrap();
    }
    let flushed = checkpoint(&mut log).unwrap();
    save(&mut log, "after", b"unflushed").unwrap();
    drop(log);
    let segment = segment_files(&sim).pop().unwrap();
    let clean = sim.read_file(&segment).unwrap();
    let hint = sim.read_file(&dir().join(crate::store::HINT_NAME)).unwrap();
    let frame_at = |position: Position| {
        let (mut log, _) = open(&sim, Options::default());
        let (i, offset) = log.store().locate(position).unwrap();
        assert_eq!(i, 0);
        offset as usize
    };
    let checkpoint_at = frame_at(flushed);
    let save_at = frame_at(Position(3));
    for at in [checkpoint_at + 3, save_at + 20] {
        let mut bad = clean.clone();
        bad[at] ^= 0x10;
        sim.put_file(&segment, &bad);
        sim.put_file(&dir().join(crate::store::HINT_NAME), &hint);
        let before = sim.snapshot();
        let opened = try_open(&sim, Options::default()).map(|(mut log, report)| {
            let read: Result<Vec<_>> = log.records(Position(1)).collect();
            (report, read.map(|r| r.len()))
        });
        assert!(
            matches!(
                opened,
                Err(Error::Corrupt(_)) | Ok((_, Err(Error::Corrupt(_))))
            ),
            "byte {at}: {opened:?}"
        );
        assert_eq!(sim.snapshot(), before, "byte {at}: nothing is cut");
        let read = reader(&sim)
            .and_then(|mut reader| reader.records(Position(1)).collect::<Result<Vec<_>>>());
        assert!(matches!(read, Err(Error::Corrupt(_))), "byte {at}");
    }
    // Past the flushed checkpoint, damage is a torn tail.
    let mut bad = clean.clone();
    let last = bad.len() - 2;
    bad[last] ^= 0x10;
    sim.put_file(&segment, &bad);
    sim.put_file(&dir().join(crate::store::HINT_NAME), &hint);
    let (log, report) = open(&sim, Options::default());
    assert!(report.cut.is_some());
    assert_eq!(log.saved(), flushed);
}
