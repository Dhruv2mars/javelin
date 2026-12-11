//! Who is using a folder or a file (vcs.md section 4): a process whose working directory is
//! inside it, one holding a file in it open (for writing or not), or one with a file in it
//! mapped writable. Hibernation, close and the trash's byte check all ask this before they
//! remove anything.
//!
//! One [`Snapshot`] reads every process once (macOS: libproc; Linux: /proc), then answers any
//! number of folder and file questions from memory. Callers treat "unknown" as in use.
//!
//! Only a confirmed exit (the process is gone) or a confirmed closure (the descriptor is no
//! longer open, or no longer names a file) rules a process or a descriptor out. Every other
//! failure while reading a process makes the whole process unknown.
//!
//! **The limit of this check.** A process the system refuses to let this user inspect is
//! decided by one rule, [`uninspected`]: with [`Uninspectable::OtherUsersIgnored`], a refused
//! process none of whose user IDs (real, effective, saved; on Linux also the filesystem ID) is
//! this user's is another user's. It is listed in [`Snapshot::others`] and does not count as
//! using anything: such a process could reach a Layer only with credentials other than this
//! user's (root, or another account), which is outside what a check run as this user can
//! promise. Every machine runs such processes (root daemons), so counting them would leave
//! nothing ever idle. On macOS the same holds for a refused process of this user that runs a
//! platform binary (Apple's own code-signed system code, which System Integrity Protection
//! keeps everyone out of, this user included): it is listed in [`Snapshot::system`]. A stock Mac
//! runs several (ScreenTimeAgent, lsd, nsurlsessiond); counting them, too, would leave nothing
//! idle. On Linux the same holds for a refused process of this user that the kernel keeps this
//! user out of: one marked non-dumpable, which shows as the files in its `/proc/<pid>`
//! belonging to root (it began with other credentials and dropped to this user, as
//! `(sd-pam)`, `sshd-session` and a `sudo` waiting for its password do, or it shields
//! itself), or one holding a capability this process lacks (`systemd --user`). Every login has
//! several, and their
//! working folder and open files cannot be read by anyone but root. If such a process does
//! write into a Layer, the byte check still keeps what it wrote before the check; only a write
//! between a file's check and its unlink is beyond this pass. Any other refused process of
//! this same user, and any failed read of a process that was not refused, stays unknown and
//! blocks hibernation, the byte check and an Update.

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
    others: Vec<u32>,
    system: Vec<u32>,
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
    /// An open folder: a process can open files relative to it.
    folder: bool,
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
    /// Folders inside it held open (also listed under reading or writing): a process can
    /// open any file below one relative to it, whatever the folder's path is now.
    pub folders: Vec<(u32, PathBuf)>,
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
    /// directory or an open folder (relative opens), or an unknown process. The close rule.
    pub fn may_write(&self) -> bool {
        !(self.cwd.is_empty()
            && self.writing.is_empty()
            && self.mapped.is_empty()
            && self.folders.is_empty()
            && self.unknown.is_empty())
    }

    /// Some process may open files inside it that it doesn't hold yet: a working directory or
    /// an open folder inside, or an unknown process. The byte check holds a whole item for it.
    pub fn may_open_inside(&self) -> bool {
        !(self.cwd.is_empty() && self.folders.is_empty() && self.unknown.is_empty())
    }
}

/// How one file is in use.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FileUse {
    pub writing: Vec<u32>,
    /// Open read-only. On Linux a reader can reopen its descriptor for writing through
    /// /proc/<pid>/fd, so the byte check holds a file any process has open.
    pub reading: Vec<u32>,
    pub mapped: Vec<u32>,
    pub unknown: Vec<u32>,
}

impl FileUse {
    /// Open for writing, mapped writable, or possibly so.
    pub fn in_use(&self) -> bool {
        !(self.writing.is_empty() && self.mapped.is_empty() && self.unknown.is_empty())
    }

    /// Held in any way, read-only included: the byte check's rule, since new writable access
    /// can't be ruled out while any process holds the file.
    pub fn held(&self) -> bool {
        self.in_use() || !self.reading.is_empty()
    }
}

/// Why a process's files could not be read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Failure {
    /// The system refused this user (EPERM or EACCES).
    Refused,
    /// Anything else: an unexpected error or a partial answer from a process this user may
    /// read. Nothing about the process is known.
    Other,
}

/// How a process the pass could not read counts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Uninspected {
    /// It may be using anything: callers treat it as in use.
    Unknown,
    /// Another user's process: reported in [`Snapshot::others`], not counted as using this
    /// user's folders.
    OtherUser,
    /// A process of this user that the system itself keeps this user out of (macOS: a platform
    /// binary under System Integrity Protection; Linux: a non-dumpable process, or one
    /// with a capability this process lacks): reported in [`Snapshot::system`], not counted.
    System,
}

/// What is known about a process that could not be read.
#[derive(Clone, Copy, Debug, Default)]
pub struct Refusal<'a> {
    /// Its user IDs, where they could be read.
    pub uids: Option<&'a [u32]>,
    /// The system itself keeps this user out of it (macOS: code-signing status
    /// CS_PLATFORM_BINARY; Linux: non-dumpable, or holding a capability this process lacks).
    pub platform: bool,
}

/// The one rule for a process that could not be read (module docs: the limit of this check).
/// It is another user's only when the policy ignores other users, the system refused the read,
/// and every one of its user IDs is someone else's. A refused protected system binary of this
/// user is the system's under the same policy. Anything less is unknown.
pub fn uninspected(
    policy: Uninspectable,
    failure: Failure,
    me: u32,
    refusal: Refusal<'_>,
) -> Uninspected {
    if policy != Uninspectable::OtherUsersIgnored || failure != Failure::Refused {
        return Uninspected::Unknown;
    }
    match refusal.uids {
        Some(uids) if !uids.is_empty() && uids.iter().all(|&uid| uid != me) => {
            Uninspected::OtherUser
        }
        Some(uids) if !uids.is_empty() && refusal.platform => Uninspected::System,
        _ => Uninspected::Unknown,
    }
}

impl Snapshot {
    /// Records a process that could not be read, by the rule.
    fn uninspected(&mut self, pid: u32, verdict: Uninspected) {
        match verdict {
            Uninspected::Unknown => self.unknown.push(pid),
            Uninspected::OtherUser => self.others.push(pid),
            Uninspected::System => self.system.push(pid),
        }
    }
}

impl Snapshot {
    /// Reads every process once. A process that exits during the pass is simply absent.
    pub fn take(policy: Uninspectable) -> io::Result<Self> {
        let started = Instant::now();
        let mut snapshot = Self::default();
        imp::collect(&mut snapshot, policy)?;
        for open in &snapshot.open {
            if let Some(id) = open.file {
                let used = snapshot.by_file.entry(id).or_default();
                if open.write {
                    used.writing.push(open.pid);
                } else {
                    used.reading.push(open.pid);
                }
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
        self.others.len()
    }

    /// The other users' processes the policy left out, reported rather than counted.
    pub fn others(&self) -> &[u32] {
        &self.others
    }

    /// This user's protected system binaries the policy left out, reported rather than counted.
    pub fn system(&self) -> &[u32] {
        &self.system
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
                if open.folder {
                    used.folders.push((open.pid, open.path.clone()));
                }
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

    /// Whether the file `meta` describes (from lstat) is open or mapped writable, matched by
    /// device and inode so a renamed or hard-linked file is still found.
    pub fn file(&self, meta: &fs::Metadata) -> FileUse {
        match file_id(meta) {
            Some((dev, ino)) => self.file_by_id(dev, ino),
            None => FileUse {
                unknown: self.unknown.clone(),
                ..FileUse::default()
            },
        }
    }

    /// The same, for a device and inode as [`crate::at::Stat`] reports them.
    pub fn file_by_id(&self, dev: u64, ino: u64) -> FileUse {
        let mut used = self.by_file.get(&(dev, ino)).cloned().unwrap_or_default();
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
    /// sys/vnode.h: the vnode type of a folder.
    const VDIR: c_int = 2;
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

    /// Stands for a partial or errno-less answer: the call neither worked nor said why.
    pub(super) const PARTIAL: i32 = -1;

    fn clear_errno() {
        // SAFETY: __error returns this thread's errno slot, valid for the thread's life.
        unsafe { *libc::__error() = 0 };
    }

    /// The errno of a call that returned `read` bytes where `size` were wanted.
    fn failed(read: c_int) -> i32 {
        match io::Error::last_os_error().raw_os_error() {
            Some(errno) if read <= 0 && errno != 0 => errno,
            _ => PARTIAL,
        }
    }

    /// proc_pidinfo into a zeroed `T`; Ok only when the kernel filled all of it.
    fn pidinfo<T>(pid: c_int, flavor: c_int, arg: u64) -> Result<T, i32> {
        // SAFETY: T is one of the plain-data proc_info structs above or in libc, for which
        // all-zero bytes are a valid value.
        let mut info: T = unsafe { zeroed() };
        let size = size_of::<T>() as c_int;
        clear_errno();
        // SAFETY: `info` is a writable buffer of exactly `size` bytes.
        let read = unsafe { libc::proc_pidinfo(pid, flavor, arg, (&raw mut info).cast(), size) };
        if read == size {
            Ok(info)
        } else {
            Err(failed(read))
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
                Err(errno) => {
                    let uids = uids_of(pid as u32);
                    let refusal = Refusal {
                        uids: uids.as_deref(),
                        platform: platform_binary(pid),
                    };
                    let verdict = uninspected(policy, failure_of(errno), me, refusal);
                    snapshot.uninspected(pid as u32, verdict);
                }
            }
        }
        Ok(())
    }

    /// Reads one process. Errors are raw errno values: ESRCH means it exited. Everything is
    /// read before anything is recorded, so a process that fails halfway is wholly unknown.
    fn inspect(snapshot: &mut Snapshot, pid: c_int) -> Result<(), i32> {
        let vnodes = pidinfo::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO, 0)?;
        let cwd = path_of(&vnodes.pvi_cdir);
        let mut open = Vec::new();
        let mut mapped = Vec::new();

        clear_errno();
        // SAFETY: a null buffer asks only for the size the list needs now.
        let bytes =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return Err(failed(bytes));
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
            return Err(failed(written));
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
            clear_errno();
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
            if read != size {
                match failed(read) {
                    // Closed since the list was read, or no longer a file: gone.
                    errno if fd_gone(errno) => continue,
                    errno => return Err(errno),
                }
            }
            open.push(OpenFile {
                pid: pid as u32,
                path: path_of(&info.pvip),
                write: info.pfi.fi_openflags & FWRITE != 0,
                folder: info.pvip.vip_vi.vi_type == VDIR,
                file: Some(id_of(&info.pvip)),
            });
        }

        let mut address = 0u64;
        loop {
            let region =
                match pidinfo::<ProcRegionWithPathInfo>(pid, PROC_PIDREGIONPATHINFO2, address) {
                    Ok(region) => region,
                    // The kernel answers EINVAL when no file-backed region lies at or past the
                    // address: the end of the list. Anything else leaves the list unread.
                    Err(libc::EINVAL) => break,
                    Err(errno) => return Err(errno),
                };
            let info = &region.prp_prinfo;
            let shared = !matches!(
                info.pri_share_mode,
                SM_COW | SM_PRIVATE | SM_PRIVATE_ALIASED
            );
            if info.pri_protection & libc::VM_PROT_WRITE as u32 != 0 && shared {
                mapped.push(MappedFile {
                    pid: pid as u32,
                    path: path_of(&region.prp_vip),
                    file: Some(id_of(&region.prp_vip)),
                });
            }
            let next = info.pri_address.saturating_add(info.pri_size);
            if next <= address {
                return Err(PARTIAL);
            }
            address = next;
        }
        if !cwd.as_os_str().is_empty() {
            snapshot.cwds.push((pid as u32, cwd));
        }
        snapshot.open.extend(open);
        snapshot.mapped.extend(mapped);
        Ok(())
    }

    /// A process's effective, real and saved user IDs, if they can be read.
    pub fn uids_of(pid: u32) -> Option<Vec<u32>> {
        pidinfo::<libc::proc_bsdshortinfo>(pid as c_int, libc::PROC_PIDT_SHORTBSDINFO, 0)
            .map(|info| vec![info.pbsi_uid, info.pbsi_ruid, info.pbsi_svuid])
            .ok()
    }

    unsafe extern "C" {
        fn csops(pid: c_int, ops: u32, useraddr: *mut c_void, usersize: usize) -> c_int;
    }

    /// The process runs an Apple platform binary (code-signing status CS_PLATFORM_BINARY):
    /// operating-system code that System Integrity Protection keeps other code out of.
    fn platform_binary(pid: c_int) -> bool {
        const CS_OPS_STATUS: u32 = 0;
        const CS_PLATFORM_BINARY: u32 = 0x0400_0000;
        let mut flags = 0u32;
        // SAFETY: CS_OPS_STATUS writes one u32 into `flags`, whose size is passed.
        let done = unsafe {
            csops(
                pid,
                CS_OPS_STATUS,
                (&raw mut flags).cast(),
                size_of::<u32>(),
            )
        };
        done == 0 && flags & CS_PLATFORM_BINARY != 0
    }

    /// A per-descriptor query that failed because the descriptor is closed (EBADF) or now names
    /// something other than a file (ENOTSUP): a confirmed closure.
    fn fd_gone(errno: i32) -> bool {
        matches!(errno, libc::EBADF | libc::ENOTSUP)
    }

    /// A refusal names missing credentials; everything else is an unknown failure.
    fn failure_of(errno: i32) -> Failure {
        if matches!(errno, libc::EPERM | libc::EACCES) {
            Failure::Refused
        } else {
            Failure::Other
        }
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
                Err(error) => {
                    let uids = uids_of(pid);
                    let failure = if error.kind() == io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(libc::EPERM)
                    {
                        Failure::Refused
                    } else {
                        Failure::Other
                    };
                    let refusal = Refusal {
                        uids: uids.as_deref(),
                        platform: me != 0 && (non_dumpable(&base) || more_capable(pid)),
                    };
                    let verdict = uninspected(policy, failure, me, refusal);
                    snapshot.uninspected(pid, verdict);
                }
            }
        }
        Ok(())
    }

    /// The kernel gives what is inside a non-dumpable process's `/proc/<pid>` to root (the
    /// folder itself stays the user's), whatever user it runs as, and then refuses that user
    /// its working folder, descriptors and maps.
    fn non_dumpable(base: &Path) -> bool {
        fs::metadata(base.join("fd")).is_ok_and(|entry| entry.uid() == 0)
    }

    /// The process holds a capability this one lacks, which is the other reason the kernel
    /// refuses a process of the same user (`systemd --user` keeps CAP_WAKE_ALARM).
    fn more_capable(pid: u32) -> bool {
        let permitted = |path: String| {
            fs::read_to_string(path)
                .ok()
                .and_then(|status| text::status_permitted(&status))
        };
        match (
            permitted(format!("/proc/{pid}/status")),
            permitted("/proc/self/status".into()),
        ) {
            (Some(theirs), Some(mine)) => theirs & !mine != 0,
            _ => false,
        }
    }

    /// A process's real, effective, saved and filesystem user IDs, if they can be read.
    pub fn uids_of(pid: u32) -> Option<Vec<u32>> {
        fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|status| text::status_uids(&status))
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
            let write = text::fdinfo_writes(&info)?;
            // Every holder's device and inode: the byte check asks about readers too, since a
            // reader can reopen its descriptor for writing through /proc.
            let meta = match fs::metadata(fd.path()) {
                Ok(meta) => meta,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(error),
            };
            open.push(OpenFile {
                pid,
                path: strip_deleted(target),
                write,
                folder: meta.is_dir(),
                file: Some((meta.dev(), meta.ino())),
            });
        }
        let maps = fs::read_to_string(base.join("maps"))?;
        let mut mapped = Vec::new();
        for line in maps.lines() {
            if let Some(map) = text::shared_writable_map(line)? {
                mapped.push(MappedFile {
                    pid,
                    path: strip_deleted(PathBuf::from(map.path)),
                    file: Some((libc::makedev(map.major, map.minor), map.inode)),
                });
            }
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

/// The /proc text formats Linux reports, parsed strictly: a line that doesn't read as the
/// format says is an error (the process becomes unknown), never skipped. Plain text, so these
/// run and are tested on every platform.
#[cfg_attr(not(any(target_os = "linux", target_os = "android")), allow(dead_code))]
mod text {
    use std::io;

    fn invalid(what: &str, line: &str) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, format!("{what}: {line:?}"))
    }

    /// Whether /proc/<pid>/fdinfo/<fd> says the descriptor was opened for writing.
    pub fn fdinfo_writes(info: &str) -> io::Result<bool> {
        let flags = info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .ok_or_else(|| invalid("fdinfo without flags", info))?;
        let flags =
            i64::from_str_radix(flags.trim(), 8).map_err(|_| invalid("fdinfo flags", flags))?;
        // O_ACCMODE is 3: 1 is O_WRONLY, 2 is O_RDWR.
        Ok(matches!(flags & 3, 1 | 2))
    }

    /// The real, effective, saved and filesystem user IDs from /proc/<pid>/status.
    pub fn status_uids(status: &str) -> Option<Vec<u32>> {
        let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
        let uids: Vec<u32> = line
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        (uids.len() == 4).then_some(uids)
    }

    /// The permitted capability set from /proc/<pid>/status.
    pub fn status_permitted(status: &str) -> Option<u64> {
        let line = status
            .lines()
            .find_map(|line| line.strip_prefix("CapPrm:"))?;
        u64::from_str_radix(line.trim(), 16).ok()
    }

    #[derive(Debug, Eq, PartialEq)]
    pub struct Map<'a> {
        pub major: u32,
        pub minor: u32,
        pub inode: u64,
        pub path: &'a str,
    }

    /// One /proc/<pid>/maps line, if it is a shared writable mapping of a file.
    pub fn shared_writable_map(line: &str) -> io::Result<Option<Map<'_>>> {
        // address perms offset dev inode, single spaces, then the padded path (may be empty).
        let mut fields = line.splitn(6, ' ');
        let (Some(_), Some(perms), Some(_), Some(dev), Some(inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(invalid("maps line", line));
        };
        let path = fields.next().unwrap_or("").trim_start();
        let perms = perms.as_bytes();
        if perms.len() < 4 {
            return Err(invalid("maps permissions", line));
        }
        if perms[1] != b'w' || perms[3] != b's' {
            return Ok(None);
        }
        let inode: u64 = inode.parse().map_err(|_| invalid("maps inode", line))?;
        if inode == 0 {
            // Shared anonymous memory: no file behind it.
            return Ok(None);
        }
        let (major, minor) = dev
            .split_once(':')
            .and_then(|(major, minor)| {
                Some((
                    u32::from_str_radix(major, 16).ok()?,
                    u32::from_str_radix(minor, 16).ok()?,
                ))
            })
            .ok_or_else(|| invalid("maps device", line))?;
        Ok(Some(Map {
            major,
            minor,
            inode,
            path,
        }))
    }
}

#[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
mod imp {
    use super::*;

    /// No process inspection here yet (Windows is a later tier): every folder is in use, so
    /// nothing is hibernated or byte-check deleted on a guess.
    pub fn collect(snapshot: &mut Snapshot, policy: Uninspectable) -> io::Result<()> {
        let uids = uids_of(0);
        let refusal = Refusal {
            uids: uids.as_deref(),
            platform: false,
        };
        snapshot.uninspected(0, uninspected(policy, Failure::Other, 0, refusal));
        Ok(())
    }

    pub fn uids_of(_pid: u32) -> Option<Vec<u32>> {
        None
    }
}

#[cfg(all(test, unix))]
mod tests;
