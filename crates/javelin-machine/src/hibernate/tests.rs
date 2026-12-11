use std::{collections::BTreeMap, fs, time::SystemTime};

use super::*;
use crate::{
    procs::Uninspectable,
    testkit::{FakeReconciler, Layout, kept, layer_fixture, rebuild_from, tree, write_tree},
};

type Fresh = (
    tempfile::TempDir,
    Layout,
    Vec<(&'static str, &'static str)>,
    BTreeMap<String, String>,
);

const POLICY: Uninspectable = Uninspectable::OtherUsersIgnored;

fn fresh() -> Fresh {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    let (all, tracked) = layer_fixture();
    write_tree(&layout.paths.folder, &all);
    (dir, layout, all, tracked)
}

fn quiet(tracked: &BTreeMap<String, String>) -> FakeReconciler {
    FakeReconciler {
        tracked: tracked.clone(),
        saved: 0,
        during: None,
    }
}

fn strings(map: &[(&str, &str)]) -> BTreeMap<String, String> {
    map.iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect()
}

fn marker_only(layout: &Layout) -> bool {
    tree(&layout.paths.folder).keys().eq([MARKER])
}

#[test]
fn hibernation_stashes_what_the_log_cannot_rebuild_and_reopen_restores_the_layer() {
    let (_dir, layout, all, tracked) = fresh();
    let outcome = hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut quiet(&tracked),
        POLICY,
    )
    .unwrap();
    let Outcome::Hibernated { item, .. } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(marker_only(&layout));
    assert!(
        fs::read_to_string(layout.paths.folder.join(MARKER))
            .unwrap()
            .contains("javelin layer open")
    );
    assert!(!layout.paths.aside.exists() && !layout.paths.intent.exists());
    // Ignored and local files, the dependency tree and the Python environment are stashed;
    // tracked files and reproducible caches wait in the trash for the byte check.
    let mut stashed = kept(&all);
    stashed.retain(|path, _| !tracked.contains_key(path));
    assert_eq!(tree(&layout.paths.stash), stashed);
    let record = layout.trash.record(&item).unwrap().unwrap();
    assert_eq!(record.kind, crate::trash::ItemKind::Hibernation);
    let check = record.check.unwrap();
    assert_eq!(check.files.len(), tracked.len());
    assert_eq!(
        check
            .disposable
            .iter()
            .map(|p| p.as_str())
            .collect::<Vec<_>>(),
        [".next", "target"]
    );

    let report = layout.drain();
    assert_eq!(report.retired, [item]);
    assert!(report.stashed.is_empty());

    let reopened = reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap();
    assert_eq!(reopened, ReopenOutcome::Reopened(Recovered::default()));
    assert_eq!(tree(&layout.paths.folder), kept(&all));
    assert!(tree(&layout.paths.stash).is_empty());
    assert!(!layout.paths.aside.exists() && !layout.paths.intent.exists());
}

#[test]
fn a_layer_with_nothing_to_stash_hibernates_and_reopens() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    let (_, tracked) = layer_fixture();
    let files: Vec<(&str, &str)> = tracked
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    write_tree(&layout.paths.folder, &files);
    let outcome = hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut quiet(&tracked),
        POLICY,
    )
    .unwrap();
    assert!(
        matches!(outcome, Outcome::Hibernated { ref stashed, .. } if stashed.is_empty()),
        "{outcome:?}"
    );
    assert_eq!(layout.drain().retired.len(), 1);
    reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap();
    assert_eq!(tree(&layout.paths.folder), tracked);
}

#[test]
fn declared_warm_folders_and_disposable_python_environments_are_deleted() {
    let (_dir, layout, all, tracked) = fresh();
    write_tree(&layout.paths.folder, &[("web/dist-cache/x", "warm")]);
    let rules = Rules {
        warm_folders: [RepoPath::parse("web/dist-cache").unwrap()].into(),
        python_env_disposable: true,
    };
    hibernate(
        &layout.paths,
        &layout.trash,
        &rules,
        &mut quiet(&tracked),
        POLICY,
    )
    .unwrap();
    let stash = tree(&layout.paths.stash);
    assert!(
        !stash
            .keys()
            .any(|p| p.starts_with(".venv/") || p.starts_with("web/")),
        "{stash:?}"
    );
    assert!(stash.contains_key("node_modules/pkg/index.js"));
    layout.drain();
    reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap();
    let mut expected = kept(&all);
    expected.retain(|path, _| !path.starts_with(".venv/"));
    assert_eq!(tree(&layout.paths.folder), expected);
}

#[test]
fn a_scan_that_saves_aborts_swaps_back_and_keeps_what_tools_wrote_into_the_stub() {
    let (_dir, layout, all, tracked) = fresh();
    let folder = layout.paths.folder.clone();
    let mut reconciler = FakeReconciler {
        tracked: tracked.clone(),
        saved: 1,
        // A tool writes to the original path while the scan runs: it lands in the stub.
        during: Some(Box::new(move || {
            write_tree(
                &folder,
                &[
                    ("src/new.rs", "written meanwhile"),
                    ("README.md", "edited meanwhile"),
                ],
            );
        })),
    };
    let outcome = hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut reconciler,
        POLICY,
    )
    .unwrap();
    let Outcome::Aborted { reason, unsaved } = outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(reason, Abort::ScanSaved(1));
    let mut unsaved: Vec<_> = unsaved
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    unsaved.sort();
    assert_eq!(unsaved, ["README.md", "src/new.rs"]);
    let mut expected = strings(&all);
    expected.insert("src/new.rs".into(), "written meanwhile".into());
    expected.insert("README.md".into(), "edited meanwhile".into());
    assert_eq!(tree(&layout.paths.folder), expected);
    // The folder's own README.md, displaced by the stub's, is kept as a recovery copy.
    assert_eq!(
        tree(&layout.paths.stash),
        strings(&[("README.md", "# readme")])
    );
    assert!(!layout.paths.aside.exists() && !layout.paths.intent.exists());
    assert!(layout.trash.list().unwrap().records.is_empty());
}

#[cfg(unix)]
#[test]
fn a_live_process_in_the_folder_aborts_and_restores_it() {
    let (_dir, layout, all, tracked) = fresh();
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .current_dir(layout.paths.folder.join("src"))
        .spawn()
        .unwrap();
    let outcome = hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut quiet(&tracked),
        POLICY,
    )
    .unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let Outcome::Aborted {
        reason: Abort::InUse(used),
        unsaved,
    } = outcome
    else {
        panic!("{outcome:?}")
    };
    assert!(used.cwd.contains(&child.id()));
    assert!(unsaved.is_empty());
    assert_eq!(tree(&layout.paths.folder), strings(&all));
    assert!(!layout.paths.aside.exists() && !layout.paths.intent.exists());
}

#[test]
fn reopen_hands_back_every_file_written_into_the_stub() {
    let (_dir, layout, all, tracked) = fresh();
    hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut quiet(&tracked),
        POLICY,
    )
    .unwrap();
    assert_eq!(
        hibernate(
            &layout.paths,
            &layout.trash,
            &Rules::default(),
            &mut quiet(&tracked),
            POLICY
        )
        .unwrap(),
        Outcome::AlreadyHibernated
    );
    write_tree(
        &layout.paths.folder,
        &[
            ("later/new.txt", "after hibernation"),
            ("src/main.rs", "edited in the stub"),
        ],
    );
    layout.drain();
    let ReopenOutcome::Reopened(done) =
        reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap()
    else {
        panic!()
    };
    let mut unsaved: Vec<_> = done
        .unsaved
        .iter()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect();
    unsaved.sort();
    assert_eq!(unsaved, ["later/new.txt", "src/main.rs"]);
    let mut expected = kept(&all);
    expected.insert("later/new.txt".into(), "after hibernation".into());
    expected.insert("src/main.rs".into(), "edited in the stub".into());
    assert_eq!(tree(&layout.paths.folder), expected);
    // The rebuilt src/main.rs the stub's write displaced is kept, not deleted.
    assert_eq!(
        tree(&layout.paths.stash),
        strings(&[("src/main.rs", "fn main() {}")])
    );
    assert_eq!(
        reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap(),
        ReopenOutcome::NotHibernated
    );
}

#[test]
fn eligibility_names_every_reason_and_honours_the_quiet_window() {
    let (_dir, layout, _, _) = fresh();
    let snapshot = Snapshot::take(POLICY).unwrap();
    let good = Facts {
        open_turn: false,
        unsaved_work: false,
        saves_flushed: true,
        node_holds_all: true,
        dependencies: Dependencies::SharedLink,
    };
    let later = SystemTime::now() + QUIET + Duration::from_secs(60);
    let idle = eligibility(&layout.paths.folder, &good, &snapshot, later).unwrap();
    assert!(idle.iter().all(|reason| matches!(reason, Ineligible::InUse(used) if used.cwd.is_empty() && used.writing.is_empty())), "{idle:?}");

    let now = eligibility(&layout.paths.folder, &good, &snapshot, SystemTime::now()).unwrap();
    assert!(
        now.iter()
            .any(|reason| matches!(reason, Ineligible::RecentWrite(_)))
    );

    let bad = Facts {
        open_turn: true,
        unsaved_work: true,
        saves_flushed: false,
        node_holds_all: false,
        dependencies: Dependencies::PrivateChanged,
    };
    let reasons = eligibility(&layout.paths.folder, &bad, &snapshot, later).unwrap();
    for expected in [
        Ineligible::OpenTurn,
        Ineligible::UnsavedWork,
        Ineligible::SavesNotFlushed,
        Ineligible::NodeMissingSaves,
        Ineligible::Dependencies(Dependencies::PrivateChanged),
    ] {
        assert!(reasons.contains(&expected), "{expected:?}");
    }
    for fine in [Dependencies::Absent, Dependencies::PrivateMatchesBaseline] {
        let facts = Facts {
            dependencies: fine,
            ..good
        };
        let reasons = eligibility(&layout.paths.folder, &facts, &snapshot, later).unwrap();
        assert!(
            !reasons
                .iter()
                .any(|reason| matches!(reason, Ineligible::Dependencies(_)))
        );
    }
}

#[cfg(unix)]
/// After a kill: the next command recovers, the drainer runs, a hibernated Layer reopens, and
/// then every file but reproducible cache output is back in the folder, byte for byte.
fn settle_and_check(
    layout: &Layout,
    all: &[(&str, &str)],
    tracked: &BTreeMap<String, String>,
    extra: &[(&str, &str)],
    point: &str,
) {
    recover(&layout.paths, &layout.trash).unwrap();
    let report = layout.drain();
    assert!(report.unrecorded.is_empty(), "{point}: {report:?}");
    if Spot::of(&layout.paths.folder).unwrap().is_stub().unwrap() {
        let outcome = reopen(&layout.paths, &layout.trash, &mut rebuild_from(tracked)).unwrap();
        assert!(
            matches!(outcome, ReopenOutcome::Reopened(_)),
            "{point}: {outcome:?}"
        );
    }
    let got = tree(&layout.paths.folder);
    for (path, content) in kept(all).into_iter().chain(strings(extra)) {
        assert_eq!(got.get(&path), Some(&content), "{point}: {path}");
    }
    assert!(!got.contains_key(MARKER), "{point}");
    assert!(
        tree(&layout.paths.stash).is_empty(),
        "{point}: {:?}",
        tree(&layout.paths.stash)
    );
    assert!(
        !layout.paths.aside.exists() && !layout.paths.intent.exists(),
        "{point}"
    );
    layout.drain();
    assert_eq!(
        fs::read_dir(layout.trash.dir()).unwrap().count(),
        0,
        "{point}"
    );
}

#[cfg(unix)]
#[test]
fn a_hibernation_killed_at_any_step_loses_no_file() {
    for point in [
        "hibernate:intent",
        "hibernate:aside",
        "hibernate:stub",
        "hibernate:swapped",
        "hibernate:scanned",
        "hibernate:checked",
        "hibernate:stashing",
        "hibernate:stashed#1",
        "hibernate:stashed#4",
        "trash:recorded",
        "trash:renamed",
        "trash:flushed",
        "hibernate:trashed",
        "hibernate:marked",
    ] {
        let (_dir, layout, all, tracked) = fresh();
        assert!(
            crate::testkit::run_killed(
                "hibernate",
                layout.paths.folder.parent().unwrap().parent().unwrap(),
                point
            ),
            "{point}"
        );
        settle_and_check(&layout, &all, &tracked, &[], point);
    }
}

#[cfg(unix)]
#[test]
fn a_reopen_killed_at_any_step_loses_no_file_and_keeps_stub_writes() {
    for point in [
        "reopen:rebuilt",
        "stub:unmarked",
        "reopen:put-back#1",
        "reopen:put-back#3",
        "reopen:restored",
        "reopen:swapped",
    ] {
        let (_dir, layout, all, tracked) = fresh();
        hibernate(
            &layout.paths,
            &layout.trash,
            &Rules::default(),
            &mut quiet(&tracked),
            POLICY,
        )
        .unwrap();
        layout.drain();
        write_tree(
            &layout.paths.folder,
            &[("stubbed.txt", "written while hibernated")],
        );
        assert!(
            crate::testkit::run_killed(
                "reopen",
                layout.paths.folder.parent().unwrap().parent().unwrap(),
                point
            ),
            "{point}"
        );
        settle_and_check(
            &layout,
            &all,
            &tracked,
            &[("stubbed.txt", "written while hibernated")],
            point,
        );
    }
}

#[cfg(unix)]
#[test]
fn an_aborted_hibernation_killed_while_it_swaps_back_keeps_what_tools_wrote() {
    for point in [
        "hibernate:scanned",
        "hibernate:swapped-back",
        "stub:unmarked",
    ] {
        let (_dir, layout, all, tracked) = fresh();
        assert!(
            crate::testkit::run_killed(
                "hibernate-saves",
                layout.paths.folder.parent().unwrap().parent().unwrap(),
                point
            ),
            "{point}"
        );
        settle_and_check(
            &layout,
            &all,
            &tracked,
            &[("during.txt", "written during the scan")],
            point,
        );
    }
}

/// Hibernates, then has a late writer change a tracked file in the trash item, so the byte
/// check fails on it.
fn hibernated_with_a_late_write(layout: &Layout, tracked: &BTreeMap<String, String>) -> String {
    let outcome = hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut quiet(tracked),
        POLICY,
    )
    .unwrap();
    let Outcome::Hibernated { item, .. } = outcome else {
        panic!("{outcome:?}")
    };
    let path = tracked.keys().next().unwrap().clone();
    let late = layout.trash.dir().join(item.to_string()).join(&path);
    crate::trash::freeze::unfreeze(late.parent().unwrap()).unwrap();
    crate::trash::freeze::unfreeze(&late).unwrap();
    let mut permissions = fs::metadata(&late).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    fs::set_permissions(&late, permissions).unwrap();
    fs::write(&late, "written late").unwrap();
    path
}

#[test]
fn a_late_write_to_a_reopened_layer_goes_back_beside_the_rebuilt_file() {
    let (_dir, layout, _all, tracked) = fresh();
    let path = hibernated_with_a_late_write(&layout, &tracked);
    reopen(&layout.paths, &layout.trash, &mut rebuild_from(&tracked)).unwrap();
    let report = layout.drain();
    assert_eq!(report.stashed.len(), 1, "{report:?}");
    let got = tree(&layout.paths.folder);
    assert_eq!(got[&path], tracked[&path]);
    let parent = std::path::Path::new(&path).parent().unwrap();
    let beside: Vec<_> = got
        .iter()
        .filter(|(p, c)| *p != &path && c.as_str() == "written late")
        .map(|(p, _)| p.clone())
        .collect();
    assert_eq!(beside.len(), 1, "{got:?}");
    assert_eq!(std::path::Path::new(&beside[0]).parent().unwrap(), parent);
    assert!(
        tree(&layout.paths.stash)
            .values()
            .all(|c| c != "written late")
    );
}

#[test]
fn a_late_write_to_a_layer_still_hibernated_goes_to_the_stash() {
    let (_dir, layout, _all, tracked) = fresh();
    let path = hibernated_with_a_late_write(&layout, &tracked);
    layout.drain();
    assert_eq!(
        tree(&layout.paths.stash).get(&path).map(String::as_str),
        Some("written late")
    );
    assert!(marker_only(&layout));
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
#[test]
fn where_there_is_no_atomic_exchange_hibernation_refuses_before_any_change() {
    let (_dir, layout, all, tracked) = fresh();
    let error = hibernate(
        &layout.paths,
        &layout.trash,
        &Rules::default(),
        &mut quiet(&tracked),
        POLICY,
    )
    .unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    assert_eq!(tree(&layout.paths.folder), strings(&all));
    assert!(!layout.paths.aside.exists() && !layout.paths.intent.exists());
    assert_eq!(fs::read_dir(layout.trash.dir()).unwrap().count(), 0);
}
