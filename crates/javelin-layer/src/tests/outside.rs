//! A write outside a sparse Layer's scope (vcs.md section 4): it is saved as a normal save
//! against the base, and the recorded scope widens to that exact path, so a later delete of
//! it is read as "deleted", never "not materialized". Every save path is covered: the edit
//! hook, the command hook, the checkpoint scan, release, narrow and hibernation.

use std::{fs, path::PathBuf, time::Duration};

use javelin_capture::{
    Checkpoint,
    journal::{ChangeSource, Coverage, JournalRead},
};
use javelin_log::{LogReader, PathState};
use javelin_machine::{Scope, layer_key};
use javelin_model::{LayerId, Mode};

use super::{hibernation::later, support::*};
use crate::{Hibernation, Narrowed, Reopen, Shape};

/// A base of a.txt, b.txt and docs/d.md; the Layer has a.txt and b.txt on disk.
pub fn outside_fixture() -> (Fixture, LayerId) {
    let fx = Fixture::new(&[
        text("a.txt", "a\n"),
        text("b.txt", "b\n"),
        text("docs/d.md", "# d\n"),
    ]);
    let id = fx.layer(Scope::sparse([p("a.txt"), p("b.txt")]));
    (fx, id)
}

pub fn log_state(fx: &Fixture, id: &LayerId, path: &str) -> Option<PathState> {
    let mut reader = LogReader::open(fx.runtime.paths(id).log_dir()).unwrap();
    reader.state().unwrap().paths.get(&p(path)).cloned()
}

fn deleted(fx: &Fixture, id: &LayerId, path: &str) -> bool {
    matches!(log_state(fx, id, path), Some(PathState::Deleted { .. }))
}

fn saved(fx: &Fixture, id: &LayerId, path: &str) -> bool {
    matches!(log_state(fx, id, path), Some(PathState::Saved { .. }))
}

pub fn complete(fx: &Fixture, id: &LayerId) {
    match fx.runtime.checkpoint(id, None).unwrap() {
        Checkpoint::Complete { .. } => {}
        other => panic!("{other:?}"),
    }
}

/// The recorded scope's prefixes, as strings.
pub fn prefixes(fx: &Fixture, id: &LayerId) -> Vec<String> {
    let record = fx.runtime.repo().layer(id).unwrap();
    record
        .scope
        .prefixes()
        .expect("a sparse Layer")
        .iter()
        .map(|path| path.to_string())
        .collect()
}

/// The record, the budget charge and the sparse marker agree on what is on disk.
pub fn assert_consistent(fx: &Fixture, id: &LayerId) {
    let record = fx.runtime.repo().layer(id).unwrap();
    let index = fx.runtime.repo().bases().index(record.base).unwrap();
    let scope: Vec<_> = record.scope.prefixes().unwrap().iter().cloned().collect();
    assert_eq!(record.entries, index.scope_entries(&scope).unwrap());
    let charge = fx
        .machine
        .budget()
        .charged(&layer_key(id))
        .unwrap()
        .unwrap();
    assert_eq!(charge.entries, record.entries, "the Layer's charge");
    let not_on_disk = index.entries() - record.entries;
    let marker =
        fs::read_to_string(fx.folder(id).join(javelin_machine::scope::SPARSE_MARKER)).unwrap();
    assert!(
        marker.contains(&format!("sparse: {not_on_disk} paths")),
        "{marker}"
    );
    assert_eq!(
        fx.runtime.status(id).unwrap().shape,
        Shape::Sparse { not_on_disk }
    );
}

/// How the test saves a write: the edit hook, the command hook (a clean journal naming the
/// path) or the checkpoint's scan.
#[derive(Clone, Copy, Debug)]
enum Via {
    Hook,
    Command,
    Checkpoint,
}

const VIAS: [Via; 3] = [Via::Hook, Via::Command, Via::Checkpoint];

/// A journal that names exactly the given paths, cleanly.
struct Named(Vec<PathBuf>);

impl ChangeSource for Named {
    fn read(&mut self, _budget: Duration) -> std::io::Result<JournalRead> {
        Ok(JournalRead {
            paths: self.0.clone(),
            rescan: Vec::new(),
            coverage: Coverage::Clean,
        })
    }

    fn commit(&mut self) -> std::io::Result<()> {
        self.0.clear();
        Ok(())
    }
}

fn capture(fx: &Fixture, id: &LayerId, via: Via, paths: &[&str]) {
    let paths: Vec<PathBuf> = paths.iter().map(|path| fx.folder(id).join(path)).collect();
    match via {
        Via::Hook => {
            fx.runtime.hook(id, &paths).unwrap();
        }
        Via::Command => {
            let mut source = Named(paths);
            let hook = fx.runtime.hook_command(id, Some(&mut source)).unwrap();
            assert_eq!(hook.dirty_since, None, "{via:?}");
        }
        Via::Checkpoint => complete(fx, id),
    }
}

#[test]
fn a_new_file_outside_the_scope_widens_it_and_its_delete_is_recorded() {
    for via in VIAS {
        let (fx, id) = outside_fixture();
        fx.write(&id, "c.txt", b"new\n");
        capture(&fx, &id, via, &["c.txt"]);
        assert!(saved(&fx, &id, "c.txt"), "{via:?}");
        assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt", "c.txt"], "{via:?}");
        assert_consistent(&fx, &id);
        complete(&fx, &id);

        fs::remove_file(fx.folder(&id).join("c.txt")).unwrap();
        capture(&fx, &id, via, &["c.txt"]);
        complete(&fx, &id);
        assert!(
            deleted(&fx, &id, "c.txt"),
            "{via:?}: {:?}",
            log_state(&fx, &id, "c.txt")
        );
        // A later process reads the same.
        let runtime = fx.reopened();
        assert!(
            runtime
                .repo()
                .layer(&id)
                .unwrap()
                .scope
                .in_scope(&p("c.txt"))
        );
    }
}

#[test]
fn a_write_onto_a_base_path_not_on_disk_widens_the_scope_and_its_charge() {
    for via in VIAS {
        let (fx, id) = outside_fixture();
        let before = fx.runtime.repo().layer(&id).unwrap().entries;
        fx.write(&id, "docs/d.md", b"# d, generated\n");
        capture(&fx, &id, via, &["docs/d.md"]);
        assert!(saved(&fx, &id, "docs/d.md"), "{via:?}");
        assert_eq!(
            prefixes(&fx, &id),
            ["a.txt", "b.txt", "docs/d.md"],
            "{via:?}"
        );
        // The base file and its folder are on disk now.
        assert_eq!(fx.runtime.repo().layer(&id).unwrap().entries, before + 2);
        assert_consistent(&fx, &id);

        fs::remove_file(fx.folder(&id).join("docs/d.md")).unwrap();
        capture(&fx, &id, via, &["docs/d.md"]);
        complete(&fx, &id);
        assert!(deleted(&fx, &id, "docs/d.md"), "{via:?}");
    }
}

/// The scope gains the files saved, not their new folder: a write widens the scope to
/// exactly its path (`Scope::after_write`).
#[test]
fn a_new_folder_outside_the_scope_widens_it_by_each_saved_file() {
    let (fx, id) = outside_fixture();
    fx.write(&id, "gen/x.ts", b"x");
    fx.write(&id, "gen/y.ts", b"y");
    fx.write(&id, "gen/sub/z.ts", b"z");
    complete(&fx, &id);
    assert_eq!(
        prefixes(&fx, &id),
        ["a.txt", "b.txt", "gen/sub/z.ts", "gen/x.ts", "gen/y.ts"]
    );
    assert_consistent(&fx, &id);

    fs::remove_dir_all(fx.folder(&id).join("gen")).unwrap();
    complete(&fx, &id);
    for path in ["gen/x.ts", "gen/y.ts", "gen/sub/z.ts"] {
        assert!(deleted(&fx, &id, path), "{path}");
    }
}

/// A held save gets no log position, so it is not a save yet and the scope does not widen;
/// the release saves it, and widens the scope. A held file removed before its release just
/// settles, with nothing recorded.
#[test]
fn a_held_path_outside_the_scope_widens_it_on_release_only() {
    let (fx, id) = outside_fixture();
    fx.write(&id, "key.pem", b"not a real key");
    fx.write(&id, "other.pem", b"not a real key either");
    complete(&fx, &id);
    assert_eq!(log_state(&fx, &id, "key.pem"), None);
    assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt"]);

    let report = fx.runtime.release(&id, &p("key.pem")).unwrap();
    assert_eq!(report.saved.len(), 1, "{report:?}");
    assert!(saved(&fx, &id, "key.pem"));
    assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt", "key.pem"]);
    assert_consistent(&fx, &id);
    fs::remove_file(fx.folder(&id).join("key.pem")).unwrap();
    complete(&fx, &id);
    assert!(deleted(&fx, &id, "key.pem"));

    fs::remove_file(fx.folder(&id).join("other.pem")).unwrap();
    complete(&fx, &id);
    assert_eq!(log_state(&fx, &id, "other.pem"), None);
    assert!(
        javelin_capture::holds(&fx.runtime.paths(&id).control_dir().join("held"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt", "key.pem"]);
}

#[test]
fn an_ignored_path_outside_the_scope_never_widens_it() {
    let (fx, id) = outside_fixture();
    fx.write(&id, ".env", b"SECRET=local");
    fx.write(&id, "node_modules/x/index.js", b"module.exports = 1;");
    capture(&fx, &id, Via::Hook, &[".env", "node_modules/x/index.js"]);
    complete(&fx, &id);
    assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt"]);
    assert_eq!(log_state(&fx, &id, ".env"), None);
    assert_consistent(&fx, &id);
}

#[test]
fn a_scope_widened_by_a_write_survives_hibernation_and_reopen() {
    let (fx, id) = outside_fixture();
    fx.write(&id, "c.txt", b"kept across sleep\n");
    capture(&fx, &id, Via::Hook, &["c.txt"]);
    complete(&fx, &id);
    fx.sync();
    let Hibernation::Hibernated { .. } = fx.runtime.hibernate(&id, later()).unwrap() else {
        panic!("the Layer did not hibernate");
    };
    fx.runtime.drain_trash().unwrap();
    let Reopen::Reopened { .. } = fx.runtime.reopen(&id).unwrap() else {
        panic!("the Layer did not reopen");
    };
    assert_eq!(
        fs::read(fx.folder(&id).join("c.txt")).unwrap(),
        b"kept across sleep\n"
    );
    assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt", "c.txt"]);
    assert_consistent(&fx, &id);
    fs::remove_file(fx.folder(&id).join("c.txt")).unwrap();
    complete(&fx, &id);
    assert!(deleted(&fx, &id, "c.txt"));
}

/// Narrowing away a path a write widened the scope to takes the file off disk without
/// recording a deletion; widening brings the saved bytes back.
#[test]
fn a_path_a_write_widened_the_scope_to_narrows_and_widens_again() {
    let (fx, id) = outside_fixture();
    fx.write(&id, "c.txt", b"saved, then narrowed away\n");
    capture(&fx, &id, Via::Hook, &["c.txt"]);
    complete(&fx, &id);
    let Narrowed::Narrowed { scope, .. } = fx.runtime.narrow(&id, &[p("c.txt")]).unwrap() else {
        panic!("the narrow was refused");
    };
    assert!(!scope.in_scope(&p("c.txt")));
    assert_eq!(prefixes(&fx, &id), ["a.txt", "b.txt"]);
    assert!(!fx.folder(&id).join("c.txt").exists());
    fx.runtime.drain_trash().unwrap();
    assert_consistent(&fx, &id);
    complete(&fx, &id);
    assert!(
        saved(&fx, &id, "c.txt"),
        "{:?}",
        log_state(&fx, &id, "c.txt")
    );

    fx.runtime.widen(&id, &[p("c.txt")]).unwrap();
    assert_eq!(
        fs::read(fx.folder(&id).join("c.txt")).unwrap(),
        b"saved, then narrowed away\n"
    );
    assert_eq!(
        snapshot(&fx.folder(&id))
            .get("c.txt")
            .map(|(_, mode)| *mode),
        Some(Mode::File)
    );
    assert_consistent(&fx, &id);
}

/// A write outside the scope that a narrow's own reconcile saves is kept in the scope the
/// narrow records.
#[test]
fn a_narrow_keeps_a_path_its_own_reconcile_widened_the_scope_to() {
    let (fx, id) = outside_fixture();
    fx.write(&id, "c.txt", b"written just before the narrow\n");
    let Narrowed::Narrowed { .. } = fx.runtime.narrow(&id, &[p("b.txt")]).unwrap() else {
        panic!("the narrow was refused");
    };
    assert!(saved(&fx, &id, "c.txt"));
    assert_eq!(prefixes(&fx, &id), ["a.txt", "c.txt"]);
    fx.runtime.drain_trash().unwrap();
    assert_consistent(&fx, &id);
    fs::remove_file(fx.folder(&id).join("c.txt")).unwrap();
    complete(&fx, &id);
    assert!(deleted(&fx, &id, "c.txt"));
}
