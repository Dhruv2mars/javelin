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

fn ids(uids: Option<&[u32]>) -> Refusal<'_> {
    Refusal {
        uids,
        platform: false,
    }
}

#[test]
fn the_uninspectable_rule_ignores_only_another_users_refused_process() {
    use Failure::{Other, Refused};
    use Uninspectable::{InUse, OtherUsersIgnored};
    let me = 501;
    // Another user's process the system refused: reported, not counted.
    assert_eq!(
        uninspected(OtherUsersIgnored, Refused, me, ids(Some(&[0, 0, 0, 0]))),
        Uninspected::OtherUser
    );
    // This user's process, even refused (a setuid or non-dumpable one): unknown.
    assert_eq!(
        uninspected(OtherUsersIgnored, Refused, me, ids(Some(&[me, me, me, me]))),
        Uninspected::Unknown
    );
    // Any one of its IDs being this user's is enough to stay unknown.
    assert_eq!(
        uninspected(OtherUsersIgnored, Refused, me, ids(Some(&[0, me, 0]))),
        Uninspected::Unknown
    );
    // IDs that can't be read: unknown.
    assert_eq!(
        uninspected(OtherUsersIgnored, Refused, me, ids(None)),
        Uninspected::Unknown
    );
    assert_eq!(
        uninspected(OtherUsersIgnored, Refused, me, ids(Some(&[]))),
        Uninspected::Unknown
    );
    // A failure that wasn't a refusal, of anyone's process: unknown.
    assert_eq!(
        uninspected(OtherUsersIgnored, Other, me, ids(Some(&[0, 0, 0]))),
        Uninspected::Unknown
    );
    // A protected system binary of this user, refused: the system's, under this policy only.
    let platform = Refusal {
        uids: Some(&[me, me, me]),
        platform: true,
    };
    assert_eq!(
        uninspected(OtherUsersIgnored, Refused, me, platform),
        Uninspected::System
    );
    assert_eq!(
        uninspected(OtherUsersIgnored, Other, me, platform),
        Uninspected::Unknown
    );
    assert_eq!(
        uninspected(InUse, Refused, me, platform),
        Uninspected::Unknown
    );
    // The strict policy counts every process it can't read.
    assert_eq!(
        uninspected(InUse, Refused, me, ids(Some(&[0, 0, 0]))),
        Uninspected::Unknown
    );
}

#[test]
fn a_snapshot_counts_no_other_users_process_as_unknown_and_reports_them() {
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    let seen = snapshot();
    for &pid in seen.unknown() {
        if let Some(uids) = imp::uids_of(pid) {
            assert!(uids.contains(&me), "pid {pid} of {uids:?} counted unknown");
        }
    }
    for &pid in seen.others() {
        if let Some(uids) = imp::uids_of(pid) {
            assert!(!uids.contains(&me), "pid {pid} of {uids:?} ignored");
        }
    }
    assert_eq!(seen.ignored(), seen.others().len());
    // On this machine nothing the tests rely on is unknown: hibernation and the drain can run.
    assert!(seen.unknown().is_empty(), "unknown: {:?}", seen.unknown());
    // The test's own processes are inspectable: this one is never unknown.
    assert!(!seen.unknown().contains(&std::process::id()));
}

#[test]
fn a_read_only_holder_is_held_for_the_byte_check_and_a_folder_handle_is_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let read = dir.path().join("read.txt");
    fs::write(&read, "r").unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    let reader = Holder::spawn("read", &read);
    let folder = Holder::spawn("read", &dir.path().join("sub"));
    let seen = snapshot();
    let used = seen.file(&fs::symlink_metadata(&read).unwrap());
    assert_eq!(used.reading, [reader.pid()]);
    assert!(used.writing.is_empty() && used.held(), "{used:?}");
    assert_eq!(used.in_use(), !seen.unknown().is_empty());
    let inside = seen.folder(&dir.path().join("sub")).unwrap();
    assert!(
        inside.reading.iter().any(|(pid, _)| *pid == folder.pid()),
        "{inside:?}"
    );
    assert!(
        inside.folders.iter().any(|(pid, _)| *pid == folder.pid()),
        "{inside:?}"
    );
    assert!(inside.in_use() && inside.may_open_inside() && inside.may_write());
    let file_only = seen.folder(&read).unwrap();
    assert!(file_only.folders.is_empty() || !seen.unknown().is_empty());
}

#[test]
fn proc_text_is_parsed_strictly() {
    use super::text::*;
    assert!(fdinfo_writes("pos:\t0\nflags:\t0100002\nmnt_id:\t1\n").unwrap());
    assert!(fdinfo_writes("flags:\t0100001\n").unwrap());
    assert!(!fdinfo_writes("flags:\t0100000\n").unwrap());
    assert!(fdinfo_writes("pos:\t0\n").is_err());
    assert!(fdinfo_writes("flags:\tzz\n").is_err());

    assert_eq!(
        status_uids("Name:\tx\nUid:\t1000\t1000\t0\t1000\nGid:\t1\t1\t1\t1\n"),
        Some(vec![1000, 1000, 0, 1000])
    );
    assert_eq!(status_uids("Uid:\t1000\n"), None);
    assert_eq!(status_uids("Name:\tx\n"), None);

    assert_eq!(
        status_permitted("Uid:\t1\t1\t1\t1\nCapPrm:\t0000000800000000\nCapEff:\t0\n"),
        Some(1 << 35)
    );
    assert_eq!(status_permitted("CapPrm:\tzz\n"), None);
    assert_eq!(status_permitted("Name:\tx\n"), None);

    let line = "7f00-7f01 rw-s 00000000 fd:01 1234                       /data/m.bin";
    assert_eq!(
        shared_writable_map(line).unwrap(),
        Some(Map {
            major: 0xfd,
            minor: 1,
            inode: 1234,
            path: "/data/m.bin"
        })
    );
    // Private, read-only and anonymous shared mappings are not file writers.
    assert_eq!(
        shared_writable_map("7f00-7f01 rw-p 00000000 fd:01 1234   /x").unwrap(),
        None
    );
    assert_eq!(
        shared_writable_map("7f00-7f01 r--s 00000000 fd:01 1234   /x").unwrap(),
        None
    );
    assert_eq!(
        shared_writable_map("7f00-7f01 rw-s 00000000 00:01 0").unwrap(),
        None
    );
    // A line that doesn't read as the format says is an error, never skipped.
    assert!(shared_writable_map("7f00-7f01 rw-s").is_err());
    assert!(shared_writable_map("7f00-7f01 rw-s 0 fd01 12 /x").is_err());
    assert!(shared_writable_map("7f00-7f01 rw-s 0 fd:01 1x2 /x").is_err());
}
