use std::{cell::Cell, collections::BTreeMap, fs};

use javelin_model::{Mode, RepoPath};

use super::*;
#[cfg(unix)]
use crate::testkit::{self, Holder};
use crate::{
    procs::{Snapshot, Uninspectable},
    testkit::{Layout, index, tree, write_tree},
};

fn path(text: &str) -> RepoPath {
    RepoPath::parse(text).unwrap()
}

fn checked(layout: &Layout, tracked: &BTreeMap<String, String>) -> ByteCheck {
    ByteCheck {
        files: index(tracked),
        disposable: [path(".next")].into(),
        stash: layout.paths.stash.clone(),
        save_lock: layout.paths.save_lock.clone(),
    }
}

fn trash_layer(layout: &Layout, check: Option<ByteCheck>) -> ItemId {
    let entries = count_entries(&layout.paths.folder).unwrap() + 1;
    layout
        .trash
        .trash_folder(FolderItem {
            id: None,
            kind: ItemKind::Close,
            layer: Some(layout.paths.layer),
            entries,
            source: layout.paths.folder.clone(),
            key: None,
            check,
        })
        .unwrap()
}

fn tracked_of(files: &[(&str, &str)]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect()
}

const TRACKED: [(&str, &str); 3] = [
    ("a.txt", "alpha"),
    ("dir/b.txt", "bravo"),
    (".next/tracked.js", "t"),
];

#[test]
fn a_checked_item_is_deleted_once_every_file_passes_and_every_entry_is_credited() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    write_tree(
        &layout.paths.folder,
        &[(".next/cache/untracked.bin", "cache")],
    );
    let id = trash_layer(&layout, Some(checked(&layout, &tracked_of(&TRACKED))));
    assert!(!layout.paths.folder.exists());
    let record = layout.trash.record(&id).unwrap().unwrap();
    assert!(record.moved);
    // 4 files and 4 folders, counting the item's own folder.
    assert_eq!(record.entries, 8);

    let credited = Cell::new(0);
    let mut options = DrainOptions::new(Uninspectable::OtherUsersIgnored);
    options.batch = 2;
    let report = layout
        .trash
        .drain(&options, &NoLoad, &mut |event| {
            if let DrainEvent::Unlinked { entries, .. } = event {
                credited.set(credited.get() + entries);
            }
        })
        .unwrap();
    assert!(report.ran);
    assert_eq!(report.retired, [id]);
    assert!(report.stashed.is_empty());
    assert_eq!(credited.get(), 8);
    assert!(!record.trash_path.exists());
    assert_eq!(layout.trash.record(&id).unwrap(), None);
    assert!(tree(&layout.paths.stash).is_empty());
}

#[test]
fn a_covered_file_rewritten_with_its_size_and_times_restored_is_stashed_not_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    let id = trash_layer(&layout, Some(checked(&layout, &tracked_of(&TRACKED))));
    let moved = layout
        .trash
        .record(&id)
        .unwrap()
        .unwrap()
        .trash_path
        .join("a.txt");
    let before = fs::metadata(&moved).unwrap();
    // Same length, then the old times put back: stat evidence says nothing changed.
    fs::write(&moved, "ALPHA").unwrap();
    fs::File::options()
        .write(true)
        .open(&moved)
        .unwrap()
        .set_times(
            fs::FileTimes::new()
                .set_accessed(before.accessed().unwrap())
                .set_modified(before.modified().unwrap()),
        )
        .unwrap();
    assert_eq!(
        fs::metadata(&moved).unwrap().modified().unwrap(),
        before.modified().unwrap()
    );

    let report = layout.drain();
    assert_eq!(report.retired, [id]);
    assert_eq!(report.stashed.len(), 1);
    assert_eq!(report.stashed[0].reason, StashReason::Changed);
    assert_eq!(
        tree(&layout.paths.stash),
        BTreeMap::from([("a.txt".to_string(), "ALPHA".to_string())])
    );
}

#[test]
fn files_with_no_entry_are_kept_except_untracked_files_in_disposable_folders() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    write_tree(
        &layout.paths.folder,
        &[
            ("notes.md", "mine"),
            ("dir/new.rs", "new"),
            (".next/cache/x", "cache"),
            ("odd:name", "colon"),
        ],
    );
    // A tracked file inside the disposable folder is still checked.
    let id = trash_layer(&layout, Some(checked(&layout, &tracked_of(&TRACKED))));
    let item = layout.trash.record(&id).unwrap().unwrap().trash_path;
    fs::write(item.join(".next/tracked.js"), "T").unwrap();

    let report = layout.drain();
    assert_eq!(report.retired, [id]);
    let stash = tree(&layout.paths.stash);
    assert_eq!(
        stash,
        BTreeMap::from([
            (".next/tracked.js".to_string(), "T".to_string()),
            ("dir/new.rs".to_string(), "new".to_string()),
            ("notes.md".to_string(), "mine".to_string()),
            ("odd:name".to_string(), "colon".to_string()),
        ])
    );
    let unlisted = report
        .stashed
        .iter()
        .filter(|s| s.reason == StashReason::Unlisted)
        .count();
    assert_eq!(unlisted, 3);
}

#[test]
fn a_mismatch_never_overwrites_the_stash_it_is_kept_beside_as_a_recovery_copy() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.stash, &[("notes.md", "already stashed")]);
    write_tree(&layout.paths.folder, &[("notes.md", "newer")]);
    let id = trash_layer(&layout, Some(checked(&layout, &BTreeMap::new())));
    layout.drain();
    let stash = tree(&layout.paths.stash);
    assert_eq!(stash["notes.md"], "already stashed");
    assert_eq!(stash[&format!("notes.md.javelin-recovered-{id}")], "newer");
}

#[cfg(unix)]
#[test]
fn a_file_open_for_writing_or_mapped_is_not_deleted_while_it_is() {
    for role in ["write", "map"] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        write_tree(&layout.paths.folder, &TRACKED);
        let id = trash_layer(&layout, Some(checked(&layout, &tracked_of(&TRACKED))));
        let item = layout.trash.record(&id).unwrap().unwrap().trash_path;
        let holder = Holder::spawn(role, &item.join("a.txt"));
        let report = layout.drain();
        assert_eq!(report.busy, [id], "{role}");
        assert_eq!(fs::read_to_string(item.join("a.txt")).unwrap(), "alpha");
        assert!(
            !item.join("dir/b.txt").exists(),
            "{role}: the rest still drains"
        );
        drop(holder);
        let report = layout.drain();
        assert_eq!(report.retired, [id], "{role}");
        assert!(!item.exists());
        assert!(tree(&layout.paths.stash).is_empty());
    }
}

#[cfg(unix)]
#[test]
fn a_process_working_inside_an_item_holds_the_whole_item() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    let id = trash_layer(&layout, Some(checked(&layout, &tracked_of(&TRACKED))));
    let item = layout.trash.record(&id).unwrap().unwrap().trash_path;
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(item.join("dir"))
        .spawn()
        .unwrap();
    let report = layout.drain();
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(report.busy, [id]);
    assert_eq!(tree(&item).len(), 3);
    assert_eq!(layout.drain().retired, [id]);
}

#[cfg(unix)]
#[test]
fn an_open_folder_handle_inside_an_item_holds_the_whole_item() {
    // A process holding a folder open inside the item can open files relative to it after the
    // drainer's snapshot, so the whole item waits.
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    let id = trash_layer(&layout, Some(checked(&layout, &tracked_of(&TRACKED))));
    let item = layout.trash.record(&id).unwrap().unwrap().trash_path;
    let holder = Holder::spawn("read", &item.join("dir"));
    let report = layout.drain();
    assert_eq!(report.busy, [id]);
    assert_eq!(tree(&item).len(), 3);
    drop(holder);
    assert_eq!(layout.drain().retired, [id]);
}

#[cfg(unix)]
#[test]
fn an_untracked_file_in_a_disposable_folder_is_not_deleted_while_a_process_holds_it() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &[(".next/cache/x.bin", "cache")]);
    // Held through a hard link outside the item, so only the per-file check can see it.
    let outside = dir.path().join("link.bin");
    fs::hard_link(layout.paths.folder.join(".next/cache/x.bin"), &outside).unwrap();
    let id = trash_layer(&layout, Some(checked(&layout, &BTreeMap::new())));
    let item = layout.trash.record(&id).unwrap().unwrap().trash_path;
    let holder = Holder::spawn("write", &outside);
    let report = layout.drain();
    assert_eq!(report.busy, [id]);
    assert!(item.join(".next/cache/x.bin").exists());
    drop(holder);
    assert_eq!(layout.drain().retired, [id]);
}

#[test]
fn an_unrecorded_folder_in_the_trash_is_reported_and_left() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.trash.dir().join("stray"), &[("keep.txt", "keep")]);
    let report = layout.drain();
    assert_eq!(report.unrecorded, [layout.trash.dir().join("stray")]);
    assert_eq!(
        fs::read_to_string(layout.trash.dir().join("stray/keep.txt")).unwrap(),
        "keep"
    );
    assert!(layout.trash.list().unwrap().unrecorded.len() == 1);
}

#[test]
fn unchecked_items_are_deleted_without_reading_and_frozen_trees_unfreeze_as_they_go() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    let tree_root = dir.path().join("store/key-1");
    write_tree(
        &tree_root,
        &[
            ("pkg/index.js", "x"),
            ("pkg/lib/a.js", "y"),
            (".bin/tool", "z"),
        ],
    );
    #[cfg(unix)]
    freeze_tree(&tree_root);
    // Eviction lifts only the top folder's rename block; the drainer does the rest.
    freeze::unfreeze(&tree_root).unwrap();
    let id = layout
        .trash
        .trash_folder(FolderItem {
            id: None,
            kind: ItemKind::Eviction,
            layer: None,
            entries: 7,
            source: tree_root.clone(),
            key: Some("key-1".into()),
            check: None,
        })
        .unwrap();
    let report = layout.drain();
    assert_eq!(report.retired, [id]);
    assert_eq!(report.unlinked, 7);
    assert!(!layout.trash.dir().join(id.to_string()).exists());
}

/// Read-only files and folders; on macOS also the user immutable flag and a deny-delete ACL.
#[cfg(unix)]
fn freeze_tree(root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut dirs = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else {
                fs::set_permissions(entry.path(), fs::Permissions::from_mode(0o444)).unwrap();
                #[cfg(target_vendor = "apple")]
                {
                    let c = crate::trash::rename::c_path(&entry.path()).unwrap();
                    // SAFETY: a NUL-terminated path that outlives the call.
                    assert_eq!(unsafe { libc::chflags(c.as_ptr(), libc::UF_IMMUTABLE) }, 0);
                }
            }
        }
        dirs.push(dir);
    }
    for dir in dirs.iter().rev() {
        #[cfg(target_vendor = "apple")]
        assert!(
            std::process::Command::new("/bin/chmod")
                .args([
                    "+a",
                    "everyone deny delete,delete_child,add_file,add_subdirectory"
                ])
                .arg(dir)
                .status()
                .unwrap()
                .success()
        );
        if dir != root {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
    }
}

#[test]
fn only_one_drainer_runs_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    let _held = javelin_os::FileLock::acquire(&dir.path().join("records/drain.lock")).unwrap();
    assert!(!layout.drain().ran);
}

#[test]
fn the_pause_rule_pauses_over_target_unless_an_admission_waits() {
    assert!(should_pause(true, false));
    assert!(!should_pause(true, true));
    assert!(!should_pause(false, false));
    assert!(!should_pause(false, true));

    struct Probe {
        over: Cell<u32>,
        admission: bool,
        waits: Cell<u32>,
    }
    impl Load for Probe {
        fn over_target(&self) -> bool {
            self.over.get() > 0
        }
        fn admission_waiting(&self) -> bool {
            self.admission
        }
        fn wait(&self) {
            self.waits.set(self.waits.get() + 1);
            self.over.set(self.over.get() - 1);
        }
    }
    for (admission, expected_waits) in [(false, 3), (true, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        write_tree(&layout.paths.folder, &TRACKED);
        trash_layer(&layout, None);
        let probe = Probe {
            over: Cell::new(3),
            admission,
            waits: Cell::new(0),
        };
        let mut options = DrainOptions::new(Uninspectable::OtherUsersIgnored);
        options.batch = 1;
        options.pause_on_load = true;
        let report = layout.trash.drain(&options, &probe, &mut |_| {}).unwrap();
        assert_eq!(report.retired.len(), 1);
        assert_eq!(
            probe.waits.get(),
            expected_waits,
            "admission waiting: {admission}"
        );
    }
}

#[test]
fn recovery_retires_a_record_whose_folder_was_rebuilt_at_the_same_path() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    let identity = Identity::of(&layout.paths.folder).unwrap().unwrap();
    // The state a kill after the record and before the rename leaves.
    let id = ItemId::generate().unwrap();
    let record = Record {
        layer: Some(layout.paths.layer),
        ..layout.trash.new_record(
            id,
            ItemKind::Close,
            &layout.paths.folder,
            Shape::Folder { identity },
        )
    };
    layout.trash.write_record(&record).unwrap();
    // Then the folder is removed and a new one built at the same path.
    fs::remove_dir_all(&layout.paths.folder).unwrap();
    write_tree(&layout.paths.folder, &[("rebuilt.txt", "new")]);
    assert_ne!(
        Identity::of(&layout.paths.folder).unwrap().unwrap(),
        identity
    );

    let recovery = layout.trash.recover().unwrap();
    assert_eq!(recovery.retired, [id]);
    assert_eq!(
        tree(&layout.paths.folder),
        BTreeMap::from([("rebuilt.txt".to_string(), "new".to_string())])
    );
    assert!(layout.trash.list().unwrap().records.is_empty());
}

#[test]
fn an_owner_and_a_recovery_racing_on_one_move_both_end_with_the_item_moved() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &TRACKED);
    let identity = Identity::of(&layout.paths.folder).unwrap().unwrap();
    let id = ItemId::generate().unwrap();
    let record = layout.trash.new_record(
        id,
        ItemKind::Close,
        &layout.paths.folder,
        Shape::Folder { identity },
    );
    layout.trash.write_record(&record).unwrap();
    // The drainer's recovery wins the rename; the owner then resumes with the same ID.
    assert_eq!(layout.trash.finish_move(&id).unwrap(), MoveOutcome::Redone);
    let again = layout.trash.trash_folder(FolderItem {
        id: Some(id),
        kind: ItemKind::Close,
        layer: None,
        entries: 0,
        source: layout.paths.folder.clone(),
        key: None,
        check: None,
    });
    assert_eq!(again.unwrap(), id);
    assert!(layout.trash.record(&id).unwrap().unwrap().moved);
    assert!(layout.trash.list().unwrap().unrecorded.is_empty());
}

#[cfg(unix)]
#[test]
fn a_trash_move_killed_at_each_step_is_finished_by_recovery_and_loses_nothing() {
    let (all, tracked) = testkit::layer_fixture();
    for (point, outcome) in [
        ("trash:recorded", "redone"),
        ("trash:renamed", "marked"),
        ("trash:flushed", "marked"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        write_tree(&layout.paths.folder, &all);
        assert!(
            testkit::run_killed("trash-folder", dir.path(), point),
            "{point}"
        );
        let recovery = layout.trash.recover().unwrap();
        let ids = if outcome == "redone" {
            &recovery.redone
        } else {
            &recovery.marked
        };
        assert_eq!(ids.len(), 1, "{point}: {recovery:?}");
        assert!(!layout.paths.folder.exists());
        let report = layout.drain();
        assert_eq!(report.retired.len(), 1, "{point}");
        // Everything untracked survives in the stash (the close named only .next disposable);
        // tracked files passed the check.
        let mut expected: BTreeMap<String, String> = tracked_of(&all);
        expected.retain(|path, _| !tracked.contains_key(path) && !path.starts_with(".next/"));
        assert_eq!(tree(&layout.paths.stash), expected, "{point}");
    }
}

/// Prepares a trashed Layer whose item holds an unchanged tracked file, a changed one and an
/// unlisted one, so a drain has every outcome.
#[cfg(unix)]
fn trashed_mix(layout: &Layout) -> (BTreeMap<String, String>, BTreeMap<String, String>) {
    let tracked: BTreeMap<String, String> = (0..12)
        .map(|i| (format!("t/{i:02}.txt"), format!("tracked {i}")))
        .collect();
    let files: Vec<(&str, &str)> = tracked
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    write_tree(&layout.paths.folder, &files);
    write_tree(
        &layout.paths.folder,
        &[("u/one.txt", "unlisted one"), ("u/two.txt", "unlisted two")],
    );
    let id = trash_layer(layout, Some(checked(layout, &tracked)));
    let item = layout.trash.record(&id).unwrap().unwrap().trash_path;
    fs::write(item.join("t/03.txt"), "CHANGED 3").unwrap();
    fs::write(item.join("t/07.txt"), "CHANGED 7").unwrap();
    let kept = BTreeMap::from([
        ("t/03.txt".to_string(), "CHANGED 3".to_string()),
        ("t/07.txt".to_string(), "CHANGED 7".to_string()),
        ("u/one.txt".to_string(), "unlisted one".to_string()),
        ("u/two.txt".to_string(), "unlisted two".to_string()),
    ]);
    (tracked, kept)
}

#[cfg(unix)]
#[test]
fn a_drain_killed_at_varied_points_resumes_and_loses_nothing() {
    for point in [
        "drain:verified#1",
        "drain:unlinked#5",
        "drain:verified#9",
        "drain:stashed#1",
        "drain:stashed#3",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        let (_, kept) = trashed_mix(&layout);
        assert!(testkit::run_killed("drain", dir.path(), point), "{point}");
        let report = layout.drain();
        assert_eq!(report.retired.len(), 1, "{point}");
        assert!(report.unrecorded.is_empty());
        // Only tracked, unchanged files are gone; every other file is in the stash.
        assert_eq!(tree(&layout.paths.stash), kept, "{point}");
        assert_eq!(fs::read_dir(layout.trash.dir()).unwrap().count(), 0);
    }
}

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

#[cfg(unix)]
#[test]
fn an_update_killed_mid_swap_is_finished_by_its_own_recovery() {
    // The child can't share the closure, so the kill is replayed by hand: record written,
    // one path staged and swapped, the next staged only, the last not staged at all.
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(
        &layout.paths.folder,
        &[("a", "old a"), ("b", "old b"), ("c", "old c")],
    );
    let e = |text: &str| Expected::of_bytes(text.as_bytes(), Mode::File);
    let id = layout
        .trash
        .begin_file_set(FileSetItem {
            kind: ItemKind::Update,
            layer: Some(layout.paths.layer),
            entries: 3,
            source: layout.paths.folder.clone(),
            paths: vec![path("a"), path("b"), path("c")],
            incoming: BTreeMap::from([
                (path("a"), e("new a")),
                (path("b"), e("new b")),
                (path("c"), e("new c")),
            ]),
            check: Some(ByteCheck {
                files: BTreeMap::from([
                    (path("a"), e("old a")),
                    (path("b"), e("old b")),
                    (path("c"), e("old c")),
                ]),
                disposable: Default::default(),
                stash: layout.paths.stash.clone(),
                save_lock: layout.paths.save_lock.clone(),
            }),
        })
        .unwrap();
    fs::write(layout.trash.file_set_path(&id, &path("a")), "new a").unwrap();
    rename::exchange(
        &layout.trash.file_set_path(&id, &path("a")),
        &layout.paths.folder.join("a"),
    )
    .unwrap();
    fs::write(layout.trash.file_set_path(&id, &path("b")), "new b").unwrap();
    assert_eq!(layout.trash.recover().unwrap().waiting, [id]);
    assert!(
        layout.drain().retired.is_empty(),
        "an unmoved file set never drains"
    );

    let target = update::Target {
        trash: &layout.trash,
        layer: layout.paths.layer,
        folder: &layout.paths.folder,
        stash: &layout.paths.stash,
        save_lock: &layout.paths.save_lock,
    };
    let snapshot = Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap();
    let staged = std::cell::RefCell::new(vec![]);
    update::recover(
        &target,
        &id,
        &mut |p, to| {
            staged.borrow_mut().push(p.clone());
            fs::write(to, format!("new {p}"))
        },
        &snapshot,
    )
    .unwrap();
    assert_eq!(*staged.borrow(), [path("c")]);
    assert_eq!(
        tree(&layout.paths.folder),
        BTreeMap::from([
            ("a".into(), "new a".into()),
            ("b".into(), "new b".into()),
            ("c".into(), "new c".into())
        ])
    );
    assert_eq!(layout.drain().retired, [id]);
    assert!(tree(&layout.paths.stash).is_empty());
}
