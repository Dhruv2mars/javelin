//! Every crash point of a scripted session, under a kill and under power loss.

use javelin_model::Position;

use super::*;
use crate::{
    Append,
    log::{INTENT_NAME, NEW_SUFFIX},
    sim::Loss,
};

#[derive(Clone, Copy)]
enum Op {
    Save(&'static str, u64, usize),
    Chunked(&'static str, u64),
    Delete(&'static str),
    Session(u64),
    Checkpoint(bool),
    /// The node acknowledges everything so far.
    Upload,
    Reclaim,
}

fn script() -> Vec<Op> {
    use Op::*;
    let mut ops = vec![
        Save("a", 1, 300),
        Save("b", 2, 40),
        Checkpoint(true),
        Save("a", 3, 500),
        Chunked("big", 1),
        Session(1),
        Checkpoint(false),
        Save("c", 4, 900),
        Upload,
        Save("a", 5, 120),
        Delete("c"),
        Reclaim,
        Checkpoint(true),
    ];
    for i in 0..30u64 {
        ops.push(Save(
            ["a", "b", "d", "e"][i as usize % 4],
            10 + i,
            100 + (i as usize * 97) % 900,
        ));
        match i % 10 {
            4 => ops.push(Checkpoint(i % 20 == 4)),
            6 => ops.push(Chunked("big", i)),
            8 => ops.extend([Upload, Delete("d"), Reclaim]),
            _ => {}
        }
    }
    ops.extend([
        Chunked("big", 2),
        Checkpoint(true),
        Upload,
        Save("b", 90, 60),
        Reclaim,
        Save("e", 91, 10),
    ]);
    ops
}

#[derive(Default)]
struct Acked {
    /// The last position whose call returned.
    returned: Position,
    /// The last checkpoint whose call returned.
    checkpointed: Position,
}

fn run(log: &mut Log, sim: &Sim, ops: &[Op], acked: &mut Acked) -> Result<()> {
    for op in ops {
        let position = match *op {
            Op::Save(at, seed, len) => save(log, at, &bytes(seed, len))?,
            Op::Chunked(at, seed) => chunked(
                log,
                at,
                &[bytes(100, 400), bytes(seed + 100, 400), bytes(102, 300)],
            )?,
            Op::Delete(at) => log.append(Append::Delete(&path(at)))?,
            Op::Session(seq) => log.append(Append::SessionChunk {
                session: "s",
                seq,
                saves: &[Position(1)],
                bytes: &bytes(seq, 80),
            })?,
            Op::Checkpoint(complete) => {
                let position = log.checkpoint(complete, StateHash([7; 32]))?;
                acked.checkpointed = position;
                position
            }
            Op::Upload => {
                crate::uploaded::set(&*sim.disk(), &dir(), log.saved())?;
                continue;
            }
            Op::Reclaim => {
                log.reclaim(&[])?;
                continue;
            }
        };
        acked.returned = position;
    }
    Ok(())
}

/// Runs the script once with no crash: its records and how many mutating calls it makes.
fn clean() -> (Vec<(Position, Record)>, u64) {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    run(&mut log, &sim, &script(), &mut Acked::default()).unwrap();
    let records = all(&mut log);
    (records, sim.mutations())
}

enum Restart {
    Kill { cut: usize },
    Power(Loss),
}

/// Crashes the script at every mutating call, restarts, and checks what survived.
fn every_crash_point(restart: Restart) {
    let (expected, total) = clean();
    assert!(
        total > 300 && expected.len() > 50,
        "{total} crash points, {} records",
        expected.len()
    );
    assert!(segment_files_after_clean() > 10);
    for at in 0..total {
        let sim = Sim::new();
        let cut = match restart {
            Restart::Kill { cut } => cut,
            Restart::Power(_) => 9,
        };
        sim.crash_after(at, cut);
        let mut acked = Acked::default();
        {
            let (mut log, _) = open(&sim, small());
            assert!(
                run(&mut log, &sim, &script(), &mut acked).is_err(),
                "crash point {at}"
            );
        }
        assert!(sim.has_crashed());
        let floor = match restart {
            Restart::Kill { .. } => {
                sim.restart_after_kill();
                acked.returned
            }
            Restart::Power(loss) => {
                sim.restart_after_power_loss(loss);
                acked.checkpointed
            }
        };
        let (mut log, report) =
            try_open(&sim, small()).unwrap_or_else(|error| panic!("crash point {at}: {error}"));
        let tail = log.saved();
        assert!(
            tail >= floor,
            "crash point {at}: tail {tail} lost acknowledged {floor}"
        );
        let records = all(&mut log);
        assert_eq!(records.len() as u64, tail.get());
        for (position, record) in &records {
            let want = &expected[position.get() as usize - 1].1;
            assert!(
                same(record, want),
                "crash point {at}, position {position}: {record:?} vs {want:?}"
            );
        }
        // The Layer can be rebuilt offline from what survived.
        rebuildable(&mut log);
        let check = log.verify().unwrap();
        assert!(
            check.is_clean(),
            "crash point {at}: {:?} after {report:?}",
            check.problems
        );
        assert!(log.checkpointed() <= tail);
        let leftovers = sim.names_in(&dir());
        assert!(
            !leftovers
                .iter()
                .any(|name| name.ends_with(NEW_SUFFIX) || name == INTENT_NAME),
            "crash point {at}: {leftovers:?}"
        );
        // The log goes on: append, checkpoint, reclaim.
        assert_eq!(save(&mut log, "after", b"x").unwrap(), tail.next());
        checkpoint(&mut log).unwrap();
        crate::uploaded::set(&*sim.disk(), &dir(), log.saved()).unwrap();
        log.reclaim(&[]).unwrap();
        assert!(log.verify().unwrap().is_clean(), "crash point {at}");
        for (position, record) in all(&mut log).iter().take(tail.get() as usize) {
            assert!(same(record, &expected[position.get() as usize - 1].1));
        }
    }
}

fn segment_files_after_clean() -> usize {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    run(&mut log, &sim, &script(), &mut Acked::default()).unwrap();
    segment_files(&sim).len()
}

#[test]
fn a_kill_at_any_call_keeps_every_returned_record() {
    every_crash_point(Restart::Kill { cut: 0 });
}

#[test]
fn a_kill_mid_write_keeps_every_returned_record() {
    every_crash_point(Restart::Kill { cut: 3 });
}

#[test]
fn a_kill_after_a_whole_write_keeps_every_returned_record() {
    every_crash_point(Restart::Kill { cut: usize::MAX });
}

#[test]
fn power_loss_at_any_call_keeps_every_acknowledged_checkpoint() {
    every_crash_point(Restart::Power(Loss::Drop));
}

#[test]
fn power_loss_with_torn_unflushed_bytes_keeps_every_acknowledged_checkpoint() {
    every_crash_point(Restart::Power(Loss::Prefix(9)));
}

#[test]
fn power_loss_with_zeroed_unflushed_bytes_keeps_every_acknowledged_checkpoint() {
    every_crash_point(Restart::Power(Loss::Zeros));
}
