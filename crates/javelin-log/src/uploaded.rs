//! The uploaded position: how far the node has acknowledged the log. The sender sets it in a
//! small sidecar beside the segments; the ordinary setter only moves it forward.
//!
//! The sidecar can outlive the records it acknowledged: the sender acknowledges records that
//! no checkpoint has flushed yet, and power loss can then take them while the sidecar stays.
//! New records would take those positions again, and nothing proves the node holds them. So a
//! writer's open that finds the acknowledgement past the surviving tail caps the trusted part
//! at the tail, durably, and the cap stays until the caller reconciles with the node and
//! calls [`reconcile_uploaded`].

use std::{io, path::Path};

use javelin_model::Position;

use crate::{
    Result,
    disk::{Disk, RealDisk},
    format::sidecar::{self, Uploaded},
};

pub(crate) const UPLOADED_NAME: &str = "uploaded";
const LOCK_NAME: &str = "uploaded.lock";
const TEMP_NAME: &str = "uploaded.tmp";

/// The acknowledged position the log in `dir` relies on (0 before any).
pub fn uploaded(dir: impl AsRef<Path>) -> Result<Position> {
    read(&RealDisk, dir.as_ref())
}

/// Records that the node acknowledged the log in `dir` through `position`, and returns the
/// acknowledged position the log now relies on. It never moves backward: an older
/// acknowledgement (from a sender and a sync that overlapped) leaves the newer one in place.
/// While an open has found the acknowledgement past the surviving tail, the trusted part
/// stays capped until [`reconcile_uploaded`].
///
/// The write replaces the sidecar atomically but does not flush it. Losing it to power loss
/// only makes it older, which is safe: the sender resends what the node already holds, and
/// the node treats that as already applied. Reclaim flushes it before it relies on it.
pub fn set_uploaded(dir: impl AsRef<Path>, position: Position) -> Result<Position> {
    set(&RealDisk, dir.as_ref(), position)
}

/// Sets the acknowledged position to exactly `position` and lifts the cap an open set after
/// power loss, durably. Only for a caller that has reconciled the log with the node (the
/// unclean-start recovery): it may move the position backward.
pub fn reconcile_uploaded(dir: impl AsRef<Path>, position: Position) -> Result<Position> {
    reconcile(&RealDisk, dir.as_ref(), position)
}

pub(crate) fn read_sidecar(disk: &dyn Disk, dir: &Path) -> Result<Uploaded> {
    let file = match disk.open(&dir.join(UPLOADED_NAME), false) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Uploaded::default()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = [0; sidecar::UPLOADED_LEN];
    if file.len()? != bytes.len() as u64 {
        return Ok(Uploaded::default());
    }
    file.read_exact_at(&mut bytes, 0)?;
    // A damaged sidecar reads as nothing acknowledged, which keeps every byte.
    Ok(sidecar::decode_uploaded(&bytes).unwrap_or_default())
}

pub(crate) fn read(disk: &dyn Disk, dir: &Path) -> Result<Position> {
    Ok(read_sidecar(disk, dir)?.trusted())
}

/// Replaces the sidecar; `durable` flushes it and the folder before returning.
fn write(disk: &dyn Disk, dir: &Path, uploaded: &Uploaded, durable: bool) -> Result<()> {
    let temp = dir.join(TEMP_NAME);
    match disk.remove(&temp) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let file = disk.create_new(&temp)?;
    file.write_all_at(&sidecar::encode_uploaded(uploaded), 0)?;
    if durable {
        file.full_flush()?;
    }
    disk.rename(&temp, &dir.join(UPLOADED_NAME))?;
    if durable {
        disk.flush_dir(dir)?;
    }
    Ok(())
}

pub(crate) fn set(disk: &dyn Disk, dir: &Path, position: Position) -> Result<Position> {
    let _lock = disk.lock(&dir.join(LOCK_NAME))?;
    let current = read_sidecar(disk, dir)?;
    if position <= current.acked {
        return Ok(current.trusted());
    }
    let next = Uploaded {
        acked: position,
        ..current
    };
    write(disk, dir, &next, false)?;
    Ok(next.trusted())
}

pub(crate) fn reconcile(disk: &dyn Disk, dir: &Path, position: Position) -> Result<Position> {
    let _lock = disk.lock(&dir.join(LOCK_NAME))?;
    let next = Uploaded {
        acked: position,
        trusted_through: None,
    };
    write(disk, dir, &next, true)?;
    Ok(position)
}

/// For a writer's open: caps the trusted acknowledgement at the surviving `tail` when it runs
/// past it, durably, so a later open still knows after the tail has grown back. Returns the
/// acknowledged position while a cap hides part of it. Costs one small read unless there is
/// something to cap.
pub(crate) fn cap_at_tail(disk: &dyn Disk, dir: &Path, tail: Position) -> Result<Option<Position>> {
    let mut current = read_sidecar(disk, dir)?;
    if current.trusted() > tail {
        let _lock = disk.lock(&dir.join(LOCK_NAME))?;
        current = read_sidecar(disk, dir)?;
        if current.trusted() > tail {
            current.trusted_through = Some(tail);
            write(disk, dir, &current, true)?;
        }
    }
    Ok((current.trusted() < current.acked).then_some(current.acked))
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
