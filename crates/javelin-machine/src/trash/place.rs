use std::{
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
};

use crate::at::{self, Dir};

/// Moves `from/name` to `root/rel`, never overwriting anything and never leaving `root`:
/// each folder on the way is opened from `root` with no-follow (made if missing). If the name
/// is taken, the entry is kept beside it as a recovery copy (`name.javelin-recovered-<tag>`, then
/// `-2`, `-3`, ...). If a parent on the way is a file or a link, it goes under
/// `root/javelin-recovered-<tag>/rel` instead. Returns where it landed, relative to `root`.
pub fn place(from: &Dir, name: &OsStr, root: &Dir, rel: &Path, tag: &str) -> io::Result<PathBuf> {
    match try_place(from, name, root, rel)? {
        Placed::Done => return Ok(rel.to_path_buf()),
        Placed::Taken => {
            if let Some(landed) = beside(from, name, root, rel, tag)? {
                return Ok(landed);
            }
        }
        Placed::Blocked => {}
    }
    let fallback = Path::new(&format!("javelin-recovered-{tag}")).join(rel);
    match try_place(from, name, root, &fallback)? {
        Placed::Done => Ok(fallback),
        Placed::Taken => beside(from, name, root, &fallback, tag)?
            .ok_or_else(|| io::Error::other("no free recovery name")),
        Placed::Blocked => Err(io::Error::other(format!(
            "no place for {} under {}",
            rel.display(),
            root.path().display()
        ))),
    }
}

enum Placed {
    Done,
    Taken,
    Blocked,
}

fn try_place(from: &Dir, name: &OsStr, root: &Dir, rel: &Path) -> io::Result<Placed> {
    let (parent, leaf) = match root.parent(rel, true) {
        Ok(found) => found,
        Err(error) if at::blocked(&error) => return Ok(Placed::Blocked),
        Err(error) => return Err(error),
    };
    match from.rename_new(name, &parent, leaf) {
        Ok(()) => Ok(Placed::Done),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(Placed::Taken),
        Err(error) if at::blocked(&error) => Ok(Placed::Blocked),
        Err(error) => Err(error),
    }
}

fn beside(
    from: &Dir,
    name: &OsStr,
    root: &Dir,
    taken: &Path,
    tag: &str,
) -> io::Result<Option<PathBuf>> {
    let Some(leaf) = taken.file_name() else {
        return Ok(None);
    };
    for n in 1..=1000u32 {
        let mut candidate = OsString::from(leaf);
        candidate.push(format!(".javelin-recovered-{tag}"));
        if n > 1 {
            candidate.push(format!("-{n}"));
        }
        let candidate = taken.with_file_name(candidate);
        match try_place(from, name, root, &candidate)? {
            Placed::Done => return Ok(Some(candidate)),
            Placed::Taken => continue,
            Placed::Blocked => return Ok(None),
        }
    }
    Ok(None)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_taken_name_keeps_both_and_a_file_parent_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("stash");
        fs::create_dir(&root).unwrap();
        let (src, stash) = (Dir::open(dir.path()).unwrap(), Dir::open(&root).unwrap());
        for content in ["one", "two", "three"] {
            fs::write(dir.path().join(content), content).unwrap();
            place(&src, OsStr::new(content), &stash, Path::new("a/f"), "t").unwrap();
        }
        assert_eq!(fs::read_to_string(root.join("a/f")).unwrap(), "one");
        assert_eq!(
            fs::read_to_string(root.join("a/f.javelin-recovered-t")).unwrap(),
            "two"
        );
        assert_eq!(
            fs::read_to_string(root.join("a/f.javelin-recovered-t-2")).unwrap(),
            "three"
        );
        fs::write(dir.path().join("deep"), "deep").unwrap();
        let landed = place(&src, OsStr::new("deep"), &stash, Path::new("a/f/g"), "t").unwrap();
        assert_eq!(landed, Path::new("javelin-recovered-t/a/f/g"));
        assert_eq!(fs::read_to_string(root.join(landed)).unwrap(), "deep");
    }

    #[test]
    fn a_linked_folder_in_the_destination_is_never_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let (root, outside) = (dir.path().join("stash"), dir.path().join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("a")).unwrap();
        fs::write(dir.path().join("f"), "late").unwrap();
        let (src, stash) = (Dir::open(dir.path()).unwrap(), Dir::open(&root).unwrap());
        let landed = place(&src, OsStr::new("f"), &stash, Path::new("a/f"), "t").unwrap();
        assert_eq!(landed, Path::new("javelin-recovered-t/a/f"));
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(root.join(landed)).unwrap(), "late");
    }
}
