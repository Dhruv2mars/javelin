//! A Layer's folder made again from its base copy plus its log's current state: hibernation's
//! reopen, a deleted or damaged folder, and the content a widen brings in.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use javelin_log::{ContentRead, LayerState, LogReader, PathState};
use javelin_machine::{Scope, clone_tree, materialize_scope};
use javelin_model::{Mode, Position, RepoPath};

use crate::error::{log_io, machine_io};

fn on_disk(root: &Path, path: &RepoPath) -> PathBuf {
    let mut out = root.to_path_buf();
    out.extend(path.components());
    out
}

/// The log's state, or an empty one when nothing was ever saved.
pub fn log_state(log_dir: &Path) -> io::Result<(Option<LogReader>, LayerState)> {
    if !log_dir.is_dir() {
        return Ok((None, LayerState::default()));
    }
    let mut reader = LogReader::open(log_dir).map_err(log_io)?;
    let state = reader.state().map_err(log_io)?;
    Ok((Some(reader), state))
}

/// Makes the new folder `dst`: a clone of the base copy `base_tree` over `scope`, then every
/// change of the log applied. A save whose bytes the log no longer holds (reclaimed after the
/// node took them) refuses with `NotFound`: the content must come from the node first.
pub fn rebuild(dst: &Path, base_tree: &Path, scope: &Scope, log_dir: &Path) -> io::Result<()> {
    match scope.prefixes() {
        None => clone_tree(base_tree, dst).map(drop).map_err(machine_io)?,
        Some(prefixes) => {
            let prefixes: Vec<RepoPath> = prefixes.iter().cloned().collect();
            materialize_scope(base_tree, dst, &prefixes)
                .map(drop)
                .map_err(machine_io)?
        }
    }
    // A base copy's root is read-only; a Layer's is not.
    set_mode(dst, 0o755)?;
    let (reader, state) = log_state(log_dir)?;
    if let Some(mut reader) = reader {
        apply(dst, base_tree, &state, &mut reader, &|_| true)?;
    }
    Ok(())
}

/// Applies the log's state to `root` for every path `wanted` says: deletions first (a
/// deleted folder's files make room for a file at its path), then saves and mode changes.
pub fn apply(
    root: &Path,
    base_tree: &Path,
    state: &LayerState,
    reader: &mut LogReader,
    wanted: &dyn Fn(&RepoPath) -> bool,
) -> io::Result<()> {
    for (path, at) in &state.paths {
        if wanted(path) && matches!(at, PathState::Deleted { .. }) {
            remove_entry(&on_disk(root, path))?;
        }
    }
    for (path, at) in &state.paths {
        if !wanted(path) {
            continue;
        }
        match at {
            PathState::Saved { mode, saved_at, .. } => {
                let bytes = content_at(reader, *saved_at, path)?;
                write_entry(root, path, &bytes, *mode)?;
            }
            PathState::ModeChanged { mode, .. } => {
                // The base's content under a new mode.
                let base = on_disk(base_tree, path);
                let bytes = read_entry(&base)?;
                write_entry(root, path, &bytes, *mode)?;
            }
            PathState::Deleted { .. } => {}
        }
    }
    Ok(())
}

fn content_at(reader: &mut LogReader, at: Position, path: &RepoPath) -> io::Result<Vec<u8>> {
    match reader.read_content(at).map_err(log_io)? {
        ContentRead::Bytes(bytes) => Ok(bytes),
        ContentRead::NotLocal { content, .. } => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{path}'s content {content} is not held on this machine"),
        )),
    }
}

/// A file's bytes, or a symlink's target as bytes.
pub(crate) fn read_entry(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(fs::read_link(path)?.into_os_string().into_encoded_bytes());
    }
    fs::read(path)
}

/// Replaces whatever is at `path` with a file (or link) holding `bytes` under `mode`.
pub(crate) fn write_entry(
    root: &Path,
    path: &RepoPath,
    bytes: &[u8],
    mode: Mode,
) -> io::Result<()> {
    let target = on_disk(root, path);
    remove_entry(&target)?;
    if let Some(parent) = target.parent() {
        make_folders(parent)?;
    }
    match mode {
        Mode::Symlink => symlink(bytes, &target),
        Mode::File | Mode::Executable => {
            fs::write(&target, bytes)?;
            set_mode(
                &target,
                if mode == Mode::Executable {
                    0o755
                } else {
                    0o644
                },
            )
        }
    }
}

/// Makes `dir` a folder: a file or link where a folder belongs is removed (the log deleted it,
/// or replaced it with this folder's files).
fn make_folders(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => fs::remove_file(dir)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = dir.parent() {
        make_folders(parent)?;
    }
    match fs::create_dir(dir) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Removes a file, a link or a whole folder. The folder being rebuilt holds only base content
/// and what the log wrote, so nothing a tool made is lost here.
pub(crate) fn remove_entry(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        // A file where a parent folder should be: nothing is at this path.
        Err(error) if error.raw_os_error() == not_a_directory() => Ok(()),
        Err(error) => Err(error),
    }
}

fn not_a_directory() -> Option<i32> {
    #[cfg(unix)]
    {
        Some(libc::ENOTDIR)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn symlink(target: &[u8], at: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), at)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, at);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "rebuilding a symlink needs a Unix volume",
        ))
    }
}

pub(crate) fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
        Ok(())
    }
}
