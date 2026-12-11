use javelin_model::Position;

use super::*;
use crate::{
    Error, Kind,
    format::{
        self,
        segment::{self, SEGMENT_HEADER},
    },
    store::{CUT_DIR, HINT_NAME, seg_name},
};

/// (start, end, kind, position) of every frame in a segment's bytes, up to its footer.
fn frames(bytes: &[u8]) -> Vec<(usize, usize, Kind, Position)> {
    let mut out = Vec::new();
    let mut at = SEGMENT_HEADER;
    while let Some(head) = bytes.get(at..).and_then(format::parse_head) {
        let end = at + head.frame_len();
        if end > bytes.len() {
            break;
        }
        out.push((at, end, head.kind, head.position));
        at = end;
    }
    out
}

/// A small one-segment log holding every kind of frame, ending in a chunked save.
fn small_log() -> (Sim, Vec<(Position, Record)>) {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    save(&mut log, "a", b"one").unwrap();
    save(&mut log, "b/c", &bytes(1, 40)).unwrap();
    checkpoint(&mut log).unwrap();
    log.append(crate::Append::Delete(&path("a"))).unwrap();
    chunked(&mut log, "big", &[bytes(2, 30), bytes(3, 20)]).unwrap();
    save(&mut log, "a", b"two").unwrap();
    log.checkpoint(false, StateHash([9; 32])).unwrap();
    save(&mut log, "d", &bytes(4, 25)).unwrap();
    chunked(&mut log, "big", &[bytes(5, 30), bytes(3, 20)]).unwrap();
    let records = all(&mut log);
    (sim, records)
}

fn first_segment() -> std::path::PathBuf {
    dir().join(seg_name(Position(1), 0))
}

#[test]
fn a_torn_tail_is_cut_at_the_last_whole_record_for_every_cut_offset() {
    let (clean, records) = small_log();
    let full = clean.read_file(&first_segment()).unwrap();
    let hint = clean.read_file(&dir().join(HINT_NAME)).unwrap();
    let frames = frames(&full);
    assert_eq!(frames.iter().filter(|f| f.2 == Kind::Chunk).count(), 3);
    // The hint names the last checkpoint, flushed: bytes through it can't be a torn tail.
    let flushed_end = frames
        .iter()
        .filter(|f| f.2 == Kind::Checkpoint)
        .map(|f| f.1)
        .max()
        .unwrap();
    for (len, with_hint) in (0..=full.len()).flat_map(|len| [(len, false), (len, true)]) {
        let sim = Sim::new();
        sim.put_file(&first_segment(), &full[..len]);
        if with_hint {
            sim.put_file(&dir().join(HINT_NAME), &hint);
        }
        if with_hint && len < flushed_end {
            let before = sim.snapshot();
            assert!(
                matches!(try_open(&sim, Options::default()), Err(Error::Corrupt(_))),
                "cut at {len}"
            );
            assert_eq!(sim.snapshot(), before, "cut at {len}");
            continue;
        }
        let expected = frames
            .iter()
            .filter(|f| f.2.is_record() && f.1 <= len)
            .map(|f| f.3)
            .max()
            .unwrap_or(Position::ZERO);
        let kept_end = frames
            .iter()
            .filter(|f| f.2.is_record() && f.3 == expected)
            .map(|f| f.1)
            .next()
            .unwrap_or(SEGMENT_HEADER);
        let (mut log, report) = open(&sim, Options::default());
        assert_eq!(log.saved(), expected, "cut at {len}");
        assert_eq!(
            all(&mut log),
            records[..expected.get() as usize],
            "cut at {len}"
        );
        if len < SEGMENT_HEADER {
            assert_eq!(report.set_aside.len(), 1, "cut at {len}");
            assert!(!exists(&sim, &first_segment()));
        } else {
            assert_eq!(report.cut.is_some(), len > kept_end, "cut at {len}");
            assert_eq!(
                sim.read_file(&first_segment()).unwrap(),
                full[..kept_end],
                "cut at {len}"
            );
        }
        if let Some(cut) = &report.cut {
            assert_eq!(cut.kept_through, expected);
            assert_eq!(sim.read_file(&cut.saved_to).unwrap(), full[kept_end..len]);
        }
        assert_eq!(save(&mut log, "after", b"x").unwrap(), expected.next());
        assert!(log.verify().unwrap().is_clean(), "cut at {len}");
    }
}

#[test]
fn bit_flips_in_the_last_frames_are_cut_and_never_accepted() {
    let (clean, records) = small_log();
    let full = clean.read_file(&first_segment()).unwrap();
    let frames = frames(&full);
    let from = frames[frames.len() - 4].0;
    for byte in from..full.len() {
        let (_, _, kind, position) = *frames.iter().find(|f| f.0 <= byte && byte < f.1).unwrap();
        // A damaged chunk frame takes its save with it; a damaged record goes itself.
        let expected = Position(position.get() - 1);
        assert!(kind == Kind::Chunk || kind.is_record());
        for bit in 0..8 {
            let mut bad = full.clone();
            bad[byte] ^= 1 << bit;
            let sim = Sim::new();
            sim.put_file(&first_segment(), &bad);
            let (mut log, report) = open(&sim, Options::default());
            assert_eq!(log.saved(), expected, "byte {byte} bit {bit}");
            assert_eq!(
                all(&mut log),
                records[..expected.get() as usize],
                "byte {byte} bit {bit}"
            );
            assert!(report.cut.is_some(), "byte {byte} bit {bit}");
            assert!(log.verify().unwrap().is_clean());
        }
    }
}

/// A log of several sealed segments and an open one.
fn segmented() -> (Sim, Vec<(Position, Record)>) {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..60u64 {
        save(&mut log, &format!("f{}", i % 7), &bytes(i, 150)).unwrap();
        if i % 9 == 0 {
            checkpoint(&mut log).unwrap();
        }
    }
    let records = all(&mut log);
    (sim, records)
}

#[test]
fn damage_in_a_sealed_segment_is_reported_and_never_cut() {
    let (sim, records) = segmented();
    let segments = segment_files(&sim);
    assert!(segments.len() >= 4);
    let victim = segments[1].clone();
    let original = sim.read_file(&victim).unwrap();
    let (start, _, _, position) = frames(&original)[1];
    let mut bad = original.clone();
    bad[start + 20] ^= 0x40;
    sim.put_file(&victim, &bad);
    let before = sim.snapshot();

    let (mut log, report) = open(&sim, small());
    assert_eq!(report, OpenReport::default());
    assert_eq!(log.saved(), records.last().unwrap().0);
    assert!(matches!(log.record(position), Err(Error::Corrupt(_))));
    let read: Vec<_> = log.records(Position(1)).collect();
    assert!(
        read[..position.get() as usize - 1]
            .iter()
            .all(Result::is_ok)
    );
    assert!(matches!(read.last(), Some(Err(Error::Corrupt(_)))));
    let report = log.verify().unwrap();
    assert!(!report.is_clean());
    let victim_name = victim.display().to_string();
    assert!(
        report.problems.iter().any(|p| p.contains(&victim_name)),
        "{:?}",
        report.problems
    );
    // Nothing was cut, and the writer still appends.
    assert_eq!(sim.snapshot(), before);
    save(&mut log, "new", b"x").unwrap();
    assert_eq!(sim.read_file(&victim).unwrap(), bad);
}

#[test]
fn a_damaged_footer_is_reported_and_never_cut() {
    let (sim, records) = segmented();
    let segments = segment_files(&sim);
    // The offsets table of an early segment: open never reads it, a read does.
    let early = segments[0].clone();
    let mut bad = sim.read_file(&early).unwrap();
    let at = bad.len() - segment::TRAILER - 12;
    bad[at] ^= 1;
    sim.put_file(&early, &bad);
    let (mut log, report) = open(&sim, small());
    assert_eq!(report, OpenReport::default());
    assert!(matches!(log.record(Position(1)), Err(Error::Corrupt(_))));
    assert!(!log.verify().unwrap().is_clean());
    assert_eq!(
        log.record(records.last().unwrap().0).unwrap(),
        records.last().unwrap().1
    );
    drop(log);

    // The trailer of the segment before the open one: open itself refuses.
    let previous = segments[segments.len() - 2].clone();
    let mut bad = sim.read_file(&previous).unwrap();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    sim.put_file(&previous, &bad);
    let before = sim.snapshot();
    assert!(matches!(try_open(&sim, small()), Err(Error::Corrupt(_))));
    assert_eq!(sim.snapshot(), before);
}

#[test]
fn a_last_segment_whose_header_never_landed_is_set_aside() {
    let (sim, records) = segmented();
    let tail = records.last().unwrap().0;
    let next = dir().join(seg_name(tail.next(), 0));
    let header = segment::segment_header(tail.next(), 0);
    sim.put_file(&next, &header[..10]);
    let (mut log, report) = open(&sim, small());
    assert_eq!(report.set_aside, std::slice::from_ref(&next));
    assert!(!exists(&sim, &next));
    assert_eq!(log.saved(), tail);
    assert_eq!(all(&mut log), records);
    drop(log);

    // Longer garbage is kept for doctor.
    sim.put_file(&next, &[0; 100]);
    let (mut log, report) = open(&sim, small());
    assert_eq!(report.set_aside.len(), 1);
    assert!(report.set_aside[0].starts_with(dir().join(CUT_DIR)));
    assert_eq!(sim.read_file(&report.set_aside[0]).unwrap(), vec![0; 100]);
    assert_eq!(save(&mut log, "after", b"x").unwrap(), tail.next());
    assert!(log.verify().unwrap().is_clean());
}

#[test]
fn a_sealed_last_segment_is_checked_whole_and_scanned_when_its_seal_is_torn() {
    let (sim, records) = segmented();
    let segments = segment_files(&sim);
    let open_one = segments.last().unwrap().clone();
    let open_bytes = sim.read_file(&open_one).unwrap();
    let in_open = frames(&open_bytes)
        .iter()
        .filter(|f| f.2.is_record())
        .count();
    // As if power failed after the seal, before the next segment existed.
    sim.remove_file(&open_one);
    let sealed_tail = Position(records.len() as u64 - in_open as u64);
    let (mut log, report) = open(&sim, small());
    assert_eq!(report, OpenReport::default());
    assert_eq!(log.saved(), sealed_tail);
    assert_eq!(save(&mut log, "next", b"x").unwrap(), sealed_tail.next());
    drop(log);
    sim.remove_file(&open_one);

    // Its seal torn: the frames scan whole, and the seal bytes are cut.
    let sealed = segments[segments.len() - 2].clone();
    let mut bad = sim.read_file(&sealed).unwrap();
    let half = bad.len() - 5;
    bad.truncate(half);
    sim.put_file(&sealed, &bad);
    let (mut log, report) = open(&sim, small());
    assert!(report.cut.is_some());
    assert_eq!(log.saved(), sealed_tail);
    assert_eq!(all(&mut log), records[..sealed_tail.get() as usize]);
    assert_eq!(save(&mut log, "next", b"x").unwrap(), sealed_tail.next());
    assert!(log.verify().unwrap().is_clean());
}

#[test]
fn a_damaged_header_on_a_populated_last_segment_is_corruption() {
    let (sim, records) = segmented();
    let last = segment_files(&sim).pop().unwrap();
    let original = sim.read_file(&last).unwrap();
    assert!(frames(&original).iter().any(|f| f.2.is_record()));
    sim.remove_file(&dir().join(HINT_NAME));
    let mut bad = original.clone();
    bad[3] ^= 1;
    sim.put_file(&last, &bad);
    let before = sim.snapshot();
    assert!(matches!(try_open(&sim, small()), Err(Error::Corrupt(_))));
    assert!(matches!(
        crate::LogReader::open_on(sim.disk(), &dir()),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(sim.snapshot(), before, "nothing is set aside");
    sim.put_file(&last, &original);
    let (mut log, _) = open(&sim, small());
    assert_eq!(all(&mut log), records);
}

/// Rewrites the footer of the segment before the open one, with a valid checksum.
fn forge_previous_footer(sim: &Sim, change: impl FnOnce(&mut segment::Footer)) {
    let segments = segment_files(sim);
    let previous = segments[segments.len() - 2].clone();
    let bytes = sim.read_file(&previous).unwrap();
    let file = sim.disk().open(&previous, false).unwrap();
    let mut footer = crate::store::read_footer(&*file, bytes.len() as u64)
        .unwrap()
        .unwrap();
    change(&mut footer);
    let mut forged = bytes[..footer.start as usize].to_vec();
    forged.extend_from_slice(&segment::encode_footer(&footer));
    sim.put_file(&previous, &forged);
}

#[test]
fn the_previous_segments_footer_is_checked_before_open_trusts_it() {
    let (sim, records) = segmented();
    let tail = records.last().unwrap().0;
    let segments = segment_files(&sim);
    let previous = segments[segments.len() - 2].clone();
    let original = sim.read_file(&previous).unwrap();
    sim.remove_file(&dir().join(HINT_NAME));

    // A flipped bit in the footer's summary (its last complete checkpoint).
    let (_, body_len, _) = segment::parse_trailer(
        &original[original.len() - segment::TRAILER..],
        original.len() as u64,
    )
    .unwrap();
    let mut bad = original.clone();
    bad[original.len() - segment::TRAILER - body_len + 24 + 7] ^= 0x40;
    sim.put_file(&previous, &bad);
    let opened = try_open(&sim, small()).map(|(log, _)| log.checkpointed());
    assert!(matches!(opened, Err(Error::Corrupt(_))), "{opened:?}");

    // A footer whose checksum holds but whose checkpoints lie past its records.
    for forge in [
        (|f: &mut segment::Footer| f.last_complete = Position(f.last.get() + 3)) as fn(&mut _),
        |f: &mut segment::Footer| f.last_checkpoint = Position(f.last.get() + 1),
        |f: &mut segment::Footer| {
            f.last_complete = f.last;
            f.last_checkpoint = Position(f.last.get() - 1);
        },
    ] {
        sim.put_file(&previous, &original);
        forge_previous_footer(&sim, forge);
        let opened = try_open(&sim, small()).map(|(log, _)| log.checkpointed());
        assert!(matches!(opened, Err(Error::Corrupt(_))), "{opened:?}");
    }
    sim.put_file(&previous, &original);
    let (log, _) = open(&sim, small());
    assert!(log.checkpointed() <= tail);
}
