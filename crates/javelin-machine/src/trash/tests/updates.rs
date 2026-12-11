//! Update: swaps, skips and recovery.

use super::*;

#[test]
fn update_swaps_files_in_and_a_late_write_through_an_old_handle_is_kept() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(
        &layout.paths.folder,
        &[
            ("a.txt", "old a"),
            ("gone.txt", "old gone"),
            ("local.txt", "mine"),
        ],
    );
    let mut handle = fs::OpenOptions::new()
        .append(true)
        .open(layout.paths.folder.join("a.txt"))
        .unwrap();
    let old = |text: &str| Expected::of_bytes(text.as_bytes(), Mode::File);
    let changes = [
        update::Change::Write {
            path: path("a.txt"),
            old: Some(old("old a")),
            new: old("new a"),
        },
        update::Change::Write {
            path: path("sub/added.txt"),
            old: None,
            new: old("added"),
        },
        update::Change::Write {
            path: path("local.txt"),
            old: None,
            new: old("theirs"),
        },
        update::Change::Delete {
            path: path("gone.txt"),
            old: old("old gone"),
        },
    ];
    let incoming = BTreeMap::from([
        ("a.txt", "new a"),
        ("sub/added.txt", "added"),
        ("local.txt", "theirs"),
    ]);
    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    let applied = update::apply(
        &target,
        ItemKind::Update,
        &changes,
        &mut |p, to| fs::write(to, incoming[p.as_str()]),
        &snapshot,
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(applied.replaced, [path("a.txt"), path("local.txt")]);
    assert_eq!(applied.added, [path("sub/added.txt")]);
    assert_eq!(applied.deleted, [path("gone.txt")]);
    assert_eq!(
        tree(&layout.paths.folder),
        BTreeMap::from([
            ("a.txt".to_string(), "new a".to_string()),
            ("local.txt".to_string(), "theirs".to_string()),
            ("sub/added.txt".to_string(), "added".to_string()),
        ])
    );
    // A tool still holding the old file writes to it after the swap.
    handle.write_all(b" + late").unwrap();
    drop(handle);
    let report = layout.drain();
    assert_eq!(report.retired.len(), 1);
    assert_eq!(
        tree(&layout.paths.stash),
        BTreeMap::from([
            ("a.txt".to_string(), "old a + late".to_string()),
            ("local.txt".to_string(), "mine".to_string())
        ])
    );
}

#[cfg(unix)]
#[test]
fn update_skips_a_path_mapped_writable_and_names_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &[("m.bin", "mapped bytes")]);
    let holder = Holder::spawn("map", &layout.paths.folder.join("m.bin"));
    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let change = update::Change::Write {
        path: path("m.bin"),
        old: Some(Expected::of_bytes(b"mapped bytes", Mode::File)),
        new: Expected::of_bytes(b"new", Mode::File),
    };
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    let applied = update::apply(
        &target,
        ItemKind::Update,
        &[change],
        &mut |_, to| fs::write(to, "new"),
        &snapshot,
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(applied.skipped.len(), 1);
    assert!(applied.skipped[0].pids.contains(&holder.pid()));
    assert_eq!(
        fs::read_to_string(layout.paths.folder.join("m.bin")).unwrap(),
        "mapped bytes"
    );
    assert_eq!(layout.drain().retired.len(), 1);
    assert!(tree(&layout.paths.stash).is_empty());
}

/// The Layer the "update" scenario changes: three tracked files the Update replaces and one
/// it adds.
#[cfg(unix)]
fn update_fixture(layout: &Layout) {
    write_tree(
        &layout.paths.folder,
        &[("a", "old a"), ("b", "old b"), ("c", "old c")],
    );
}

#[cfg(unix)]
fn recover_update(layout: &Layout, id: &ItemId) -> update::Applied {
    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    update::recover(&target, id, &mut testkit::stage_new, &snapshot, &mut |_| {
        Ok(())
    })
    .unwrap()
}

#[cfg(unix)]
fn the_update(layout: &Layout) -> ItemId {
    let listing = layout.trash.list().unwrap();
    assert_eq!(listing.records.len(), 1, "{listing:?}");
    listing.records[0].id
}

#[cfg(unix)]
#[test]
fn an_update_killed_at_each_step_is_finished_by_its_own_recovery() {
    for point in [
        "fileset:recorded",
        "fileset:made",
        "update:recorded",
        "update:staged#2",
        "update:identified",
        "update:settled#1",
        "update:settled#3",
        "update:skips-recorded",
        "update:skips-reported",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        update_fixture(&layout);
        assert!(testkit::run_killed("update", dir.path(), point), "{point}");
        let id = the_update(&layout);
        assert_eq!(layout.trash.recover().unwrap().waiting, [id], "{point}");
        assert!(
            layout.drain().retired.is_empty(),
            "{point}: an unmoved file set never drains"
        );
        let applied = recover_update(&layout, &id);
        let expected = if applied.item.is_none() {
            // Killed before the item existed: undone, the Layer untouched.
            BTreeMap::from([
                ("a".into(), "old a".into()),
                ("b".into(), "old b".into()),
                ("c".into(), "old c".into()),
            ])
        } else {
            BTreeMap::from([
                ("a".into(), "new a".into()),
                ("b".into(), "new b".into()),
                ("c".into(), "new c".into()),
                ("d".into(), "new d".into()),
            ])
        };
        assert_eq!(tree(&layout.paths.folder), expected, "{point}");
        layout.drain();
        assert!(tree(&layout.paths.stash).is_empty(), "{point}");
        assert!(layout.trash.list().unwrap().records.is_empty(), "{point}");
        assert_eq!(
            fs::read_dir(layout.trash.dir()).unwrap().count(),
            0,
            "{point}"
        );
    }
}

#[cfg(unix)]
#[test]
fn recovery_after_a_swap_keeps_displaced_bytes_even_when_the_installed_file_was_replaced() {
    // Killed right after the first swap; then an editor replaces the installed file (a new
    // file renamed over it) and a tool still holding the displaced file writes to it.
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    update_fixture(&layout);
    assert!(testkit::run_killed(
        "update",
        dir.path(),
        "update:settled#1"
    ));
    let id = the_update(&layout);
    let displaced = layout.trash.file_set_path(&id, &path("a"));
    assert_eq!(fs::read_to_string(&displaced).unwrap(), "old a");
    fs::write(&displaced, "old a + late write").unwrap();
    let edited = dir.path().join("edited");
    fs::write(&edited, "edited after the swap").unwrap();
    fs::rename(&edited, layout.paths.folder.join("a")).unwrap();

    recover_update(&layout, &id);
    assert_eq!(
        fs::read_to_string(layout.paths.folder.join("a")).unwrap(),
        "edited after the swap"
    );
    layout.drain();
    assert_eq!(
        tree(&layout.paths.stash),
        BTreeMap::from([("a".to_string(), "old a + late write".to_string())])
    );
}

#[cfg(unix)]
#[test]
fn a_skipped_path_is_durable_before_the_item_drains_and_recovery_hands_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    update_fixture(&layout);
    let holder = Holder::spawn("map", &layout.paths.folder.join("b"));
    // Killed after the skip is in the record, before the caller recorded it.
    assert!(testkit::run_killed(
        "update",
        dir.path(),
        "update:skips-recorded"
    ));
    assert!(!dir.path().join("skips.txt").exists());
    let id = the_update(&layout);
    assert!(
        layout.drain().retired.is_empty(),
        "not drainable before the skips are recorded"
    );
    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    let reported = std::cell::RefCell::new(Vec::new());
    let applied = update::recover(
        &target,
        &id,
        &mut testkit::stage_new,
        &snapshot,
        &mut |skipped| {
            reported.borrow_mut().extend(skipped.iter().cloned());
            Ok(())
        },
    )
    .unwrap();
    let reported = reported.into_inner();
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].path, path("b"));
    assert!(reported[0].pids.contains(&holder.pid()));
    assert_eq!(
        reported[0].old,
        Some(Expected::of_bytes(b"old b", Mode::File))
    );
    assert_eq!(
        reported[0].new,
        Some(Expected::of_bytes(b"new b", Mode::File))
    );
    assert_eq!(applied.skipped, reported);
    assert_eq!(
        fs::read_to_string(layout.paths.folder.join("b")).unwrap(),
        "old b"
    );
    // Once moved, recovery still hands the skips back from the record.
    let again = recover_update(&layout, &id);
    assert_eq!(again.skipped, reported);
    drop(holder);
    assert_eq!(layout.drain().retired, [id]);
}

#[cfg(unix)]
#[test]
fn an_update_never_moves_anything_through_a_linked_folder() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &[("keep.txt", "keep")]);
    write_tree(elsewhere.path(), &[("victim.txt", "outside")]);
    std::os::unix::fs::symlink(elsewhere.path(), layout.paths.folder.join("sub")).unwrap();
    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let e = |text: &str| Expected::of_bytes(text.as_bytes(), Mode::File);
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    // A delete through the link finds nothing to delete.
    update::apply(
        &target,
        ItemKind::Update,
        &[update::Change::Delete {
            path: path("sub/victim.txt"),
            old: e("outside"),
        }],
        &mut |_, _| Ok(()),
        &snapshot,
        &mut |_| Ok(()),
    )
    .unwrap();
    // A write through the link is refused.
    let refused = update::apply(
        &target,
        ItemKind::Update,
        &[update::Change::Write {
            path: path("sub/victim.txt"),
            old: Some(e("outside")),
            new: e("replaced"),
        }],
        &mut |_, to| fs::write(to, "replaced"),
        &snapshot,
        &mut |_| Ok(()),
    );
    assert!(refused.is_err());
    assert_eq!(
        fs::read_to_string(elsewhere.path().join("victim.txt")).unwrap(),
        "outside"
    );
    assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 1);
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
#[test]
fn where_there_is_no_atomic_exchange_an_update_refuses_before_any_change() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &[("a.txt", "old")]);
    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    let error = update::apply(
        &target,
        ItemKind::Update,
        &[update::Change::Write {
            path: path("added.txt"),
            old: None,
            new: Expected::of_bytes(b"new", Mode::File),
        }],
        &mut |_, to| fs::write(to, "new"),
        &snapshot,
        &mut |_| Ok(()),
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert!(!layout.paths.folder.join("added.txt").exists());
    assert_eq!(fs::read_dir(layout.trash.dir()).unwrap().count(), 0);
}
