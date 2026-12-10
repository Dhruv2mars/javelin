//! Who is using a folder or a file (vcs.md section 4): a process whose working directory is
//! inside it, one holding a file in it open (for writing or not), or one with a file in it
//! mapped writable. Hibernation, close and the trash's byte check all ask this before they
//! remove anything.
//!
//! One [`Snapshot`] reads every process once (macOS: libproc; Linux: /proc), then answers any
//! number of folder and file questions from memory. A process this user may not inspect (most
//! are root's) can't be ruled out; [`Uninspectable`] says whether it counts as "unknown", and
//! callers treat unknown as in use.

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// What to do with a process whose files can't be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Uninspectable {
    /// Every process that can't be inspected is unknown, and so in use. Sound, but on a stock
    /// Mac about 60% of processes belong to root or system users, so nothing is ever idle.
    InUse,
    /// Processes of other users are counted, not reported: they are assumed to stay out of
    /// this user's Layers. Processes of this user that can't be inspected stay unknown.
    OtherUsersIgnored,
}

/// One pass over every process.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    processes: usize,
    cwds: Vec<(u32, PathBuf)>,
    open: Vec<OpenFile>,
    mapped: Vec<MappedFile>,
    unknown: Vec<u32>,
    ignored: usize,
    took: Duration,
    /// Writers and writable mappings by device and inode, so the drainer's per-file question
    /// costs one lookup however many files are open machine-wide.
    by_file: HashMap<(u64, u64), FileUse>,
}

#[derive(Clone, Debug)]
struct OpenFile {
    pid: u32,
    path: PathBuf,
    write: bool,
    /// Device and inode, where the platform reports them for this open file.
    file: Option<(u64, u64)>,
}

#[derive(Clone, Debug)]
struct MappedFile {
    pid: u32,
    path: PathBuf,
    file: Option<(u64, u64)>,
}

/// How a folder is in use. Each list names process IDs (and the path, for files).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FolderUse {
    /// Processes whose working directory is the folder or inside it.
    pub cwd: Vec<u32>,
    /// Files inside it open read-only.
    pub reading: Vec<(u32, PathBuf)>,
    /// Files inside it open for writing.
    pub writing: Vec<(u32, PathBuf)>,
    /// Files inside it mapped writable and shared.
    pub mapped: Vec<(u32, PathBuf)>,
    /// Processes that could not be inspected and are not ignored.
    pub unknown: Vec<u32>,
}

impl FolderUse {
    /// Any use at all, unknown included: the hibernation rule.
    pub fn in_use(&self) -> bool {
        !(self.cwd.is_empty()
            && self.reading.is_empty()
            && self.writing.is_empty()
            && self.mapped.is_empty()
            && self.unknown.is_empty())
    }

    /// Something could still change bytes in it: a writer, a writable mapping, a working
    /// directory (relative opens), or an unknown process. The close and byte-check rule.
    pub fn may_write(&self) -> bool {
        !(self.cwd.is_empty()
            && self.writing.is_empty()
            && self.mapped.is_empty()
            && self.unknown.is_empty())
    }
}

/// How one file is in use.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FileUse {
    pub writing: Vec<u32>,
    pub mapped: Vec<u32>,
    pub unknown: Vec<u32>,
}

impl FileUse {
    /// Open for writing, mapped writable, or possibly so.
    pub fn in_use(&self) -> bool {
        !(self.writing.is_empty() && self.mapped.is_empty() && self.unknown.is_empty())
    }
}

impl Snapshot {
    /// Reads every process once. A process that exits during the pass is simply absent.
    pub fn take(policy: Uninspectable) -> io::Result<Self> {
        let started = Instant::now();
        let mut snapshot = Self::default();
        imp::collect(&mut snapshot, policy)?;
        for open in snapshot.open.iter().filter(|open| open.write) {
            if let Some(id) = open.file {
                snapshot
                    .by_file
                    .entry(id)
                    .or_default()
                    .writing
                    .push(open.pid);
            }
        }
        for mapped in &snapshot.mapped {
            if let Some(id) = mapped.file {
                snapshot
                    .by_file
                    .entry(id)
                    .or_default()
                    .mapped
                    .push(mapped.pid);
            }
        }
        snapshot.took = started.elapsed();
        Ok(snapshot)
    }

    /// Processes the pass looked at.
    pub fn processes(&self) -> usize {
        self.processes
    }

    /// Processes that couldn't be inspected and were left out by the policy.
    pub fn ignored(&self) -> usize {
        self.ignored
    }

    /// Processes that couldn't be inspected and count as unknown.
    pub fn unknown(&self) -> &[u32] {
        &self.unknown
    }

    /// What the pass cost in wall time.
    pub fn took(&self) -> Duration {
        self.took
    }

    /// How `folder` (and everything below it) is in use.
    pub fn folder(&self, folder: &Path) -> io::Result<FolderUse> {
        let root = fs::canonicalize(folder)?;
        let inside = |path: &Path| path.starts_with(&root);
        let mut used = FolderUse {
            unknown: self.unknown.clone(),
            ..FolderUse::default()
        };
        for (pid, cwd) in &self.cwds {
            if inside(cwd) {
                used.cwd.push(*pid);
            }
        }
        for open in &self.open {
            if inside(&open.path) {
                let list = if open.write {
                    &mut used.writing
                } else {
                    &mut used.reading
                };
                list.push((open.pid, open.path.clone()));
            }
        }
        for mapped in &self.mapped {
            if inside(&mapped.path) {
                used.mapped.push((mapped.pid, mapped.path.clone()));
            }
        }
        Ok(used)
    }

    /// Whether the file `meta` describes (from lstat) is open for writing or mapped writable,
    /// matched by device and inode so a renamed or hard-linked file is still found.
    pub fn file(&self, meta: &fs::Metadata) -> FileUse {
        let mut used = file_id(meta)
            .and_then(|id| self.by_file.get(&id).cloned())
            .unwrap_or_default();
        used.unknown = self.unknown.clone();
        used
    }
}

/// Device and inode, in the form the process pass records them.
fn file_id(meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::unix::fs::MetadataExt;
        // libproc reports a 32-bit device; std widens st_dev with sign extension.
        Some((u64::from(meta.dev() as u32), meta.ino()))
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

#[cfg(target_vendor = "apple")]
mod imp {
    use super::*;
    use std::{
        ffi::{OsString, c_int, c_void},
        mem::{size_of, zeroed},
        os::unix::ffi::OsStringExt,
    };

    // sys/proc_info.h. Sizes checked against the SDK: 24, 1200, 96 and 1272 bytes.
    #[repr(C)]
    struct ProcFileInfo {
        fi_openflags: u32,
        fi_status: u32,
        fi_offset: i64,
        fi_type: i32,
        fi_guardflags: u32,
    }

    #[repr(C)]
    struct VnodeFdInfoWithPath {
        pfi: ProcFileInfo,
        pvip: libc::vnode_info_path,
    }

    #[repr(C)]
    struct ProcRegionInfo {
        pri_protection: u32,
        pri_max_protection: u32,
        pri_inheritance: u32,
        pri_flags: u32,
        pri_offset: u64,
        pri_behavior: u32,
        pri_user_wired_count: u32,
        pri_user_tag: u32,
        pri_pages_resident: u32,
        pri_pages_shared_now_private: u32,
        pri_pages_swapped_out: u32,
        pri_pages_dirtied: u32,
        pri_ref_count: u32,
        pri_shadow_depth: u32,
        pri_share_mode: u32,
        pri_private_pages_resident: u32,
        pri_shared_pages_resident: u32,
        pri_obj_id: u32,
        pri_depth: u32,
        pri_address: u64,
        pri_size: u64,
    }

    #[repr(C)]
    struct ProcRegionWithPathInfo {
        prp_prinfo: ProcRegionInfo,
        prp_vip: libc::vnode_info_path,
    }

    const PROC_PIDFDVNODEPATHINFO: c_int = 2;
    /// Like PROC_PIDREGIONPATHINFO, but steps straight to the next file-backed region, so a
    /// pass costs one call per mapped file rather than one per region.
    const PROC_PIDREGIONPATHINFO2: c_int = 22;
    /// The kernel's FWRITE open flag.
    const FWRITE: u32 = 0x2;
    const SM_COW: u32 = 1;
    const SM_PRIVATE: u32 = 2;
    const SM_PRIVATE_ALIASED: u32 = 6;

    fn path_of(info: &libc::vnode_info_path) -> PathBuf {
        let bytes: Vec<u8> = info
            .vip_path
            .iter()
            .flatten()
            .map(|&c| c as u8)
            .take_while(|&b| b != 0)
            .collect();
        PathBuf::from(OsString::from_vec(bytes))
    }

    fn id_of(info: &libc::vnode_info_path) -> (u64, u64) {
        let stat = &info.vip_vi.vi_stat;
        (u64::from(stat.vst_dev), stat.vst_ino)
    }

    /// proc_pidinfo into a zeroed `T`; Some only when the kernel filled all of it.
    fn pidinfo<T>(pid: c_int, flavor: c_int, arg: u64) -> Result<T, i32> {
        // SAFETY: T is one of the plain-data proc_info structs above or in libc, for which
        // all-zero bytes are a valid value.
        let mut info: T = unsafe { zeroed() };
        let size = size_of::<T>() as c_int;
        // SAFETY: `info` is a writable buffer of exactly `size` bytes.
        let read = unsafe { libc::proc_pidinfo(pid, flavor, arg, (&raw mut info).cast(), size) };
        if read == size {
            Ok(info)
        } else {
            Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
        }
    }

    fn pids() -> io::Result<Vec<c_int>> {
        // SAFETY: a null buffer asks only for the count.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut pids = vec![0 as c_int; count as usize + 64];
        let bytes = (pids.len() * size_of::<c_int>()) as c_int;
        // SAFETY: `pids` is a writable buffer of `bytes` bytes.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast::<c_void>(), bytes) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        pids.truncate(count as usize);
        Ok(pids)
    }

    pub fn collect(snapshot: &mut Snapshot, policy: Uninspectable) -> io::Result<()> {
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        for pid in pids()? {
            if pid <= 0 {
                continue;
            }
            snapshot.processes += 1;
            match inspect(snapshot, pid) {
                Ok(()) => {}
                Err(libc::ESRCH) => {}
                Err(_) => {
                    let uid =
                        pidinfo::<libc::proc_bsdshortinfo>(pid, libc::PROC_PIDT_SHORTBSDINFO, 0)
                            .map(|info| info.pbsi_uid)
                            .ok();
                    if policy == Uninspectable::OtherUsersIgnored
                        && uid.is_some_and(|uid| uid != me)
                    {
                        snapshot.ignored += 1;
                    } else {
                        snapshot.unknown.push(pid as u32);
                    }
                }
            }
        }
        Ok(())
    }

    /// Reads one process. Errors are raw errno values: ESRCH means it exited.
    fn inspect(snapshot: &mut Snapshot, pid: c_int) -> Result<(), i32> {
        let vnodes = pidinfo::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO, 0)?;
        let cwd = path_of(&vnodes.pvi_cdir);
        if !cwd.as_os_str().is_empty() {
            snapshot.cwds.push((pid as u32, cwd));
        }

        // SAFETY: a null buffer asks only for the size the list needs now.
        let bytes =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        let entry = size_of::<libc::proc_fdinfo>();
        // Room for descriptors opened between the two calls.
        let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(bytes as usize / entry + 32);
        let capacity = (fds.capacity() * entry) as c_int;
        // SAFETY: the buffer has room for `capacity` bytes of proc_fdinfo entries; the length is
        // set to what the kernel wrote, which it never makes larger than the buffer.
        let written = unsafe {
            let written = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                capacity,
            );
            if written > 0 {
                fds.set_len(written as usize / entry);
            }
            written
        };
        if written <= 0 {
            return Err(io::Error::last_os_error().raw_os_error().unwrap_or(0));
        }
        for fd in &fds {
            if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 {
                continue;
            }
            let mut info: VnodeFdInfoWithPath = {
                // SAFETY: plain data; all-zero bytes are a valid value.
                unsafe { zeroed() }
            };
            let size = size_of::<VnodeFdInfoWithPath>() as c_int;
            // SAFETY: `info` is a writable buffer of exactly `size` bytes.
            let read = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDVNODEPATHINFO,
                    (&raw mut info).cast(),
                    size,
                )
            };
            // A descriptor closed since the list was read is simply gone.
            if read != size {
                continue;
            }
            snapshot.open.push(OpenFile {
                pid: pid as u32,
                path: path_of(&info.pvip),
                write: info.pfi.fi_openflags & FWRITE != 0,
                file: Some(id_of(&info.pvip)),
            });
        }

        let mut address = 0u64;
        while let Ok(region) =
            pidinfo::<ProcRegionWithPathInfo>(pid, PROC_PIDREGIONPATHINFO2, address)
        {
            let info = &region.prp_prinfo;
            let shared = !matches!(
                info.pri_share_mode,
                SM_COW | SM_PRIVATE | SM_PRIVATE_ALIASED
            );
            if info.pri_protection & libc::VM_PROT_WRITE as u32 != 0 && shared {
                snapshot.mapped.push(MappedFile {
                    pid: pid as u32,
                    path: path_of(&region.prp_vip),
                    file: Some(id_of(&region.prp_vip)),
                });
            }
            let next = info.pri_address.saturating_add(info.pri_size);
            if next <= address {
                break;
            }
            address = next;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod imp {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    pub fn collect(snapshot: &mut Snapshot, policy: Uninspectable) -> io::Result<()> {
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            snapshot.processes += 1;
            let base = entry.path();
            match inspect(snapshot, pid, &base) {
                Ok(()) => {}
                Err(error) if gone(&error) => {}
                Err(_) => {
                    let uid = fs::metadata(&base).map(|meta| meta.uid()).ok();
                    if policy == Uninspectable::OtherUsersIgnored
                        && uid.is_some_and(|uid| uid != me)
                    {
                        snapshot.ignored += 1;
                    } else {
                        snapshot.unknown.push(pid);
                    }
                }
            }
        }
        Ok(())
    }

    /// The process exited while it was being read.
    fn gone(error: &io::Error) -> bool {
        error.kind() == io::ErrorKind::NotFound || error.raw_os_error() == Some(libc::ESRCH)
    }

    fn inspect(snapshot: &mut Snapshot, pid: u32, base: &Path) -> io::Result<()> {
        // Read everything before recording anything, so a process refused halfway is wholly
        // unknown rather than partly seen.
        let cwd = fs::read_link(base.join("cwd"))?;
        let mut open = Vec::new();
        for fd in fs::read_dir(base.join("fd"))? {
            let fd = match fd {
                Ok(fd) => fd,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            let target = match fs::read_link(fd.path()) {
                Ok(target) => target,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            // Sockets, pipes and anonymous inodes read as "socket:[...]" and the like.
            if !target.is_absolute() {
                continue;
            }
            let info = match fs::read_to_string(base.join("fdinfo").join(fd.file_name())) {
                Ok(info) => info,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            let flags = info
                .lines()
                .find_map(|line| line.strip_prefix("flags:"))
                .and_then(|flags| i64::from_str_radix(flags.trim(), 8).ok())
                .unwrap_or(0);
            let write = matches!(flags & i64::from(libc::O_ACCMODE), 1 | 2);
            // Only writers need their device and inode: the file check asks only about them.
            let file = if write {
                fs::metadata(fd.path())
                    .ok()
                    .map(|meta| (meta.dev(), meta.ino()))
            } else {
                None
            };
            open.push(OpenFile {
                pid,
                path: strip_deleted(target),
                write,
                file,
            });
        }
        let maps = fs::read_to_string(base.join("maps"))?;
        let mut mapped = Vec::new();
        for line in maps.lines() {
            // address perms offset dev inode, single spaces, then the padded path.
            let mut fields = line.splitn(6, ' ');
            let (Some(_), Some(perms), Some(_), Some(dev), Some(inode), Some(path)) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                continue;
            };
            let perms = perms.as_bytes();
            if perms.len() < 4 || perms[1] != b'w' || perms[3] != b's' {
                continue;
            }
            let Ok(inode) = inode.parse::<u64>() else {
                continue;
            };
            if inode == 0 {
                continue;
            }
            let file = dev.split_once(':').and_then(|(major, minor)| {
                let major = u32::from_str_radix(major, 16).ok()?;
                let minor = u32::from_str_radix(minor, 16).ok()?;
                Some((libc::makedev(major, minor), inode))
            });
            mapped.push(MappedFile {
                pid,
                path: strip_deleted(PathBuf::from(path.trim_start())),
                file,
            });
        }
        snapshot.cwds.push((pid, strip_deleted(cwd)));
        snapshot.open.extend(open);
        snapshot.mapped.extend(mapped);
        Ok(())
    }

    /// /proc marks a removed file or folder with a " (deleted)" suffix.
    fn strip_deleted(path: PathBuf) -> PathBuf {
        match path
            .to_str()
            .and_then(|text| text.strip_suffix(" (deleted)"))
        {
            Some(stripped) => PathBuf::from(stripped),
            None => path,
        }
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
mod imp {
    use super::*;

    /// No process inspection here yet (Windows is a later tier): every folder is in use, so
    /// nothing is hibernated or byte-check deleted on a guess.
    pub fn collect(snapshot: &mut Snapshot, _policy: Uninspectable) -> io::Result<()> {
        snapshot.unknown.push(0);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests;
