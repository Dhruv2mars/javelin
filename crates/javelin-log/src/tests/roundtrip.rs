use javelin_model::{ContentId, Mode, Position};

use super::*;
use crate::{
    Append, ContentRead, Data, Error, NewChunk, NewSave, PathState, Positions, decode_frame,
    format::{Checkpoint, SessionChunk},
};

#[test]
fn every_record_type_round_trips_through_the_log_and_a_reopen() {
    let sim = Sim::new();
    let (mut log, report) = open(&sim, Options::default());
    assert_eq!(report, OpenReport::default());
    let code = b"fn main() {}\n".to_vec();
    let held = b"dist bytes".to_vec();
    let chunks = vec![bytes(1, 700), bytes(2, 300)];
    let session_saves = [Position(1), Position(2)];
    let mut expected = vec![save(&mut log, "src/main.rs", &code).unwrap()];
    expected.push(
        log.append(Append::Release(NewSave {
            path: &path("dist/app.js"),
            mode: Mode::File,
            content: ContentId::of(&held),
            data: Data::Inline(&held),
        }))
        .unwrap(),
    );
    expected.push(
        log.append(Append::Save(NewSave {
            path: &path("vendor/lib.so"),
            mode: Mode::Executable,
            content: ContentId::of(b"in the base"),
            data: Data::Elsewhere { size: 11 },
        }))
        .unwrap(),
    );
    expected.push(chunked(&mut log, "big.bin", &chunks).unwrap());
    expected.push(log.append(Append::Delete(&path("gone.txt"))).unwrap());
    expected.push(
        log.append(Append::ModeChange(&path("src/main.rs"), Mode::Executable))
            .unwrap(),
    );
    expected.push(
        log.append(Append::SessionChunk {
            session: "session-1",
            seq: 0,
            saves: &session_saves,
            bytes: b"{\"turn\":1}",
        })
        .unwrap(),
    );
    expected.push(log.append(Append::Generation(4)).unwrap());
    expected.push(log.checkpoint(false, StateHash([1; 32])).unwrap());
    expected.push(log.checkpoint(true, StateHash([2; 32])).unwrap());
    assert_eq!(expected, (1..=10).map(Position).collect::<Vec<_>>());

    let records = all(&mut log);
    let kinds: Vec<_> = records.iter().map(|(_, record)| record.kind()).collect();
    {
        use crate::Kind::*;
        assert_eq!(
            kinds,
            [
                Save,
                Release,
                Save,
                Save,
                Delete,
                ModeChange,
                SessionChunk,
                Generation,
                Checkpoint,
                Checkpoint
            ]
        );
    }
    assert_eq!(
        records[6].1,
        Record::SessionChunk(SessionChunk {
            session: "session-1".into(),
            seq: 0,
            saves: session_saves.to_vec(),
            bytes: b"{\"turn\":1}".to_vec(),
        })
    );
    assert_eq!(
        records[9].1,
        Record::Checkpoint(Checkpoint {
            capture_complete: true,
            state_hash: StateHash([2; 32]),
        })
    );
    match &records[3].1 {
        Record::Save(save) => {
            assert_eq!(save.size, 1000);
            assert!(save.body.chunks().iter().all(|chunk| chunk.local));
        }
        other => panic!("{other:?}"),
    }

    // The raw frames are the records, byte for byte, without the chunk frames.
    let raw = log
        .raw_frames(Position(1)..=Position(10), usize::MAX)
        .unwrap();
    assert_eq!(raw.frames.len(), 10);
    for (frame, (position, record)) in raw.frames.iter().zip(&records) {
        let bytes = &raw.bytes[frame.offset..frame.offset + frame.len];
        assert_eq!(decode_frame(bytes).unwrap(), (*position, record.clone()));
    }

    assert_eq!(
        log.positions().unwrap(),
        Positions {
            saved: Position(10),
            checkpointed: Position(10),
            uploaded: Position::ZERO,
        }
    );
    let state = log.state().unwrap();
    assert_eq!(state.through, Position(10));
    assert!(matches!(
        state.paths[&path("src/main.rs")],
        PathState::Saved {
            mode: Mode::Executable,
            saved_at: Position(1),
            ..
        }
    ));
    assert_eq!(
        state.paths[&path("gone.txt")],
        PathState::Deleted { at: Position(5) }
    );
    assert_eq!(
        log.read_content(Position(1)).unwrap(),
        ContentRead::Bytes(code)
    );
    assert_eq!(
        log.read_content(Position(4)).unwrap(),
        ContentRead::Bytes(chunks.concat())
    );
    assert!(log.verify().unwrap().is_clean());
    drop(log);

    let (mut log, report) = open(&sim, Options::default());
    assert_eq!(report, OpenReport::default());
    assert_eq!(all(&mut log), records);
    assert_eq!(log.checkpointed(), Position(10));
}

#[test]
fn positions_continue_across_segments_and_reopens() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    let mut last_complete = Position::ZERO;
    for i in 1..=300u64 {
        let position = if i % 37 == 0 {
            let complete = i % 74 != 0;
            let position = log.checkpoint(complete, StateHash([i as u8; 32])).unwrap();
            if complete {
                last_complete = position;
            }
            position
        } else {
            save(
                &mut log,
                &format!("f{}", i % 11),
                &bytes(i, 90 + (i as usize % 50)),
            )
            .unwrap()
        };
        assert_eq!(position, Position(i));
    }
    assert!(
        segment_files(&sim).len() > 10,
        "{} segments",
        segment_files(&sim).len()
    );
    let records = all(&mut log);
    assert_eq!(records.len(), 300);
    assert!(
        records
            .iter()
            .enumerate()
            .all(|(i, (position, _))| *position == Position(i as u64 + 1))
    );
    assert!(log.verify().unwrap().is_clean());
    assert_eq!(log.checkpointed(), last_complete);
    drop(log);

    for hint in [true, false] {
        if !hint {
            sim.remove_file(&dir().join(crate::store::HINT_NAME));
        }
        let (mut log, report) = open(&sim, small());
        assert_eq!(report, OpenReport::default());
        assert_eq!(log.saved(), Position(300));
        assert_eq!(log.checkpointed(), last_complete, "hint {hint}");
        assert_eq!(all(&mut log), records);
        assert_eq!(
            crate::LogReader::open_on(sim.disk(), &dir())
                .unwrap()
                .positions()
                .unwrap()
                .checkpointed,
            last_complete
        );
    }

    // The last complete checkpoint can sit several segments back.
    let (mut log, _) = open(&sim, small());
    log.checkpoint(false, StateHash::default()).unwrap();
    for i in 0..40 {
        save(&mut log, "late", &bytes(1000 + i, 200)).unwrap();
    }
    drop(log);
    let (log, _) = open(&sim, small());
    assert_eq!(log.checkpointed(), last_complete);
}

#[test]
fn a_second_writer_on_the_same_folder_is_refused() {
    let sim = Sim::new();
    let (first, _) = open(&sim, Options::default());
    assert!(matches!(
        try_open(&sim, Options::default()),
        Err(Error::Busy(_))
    ));
    drop(first);
    assert!(try_open(&sim, Options::default()).is_ok());
}

#[test]
fn content_is_checked_before_anything_is_written() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    save(&mut log, "a", b"first").unwrap();
    let before = sim.mutations();
    let wrong = log.append(Append::Save(NewSave {
        path: &path("a"),
        mode: Mode::File,
        content: ContentId::of(b"something else"),
        data: Data::Inline(b"second"),
    }));
    assert!(matches!(wrong, Err(Error::Invalid(_))));
    let chunk = bytes(9, 64);
    let wrong_chunk = log.append(Append::Save(NewSave {
        path: &path("big"),
        mode: Mode::File,
        content: ContentId::of(&chunk),
        data: Data::Chunks(&[NewChunk {
            id: ContentId::of(b"not it"),
            len: 64,
            bytes: Some(&chunk),
        }]),
    }));
    assert!(matches!(wrong_chunk, Err(Error::Invalid(_))));
    let too_big = vec![0; crate::MAX_PAYLOAD];
    assert!(matches!(
        save(&mut log, "huge", &too_big),
        Err(Error::Invalid(_))
    ));
    assert_eq!(sim.mutations(), before);
    // The writer is still usable.
    assert_eq!(save(&mut log, "a", b"second").unwrap(), Position(2));
}

#[test]
fn large_files_store_each_new_chunk_once_and_read_back_verified() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    let (a, b, c, d) = (bytes(1, 900), bytes(2, 900), bytes(3, 900), bytes(4, 900));
    let first = chunked(&mut log, "disk.img", &[a.clone(), b.clone(), c.clone()]).unwrap();
    let b_again = b.clone();
    // The second version changes the middle chunk; the base copy holds the last one.
    let in_base = bytes(5, 400);
    let whole = [a.clone(), d.clone(), c.clone(), in_base.clone()].concat();
    let refs = [
        NewChunk {
            id: ContentId::of(&a),
            len: 900,
            bytes: Some(&a),
        },
        NewChunk {
            id: ContentId::of(&d),
            len: 900,
            bytes: Some(&d),
        },
        NewChunk {
            id: ContentId::of(&c),
            len: 900,
            bytes: None,
        },
        NewChunk {
            id: ContentId::of(&in_base),
            len: 400,
            bytes: None,
        },
    ];
    let second = log
        .append(Append::Save(NewSave {
            path: &path("disk.img"),
            mode: Mode::File,
            content: ContentId::of(&whole),
            data: Data::Chunks(&refs),
        }))
        .unwrap();
    let report = log.verify().unwrap();
    assert!(report.is_clean(), "{:?}", report.problems);
    assert_eq!(report.chunks, 4, "a, b, c and d once each");
    let Record::Save(saved) = log.record(second).unwrap() else {
        panic!()
    };
    let local: Vec<bool> = saved
        .body
        .chunks()
        .iter()
        .map(|chunk| chunk.local)
        .collect();
    assert_eq!(local, [true, true, true, false]);

    assert_eq!(
        log.read_content(first).unwrap(),
        ContentRead::Bytes([a, b, c].concat())
    );
    assert_eq!(
        log.read_content(second).unwrap(),
        ContentRead::NotLocal {
            content: ContentId::of(&whole),
            missing: vec![ContentId::of(&in_base)],
        }
    );
    let mut from_base =
        |id: &ContentId| Ok((*id == ContentId::of(&in_base)).then(|| in_base.clone()));
    assert_eq!(
        log.read_content_with(second, &mut from_base).unwrap(),
        ContentRead::Bytes(whole.clone())
    );
    let mut lying = |_: &ContentId| Ok(Some(b"wrong".to_vec()));
    assert!(matches!(
        log.read_content_with(second, &mut lying),
        Err(Error::Corrupt(_))
    ));
    assert_eq!(log.read_chunk(&ContentId::of(&d)).unwrap(), Some(d));
    assert_eq!(log.read_chunk(&ContentId::of(&in_base)).unwrap(), None);
    assert_eq!(
        log.find_content(&ContentId::of(&whole)).unwrap(),
        Some(second)
    );
    drop(log);

    // Chunks found after a reopen are still not written twice.
    let (mut log, _) = open(&sim, small());
    let again = [b_again];
    chunked(&mut log, "copy.img", &again).unwrap();
    assert_eq!(log.verify().unwrap().chunks, 4);
}

#[test]
fn content_held_elsewhere_is_named_not_invented() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    let base = b"base bytes".to_vec();
    let at = log
        .append(Append::Save(NewSave {
            path: &path("restored.txt"),
            mode: Mode::File,
            content: ContentId::of(&base),
            data: Data::Elsewhere {
                size: base.len() as u64,
            },
        }))
        .unwrap();
    assert_eq!(
        log.read_content(at).unwrap(),
        ContentRead::NotLocal {
            content: ContentId::of(&base),
            missing: vec![ContentId::of(&base)],
        }
    );
    let mut store = |_: &ContentId| Ok(Some(base.clone()));
    assert_eq!(
        log.read_content_with(at, &mut store).unwrap(),
        ContentRead::Bytes(base.clone())
    );
    let deleted = log.append(Append::Delete(&path("x"))).unwrap();
    assert!(matches!(log.read_content(deleted), Err(Error::Invalid(_))));
    assert!(matches!(
        log.read_content(Position(99)),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn raw_frames_stop_at_the_byte_limit_but_always_make_progress() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, small());
    for i in 0..20 {
        save(&mut log, "f", &bytes(i, 300)).unwrap();
    }
    let one = log.raw_frames(Position(3)..=Position(20), 1).unwrap();
    assert_eq!(one.frames.len(), 1);
    assert_eq!(one.frames[0].position, Position(3));
    let some = log.raw_frames(Position(3)..=Position(20), 1000).unwrap();
    assert!(some.bytes.len() <= 1000);
    assert_eq!(
        some.frames.iter().map(|f| f.position).collect::<Vec<_>>(),
        [Position(3), Position(4)]
    );
    let clamped = log
        .raw_frames(Position(18)..=Position(99), usize::MAX)
        .unwrap();
    assert_eq!(clamped.frames.len(), 3);
    assert!(
        log.raw_frames(Position(21)..=Position(30), usize::MAX)
            .unwrap()
            .frames
            .is_empty()
    );
}

#[test]
fn a_reused_chunk_has_the_length_the_log_holds() {
    let sim = Sim::new();
    let (mut log, _) = open(&sim, Options::default());
    let abc = b"abc".to_vec();
    let id = ContentId::of(&abc);
    chunked(&mut log, "x", std::slice::from_ref(&abc)).unwrap();
    let short = log.append(Append::Save(NewSave {
        path: &path("y"),
        mode: Mode::File,
        content: id,
        data: Data::Chunks(&[NewChunk {
            id,
            len: 2,
            bytes: None,
        }]),
    }));
    assert!(matches!(short, Err(Error::Invalid(_))), "{short:?}");
    drop(log);

    // A save on disk that records the chunk as 2 bytes is refused on read.
    let forged = Record::Save(crate::Save {
        path: path("y"),
        mode: Mode::File,
        content: id,
        size: 2,
        body: Body::Chunks(vec![crate::ChunkRef {
            id,
            len: 2,
            local: true,
        }]),
    });
    let segment = segment_files(&sim).pop().unwrap();
    let mut bytes = sim.read_file(&segment).unwrap();
    bytes.extend_from_slice(&forged.encode(Position(2)).unwrap());
    sim.put_file(&segment, &bytes);
    let (mut log, _) = open(&sim, Options::default());
    assert_eq!(log.saved(), Position(2));
    let read = log.read_content(Position(2));
    assert!(matches!(read, Err(Error::Corrupt(_))), "{read:?}");
}
