use std::{cell::RefCell, collections::BTreeMap, fs};

use javelin_model::Mode;

use super::*;
use crate::testkit::{Layout, tree, write_tree};

fn p(text: &str) -> RepoPath {
    RepoPath::parse(text).unwrap()
}

fn sparse(prefixes: &[&str]) -> Scope {
    Scope::sparse(prefixes.iter().map(|text| p(text)))
}

fn listed(scope: &Scope) -> Vec<String> {
    scope
        .prefixes()
        .unwrap()
        .iter()
        .map(|prefix| prefix.to_string())
        .collect()
}

#[test]
fn a_scope_is_canonical_and_round_trips_through_the_layer_record() {
    let scope = sparse(&["web/src", "web", "api/x", "api/x/y", "apis", "api/x"]);
    assert_eq!(listed(&scope), ["api/x", "apis", "web"]);
    let json = serde_json::to_string(&scope).unwrap();
    assert_eq!(json, r#"{"sparse":["api/x","apis","web"]}"#);
    assert_eq!(serde_json::from_str::<Scope>(&json).unwrap(), scope);
    // A record written non-canonically reads back canonical.
    let loose: Scope = serde_json::from_str(r#"{"sparse":["a/b","a"]}"#).unwrap();
    assert_eq!(listed(&loose), ["a"]);
    assert_eq!(serde_json::to_string(&Scope::full()).unwrap(), r#""full""#);
    assert!(serde_json::from_str::<Scope>(r#"{"sparse":["../x"]}"#).is_err());
}

#[test]
fn in_scope_and_reaches_respect_component_boundaries() {
    let scope = sparse(&["api/x", "web"]);
    for inside in ["web", "web/a.ts", "api/x", "api/x/deep/f"] {
        assert!(scope.in_scope(&p(inside)), "{inside}");
    }
    for outside in ["webby", "api", "api/xy", "api/y/f", "README.md"] {
        assert!(!scope.in_scope(&p(outside)), "{outside}");
    }
    assert!(scope.reaches(&p("api")));
    assert!(!scope.reaches(&p("ap")));
    assert!(!scope.reaches(&p("docs")));
    assert!(Scope::full().in_scope(&p("anything/at/all")));
}

#[test]
fn deletion_is_inferred_only_inside_the_scope() {
    let scope = sparse(&["web"]);
    assert_eq!(scope.absence(&p("web/gone.ts")), Absence::Deleted);
    assert_eq!(scope.absence(&p("api/never.rs")), Absence::NotMaterialized);
    let tracked = [p("web/kept.ts"), p("web/gone.ts"), p("api/never.rs")];
    let deleted = scope.deletions(&tracked, |path| path.as_str() == "web/kept.ts");
    assert_eq!(deleted, [p("web/gone.ts")]);
    let all = Scope::full().deletions(&tracked, |path| path.as_str() == "web/kept.ts");
    assert_eq!(all.len(), 2);
}

#[test]
fn a_write_outside_the_scope_widens_it_to_that_path() {
    let scope = sparse(&["web"]);
    assert_eq!(scope.after_write(&p("web/new.ts")), None);
    let widened = scope.after_write(&p("generated/schema.ts")).unwrap();
    assert_eq!(listed(&widened), ["generated/schema.ts", "web"]);
    assert!(!widened.in_scope(&p("generated/other.ts")));
    assert_eq!(Scope::full().after_write(&p("x")), None);
}

#[test]
fn narrowing_removes_prefixes_and_splits_one_that_holds_the_removed_path() {
    let tree: BTreeMap<&str, Vec<&str>> = BTreeMap::from([
        ("", vec!["README.md", "api", "web"]),
        ("web", vec!["web/a", "web/b", "web/c.ts"]),
        ("web/b", vec!["web/b/1", "web/b/2"]),
    ]);
    let children = |folder: Option<&RepoPath>| -> Vec<RepoPath> {
        tree.get(folder.map_or("", |f| f.as_str()))
            .into_iter()
            .flatten()
            .map(|path| p(path))
            .collect()
    };
    let scope = sparse(&["web", "api/x"]);
    assert_eq!(listed(&scope.narrowed(&[p("api")], &children)), ["web"]);
    assert_eq!(
        listed(&scope.narrowed(&[p("web/b/2")], &children)),
        ["api/x", "web/a", "web/b/1", "web/c.ts"]
    );
    assert_eq!(
        listed(&Scope::full().narrowed(&[p("api")], &children)),
        ["README.md", "web"]
    );
}

#[test]
fn the_default_rule_picks_full_or_sparse() {
    let base = ShapeInputs {
        entries: 50_000,
        volume_clones: true,
        budget_allows_full: true,
        ..ShapeInputs::default()
    };
    let shape = |inputs: ShapeInputs| default_shape(&inputs);
    assert_eq!(shape(base), Ok(LayerShape::Full));
    assert_eq!(
        shape(ShapeInputs {
            declared_scope: true,
            ..base
        }),
        Ok(LayerShape::SparseDeclared)
    );
    let big = ShapeInputs {
        entries: SPARSE_THRESHOLD,
        ..base
    };
    assert_eq!(
        shape(ShapeInputs {
            closure_passed: true,
            ..big
        }),
        Ok(LayerShape::SparseClosure)
    );
    assert_eq!(shape(big), Ok(LayerShape::Full));
    assert_eq!(
        shape(ShapeInputs {
            budget_allows_full: false,
            ..big
        }),
        Ok(LayerShape::SparseClosure)
    );
    assert_eq!(
        shape(ShapeInputs {
            declared_scope: true,
            ..big
        }),
        Ok(LayerShape::SparseDeclared)
    );
    let flat = ShapeInputs {
        volume_clones: false,
        ..base
    };
    assert_eq!(shape(flat), Ok(LayerShape::SparseClosure));
    assert_eq!(
        shape(ShapeInputs {
            full_requested: true,
            ..flat
        }),
        Err(ShapeRefusal::NeedsCloning)
    );
    assert_eq!(
        shape(ShapeInputs {
            full_requested: true,
            ..big
        }),
        Ok(LayerShape::Full)
    );
    let tight = ShapeInputs {
        full_requested: true,
        budget_allows_full: false,
        ..big
    };
    assert_eq!(shape(tight), Err(ShapeRefusal::FullOverBudget));
    assert_eq!(
        ShapeRefusal::FullOverBudget.code(),
        ErrorCode::BudgetExceeded
    );
    assert_eq!(ShapeRefusal::NeedsCloning.code(), ErrorCode::Unsupported);
}

#[test]
fn the_marker_sits_in_the_reserved_folder_says_how_much_is_missing_and_spares_user_files() {
    let dir = tempfile::tempdir().unwrap();
    let mine = [("javelin-sparse.txt", "mine"), ("sparse.txt", "also mine")];
    write_tree(dir.path(), &mine);
    write_marker(dir.path(), 41_200).unwrap();
    let text = fs::read_to_string(dir.path().join(SPARSE_MARKER)).unwrap();
    assert!(text.contains("41200 paths"));
    // No repository path can name it, so capture never records it and no user file is it.
    assert!(RepoPath::parse(SPARSE_MARKER).is_err());
    assert!(RepoPath::parse(CONTROL_FOLDER).is_err());
    // Anything else in the control folder stays when the marker goes.
    write_tree(dir.path(), &[(".javelin/other", "kept")]);
    remove_marker(dir.path()).unwrap();
    remove_marker(dir.path()).unwrap();
    assert!(!dir.path().join(SPARSE_MARKER).exists());
    let mut expected = BTreeMap::from(mine.map(|(p, c)| (p.to_string(), c.to_string())));
    expected.insert(".javelin/other".to_string(), "kept".to_string());
    assert_eq!(tree(dir.path()), expected);
}

#[cfg(unix)]
#[test]
fn a_linked_control_folder_is_never_written_through() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    write_tree(elsewhere.path(), &[("sparse.txt", "theirs")]);
    std::os::unix::fs::symlink(elsewhere.path(), dir.path().join(CONTROL_FOLDER)).unwrap();
    assert!(write_marker(dir.path(), 1).is_err());
    let _ = remove_marker(dir.path());
    assert_eq!(
        tree(elsewhere.path()),
        BTreeMap::from([("sparse.txt".to_string(), "theirs".to_string())])
    );
}

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    staging: std::path::PathBuf,
    intent: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        Self {
            staging: dir.path().join("staging/L"),
            intent: dir.path().join("intents/L.scope.json"),
            _dir: dir,
            layout,
        }
    }

    fn target(&self) -> ScopeTarget<'_> {
        ScopeTarget {
            layer: self.layout.paths.layer,
            folder: &self.layout.paths.folder,
            staging: &self.staging,
            intent: &self.intent,
            stash: &self.layout.paths.stash,
            save_lock: &self.layout.paths.save_lock,
        }
    }
}

const REPO: [(&str, &str); 4] = [
    ("web/a.ts", "a"),
    ("api/x/m.rs", "m"),
    ("api/x/n.rs", "n"),
    ("api/y.rs", "y"),
];

fn content(prefix: &RepoPath, into: &std::path::Path) -> std::io::Result<()> {
    for (path, text) in REPO {
        if prefix.contains(&p(path)) {
            write_tree(into, &[(path, text)]);
        }
    }
    Ok(())
}

#[test]
fn widen_brings_in_the_prefix_keeps_local_files_and_records_the_scope_last() {
    let fixture = Fixture::new();
    let folder = &fixture.layout.paths.folder;
    write_tree(
        folder,
        &[("web/a.ts", "a"), ("api/x/n.rs", "written locally")],
    );
    let committed = RefCell::new(None);
    let scope = widen(
        &fixture.target(),
        &sparse(&["web"]),
        &[p("api/x")],
        &mut content,
        &mut |scope| {
            // The files are in place before the scope is recorded.
            assert!(folder.join("api/x/m.rs").exists());
            *committed.borrow_mut() = Some(scope.clone());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(listed(&scope), ["api/x", "web"]);
    assert_eq!(committed.into_inner(), Some(scope));
    assert_eq!(
        tree(folder),
        BTreeMap::from([
            ("api/x/m.rs".to_string(), "m".to_string()),
            ("api/x/n.rs".to_string(), "written locally".to_string()),
            ("web/a.ts".to_string(), "a".to_string()),
        ])
    );
    assert!(!fixture.intent.exists() && !fixture.staging.exists());
}

#[test]
fn a_widen_cut_before_its_scope_is_recorded_is_redone_by_recovery() {
    let fixture = Fixture::new();
    let folder = &fixture.layout.paths.folder;
    write_tree(folder, &[("web/a.ts", "a")]);
    let failed = widen(
        &fixture.target(),
        &sparse(&["web"]),
        &[p("api")],
        &mut content,
        &mut |_| Err(std::io::Error::other("cut")),
    );
    assert!(failed.is_err());
    assert!(fixture.intent.exists());
    let recorded = RefCell::new(sparse(&["web"]));
    let before = recorded.borrow().clone();
    let did = recover(
        &fixture.target(),
        &fixture.layout.trash,
        &before,
        &mut content,
        &mut |scope| {
            *recorded.borrow_mut() = scope.clone();
            Ok(())
        },
    )
    .unwrap();
    assert!(did);
    assert_eq!(listed(&recorded.borrow()), ["api", "web"]);
    assert_eq!(tree(folder).len(), 4);
    assert!(!fixture.intent.exists());
}

struct Check {
    blocked: Vec<RepoPath>,
}

impl NarrowCheck for Check {
    fn blocked(&mut self, _prefixes: &[RepoPath]) -> std::io::Result<Vec<RepoPath>> {
        Ok(self.blocked.clone())
    }
    fn expected(&mut self, prefixes: &[RepoPath]) -> std::io::Result<BTreeMap<RepoPath, Expected>> {
        Ok(REPO
            .iter()
            .filter(|(path, _)| prefixes.iter().any(|prefix| prefix.contains(&p(path))))
            .map(|(path, text)| (p(path), Expected::of_bytes(text.as_bytes(), Mode::File)))
            .collect())
    }
}

fn no_children(_: Option<&RepoPath>) -> Vec<RepoPath> {
    Vec::new()
}

#[test]
fn narrow_refuses_paths_with_unsaved_held_or_changed_content_and_changes_nothing() {
    let fixture = Fixture::new();
    write_tree(&fixture.layout.paths.folder, &REPO);
    let mut check = Check {
        blocked: vec![p("api/x/n.rs")],
    };
    let result = narrow(
        &fixture.target(),
        &fixture.layout.trash,
        &sparse(&["web", "api"]),
        &[p("api")],
        &no_children,
        &mut check,
        &mut |_| panic!("a refused narrow records nothing"),
    );
    let Err(NarrowError::Refused(paths)) = result else {
        panic!("{result:?}")
    };
    assert_eq!(paths, [p("api/x/n.rs")]);
    assert_eq!(tree(&fixture.layout.paths.folder).len(), 4);
    assert!(fixture.layout.trash.list().unwrap().records.is_empty());
}

#[test]
fn narrowed_away_files_go_through_the_trash_with_the_byte_check() {
    let fixture = Fixture::new();
    write_tree(&fixture.layout.paths.folder, &REPO);
    write_tree(
        &fixture.layout.paths.folder,
        &[("api/scratch.txt", "untracked")],
    );
    let mut check = Check { blocked: vec![] };
    let recorded = RefCell::new(None);
    let (scope, item) = narrow(
        &fixture.target(),
        &fixture.layout.trash,
        &sparse(&["web", "api"]),
        &[p("api")],
        &no_children,
        &mut check,
        &mut |scope| {
            *recorded.borrow_mut() = Some(scope.clone());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(listed(&scope), ["web"]);
    assert_eq!(recorded.into_inner(), Some(scope));
    // api, api/x, three tracked files and the untracked one.
    assert_eq!(
        fixture.layout.trash.record(&item).unwrap().unwrap().entries,
        6
    );
    assert_eq!(
        tree(&fixture.layout.paths.folder),
        BTreeMap::from([("web/a.ts".to_string(), "a".to_string())])
    );
    assert_eq!(fixture.layout.drain().retired, [item]);
    // Tracked files passed the check; the untracked file is kept.
    assert_eq!(
        tree(&fixture.layout.paths.stash),
        BTreeMap::from([("api/scratch.txt".to_string(), "untracked".to_string())])
    );
}

#[test]
fn a_narrow_cut_before_its_scope_is_recorded_is_undone() {
    let fixture = Fixture::new();
    write_tree(&fixture.layout.paths.folder, &REPO);
    let mut check = Check { blocked: vec![] };
    let result = narrow(
        &fixture.target(),
        &fixture.layout.trash,
        &sparse(&["web", "api"]),
        &[p("api")],
        &no_children,
        &mut check,
        &mut |_| Err(std::io::Error::other("cut")),
    );
    assert!(result.is_err());
    let did = recover(
        &fixture.target(),
        &fixture.layout.trash,
        &sparse(&["web", "api"]),
        &mut content,
        &mut |_| Ok(()),
    )
    .unwrap();
    assert!(did);
    assert_eq!(tree(&fixture.layout.paths.folder).len(), 4);
    assert!(fixture.layout.trash.list().unwrap().records.is_empty());
    assert_eq!(fs::read_dir(fixture.layout.trash.dir()).unwrap().count(), 0);
}

#[test]
fn widen_never_brings_back_a_file_deleted_inside_the_old_scope() {
    let fixture = Fixture::new();
    let folder = &fixture.layout.paths.folder;
    // api/x was in scope and its m.rs was deleted; widening to api must not restore it.
    write_tree(folder, &[("api/x/n.rs", "n")]);
    widen(
        &fixture.target(),
        &sparse(&["api/x"]),
        &[p("api")],
        &mut content,
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(
        tree(folder),
        BTreeMap::from([
            ("api/x/n.rs".to_string(), "n".to_string()),
            ("api/y.rs".to_string(), "y".to_string()),
        ])
    );
}

#[test]
fn narrow_takes_a_nested_or_repeated_prefix_once() {
    let fixture = Fixture::new();
    write_tree(&fixture.layout.paths.folder, &REPO);
    let mut check = Check { blocked: vec![] };
    let (scope, item) = narrow(
        &fixture.target(),
        &fixture.layout.trash,
        &sparse(&["web", "api"]),
        &[p("api/x"), p("api"), p("api/x/m.rs"), p("api")],
        &no_children,
        &mut check,
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(listed(&scope), ["web"]);
    let record = fixture.layout.trash.record(&item).unwrap().unwrap();
    let Shape::FileSet { paths, .. } = &record.shape else {
        panic!("{record:?}")
    };
    assert_eq!(paths, &[p("api")]);
    assert_eq!(fixture.layout.drain().retired, [item]);
    assert_eq!(tree(&fixture.layout.paths.folder).len(), 1);
}

#[cfg(unix)]
#[test]
fn widen_and_narrow_never_write_through_a_linked_folder() {
    let fixture = Fixture::new();
    let elsewhere = tempfile::tempdir().unwrap();
    let folder = &fixture.layout.paths.folder;
    write_tree(folder, &[("web/a.ts", "a")]);
    write_tree(elsewhere.path(), &[("x/m.rs", "outside")]);
    std::os::unix::fs::symlink(elsewhere.path(), folder.join("api")).unwrap();
    widen(
        &fixture.target(),
        &sparse(&["web"]),
        &[p("api")],
        &mut content,
        &mut |_| Ok(()),
    )
    .unwrap();
    let mut check = Check { blocked: vec![] };
    let _ = narrow(
        &fixture.target(),
        &fixture.layout.trash,
        &sparse(&["web", "api"]),
        &[p("api/x")],
        &no_children,
        &mut check,
        &mut |_| Ok(()),
    );
    fixture.layout.drain();
    assert_eq!(
        tree(elsewhere.path()),
        BTreeMap::from([("x/m.rs".to_string(), "outside".to_string())])
    );
}

#[cfg(unix)]
#[test]
fn widen_and_narrow_hold_the_save_lock_while_they_change_the_layer() {
    use crate::testkit::Paused;
    let locked = |layout: &Layout| {
        javelin_os::FileLock::try_acquire(&layout.paths.save_lock)
            .unwrap()
            .is_none()
    };
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &[("web/a.ts", "a")]);
    let widening = Paused::start("widen", dir.path(), "widen:merged");
    assert!(locked(&layout));
    widening.resume();
    assert!(!locked(&layout));
    assert_eq!(tree(&layout.paths.folder).len(), 4);

    write_tree(&layout.paths.folder, &[("api/scratch.txt", "untracked")]);
    let narrowing = Paused::start("narrow", dir.path(), "narrow:recorded");
    assert!(locked(&layout));
    narrowing.resume();
    assert!(!locked(&layout));
    assert!(tree(&layout.paths.folder).is_empty());
}

/// After a kill in a scope change: recovery, then the drainer; every file is back in the
/// Layer, or in the stash, or was a tracked file the byte check matched.
#[cfg(unix)]
fn settle_scope(dir: &std::path::Path, layout: &Layout, before: &Scope, point: &str) -> Scope {
    use crate::testkit::{recorded_scope, scope_content, scope_paths, scope_target};
    let (staging, intent) = scope_paths(dir);
    let target = scope_target(layout, &staging, &intent);
    let recorded = recorded_scope(dir, before.clone());
    recover(
        &target,
        &layout.trash,
        &recorded,
        &mut scope_content,
        &mut |scope| crate::testkit::record_scope(dir, scope),
    )
    .unwrap();
    let recovery = layout.trash.recover().unwrap();
    assert!(recovery.refused.is_empty(), "{point}: {recovery:?}");
    let report = layout.drain();
    assert!(
        report.unrecorded.is_empty() && report.refused.is_empty(),
        "{point}: {report:?}"
    );
    assert!(!intent.exists() && !staging.exists(), "{point}");
    assert!(
        layout.trash.list().unwrap().records.is_empty(),
        "{point}: {:?}",
        layout.trash.list()
    );
    assert_eq!(
        fs::read_dir(layout.trash.dir()).unwrap().count(),
        0,
        "{point}"
    );
    recorded_scope(dir, before.clone())
}

#[cfg(unix)]
#[test]
fn a_widen_killed_at_any_step_ends_widened_with_every_local_file() {
    for point in ["widen:merged#1", "widen:committed"] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        write_tree(
            &layout.paths.folder,
            &[("web/a.ts", "a"), ("api/x/n.rs", "written locally")],
        );
        assert!(
            crate::testkit::run_killed("widen", dir.path(), point),
            "{point}"
        );
        let scope = settle_scope(dir.path(), &layout, &sparse(&["web"]), point);
        assert_eq!(listed(&scope), ["api", "web"], "{point}");
        let got = tree(&layout.paths.folder);
        assert_eq!(got.len(), 4, "{point}: {got:?}");
        assert_eq!(got["api/x/n.rs"], "written locally", "{point}");
    }
}

#[cfg(unix)]
#[test]
fn a_narrow_killed_at_any_step_loses_no_file() {
    let before = sparse(&["web", "api"]);
    for point in [
        "narrow:intent",
        "fileset:recorded",
        "fileset:made",
        "narrow:recorded",
        "narrow:committed",
        "narrow:moved#1",
        "narrow:moved#2",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::at(dir.path());
        write_tree(&layout.paths.folder, &REPO);
        write_tree(&layout.paths.folder, &[("api/scratch.txt", "untracked")]);
        assert!(
            crate::testkit::run_killed("narrow", dir.path(), point),
            "{point}"
        );
        let scope = settle_scope(dir.path(), &layout, &before, point);
        let folder = tree(&layout.paths.folder);
        let stash = tree(&layout.paths.stash);
        if scope == before {
            assert_eq!(folder.len(), 5, "{point}: {folder:?}");
            assert!(stash.is_empty(), "{point}: {stash:?}");
        } else {
            assert_eq!(listed(&scope), Vec::<String>::new(), "{point}");
            assert!(folder.is_empty(), "{point}: {folder:?}");
            assert_eq!(
                stash,
                BTreeMap::from([("api/scratch.txt".to_string(), "untracked".to_string())]),
                "{point}"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn a_prefix_recreated_after_its_move_is_left_in_the_layer_by_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::at(dir.path());
    write_tree(&layout.paths.folder, &REPO);
    assert!(crate::testkit::run_killed(
        "narrow",
        dir.path(),
        "narrow:moved#1"
    ));
    // api moved to the trash; a tool recreates it before recovery runs.
    assert!(!layout.paths.folder.join("api/y.rs").exists());
    write_tree(&layout.paths.folder, &[("api/new.rs", "recreated")]);
    settle_scope(dir.path(), &layout, &sparse(&["web", "api"]), "moved#1");
    assert_eq!(
        tree(&layout.paths.folder),
        BTreeMap::from([("api/new.rs".to_string(), "recreated".to_string())])
    );
    assert!(tree(&layout.paths.stash).is_empty());
}
