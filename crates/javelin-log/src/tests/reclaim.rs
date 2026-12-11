use javelin_model::{ContentId, Position};

use super::*;
use crate::{Append, ContentRead, Data, Error, NewChunk, NewSave};

fn set_uploaded(sim: &Sim, position: Position) -> Position {
    crate::uploaded::set(&*sim.disk(), &dir(), position).unwrap()
}

#[test]
fn reclaim_keeps_current_state_pins_and_unacknowledged_saves() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    let v = |n: u64| bytes(n, 250);
    let (c1, c2, c3, c2b) = (
        bytes(21, 300),
        bytes(22, 300),
        bytes(23, 300),
        bytes(24, 300),
    );
    assert_eq!(save(&mut log, "a", &v(1)).unwrap(), Position(1));
    assert_eq!(save(&mut log, "a", &v(2)).unwrap(), Position(2));
    assert_eq!(save(&mut log, "b", &v(3)).unwrap(), Position(3));
    checkpoint(&mut log).unwrap();
    assert_eq!(
        chunked(&mut log, "big", &[c1.clone(), c2.clone(), c3.clone()]).unwrap(),
        Position(5)
    );
    assert_eq!(save(&mut log, "a", &v(6)).unwrap(), Position(6));
    assert_eq!(
        chunked(&mut log, "big", &[c1.clone(), c2b.clone(), c3.clone()]).unwrap(),
        Position(7)
    );
    assert_eq!(save(&mut log, "d", &v(8)).unwrap(), Position(8));
    log.append(Append::Delete(&path("d"))).unwrap();
    checkpoint(&mut log).unwrap();
    assert_eq!(save(&mut log, "b", &v(11)).unwrap(), Position(11));
    assert_eq!(save(&mut log, "a", &v(12)).unwrap(), Position(12));
    let before = all(&mut log);
    let state = log.state().unwrap();
    set_uploaded(&sim, Position(10));

    // A queued Publish's snapshot as of position 2 pins a@2.
    let report = log.reclaim(&[Position(1)..=Position(2)]).unwrap();
    assert_eq!(report.uploaded, Position(10));
    assert_eq!(report.saves_reclaimed, 5, "a@1, b@3, big@5, a@6, d@8");
    assert_eq!(report.chunks_dropped, 1, "only c2 is no longer named");
    assert!(report.bytes_after < report.bytes_before);
    assert!(log.verify().unwrap().is_clean());

    // Every record, position and hash stays.
    let after = all(&mut log);
    assert_eq!(after.len(), before.len());
    for ((p, a), (q, b)) in after.iter().zip(&before) {
        assert_eq!(p, q);
        assert!(same(a, b), "{p}");
    }
    assert_eq!(log.state().unwrap(), state);
    for gone in [1, 3, 6, 8] {
        assert!(
            matches!(
                log.read_content(Position(gone)).unwrap(),
                ContentRead::NotLocal { .. }
            ),
            "{gone}"
        );
    }
    assert_eq!(
        log.read_content(Position(5)).unwrap(),
        ContentRead::NotLocal {
            content: ContentId::of(&[c1.clone(), c2.clone(), c3.clone()].concat()),
            missing: vec![ContentId::of(&c2)],
        }
    );
    for kept in [2, 11, 12] {
        assert_eq!(
            log.read_content(Position(kept)).unwrap(),
            ContentRead::Bytes(v(kept)),
            "{kept}"
        );
    }
    assert_eq!(
        log.read_content(Position(7)).unwrap(),
        ContentRead::Bytes([c1, c2b, c3].concat())
    );

    // Nothing more to do: nothing is rewritten.
    let again = log.reclaim(&[Position(1)..=Position(2)]).unwrap();
    assert_eq!((again.saves_reclaimed, again.segments_rewritten), (0, 0));
    // Without the pin, and with everything acknowledged, a@2 goes too; current state stays.
    set_uploaded(&sim, log.saved());
    let last = log.reclaim(&[]).unwrap();
    assert_eq!(last.saves_reclaimed, 1);
    for kept in [11, 12] {
        assert_eq!(
            log.read_content(Position(kept)).unwrap(),
            ContentRead::Bytes(v(kept))
        );
    }
    drop(log);
    let (mut log, report) = open(&sim, small());
    assert_eq!(report, OpenReport::default());
    assert_eq!(all(&mut log).len(), before.len());
    assert!(log.verify().unwrap().is_clean());
}

#[test]
fn nothing_is_reclaimed_before_the_node_acknowledges_it() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..20 {
        save(&mut log, "a", &bytes(i, 200)).unwrap();
    }
    let report = log.reclaim(&[]).unwrap();
    assert_eq!((report.saves_reclaimed, report.segments_rewritten), (0, 0));
    for i in 1..=20 {
        assert!(matches!(
            log.read_content(Position(i)).unwrap(),
            ContentRead::Bytes(_)
        ));
    }
    set_uploaded(&sim, Position(10));
    assert_eq!(log.reclaim(&[]).unwrap().saves_reclaimed, 10);
    assert!(matches!(
        log.read_content(Position(11)).unwrap(),
        ContentRead::Bytes(_)
    ));
    assert!(matches!(
        log.reclaim(&[Position(3)..=Position(2)]),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn chunks_another_kept_save_names_are_kept() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    let shared = bytes(1, 400);
    let first = chunked(&mut log, "x.img", &[shared.clone(), bytes(2, 400)]).unwrap();
    let copy = log
        .append(Append::Save(NewSave {
            path: &path("y.img"),
            mode: javelin_model::Mode::File,
            content: ContentId::of(&shared),
            data: Data::Chunks(&[NewChunk {
                id: ContentId::of(&shared),
                len: 400,
                bytes: None,
            }]),
        }))
        .unwrap();
    chunked(&mut log, "x.img", &[bytes(3, 400)]).unwrap();
    set_uploaded(&sim, log.saved());
    let report = log.reclaim(&[]).unwrap();
    assert_eq!((report.saves_reclaimed, report.chunks_dropped), (1, 1));
    assert_eq!(log.read_content(copy).unwrap(), ContentRead::Bytes(shared));
    assert!(matches!(
        log.read_content(first).unwrap(),
        ContentRead::NotLocal { .. }
    ));
    assert!(log.verify().unwrap().is_clean());
}

#[test]
fn uploaded_never_moves_backward() {
    let sim = Sim::new();
    let (log, _) = open(&sim, Options::default());
    let read = || crate::uploaded::read(&*sim.disk(), &dir()).unwrap();
    assert_eq!(read(), Position::ZERO);
    assert_eq!(set_uploaded(&sim, Position(10)), Position(10));
    assert_eq!(set_uploaded(&sim, Position(5)), Position(10));
    assert_eq!(read(), Position(10));
    // Status never reports an acknowledgement past the records it sees.
    assert_eq!(log.positions().unwrap().uploaded, log.saved());
    assert_eq!(set_uploaded(&sim, Position(12)), Position(12));
    assert_eq!(
        crate::uploaded::read(&*sim.disk(), &dir()).unwrap(),
        Position(12)
    );
    // A damaged sidecar reads as nothing acknowledged, which keeps every byte.
    sim.put_file(&dir().join(crate::uploaded::UPLOADED_NAME), b"garbage");
    assert_eq!(read(), Position::ZERO);
}

#[test]
fn a_thousand_edits_of_one_file_reclaim_to_about_one_payload() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    let size = 100 << 10;
    let mut edit = bytes(7, size);
    for i in 0..1000u64 {
        edit[..8].copy_from_slice(&i.to_le_bytes());
        save(&mut log, "assets/model.bin", &edit).unwrap();
        if i % 100 == 99 {
            checkpoint(&mut log).unwrap();
        }
    }
    set_uploaded(&sim, log.saved());
    let report = log.reclaim(&[]).unwrap();
    assert_eq!(report.saves_reclaimed, 999);
    assert!(report.bytes_before > 1000 * size as u64);
    // One payload, plus the records reclaim keeps (about 70 bytes each).
    assert!(report.bytes_after < 2 * size as u64, "{report:?}");
    assert_eq!(
        log.read_content(Position(1009)).unwrap(),
        ContentRead::Bytes(edit)
    );
}

#[test]
fn reclaim_flushes_only_what_its_rewrites_need_and_a_kill_inside_it_is_reported() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..40 {
        save(&mut log, ["a", "b"][i % 2], &bytes(i as u64, 300)).unwrap();
    }
    checkpoint(&mut log).unwrap();
    set_uploaded(&sim, log.saved());
    let before = sim.flushes();
    let report = log.reclaim(&[]).unwrap();
    assert!(report.segments_rewritten >= 2, "{report:?}");
    // The sidecar (file and folder), sealing the open segment (file, then the next one's
    // folder entry), and two per rewrite: nothing more.
    assert!(
        sim.flushes() - before <= 4 + 2 * report.segments_rewritten as u64,
        "{} flushes for {report:?}",
        sim.flushes() - before
    );
    drop(log);

    // A kill between two rewrites is reported, and leaves a whole log.
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..40 {
        save(&mut log, ["a", "b"][i % 2], &bytes(i as u64, 300)).unwrap();
    }
    checkpoint(&mut log).unwrap();
    set_uploaded(&sim, log.saved());
    sim.crash_on_nth(crate::sim::Call::Rename, 1);
    assert!(log.reclaim(&[]).is_err());
    drop(log);
    sim.restart_after_kill();
    let (mut log, report) = open(&sim, small());
    assert!(report.interrupted_reclaim);
    assert!(log.verify().unwrap().is_clean());
    rebuildable(&mut log);
}
