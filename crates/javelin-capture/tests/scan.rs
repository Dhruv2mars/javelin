//! The stat scan finds every kind of change, reports nothing on an untouched tree, never lets
//! a rule touch a tracked path, infers deletions only inside the scope, and never saves a file
//! torn by a concurrent writer.

mod support;

use std::fs;

use javelin_capture::{
    LayerIndex, Origin,
    checkpoint::Checkpoint,
    index::{IndexEntry, Known},
    lock::SaveLock,
    scan::SavedChange,
    scan_layer,
    sink::{Recorded, SaveSink},
    stat::lstat,
};
use javelin_model::{ContentId, Mode, Position};
use support::*;

#[test]
fn an_untouched_tree_reports_nothing_and_hashes_nothing() {
    let mut fx = Fixture::new(&[
        ("a.txt", b"a"),
        ("src/lib.rs", b"fn x() {}"),
        ("src/deep/more.rs", b"1"),
    ]);
    let report = fx.scan();
    assert_eq!(report.saved, []);
    assert_eq!(report.held, []);
    assert_eq!(report.hashed, 0);
    assert_eq!(report.stats, 3);
    assert!(fx.sink.records.is_empty());
}

#[test]
fn content_add_delete_and_rename_are_saved() {
    let mut fx = Fixture::new(&[
        ("keep.txt", b"keep"),
        ("edit.txt", b"old"),
        ("gone.txt", b"x"),
        ("from.txt", b"moved"),
    ]);
    fx.write("edit.txt", b"new content");
    fx.write("dir/added.txt", b"added");
    fs::remove_file(fx.path("gone.txt")).unwrap();
    fs::create_dir_all(fx.path("to")).unwrap();
    fs::rename(fx.path("from.txt"), fx.path("to/renamed.txt")).unwrap();
    let report = fx.scan();
    assert_eq!(
        fx.logged("edit.txt"),
        Some(written(b"new content", Mode::File))
    );
    assert_eq!(
        fx.logged("dir/added.txt"),
        Some(written(b"added", Mode::File))
    );
    assert_eq!(fx.logged("gone.txt"), Some(Recorded::Delete));
    assert_eq!(fx.logged("from.txt"), Some(Recorded::Delete));
    assert_eq!(
        fx.logged("to/renamed.txt"),
        Some(written(b"moved", Mode::File))
    );
    assert_eq!(fx.logged("keep.txt"), None);
    assert_eq!(report.saved.len(), 5);
    // Positions rise one per save, deletes first.
    let positions: Vec<u64> = report.saved.iter().map(|s| s.position.get()).collect();
    assert_eq!(positions, [1, 2, 3, 4, 5]);
    assert_eq!(report.saved[0].change, SavedChange::Delete);
    // A second scan finds nothing new.
    assert_eq!(fx.scan().saved, []);
}

#[test]
fn a_same_size_rewrite_inside_the_timestamp_tick_is_caught() {
    let mut fx = Fixture::new(&[]);
    fx.write("f", b"aaaa");
    fx.scan();
    fx.write("f", b"bbbb");
    // Make the index claim the file's current stat for the old content, as a coarse clock
    // (or a tool restoring timestamps) would leave it. The stat was recorded just now, within
    // 2 s of its timestamps, so it vouches for nothing.
    let (_, stat) = lstat(&fx.path("f")).unwrap();
    let stale = IndexEntry {
        known: Known::Present {
            content: ContentId::of(b"aaaa"),
            mode: Mode::File,
            size: 4,
        },
        stat: Some(stat),
        trusted: false,
        position: Some(Position(1)),
    };
    {
        let _lock = SaveLock::acquire(&fx.dirs.control).unwrap();
        let mut index = LayerIndex::open(&fx.dirs.control, fx.sink.tail()).unwrap();
        index.record(p("f"), stale);
        index.write().unwrap();
    }
    let report = fx.scan();
    assert_eq!(report.hashed, 1);
    assert_eq!(fx.logged("f"), Some(written(b"bbbb", Mode::File)));
}

#[test]
fn a_settled_stat_is_trusted_without_hashing() {
    let mut fx = Fixture::new(&[("f", b"aaaa")]);
    fx.write("f", b"bbbb");
    let (_, stat) = lstat(&fx.path("f")).unwrap();
    {
        let _lock = SaveLock::acquire(&fx.dirs.control).unwrap();
        let mut index = LayerIndex::open(&fx.dirs.control, Position(1)).unwrap();
        index.record(
            p("f"),
            IndexEntry {
                known: Known::Base,
                stat: Some(stat),
                trusted: true,
                position: None,
            },
        );
        index.write().unwrap();
    }
    // A trusted stat that matches is believed: this is what keeps a scan to metadata only.
    let report = fx.scan();
    assert_eq!(report.hashed, 0);
    assert_eq!(report.saved, []);
}

#[test]
fn a_file_replaced_by_a_folder_and_back_is_saved_each_way() {
    let mut fx = Fixture::new(&[("x", b"file"), ("other", b"o")]);
    fs::remove_file(fx.path("x")).unwrap();
    fx.write("x/inner.txt", b"inside");
    fx.scan();
    assert_eq!(fx.logged("x"), Some(Recorded::Delete));
    assert_eq!(
        fx.logged("x/inner.txt"),
        Some(written(b"inside", Mode::File))
    );
    fs::remove_dir_all(fx.path("x")).unwrap();
    fx.write("x", b"file again");
    let report = fx.scan();
    assert_eq!(fx.logged("x/inner.txt"), Some(Recorded::Delete));
    assert_eq!(fx.logged("x"), Some(written(b"file again", Mode::File)));
    // The delete of the folder's file comes before the write of the file that replaced it.
    assert_eq!(report.saved[0].change, SavedChange::Delete);
}

#[cfg(unix)]
#[test]
fn mode_changes_and_symlink_retargets_are_saved_and_links_never_followed() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let mut fx = Fixture::new(&[
        ("run.sh", b"echo hi"),
        ("target-a", b"A"),
        ("target-b", b"B"),
    ]);
    symlink("target-a", fx.path("link")).unwrap();
    // The link is new to this Layer (the base was adopted before it existed).
    fx.scan();
    assert_eq!(fx.logged("link"), Some(written(b"target-a", Mode::Symlink)));
    fs::set_permissions(fx.path("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(fx.path("link")).unwrap();
    symlink("target-b", fx.path("link")).unwrap();
    // A link to a folder outside the Layer is a link, not a folder to walk.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.txt"), b"not ours").unwrap();
    symlink(outside.path(), fx.path("outside")).unwrap();
    let report = fx.scan();
    let run = report.saved.iter().find(|s| s.path == p("run.sh")).unwrap();
    assert_eq!(run.change, SavedChange::Mode);
    assert_eq!(
        fx.logged("run.sh"),
        Some(written(b"echo hi", Mode::Executable))
    );
    assert_eq!(fx.logged("link"), Some(written(b"target-b", Mode::Symlink)));
    assert!(matches!(
        fx.logged("outside"),
        Some(Recorded::Write {
            mode: Mode::Symlink,
            ..
        })
    ));
    assert!(
        fx.sink
            .latest()
            .keys()
            .all(|path| !path.as_str().starts_with("outside/"))
    );
}

#[test]
fn deletions_are_inferred_only_inside_the_scope() {
    let mut fx = Fixture::new(&[
        ("src/a.rs", b"a"),
        ("src/b.rs", b"b"),
        ("docs/guide.md", b"g"),
    ]);
    // A sparse Layer: docs/ was never materialized, and src/a.rs was really deleted.
    fs::remove_dir_all(fx.path("docs")).unwrap();
    fs::remove_file(fx.path("src/a.rs")).unwrap();
    // A write outside the scope is still a normal save.
    fx.write("tools/new.sh", b"new");
    let in_src = |path: &javelin_model::RepoPath| path.as_str().starts_with("src/");
    fx.with(|layer, sink| scan_layer(layer.with_scope(&in_src), sink).unwrap());
    assert_eq!(fx.logged("src/a.rs"), Some(Recorded::Delete));
    assert_eq!(fx.logged("docs/guide.md"), None);
    assert_eq!(fx.logged("tools/new.sh"), Some(written(b"new", Mode::File)));
}

#[test]
fn no_rule_ever_applies_to_a_tracked_path() {
    let tracked: &[(&str, &[u8])] = &[
        (".env", b"A=1"),
        (".DS_Store", b"junk"),
        ("node_modules/pkg/index.js", b"js"),
        ("Cargo.toml", b"[package]"),
        ("target/debug/out", b"bin"),
        ("dist/app.js", b"app"),
        ("build/gulpfile.ts", b"gulp"),
        ("certs/test.pem", b"cert"),
        (".ignore", b"x"),
        ("generated/x.ts", b"x"),
    ];
    let mut fx = Fixture::new(tracked);
    fx.write(".javelinignore", b"generated/\n");
    for (path, _) in tracked {
        fx.write(path, b"edited");
    }
    let report = fx.scan();
    assert_eq!(report.held, []);
    for (path, _) in tracked {
        assert_eq!(
            fx.logged(path),
            Some(written(b"edited", Mode::File)),
            "{path}"
        );
    }
    // A new file inside a tracked-but-ignored folder is new, so the folder's rule applies.
    fx.write("node_modules/pkg/new.js", b"new");
    fx.write("generated/y.ts", b"new");
    let report = fx.scan();
    assert_eq!(report.saved, []);
    assert_eq!(report.ignored.len(), 2);
}

#[test]
fn new_paths_follow_the_rules_and_status_counts_the_default_ignores() {
    let mut fx = Fixture::new(&[("src/main.rs", b"fn main() {}")]);
    fx.write(".env.local", b"TOKEN=x");
    fx.write(".env.example", b"TOKEN=");
    fx.write("web/node_modules/a/index.js", b"js");
    fx.write("Cargo.toml", b"[package]");
    fx.write("target/debug/app", b"bin");
    fx.write("py/.venv/pyvenv.cfg", b"home = /usr");
    fx.write("py/.venv/lib/x.py", b"x");
    fx.write("notes.tmp", b"tmp");
    fx.write(".javelinignore", b"*.tmp\n");
    fx.write("dist/bundle.js", b"bundle");
    fx.write("keys/server.key", b"key");
    let report = fx.scan();
    for saved in [".env.example", "Cargo.toml", ".javelinignore"] {
        assert!(fx.logged(saved).is_some(), "{saved}");
    }
    for ignored in [
        ".env.local",
        "web/node_modules/a/index.js",
        "target/debug/app",
        "py/.venv/lib/x.py",
        "notes.tmp",
    ] {
        assert_eq!(fx.logged(ignored), None, "{ignored}");
    }
    let mut listed: Vec<(String, Option<Origin>)> = report
        .ignored
        .iter()
        .map(|i| (i.path.to_string(), i.origin))
        .collect();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        listed,
        [
            (".env.local".into(), Some(Origin::Default)),
            ("notes.tmp".into(), Some(Origin::Repo)),
            ("py/.venv".into(), Some(Origin::Default)),
            ("target".into(), Some(Origin::Default)),
            ("web/node_modules".into(), Some(Origin::Default)),
        ]
    );
    assert_eq!(report.ignored_by_default(), 4);
    let mut held: Vec<String> = report.held.iter().map(|h| h.path.to_string()).collect();
    held.sort();
    assert_eq!(held, ["dist/bundle.js", "keys/server.key"]);
}

#[test]
fn the_pre_publish_scan_catches_a_write_no_hook_or_journal_reported() {
    let mut fx = Fixture::new(&[("a.txt", b"a")]);
    fx.write("a.txt", b"hooked");
    fx.hook(&["a.txt"]);
    // A background process writes; nothing reports it, and the journal says all is clean.
    fx.write("quiet.txt", b"unreported");
    fx.write("a.txt", b"changed again quietly");
    let mut source = FakeSource::clean();
    let done = fx.checkpoint(Some(&mut source));
    assert!(matches!(done, Checkpoint::Complete { .. }));
    assert_eq!(fx.logged("quiet.txt"), None);
    fx.scan();
    assert_eq!(
        fx.logged("quiet.txt"),
        Some(written(b"unreported", Mode::File))
    );
    assert_eq!(
        fx.logged("a.txt"),
        Some(written(b"changed again quietly", Mode::File))
    );
}

#[test]
fn a_file_rewritten_during_its_save_is_never_saved_torn() {
    use std::{
        io::{Seek, SeekFrom, Write},
        sync::atomic::{AtomicBool, Ordering},
    };
    const SIZE: usize = 256 * 1024;
    let patterns: Vec<Vec<u8>> = (b'a'..=b'h').map(|b| vec![b; SIZE]).collect();
    let mut fx = Fixture::new(&[]);
    fx.write("hot.bin", &patterns[0]);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let path = fx.path("hot.bin");
        let writer = scope.spawn(|| {
            let mut file = fs::OpenOptions::new().write(true).open(path).unwrap();
            let mut n = 0;
            // Each pass overwrites the whole file in place, so every state between passes is
            // one whole pattern and any mix is a torn read.
            while !stop.load(Ordering::Relaxed) {
                file.seek(SeekFrom::Start(0)).unwrap();
                file.write_all(&patterns[n % patterns.len()]).unwrap();
                n += 1;
            }
        });
        for _ in 0..200 {
            fx.hook(&["hot.bin"]);
        }
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
    });
    // Once the writer is done the file is still, and the scan Publish runs saves it on every
    // volume (where reads rely on timestamps, after waiting out the read window).
    let report = fx.scan();
    assert_eq!(report.unread(), []);
    assert!(!fx.sink.records.is_empty());
    for (_, _, recorded) in &fx.sink.records {
        let Recorded::Write { content, .. } = recorded else {
            panic!("{recorded:?}")
        };
        let bytes = &fx.sink.bytes[content];
        assert!(
            patterns.contains(bytes),
            "a torn save: {} bytes mixing {:?}",
            bytes.len(),
            {
                let mut kinds: Vec<u8> = bytes.clone();
                kinds.sort();
                kinds.dedup();
                kinds
            }
        );
    }
}
