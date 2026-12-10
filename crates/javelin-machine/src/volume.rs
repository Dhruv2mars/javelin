use std::{
    fs,
    path::{Path, PathBuf},
};

use javelin_model::ActionId;
use serde::{Deserialize, Serialize};

use crate::{Error, Layout, Result, sys};

/// What a volume can do for Layers (vcs.md section 4, "Filesystem support matrix").
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// APFS, btrfs, XFS with reflink: full or sparse Layers, no data copied.
    Clone,
    /// ext4, overlayfs, tmpfs, network disks (and Windows until its ReFS tier): sparse
    /// Layers only, made by a real copy of the scope, with a tenth of the budget.
    SparseOnly,
}

/// The primitive that proved the volume can clone.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Primitive {
    /// APFS `clonefile(2)`, one call per tree.
    Clonefile,
    /// btrfs subvolume snapshot, one call per tree.
    BtrfsSnapshot,
    /// Per-file `FICLONE` (XFS with reflink, bcachefs, btrfs outside a subvolume).
    Reflink,
    /// None worked: the volume is sparse-only.
    None,
}

/// What detection found, for `javelin doctor` and the first `layer create` on a volume.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VolumeReport {
    pub tier: Tier,
    pub primitive: Primitive,
    pub filesystem: String,
    /// Why the volume is sparse-only, when it is.
    pub reason: Option<String>,
}

/// Bytes on the Javelin volume.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Space {
    pub total: u64,
    pub available: u64,
    pub reserve: u64,
}

impl Space {
    /// Free space minus the reserve: what the budget may spend.
    pub fn usable(&self) -> u64 {
        self.available.saturating_sub(self.reserve)
    }
}

/// The reserve kept free on the volume: 2% of it, at least 1 GiB and at most 10 GiB. At the
/// reserve, saves and admissions refuse with `disk_full`, so the filesystem itself never fills.
pub fn default_reserve(total: u64) -> u64 {
    (total / 50).clamp(1 << 30, 10 << 30).min(total / 4)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Marker {
    format: u32,
    /// A random ID, so two Javelin volumes are never confused.
    id: String,
    device: u64,
    report: VolumeReport,
    reserve: Option<u64>,
}

/// The Javelin volume: where it is, what it can do, and the proof it is mounted.
///
/// Every write path calls [`Volume::check`] (one stat) on its target folder: if the volume
/// is unmounted, the folder underneath is on another device and the write refuses, so
/// nothing ever lands on the bare mount point.
#[derive(Clone, Debug)]
pub struct Volume {
    root: PathBuf,
    id: String,
    device: u64,
    report: VolumeReport,
    reserve: Option<u64>,
}

impl Volume {
    /// Tries each clone primitive on the real volume holding `dir` and reports the tier.
    /// It writes and removes a few bytes in a scratch folder under `dir`.
    pub fn detect(dir: &Path) -> Result<VolumeReport> {
        let filesystem = sys::filesystem_name(dir)?;
        let probe = dir.join(format!(
            ".javelin-probe-{}-{}",
            std::process::id(),
            ActionId::generate()?
        ));
        fs::create_dir(&probe)?;
        let found = try_primitives(&probe);
        // The probe holds two tiny files; it is ours alone, so it is removed in place.
        let _ = fs::remove_dir_all(&probe);
        let (primitive, reason) = found?;
        Ok(VolumeReport {
            tier: if primitive == Primitive::None {
                Tier::SparseOnly
            } else {
                Tier::Clone
            },
            primitive,
            filesystem,
            reason,
        })
    }

    /// Makes the Javelin root (see [`Layout::create`]), detects its tier and writes the
    /// marker. An existing valid marker is kept: `init` is safe to run again.
    pub fn init(layout: &Layout) -> Result<Volume> {
        layout.create()?;
        if layout.volume_marker().exists() {
            return Self::open(layout);
        }
        let report = Self::detect(layout.root())?;
        let marker = Marker {
            format: 1,
            id: ActionId::generate()?.to_string(),
            device: sys::device_of(layout.root())?,
            report,
            reserve: None,
        };
        Self::write_marker(layout, &marker)?;
        Self::open(layout)
    }

    /// Opens the volume, refusing when the marker is missing or sits on another device.
    pub fn open(layout: &Layout) -> Result<Volume> {
        let path = layout.volume_marker();
        let missing = |reason: String| Error::VolumeMissing {
            root: layout.root().to_path_buf(),
            reason,
        };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(missing("no volume marker".into()));
            }
            Err(e) => return Err(e.into()),
        };
        let marker: Marker = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Corrupt(format!("volume marker {}: {e}", path.display())))?;
        let device = sys::device_of(&path)?;
        if device != marker.device {
            return Err(missing(format!(
                "the marker is on device {device}, recorded as {}",
                marker.device
            )));
        }
        Ok(Volume {
            root: layout.root().to_path_buf(),
            id: marker.id,
            device,
            report: marker.report,
            reserve: marker.reserve,
        })
    }

    /// Re-detects the tier and records the current device, for `javelin doctor` after a
    /// remount that changed the device number. The marker must still be there.
    pub fn rebind(layout: &Layout) -> Result<Volume> {
        let bytes = fs::read(layout.volume_marker()).map_err(|_| Error::VolumeMissing {
            root: layout.root().to_path_buf(),
            reason: "no volume marker".into(),
        })?;
        let mut marker: Marker = serde_json::from_slice(&bytes)
            .map_err(|e| Error::Corrupt(format!("volume marker: {e}")))?;
        marker.device = sys::device_of(&layout.volume_marker())?;
        marker.report = Self::detect(layout.root())?;
        Self::write_marker(layout, &marker)?;
        Self::open(layout)
    }

    /// Sets a per-machine reserve in bytes; `None` returns to [`default_reserve`].
    pub fn set_reserve(layout: &Layout, reserve: Option<u64>) -> Result<Volume> {
        let volume = Self::open(layout)?;
        let marker = Marker {
            format: 1,
            id: volume.id.clone(),
            device: volume.device,
            report: volume.report.clone(),
            reserve,
        };
        Self::write_marker(layout, &marker)?;
        Self::open(layout)
    }

    fn write_marker(layout: &Layout, marker: &Marker) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(marker).map_err(std::io::Error::other)?;
        javelin_os::write_atomic(&layout.volume_marker(), &bytes, true)?;
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn tier(&self) -> Tier {
        self.report.tier
    }

    pub fn report(&self) -> &VolumeReport {
        &self.report
    }

    /// One stat: refuses when `path` is not on the Javelin volume (it was unmounted, or the
    /// path leads elsewhere). Call it on the folder a write is about to land in.
    pub fn check(&self, path: &Path) -> Result<()> {
        let device = sys::device_of(path)?;
        if device == self.device {
            Ok(())
        } else {
            Err(Error::VolumeMissing {
                root: self.root.clone(),
                reason: format!(
                    "{} is on device {device}, not the Javelin volume's {}",
                    path.display(),
                    self.device
                ),
            })
        }
    }

    pub fn space(&self) -> Result<Space> {
        let (total, available) = sys::disk_space(&self.root)?;
        Ok(Space {
            total,
            available,
            reserve: self.reserve.unwrap_or_else(|| default_reserve(total)),
        })
    }

    /// The space, or `disk_full` when the volume is at its reserve.
    pub fn require_space(&self) -> Result<Space> {
        let space = self.space()?;
        if space.available <= space.reserve {
            Err(Error::DiskFull {
                free: space.available,
                reserve: space.reserve,
            })
        } else {
            Ok(space)
        }
    }
}

/// Tries the tree primitive, then the per-file one, in a fresh scratch folder.
fn try_primitives(probe: &Path) -> Result<(Primitive, Option<String>)> {
    let mut reasons: Vec<String> = Vec::new();
    let src = probe.join("src");
    #[cfg(target_os = "linux")]
    {
        if crate::clone::create_base_dir(&src).is_ok() {
            fs::write(src.join("f"), b"javelin volume probe")?;
            match crate::clone::btrfs::snapshot(&src, &probe.join("snap")) {
                Ok(()) => {
                    let _ = fs::remove_file(probe.join("snap/f"));
                    return Ok((Primitive::BtrfsSnapshot, None));
                }
                Err(e) => reasons.push(format!("subvolume snapshot: {e}")),
            }
        }
    }
    if !src.exists() {
        fs::create_dir(&src)?;
        fs::write(src.join("f"), b"javelin volume probe")?;
    }
    #[cfg(target_os = "macos")]
    {
        match crate::clone::clone_tree(&src, &probe.join("tree")) {
            Ok(report) if report.strategy == crate::clone::Strategy::DirectoryClone => {
                return Ok((Primitive::Clonefile, None));
            }
            Ok(_) => return Ok((Primitive::Reflink, None)),
            Err(e) => reasons.push(format!("clonefile: {e}")),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match crate::clone::clone_file(&src.join("f"), &probe.join("f")) {
            Ok(()) => return Ok((Primitive::Reflink, None)),
            Err(e) => reasons.push(format!("FICLONE: {e}")),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    reasons.push("no clone primitive on this platform (Windows ReFS is a later tier)".into());
    Ok((Primitive::None, Some(reasons.join("; "))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_tries_the_primitive_and_agrees_with_a_real_clone() {
        let dir = tempfile::tempdir().unwrap();
        let report = Volume::detect(dir.path()).unwrap();
        // The scratch folder is gone again.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        let src = dir.path().join("a");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("f"), b"x").unwrap();
        let cloned = crate::clone::clone_tree(&src, &dir.path().join("b"));
        assert_eq!(
            report.tier == Tier::Clone,
            cloned.is_ok(),
            "{report:?} {cloned:?}"
        );
        assert_eq!(report.reason.is_some(), report.tier == Tier::SparseOnly);
        #[cfg(target_os = "macos")]
        if report.filesystem == "apfs" {
            assert_eq!(report.primitive, Primitive::Clonefile);
        }
    }

    /// tmpfs exists on every Linux machine and can never clone.
    #[cfg(target_os = "linux")]
    #[test]
    fn tmpfs_is_sparse_only() {
        let dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let report = Volume::detect(dir.path()).unwrap();
        assert_eq!(report.filesystem, "tmpfs");
        assert_eq!(report.tier, Tier::SparseOnly);
    }

    /// The Linux tiers of the support matrix, on every folder listed in
    /// `JAVELIN_MACHINE_TEST_DIRS` (colon-separated; the lead's VM lists its XFS, btrfs and ext4
    /// mounts) plus the test temp folder.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_tiers_follow_the_support_matrix() {
        let mut dirs = vec![std::env::temp_dir()];
        if let Ok(list) = std::env::var("JAVELIN_MACHINE_TEST_DIRS") {
            dirs.extend(list.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
        }
        for dir in dirs {
            let scratch = tempfile::tempdir_in(&dir).unwrap();
            let report = Volume::detect(scratch.path()).unwrap();
            match report.filesystem.as_str() {
                "btrfs" => assert_eq!(report.primitive, Primitive::BtrfsSnapshot, "{dir:?}"),
                // mkfs.xfs enables reflink by default since xfsprogs 5.1.
                "xfs" => assert_eq!(report.primitive, Primitive::Reflink, "{dir:?}"),
                "ext4" | "tmpfs" | "overlayfs" | "nfs" | "smb" => {
                    assert_eq!(report.tier, Tier::SparseOnly, "{dir:?}")
                }
                _ => {}
            }
        }
    }

    #[test]
    fn the_marker_guards_every_write_path() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("root"));
        assert!(matches!(
            Volume::open(&layout),
            Err(Error::VolumeMissing { .. })
        ));
        let volume = Volume::init(&layout).unwrap();
        let again = Volume::init(&layout).unwrap();
        assert_eq!(volume.id(), again.id());
        volume.check(&layout.machine_dir()).unwrap();
        // A root whose marker is gone, as under a missing mount, refuses to open.
        fs::remove_file(layout.volume_marker()).unwrap();
        let error = Volume::open(&layout).unwrap_err();
        assert_eq!(error.code(), javelin_model::ErrorCode::Io);
        assert!(error.to_string().contains("not mounted"), "{error}");
    }

    /// A path on another device fails the check; `/dev` is its own filesystem on Unix.
    #[cfg(unix)]
    #[test]
    fn a_path_on_another_device_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("root"));
        let volume = Volume::init(&layout).unwrap();
        assert!(matches!(
            volume.check(Path::new("/dev")),
            Err(Error::VolumeMissing { .. })
        ));
    }

    #[test]
    fn space_is_free_bytes_minus_the_reserve_and_refuses_at_the_reserve() {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("root"));
        let volume = Volume::init(&layout).unwrap();
        let space = volume.space().unwrap();
        assert_eq!(
            space.usable(),
            space.available.saturating_sub(space.reserve)
        );
        assert_eq!(default_reserve(1 << 40), 10 << 30);
        assert_eq!(default_reserve(100 << 30), 2 << 30);
        assert_eq!(default_reserve(8 << 30), 1 << 30);
        let full = Volume::set_reserve(&layout, Some(u64::MAX)).unwrap();
        assert_eq!(
            full.require_space().unwrap_err().code(),
            javelin_model::ErrorCode::DiskFull
        );
        let fine = Volume::set_reserve(&layout, Some(0)).unwrap();
        fine.require_space().unwrap();
    }
}
