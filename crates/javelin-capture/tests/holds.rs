//! Guards and holds: each threshold on both sides, a held save gets no position while later
//! saves do, release appends it at a new position, its bytes survive in the stash, and an
//! ignore entry or removing the file settles it.

mod support;

use std::fs;

use javelin_capture::{Allowlist, Hold, SaveSink, holds, release, scan::SavedChange};
use javelin_model::{ContentId, ErrorCode, Mode};
use support::*;

fn codes_at(fx: &Fixture, path: &str) -> Option<Vec<ErrorCode>> {
    holds(&fx.dirs.stash)
        .unwrap()
        .into_iter()
        .find(|hold| hold.path == p(path))
        .map(|hold| hold.codes)
}

fn token(seed: u64) -> String {
    // A GitHub-format token assembled at run time, so none is ever written into a source file.
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut state = seed.wrapping_mul(6364136223846793005) | 1;
    let body: String = (0..36)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            alphabet[(state % 62) as usize] as char
        })
        .collect();
    ["gh", "p_", &body].concat()
}

#[test]
fn the_size_cap_holds_only_files_over_it() {
    let mut fx = Fixture::new(&[]);
    fx.settings.guards.size_cap = 1000;
    fx.write("at-cap.bin", &[7; 1000]);
    fx.write("over-cap.bin", &[7; 1001]);
    let report = fx.scan();
    assert!(fx.logged("at-cap.bin").is_some());
    assert_eq!(fx.logged("over-cap.bin"), None);
    assert_eq!(report.held.len(), 1);
    assert_eq!(
        codes_at(&fx, "over-cap.bin"),
        Some(vec![ErrorCode::LargeFileHeld])
    );
    // --allow-large: released, and later edits of it aren't held again.
    fx.with(|layer, sink| release(layer, sink, &p("over-cap.bin")).unwrap());
    assert_eq!(fx.logged_bytes("over-cap.bin"), Some(vec![7; 1001]));
    fx.write("over-cap.bin", &[8; 2000]);
    fx.scan();
    assert_eq!(fx.logged_bytes("over-cap.bin"), Some(vec![8; 2000]));
}

#[test]
fn the_default_thresholds_are_the_specs() {
    let guards = javelin_capture::Guards::default();
    assert_eq!(
        (guards.size_cap, guards.bulk_files, guards.bulk_bytes),
        (100_000_000, 5_000, 200_000_000)
    );
}

#[test]
fn the_bulk_guard_counts_files_under_one_new_folder() {
    let mut fx = Fixture::new(&[("src/lib.rs", b"x")]);
    fx.settings.guards.bulk_files = 5;
    for n in 0..5 {
        fx.write(&format!("vendor-a/f{n}"), b"a");
    }
    for n in 0..6 {
        fx.write(&format!("vendor-b/deep/f{n}"), b"b");
    }
    // Adds to a folder the base already has are never bulk-guarded.
    for n in 0..6 {
        fx.write(&format!("src/f{n}.rs"), b"s");
    }
    let report = fx.scan();
    assert_eq!(report.held.len(), 6);
    assert!(
        report
            .held
            .iter()
            .all(|h| h.path.as_str().starts_with("vendor-b/")
                && h.codes == [ErrorCode::BulkAddSuspected])
    );
    assert!(fx.logged("vendor-a/f4").is_some());
    assert!(fx.logged("src/f5.rs").is_some());
    // Releasing the folder saves them all and lets the folder grow.
    let released = fx.with(|layer, sink| release(layer, sink, &p("vendor-b")).unwrap());
    assert_eq!(released.saved.len(), 6);
    for n in 6..20 {
        fx.write(&format!("vendor-b/deep/f{n}"), b"b");
    }
    assert_eq!(fx.scan().held, []);
}

#[test]
fn the_bulk_guard_counts_bytes_too() {
    let mut fx = Fixture::new(&[]);
    fx.settings.guards.bulk_bytes = 100;
    fx.write("exact/a", &[1; 50]);
    fx.write("exact/b", &[2; 50]);
    fx.write("over/a", &[1; 50]);
    fx.write("over/b", &[2; 51]);
    let report = fx.scan();
    assert!(fx.logged("exact/a").is_some() && fx.logged("exact/b").is_some());
    let mut held: Vec<_> = report.held.iter().map(|h| h.path.to_string()).collect();
    held.sort();
    assert_eq!(held, ["over/a", "over/b"]);
}

#[test]
fn a_held_save_gets_no_position_later_saves_do_and_release_appends_it() {
    let mut fx = Fixture::new(&[("readme.md", b"r")]);
    let secret = format!("let token = \"{}\";\n", token(1));
    fx.write("config.rs", secret.as_bytes());
    let first = fx.scan();
    assert_eq!(first.held.len(), 1);
    assert_eq!(first.held[0].codes, [ErrorCode::SecretSuspected]);
    assert!(
        fx.sink.records.is_empty(),
        "a held save has no log position"
    );
    // Its bytes are in the stash, flushed, and survive this process.
    let stash_file = fx
        .dirs
        .stash
        .join("held")
        .join(ContentId::of(secret.as_bytes()).to_string());
    assert_eq!(fs::read(&stash_file).unwrap(), secret.as_bytes());
    // Later ordinary saves proceed.
    fx.write("readme.md", b"r2");
    fx.write("new.txt", b"n");
    let later = fx.scan();
    assert_eq!(later.saved.len(), 2);
    assert_eq!(fx.sink.tail().get(), 2);
    assert_eq!(
        codes_at(&fx, "config.rs"),
        Some(vec![ErrorCode::SecretSuspected])
    );
    // The hold survives a reload (a new process reading the stash).
    let listed: Vec<Hold> = holds(&fx.dirs.stash).unwrap();
    assert_eq!(listed.len(), 1);
    // Both the token format and the high-entropy assignment matched.
    let mut rules: Vec<_> = listed[0].findings.iter().map(|f| f.rule.as_str()).collect();
    rules.sort();
    assert_eq!(rules, ["assignment", "github_token"]);
    // Release appends it at a new position.
    let released = fx.with(|layer, sink| release(layer, sink, &p("config.rs")).unwrap());
    assert_eq!(released.saved[0].position.get(), 3);
    assert_eq!(released.saved[0].change, SavedChange::Write);
    assert_eq!(
        fx.logged_bytes("config.rs"),
        Some(secret.clone().into_bytes())
    );
    assert!(holds(&fx.dirs.stash).unwrap().is_empty());
    // The released finding is settled for this Layer; nothing re-holds it.
    fx.write("config.rs", format!("{secret}// more\n").as_bytes());
    assert_eq!(fx.scan().held, []);
    // A checkpoint past the release lets the stash drop the bytes.
    fx.checkpoint(Some(&mut FakeSource::clean()));
    assert!(!stash_file.exists());
}

#[test]
fn the_secret_allowlist_settles_paths_and_fingerprints_for_everyone() {
    let mut fx = Fixture::new(&[]);
    let fixture = format!("{}\n", token(2));
    let known = format!("{}\n", token(3));
    fx.write("tests/fixtures/token.txt", fixture.as_bytes());
    fx.write("src/known.txt", known.as_bytes());
    fx.write("src/new.txt", format!("{}\n", token(4)).as_bytes());
    let fingerprint = javelin_capture::secret::check(known.as_bytes())[0].fingerprint;
    fx.write(
        ".javelinsecrets",
        format!("path tests/fixtures/\nfingerprint {fingerprint}\n").as_bytes(),
    );
    let report = fx.scan();
    assert!(fx.logged("tests/fixtures/token.txt").is_some());
    assert!(fx.logged("src/known.txt").is_some());
    assert_eq!(report.held.len(), 1);
    assert_eq!(report.held[0].path, p("src/new.txt"));
    assert!(
        Allowlist::load(&fx.dirs.folder)
            .unwrap()
            .allows(&fingerprint)
    );
}

#[test]
fn ambiguous_paths_are_held_and_a_repo_override_or_release_lets_them_through() {
    let mut fx = Fixture::new(&[]);
    fx.write("dist/app.js", b"bundle");
    fx.write("tls/server.pem", b"cert");
    let report = fx.scan();
    assert_eq!(report.held.len(), 2);
    assert!(
        report
            .held
            .iter()
            .all(|h| h.codes == [ErrorCode::AmbiguousPathHeld])
    );
    // Releasing dist/ lets later files there through.
    fx.with(|layer, sink| release(layer, sink, &p("dist")).unwrap());
    fx.write("dist/more.js", b"more");
    fx.scan();
    assert!(fx.logged("dist/more.js").is_some());
    // The repo's config can say certs are fine.
    fx.write(".javelinignore", b"!*.pem\n");
    fx.write("tls/server.pem", b"cert v2");
    let report = fx.scan();
    assert_eq!(fx.logged_bytes("tls/server.pem"), Some(b"cert v2".to_vec()));
    assert_eq!(report.settled, [p("tls/server.pem")]);
}

#[test]
fn an_ignore_entry_or_removing_the_file_settles_a_hold() {
    let mut fx = Fixture::new(&[]);
    fx.write("build/out.o", b"obj");
    fx.write("keys/id_ed25519", b"key");
    fx.write("unsafe.txt", format!("{}\n", token(5)).as_bytes());
    assert_eq!(fx.scan().held.len(), 3);
    fx.write(".javelinignore", b"build/\n");
    fs::remove_file(fx.path("keys/id_ed25519")).unwrap();
    // Fixing the file supersedes its hold with an ordinary save.
    fx.write("unsafe.txt", b"clean now\n");
    let report = fx.scan();
    let mut settled: Vec<_> = report.settled.iter().map(|p| p.to_string()).collect();
    settled.sort();
    assert_eq!(settled, ["build/out.o", "keys/id_ed25519", "unsafe.txt"]);
    assert!(holds(&fx.dirs.stash).unwrap().is_empty());
    assert_eq!(fx.logged_bytes("unsafe.txt"), Some(b"clean now\n".to_vec()));
    assert_eq!(fx.logged("build/out.o"), None);
    assert_eq!(fx.logged("keys/id_ed25519"), None);
    // The stash drops the settled bytes at the next checkpoint.
    fx.checkpoint(Some(&mut FakeSource::clean()));
    assert_eq!(fs::read_dir(fx.dirs.stash.join("held")).unwrap().count(), 0);
}

#[test]
fn a_held_file_is_not_hashed_again_while_unchanged_and_a_new_version_replaces_it() {
    let mut fx = Fixture::new(&[]);
    fx.write("dist/a.js", b"v1");
    fx.scan();
    fx.write("dist/a.js", b"v2");
    fx.scan();
    let listed = holds(&fx.dirs.stash).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].content, ContentId::of(b"v2"));
    assert_eq!(listed[0].mode, Mode::File);
    let released = fx.with(|layer, sink| release(layer, sink, &p("dist/a.js")).unwrap());
    assert_eq!(released.saved.len(), 1);
    assert_eq!(fx.logged_bytes("dist/a.js"), Some(b"v2".to_vec()));
    assert!(
        fx.with(|layer, sink| release(layer, sink, &p("dist/a.js")))
            .is_err()
    );
}
