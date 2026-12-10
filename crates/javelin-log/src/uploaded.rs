//! The uploaded position: how far the node has acknowledged the log. The sender sets it in a
//! small sidecar beside the segments; it only moves forward.

use std::{io, path::Path};

use javelin_model::Position;

use crate::{
    Result,
    disk::{Disk, RealDisk},
    format::sidecar,
};

pub(crate) const UPLOADED_NAME: &str = "uploaded";
const LOCK_NAME: &str = "uploaded.lock";
const TEMP_NAME: &str = "uploaded.tmp";

/// The position the node has acknowledged for the log in `dir` (0 before any).
pub fn uploaded(dir: impl AsRef<Path>) -> Result<Position> {
    read(&RealDisk, dir.as_ref())
}

/// Records that the node acknowledged the log in `dir` through `position`, and returns the
/// recorded position. It never moves backward: an older acknowledgement (from a sender and a
/// sync that overlapped) leaves the newer one in place.
///
/// The write replaces the sidecar atomically but does not flush it. Losing it to power loss
/// only makes it older, which is safe: the sender resends what the node already holds, and
/// the node treats that as already applied. Reclaim flushes it before it relies on it.
pub fn set_uploaded(dir: impl AsRef<Path>, position: Position) -> Result<Position> {
    set(&RealDisk, dir.as_ref(), position)
}

pub(crate) fn read(disk: &dyn Disk, dir: &Path) -> Result<Position> {
    let file = match disk.open(&dir.join(UPLOADED_NAME), false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Position::ZERO),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = [0; sidecar::UPLOADED_LEN];
    if file.len()? != bytes.len() as u64 {
        return Ok(Position::ZERO);
    }
    file.read_exact_at(&mut bytes, 0)?;
    // A damaged sidecar reads as nothing acknowledged, which keeps every byte.
    Ok(sidecar::decode_uploaded(&bytes).unwrap_or(Position::ZERO))
}

pub(crate) fn set(disk: &dyn Disk, dir: &Path, position: Position) -> Result<Position> {
    let _lock = disk.lock(&dir.join(LOCK_NAME))?;
    let current = read(disk, dir)?;
    if position <= current {
        return Ok(current);
    }
    let temp = dir.join(TEMP_NAME);
    match disk.remove(&temp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let file = disk.create_new(&temp)?;
    file.write_all_at(&sidecar::encode_uploaded(position), 0)?;
    disk.rename(&temp, &dir.join(UPLOADED_NAME))?;
    Ok(position)
}

/// Flushes the sidecar so the position reclaim relies on survives power loss, and reads it.
pub(crate) fn make_durable(disk: &dyn Disk, dir: &Path) -> Result<Position> {
    let _lock = disk.lock(&dir.join(LOCK_NAME))?;
    // Write access: Windows flushes only a handle opened for writing.
    match disk.open(&dir.join(UPLOADED_NAME), true) {
        Ok(file) => file.full_flush()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Position::ZERO),
        Err(error) => return Err(error.into()),
    }
    disk.flush_dir(dir)?;
    read(disk, dir)
}
