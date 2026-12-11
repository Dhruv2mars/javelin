use std::{fs, os::unix::fs::symlink};

use super::*;

#[test]
fn a_linked_parent_is_refused_and_a_linked_leaf_moves_as_a_link() {
    let dir = tempfile::tempdir().unwrap();
    let (root, outside) = (dir.path().join("root"), dir.path().join("outside"));
    fs::create_dir_all(root.join("real")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    symlink(&outside, root.join("link")).unwrap();
    let root_dir = Dir::open(&root).unwrap();

    // Writing, creating or moving through the linked parent is refused; nothing lands outside.
    let error = root_dir.walk(Path::new("link/sub"), true).unwrap_err();
    assert!(blocked(&error), "{error:?}");
    let error = root_dir.parent(Path::new("link/f"), true).unwrap_err();
    assert!(blocked(&error), "{error:?}");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    // A plain relative path only: no .., no absolute path, no empty path.
    for bad in ["../x", "/etc/x", "", "real/../x", "./x"] {
        assert!(root_dir.walk(Path::new(bad), false).is_err(), "{bad}");
    }

    // The leaf link itself moves, as a link, never followed.
    let (real, leaf) = root_dir.parent(Path::new("real/moved"), true).unwrap();
    root_dir
        .rename_new(OsStr::new("link"), &real, leaf)
        .unwrap();
    assert!(
        fs::symlink_metadata(root.join("real/moved"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(real.stat(leaf).unwrap().unwrap().kind, Kind::Symlink);
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn rename_new_never_replaces_exchange_swaps_and_stat_matches_identity() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a"), "one").unwrap();
    fs::write(dir.path().join("b"), "two").unwrap();
    let root = Dir::open(dir.path()).unwrap();
    let error = root
        .rename_new(OsStr::new("a"), &root, OsStr::new("b"))
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    root.exchange(OsStr::new("a"), &root, OsStr::new("b"))
        .unwrap();
    assert_eq!(fs::read_to_string(dir.path().join("a")).unwrap(), "two");
    let stat = root.stat(OsStr::new("a")).unwrap().unwrap();
    assert_eq!(
        Some(stat.identity()),
        Identity::of(&dir.path().join("a")).unwrap()
    );
    assert_eq!(stat.size, 3);
    let mut names = root.list().unwrap();
    names.sort();
    assert_eq!(names, ["a", "b"]);
    root.remove(OsStr::new("a"), false).unwrap();
    assert_eq!(root.stat(OsStr::new("a")).unwrap(), None);
    assert_eq!(root.stat_rel(Path::new("missing/x")).unwrap(), None);
}
