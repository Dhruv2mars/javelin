use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use super::rename::rename_new;

/// Moves `src` to `root/rel`, never overwriting anything. If that name is taken, the entry is
/// kept beside it as a recovery copy (`name.javelin-recovered-<tag>`, then `-2`, `-3`, ...).
/// If a parent on the way is a file, it goes under `root/javelin-recovered-<tag>/rel` instead.
/// Returns where it landed.
pub fn place(src: &Path, root: &Path, rel: &Path, tag: &str) -> io::Result<PathBuf> {
    let direct = root.join(rel);
    match try_place(src, &direct)? {
        Placed::Done => return Ok(direct),
        Placed::Taken => {
            if let Some(landed) = beside(src, &direct, tag)? {
                return Ok(landed);
            }
        }
        Placed::Blocked => {}
    }
    let fallback = root.join(format!("javelin-recovered-{tag}")).join(rel);
    match try_place(src, &fallback)? {
        Placed::Done => Ok(fallback),
        Placed::Taken => {
            beside(src, &fallback, tag)?.ok_or_else(|| io::Error::other("no free recovery name"))
        }
        Placed::Blocked => Err(io::Error::other(format!(
            "no place for {} under {}",
            rel.display(),
            root.display()
        ))),
    }
}

enum Placed {
    Done,
    Taken,
    Blocked,
}

fn try_place(src: &Path, dest: &Path) -> io::Result<Placed> {
    if let Some(parent) = dest.parent()
        && let Err(error) = fs::create_dir_all(parent)
    {
        return if parent_blocked(&error) {
            Ok(Placed::Blocked)
        } else {
            Err(error)
        };
    }
    match rename_new(src, dest) {
        Ok(()) => Ok(Placed::Done),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(Placed::Taken),
        Err(error) if parent_blocked(&error) => Ok(Placed::Blocked),
        Err(error) => Err(error),
    }
}

fn parent_blocked(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::AlreadyExists | io::ErrorKind::NotADirectory
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ENOTDIR)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn beside(src: &Path, taken: &Path, tag: &str) -> io::Result<Option<PathBuf>> {
    let Some(name) = taken.file_name() else {
        return Ok(None);
    };
    for n in 1..=1000u32 {
        let mut candidate = OsString::from(name);
        candidate.push(format!(".javelin-recovered-{tag}"));
        if n > 1 {
            candidate.push(format!("-{n}"));
        }
        let candidate = taken.with_file_name(candidate);
        match try_place(src, &candidate)? {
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

    #[test]
    fn a_taken_name_keeps_both_and_a_file_parent_falls_back() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("stash");
        for content in ["one", "two", "three"] {
            let src = dir.path().join(content);
            fs::write(&src, content).unwrap();
            place(&src, &root, Path::new("a/f"), "t").unwrap();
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
        let src = dir.path().join("deep");
        fs::write(&src, "deep").unwrap();
        let landed = place(&src, &root, Path::new("a/f/g"), "t").unwrap();
        assert_eq!(landed, root.join("javelin-recovered-t/a/f/g"));
        assert_eq!(fs::read_to_string(landed).unwrap(), "deep");
    }
}
