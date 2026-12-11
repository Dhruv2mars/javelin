//! Rebuild equals the folder: after any sequence of saves, base plus log is byte-identical to
//! the working folder at every tracked path.

use std::fs;

use javelin_capture::Checkpoint;
use javelin_machine::Scope;
use javelin_model::Mode;

use super::support::*;
use crate::rebuild::rebuild;

#[cfg(unix)]
fn chmod(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_rebuild_from_base_and_log_is_the_folder_byte_for_byte() {
    let fx = Fixture::new(&[
        text("keep.txt", "unchanged"),
        text("edit.txt", "before"),
        text("gone.txt", "deleted later"),
        text("dir/inner.txt", "inner"),
        text("dir/sub/deep.txt", "deep"),
        (
            "tool.sh",
            b"#!/bin/sh\necho hi\n".to_vec(),
            Mode::Executable,
        ),
        text("run.sh", "#!/bin/sh\n"),
        text("becomes-link", "a file first"),
    ]);
    let id = fx.layer(Scope::full());
    let folder = fx.folder(&id);
    let steps: Vec<Box<dyn Fn()>> = vec![
        Box::new(|| {
            fx.write(&id, "edit.txt", b"after");
        }),
        Box::new(|| {
            fx.write(&id, "new/added.txt", b"added");
        }),
        Box::new(|| fs::remove_file(folder.join("gone.txt")).unwrap()),
        Box::new(|| chmod(&folder.join("run.sh"), 0o755)),
        Box::new(|| chmod(&folder.join("tool.sh"), 0o644)),
        Box::new(|| std::os::unix::fs::symlink("edit.txt", folder.join("link")).unwrap()),
        Box::new(|| {
            fs::remove_file(folder.join("becomes-link")).unwrap();
            std::os::unix::fs::symlink("dir/inner.txt", folder.join("becomes-link")).unwrap();
        }),
        Box::new(|| {
            fx.write(&id, "data/big.bin", &noise(6 << 20, 11));
        }),
        Box::new(|| fs::remove_dir_all(folder.join("dir/sub")).unwrap()),
        Box::new(|| {
            fx.write(&id, "edit.txt", b"after, twice");
        }),
        Box::new(|| {
            let mut big = noise(6 << 20, 11);
            big[5 << 20] ^= 0xff;
            fx.write(&id, "data/big.bin", &big);
        }),
    ];
    for (n, step) in steps.iter().enumerate() {
        step();
        let Checkpoint::Complete { .. } = fx.runtime.checkpoint(&id, None).unwrap() else {
            panic!("checkpoint {n} did not complete");
        };
        let rebuilt = fx.dir.path().join(format!("rebuilt-{n}"));
        let paths = fx.runtime.paths(&id);
        let record = fx.runtime.repo().layer(&id).unwrap();
        let lease = fx
            .runtime
            .repo()
            .bases()
            .lease_version(record.base)
            .unwrap()
            .unwrap();
        rebuild(&rebuilt, &lease.tree, &record.scope, &paths.log_dir()).unwrap();
        assert_eq!(snapshot(&rebuilt), snapshot(&folder), "after step {n}");
        fs::remove_dir_all(&rebuilt).unwrap();
    }
}

#[test]
fn a_deleted_folder_is_rebuilt_on_the_next_call_and_a_damaged_one_on_request() {
    let fx = Fixture::new(&[text("a.txt", "a"), text("b/c.txt", "c")]);
    let id = fx.layer(Scope::full());
    let edited = fx.write(&id, "a.txt", b"a, edited");
    let added = fx.write(&id, "b/new.txt", b"new");
    fx.runtime.hook(&id, &[edited, added]).unwrap();
    let before = snapshot(&fx.folder(&id));

    fs::remove_dir_all(fx.folder(&id)).unwrap();
    // Any call recovers first: status doesn't (it changes nothing), the next operation does.
    fx.runtime.hook(&id, &[]).unwrap();
    assert_eq!(snapshot(&fx.folder(&id)), before);

    // Damage: a file truncated behind Javelin's back. The rebuild keeps the damaged folder.
    fs::write(fx.folder(&id).join("b/c.txt"), b"").unwrap();
    fx.runtime.rebuild(&id).unwrap();
    assert_eq!(snapshot(&fx.folder(&id)), before);
    let kept: Vec<_> = fs::read_dir(fx.machine.layout().recovery_dir())
        .unwrap()
        .collect();
    assert_eq!(kept.len(), 1);
}
