//! Copy-on-write clones of folder trees, ported from the accepted `src/workspace/clone.rs`
//! (measured on six filesystems). A full Layer is only ever a clone: where the volume can't
//! clone, [`clone_tree`] refuses rather than copying. A real copy happens only for a sparse
//! scope, through [`materialize_scope`], and its bytes are reported.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use javelin_model::RepoPath;
use serde::Serialize;

use crate::{Error, Result};

/// How a tree was made. `Copy` duplicated file data; every other strategy shares it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Strategy {
    /// One APFS `clonefile(2)` of the whole folder.
    DirectoryClone,
    /// One btrfs subvolume snapshot.
    Snapshot,
    /// Per-file copy-on-write clones (`FICLONE` reflinks, per-file `clonefile`).
    FileClone,
    /// A byte copy, only ever of a sparse scope.
    Copy,
}

/// The outcome of one clone: the strategy that worked, why faster ones didn't, and how much
/// file data was duplicated.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CloneReport {
    pub strategy: Strategy,
    /// Why each faster strategy was not used, when one was tried and failed.
    pub fallback: Option<String>,
    /// File bytes written by a copy. Zero when every file was cloned.
    pub copied_bytes: u64,
}

/// Clones the folder `src` to the new path `dst` without copying file data. Refuses with
/// `unsupported` when the volume can't clone; `dst` may then hold a partial tree, which the
/// caller trashes.
pub fn clone_tree(src: &Path, dst: &Path) -> Result<CloneReport> {
    let mut reasons = Vec::new();
    if let Some(strategy) = whole_tree(src, dst, &mut reasons)? {
        return Ok(CloneReport {
            strategy,
            fallback: joined(reasons),
            copied_bytes: 0,
        });
    }
    let mut walk = Walk::new(Mode::CloneOnly, reasons);
    walk.tree(src, dst)?;
    Ok(walk.report())
}

/// Materializes only `scope` (path prefixes) of `src` into the new folder `dst`: cloned
/// where the volume can, else copied, and the report says which. Prefixes absent from
/// `src` are skipped: a scope may name paths the base doesn't hold yet.
pub fn materialize_scope(src: &Path, dst: &Path, scope: &[RepoPath]) -> Result<CloneReport> {
    // The root keeps default permissions: a base copy's root is read-only, a Layer's isn't.
    fs::create_dir(dst)?;
    let mut parents = Vec::new();
    let mut walk = Walk::new(Mode::CloneOrCopy, Vec::new());
    let mut tried_whole = false;
    for prefix in outermost(scope) {
        let from = join(src, &prefix);
        let to = join(dst, &prefix);
        let Ok(meta) = fs::symlink_metadata(&from) else {
            continue;
        };
        make_parents(dst, &prefix, &mut parents)?;
        if meta.is_dir() {
            if !walk.copying {
                let mut reasons = Vec::new();
                if let Some(strategy) = whole_tree_folder(&from, &to, &mut reasons)? {
                    walk.whole = Some(strategy);
                    continue;
                }
                if !tried_whole {
                    walk.reasons.extend(reasons);
                    tried_whole = true;
                }
            }
            walk.tree(&from, &to)?;
        } else if meta.file_type().is_symlink() {
            symlink(&fs::read_link(&from)?, &to)?;
        } else {
            walk.file(&from, &to)?;
        }
    }
    // Folder modes last, deepest first, so a read-only folder never blocks its children.
    parents.sort_by_key(|p: &RepoPath| std::cmp::Reverse(p.components().count()));
    for parent in parents {
        copy_dir_permissions(&join(src, &parent), &join(dst, &parent))?;
    }
    Ok(walk.report())
}

/// Clones `src` to `dst` where the volume can, else copies it. Only for base copies on a
/// sparse-only volume, which need one real copy per machine for their scopes to copy from.
pub(crate) fn clone_or_copy_tree(src: &Path, dst: &Path) -> Result<CloneReport> {
    let mut reasons = Vec::new();
    if let Some(strategy) = whole_tree(src, dst, &mut reasons)? {
        return Ok(CloneReport {
            strategy,
            fallback: joined(reasons),
            copied_bytes: 0,
        });
    }
    let mut walk = Walk::new(Mode::CloneOrCopy, reasons);
    walk.tree(src, dst)?;
    Ok(walk.report())
}

/// Makes a fresh empty folder for a base: a subvolume where btrfs allows it, so Layers can
/// snapshot it in one call.
pub fn create_base_dir(dst: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    match btrfs::create(dst) {
        Ok(()) => return Ok(()),
        Err(e) if unsupported(&e) => {}
        Err(e) => return Err(e),
    }
    fs::create_dir(dst)
}

fn join(root: &Path, path: &RepoPath) -> PathBuf {
    let mut out = root.to_path_buf();
    out.extend(path.components());
    out
}

/// Drops prefixes inside another prefix, so nothing is materialized twice.
fn outermost(scope: &[RepoPath]) -> Vec<RepoPath> {
    let mut sorted: Vec<RepoPath> = scope.to_vec();
    sorted.sort();
    sorted.dedup();
    let mut out: Vec<RepoPath> = Vec::new();
    for path in sorted {
        if !out.iter().any(|kept| kept.contains(&path)) {
            out.push(path);
        }
    }
    out
}

/// Creates the folders above `prefix` in `dst` and notes them, so their modes are copied
/// from `src` once everything below them exists.
fn make_parents(dst: &Path, prefix: &RepoPath, made: &mut Vec<RepoPath>) -> io::Result<()> {
    for ancestor in prefix.ancestors() {
        let to = join(dst, &ancestor);
        if !to.exists() {
            fs::create_dir(&to)?;
            made.push(ancestor);
        }
    }
    Ok(())
}

fn copy_dir_permissions(src: &Path, dst: &Path) -> io::Result<()> {
    fs::set_permissions(dst, fs::symlink_metadata(src)?.permissions())
}

fn joined(reasons: Vec<String>) -> Option<String> {
    (!reasons.is_empty()).then(|| reasons.join("; "))
}

/// Errors that mean "this volume can't do that", as opposed to a real failure.
pub(crate) fn unsupported(error: &io::Error) -> bool {
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error() {
        return [
            libc::ENOTSUP,
            libc::EOPNOTSUPP,
            libc::EXDEV,
            libc::EINVAL,
            libc::ENOTTY,
            libc::ENOSYS,
            libc::EPERM,
        ]
        .contains(&code);
    }
    error.kind() == io::ErrorKind::Unsupported
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Mode {
    CloneOnly,
    CloneOrCopy,
}

struct Walk {
    mode: Mode,
    /// The first file decides: an unsupported clone there means the volume can't clone.
    tried: bool,
    copying: bool,
    whole: Option<Strategy>,
    cloned_files: u64,
    copied_files: u64,
    reasons: Vec<String>,
    copied: u64,
}

impl Walk {
    fn new(mode: Mode, reasons: Vec<String>) -> Self {
        Self {
            mode,
            tried: false,
            copying: !cfg!(any(target_os = "macos", target_os = "linux")),
            whole: None,
            cloned_files: 0,
            copied_files: 0,
            reasons,
            copied: 0,
        }
    }

    fn report(self) -> CloneReport {
        let strategy = match self.whole {
            _ if self.copied_files > 0 => Strategy::Copy,
            Some(whole) if self.cloned_files == 0 => whole,
            _ => Strategy::FileClone,
        };
        CloneReport {
            strategy,
            fallback: joined(self.reasons),
            copied_bytes: self.copied,
        }
    }

    fn tree(&mut self, src: &Path, dst: &Path) -> Result<()> {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let (from, to) = (entry.path(), dst.join(entry.file_name()));
            let kind = entry.file_type()?;
            if kind.is_dir() {
                self.tree(&from, &to)?;
            } else if kind.is_symlink() {
                symlink(&fs::read_link(&from)?, &to)?;
            } else {
                self.file(&from, &to)?;
            }
        }
        copy_dir_permissions(src, dst)?;
        Ok(())
    }

    fn file(&mut self, from: &Path, to: &Path) -> Result<()> {
        if !self.copying {
            let first = !std::mem::replace(&mut self.tried, true);
            match clone_file(from, to) {
                Ok(()) => {
                    self.cloned_files += 1;
                    return Ok(());
                }
                Err(e) if first && unsupported(&e) => {
                    let _ = fs::remove_file(to);
                    if self.mode == Mode::CloneOnly {
                        self.reasons
                            .push(format!("per-file clone unavailable: {e}"));
                        return Err(Error::Unsupported(format!(
                            "this volume can't clone, so a full Layer can't be made here ({})",
                            self.reasons.join("; ")
                        )));
                    }
                    self.reasons
                        .push(format!("per-file clone unavailable: {e}"));
                    self.copying = true;
                }
                Err(e) => return Err(e.into()),
            }
        } else if self.mode == Mode::CloneOnly {
            return Err(Error::Unsupported(
                "this platform can't clone, so a full Layer can't be made here".into(),
            ));
        }
        self.copied += copy_file(from, to)?;
        self.copied_files += 1;
        Ok(())
    }
}

/// Copies a file's modification time onto its clone or copy, so the Layer's first stat scan
/// sees what the base index recorded.
fn keep_mtime(from: &Path, to: &Path) -> io::Result<()> {
    let modified = fs::symlink_metadata(from)?.modified()?;
    fs::OpenOptions::new()
        .write(true)
        .open(to)
        .or_else(|_| fs::File::open(to))?
        .set_modified(modified)
}

#[cfg(unix)]
pub(crate) fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
pub(crate) fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(target_os = "macos")]
fn whole_tree(src: &Path, dst: &Path, reasons: &mut Vec<String>) -> io::Result<Option<Strategy>> {
    match clonefile(src, dst) {
        Ok(()) => Ok(Some(Strategy::DirectoryClone)),
        Err(e) if unsupported(&e) => {
            reasons.push(format!("directory clonefile unavailable: {e}"));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(target_os = "linux")]
fn whole_tree(src: &Path, dst: &Path, reasons: &mut Vec<String>) -> io::Result<Option<Strategy>> {
    match btrfs::snapshot(src, dst) {
        Ok(()) => Ok(Some(Strategy::Snapshot)),
        Err(e) if unsupported(&e) => {
            reasons.push(format!("subvolume snapshot unavailable: {e}"));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn whole_tree(_: &Path, _: &Path, reasons: &mut Vec<String>) -> io::Result<Option<Strategy>> {
    reasons.push("no tree clone on this platform".into());
    Ok(None)
}

/// A folder inside a base: APFS clones any folder in one call; a btrfs snapshot needs a
/// subvolume root, so on Linux scope folders are cloned file by file.
#[cfg(target_os = "macos")]
fn whole_tree_folder(
    src: &Path,
    dst: &Path,
    reasons: &mut Vec<String>,
) -> io::Result<Option<Strategy>> {
    whole_tree(src, dst, reasons)
}

#[cfg(not(target_os = "macos"))]
fn whole_tree_folder(_: &Path, _: &Path, _: &mut Vec<String>) -> io::Result<Option<Strategy>> {
    Ok(None)
}

#[cfg(target_os = "macos")]
fn clonefile(src: &Path, dst: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    // CLONE_NOFOLLOW: clone symlinks themselves. Without CLONE_ACL the clone inherits the
    // destination folder's ACLs, so nothing copies base protection over.
    // SAFETY: both paths are NUL-terminated and live across the call.
    if unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), 0x0001) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    clonefile(src, dst)
}

#[cfg(target_os = "linux")]
pub(crate) fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let from = fs::File::open(src)?;
    let meta = from.metadata()?;
    let to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    // SAFETY: both descriptors are open for the duration of the call.
    if unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    to.set_permissions(meta.permissions())?;
    to.set_modified(meta.modified()?)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub(crate) fn clone_file(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

/// A byte copy that keeps permissions and the modification time; returns the bytes written.
fn copy_file(src: &Path, dst: &Path) -> io::Result<u64> {
    let bytes = fs::copy(src, dst)?;
    keep_mtime(src, dst)?;
    Ok(bytes)
}

/// btrfs subvolumes through ioctls. Creating and snapshotting a subvolume you own needs no
/// privilege; deletion is ordinary unlink and `rmdir` (Linux 4.18+).
#[cfg(target_os = "linux")]
pub(crate) mod btrfs {
    use std::{
        ffi::CString,
        fs, io,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
        path::Path,
    };

    #[repr(C)]
    struct VolArgs {
        fd: i64,
        name: [u8; 4088],
    }

    const SNAP_CREATE: libc::Ioctl = libc::_IOW::<VolArgs>(0x94, 1);
    const SUBVOL_CREATE: libc::Ioctl = libc::_IOW::<VolArgs>(0x94, 14);

    fn call(request: libc::Ioctl, source: i64, dst: &Path) -> io::Result<()> {
        let parent = fs::File::open(dst.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let name = CString::new(
            dst.file_name()
                .ok_or(io::ErrorKind::InvalidInput)?
                .as_bytes(),
        )?;
        let mut args = VolArgs {
            fd: source,
            name: [0; 4088],
        };
        let bytes = name.as_bytes_with_nul();
        if bytes.len() > args.name.len() {
            return Err(io::ErrorKind::InvalidFilename.into());
        }
        args.name[..bytes.len()].copy_from_slice(bytes);
        // SAFETY: `parent` is open and `args` is the struct this request reads.
        if unsafe { libc::ioctl(parent.as_raw_fd(), request, &args) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// A writable snapshot of the subvolume `src` at the new path `dst`.
    pub(crate) fn snapshot(src: &Path, dst: &Path) -> io::Result<()> {
        let source = fs::File::open(src)?;
        call(SNAP_CREATE, source.as_raw_fd().into(), dst)
    }

    /// An empty subvolume at the new path `dst`.
    pub(crate) fn create(dst: &Path) -> io::Result<()> {
        call(SUBVOL_CREATE, 0, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(root: &Path) {
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("README"), b"readme").unwrap();
        fs::write(root.join("src/a.rs"), b"fn a() {}").unwrap();
        fs::write(root.join("src/deep/b.rs"), vec![7u8; 200_000]).unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/x.md"), b"x").unwrap();
        symlink(Path::new("src/a.rs"), &root.join("link")).unwrap_or(());
    }

    fn listing(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let rel = entry
                    .path()
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    stack.push(entry.path());
                    out.push((rel, b"<dir>".to_vec()));
                } else if kind.is_symlink() {
                    out.push((
                        rel,
                        fs::read_link(entry.path())
                            .unwrap()
                            .to_string_lossy()
                            .into_owned()
                            .into_bytes(),
                    ));
                } else {
                    out.push((rel, fs::read(entry.path()).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn a_full_clone_matches_its_source_or_is_refused_without_copying() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("base");
        tree(&src);
        let dst = dir.path().join("layer");
        match clone_tree(&src, &dst) {
            Ok(report) => {
                assert_eq!(report.copied_bytes, 0);
                assert_ne!(report.strategy, Strategy::Copy);
                assert_eq!(listing(&src), listing(&dst));
            }
            Err(error) => {
                assert_eq!(
                    error.code(),
                    javelin_model::ErrorCode::Unsupported,
                    "{error}"
                );
                assert_eq!(
                    crate::Volume::detect(dir.path()).unwrap().tier,
                    crate::Tier::SparseOnly
                );
            }
        }
    }

    #[test]
    fn a_scope_holds_exactly_its_prefixes_and_their_parents() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("base");
        tree(&src);
        let dst = dir.path().join("scoped");
        let scope = [
            RepoPath::parse("src/deep").unwrap(),
            RepoPath::parse("src/deep/b.rs").unwrap(),
            RepoPath::parse("README").unwrap(),
            RepoPath::parse("absent/x").unwrap(),
        ];
        let report = materialize_scope(&src, &dst, &scope).unwrap();
        let names: Vec<String> = listing(&dst).into_iter().map(|(name, _)| name).collect();
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(
            names,
            [
                "README".to_string(),
                "src".into(),
                format!("src{sep}deep"),
                format!("src{sep}deep{sep}b.rs"),
            ]
        );
        assert_eq!(
            fs::read(dst.join("src/deep/b.rs")).unwrap(),
            vec![7u8; 200_000]
        );
        // A copy is never silent: its bytes are reported.
        if report.strategy == Strategy::Copy {
            assert_eq!(report.copied_bytes, 200_000 + 6);
        } else {
            assert_eq!(report.copied_bytes, 0);
        }
    }

    #[test]
    fn copies_keep_modification_times() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("base");
        tree(&src);
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        fs::File::options()
            .write(true)
            .open(src.join("README"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let dst = dir.path().join("scoped");
        materialize_scope(&src, &dst, &[RepoPath::parse("README").unwrap()]).unwrap();
        assert_eq!(
            fs::metadata(dst.join("README"))
                .unwrap()
                .modified()
                .unwrap(),
            old
        );
    }
}
