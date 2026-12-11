use std::{fs, process::Command};

use super::*;
use crate::testkit::Holder;

fn snapshot() -> Snapshot {
    Snapshot::take(Uninspectable::OtherUsersIgnored).unwrap()
}

#[test]
fn a_working_directory_inside_the_folder_is_seen_and_a_sibling_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let (layer, other) = (dir.path().join("layer"), dir.path().join("other"));
    fs::create_dir_all(layer.join("deep/er")).unwrap();
    fs::create_dir_all(&other).unwrap();
    // spawn returns after exec, and the working directory is set before exec.
    let mut child = Command::new("sleep")
        .arg("30")
        .current_dir(layer.join("deep/er"))
        .spawn()
        .unwrap();
    let pid = child.id();
    let seen = snapshot();
    let used = seen.folder(&layer).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(used.cwd.contains(&pid), "{used:?}");
    assert!(used.in_use() && used.may_write());
    assert!(!seen.folder(&other).unwrap().cwd.contains(&pid));
    assert!(seen.processes() > 1);
}

#[test]
fn a_file_open_for_writing_is_a_writer_and_a_read_only_open_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let (written, read) = (dir.path().join("written.txt"), dir.path().join("read.txt"));
    fs::write(&written, "w").unwrap();
    fs::write(&read, "r").unwrap();
    let writer = Holder::spawn("write", &written);
    let reader = Holder::spawn("read", &read);
    let seen = snapshot();
    let used = seen.folder(dir.path()).unwrap();
    let canonical = |path: &Path| fs::canonicalize(path).unwrap();
    assert!(
        used.writing.contains(&(writer.pid(), canonical(&written))),
        "{used:?}"
    );
    assert!(
        used.reading.contains(&(reader.pid(), canonical(&read))),
        "{used:?}"
    );
    assert!(!used.writing.iter().any(|(pid, _)| *pid == reader.pid()));
    assert!(used.in_use());

    let written_use = seen.file(&fs::symlink_metadata(&written).unwrap());
    assert_eq!(written_use.writing, [writer.pid()]);
    let read_use = seen.file(&fs::symlink_metadata(&read).unwrap());
    assert!(read_use.writing.is_empty() && read_use.mapped.is_empty());

    drop(writer);
    let after = snapshot().file(&fs::symlink_metadata(&written).unwrap());
    assert!(after.writing.is_empty());
}

#[test]
fn a_shared_writable_mapping_is_seen_after_its_descriptor_closes() {
    let dir = tempfile::tempdir().unwrap();
    let mapped = dir.path().join("mapped.bin");
    fs::write(&mapped, vec![7u8; 8192]).unwrap();
    let holder = Holder::spawn("map", &mapped);
    let seen = snapshot();
    let used = seen.folder(dir.path()).unwrap();
    assert!(
        used.mapped.iter().any(|(pid, _)| *pid == holder.pid()),
        "{used:?}"
    );
    assert!(!used.writing.iter().any(|(pid, _)| *pid == holder.pid()));
    let file = seen.file(&fs::symlink_metadata(&mapped).unwrap());
    assert_eq!(file.mapped, [holder.pid()]);
    assert!(file.in_use());
}

#[test]
fn an_idle_folder_is_in_use_only_through_unknown_processes() {
    let dir = tempfile::tempdir().unwrap();
    for policy in [Uninspectable::InUse, Uninspectable::OtherUsersIgnored] {
        let seen = Snapshot::take(policy).unwrap();
        let used = seen.folder(dir.path()).unwrap();
        assert!(
            used.cwd.is_empty()
                && used.reading.is_empty()
                && used.writing.is_empty()
                && used.mapped.is_empty()
        );
        assert_eq!(used.in_use(), !seen.unknown().is_empty());
    }
}
