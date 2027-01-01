// spell-checker:ignore CANTCREAT NOHOST NOPERM TEMPFAIL DATAERR NOINPUT NOUSER

use alloc::ffi::CString;
use alloc::vec::Vec;
use core::ffi::CStr;
use core::ptr::NonNull;
use std::ffi::{OsStr, OsString};
use std::os::fd::FromRawFd;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, IntoRawFd, OwnedFd};
use std::path::Path;

pub use super::posix_unix_like::*;
pub use crate::os::{AccessMode, F_OK, R_OK, W_OK, X_OK};

pub use libc::{c_char, pid_t};
#[cfg(target_os = "linux")]
pub mod xattr;

// CPython caps subprocess extra_groups using NGROUPS_MAX from the target
// headers, not sysconf(_SC_NGROUPS_MAX). These are the verified header values;
// leave other targets uncapped until their compile-time limit is available.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub const SUBPROCESS_MAX_GROUPS: Option<usize> = Some(65_536);
#[cfg(target_os = "macos")]
pub const SUBPROCESS_MAX_GROUPS: Option<usize> = Some(16);
#[cfg(any(target_os = "freebsd", target_os = "netbsd"))]
pub const SUBPROCESS_MAX_GROUPS: Option<usize> = Some(libc::NGROUPS_MAX as usize);
#[cfg(not(any(
    all(target_os = "linux", target_env = "gnu"),
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
)))]
pub const SUBPROCESS_MAX_GROUPS: Option<usize> = None;

/// `<sys/param.h>` on glibc defines NODEV as `(dev_t)-1`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub const NODEV: i32 = -1;

/// `<sysexits.h>`. The `libc` crate does not bind these.
pub const EX_OK: i32 = 0;
pub const EX_USAGE: i32 = 64;
pub const EX_DATAERR: i32 = 65;
pub const EX_NOINPUT: i32 = 66;
pub const EX_NOUSER: i32 = 67;
pub const EX_NOHOST: i32 = 68;
pub const EX_UNAVAILABLE: i32 = 69;
pub const EX_SOFTWARE: i32 = 70;
pub const EX_OSERR: i32 = 71;
pub const EX_OSFILE: i32 = 72;
pub const EX_CANTCREAT: i32 = 73;
pub const EX_IOERR: i32 = 74;
pub const EX_TEMPFAIL: i32 = 75;
pub const EX_PROTOCOL: i32 = 76;
pub const EX_NOPERM: i32 = 77;
pub const EX_CONFIG: i32 = 78;

/// Remaining `posix` integer names the VM still took from `libc`.
#[cfg(any(target_os = "android", target_os = "redox", unix))]
pub use libc::{PRIO_PGRP, PRIO_PROCESS, PRIO_USER};

#[cfg(target_os = "macos")]
pub use libc::{
    COPYFILE_ACL, COPYFILE_DATA, COPYFILE_STAT, COPYFILE_XATTR, PRIO_DARWIN_BG, PRIO_DARWIN_NONUI,
    PRIO_DARWIN_PROCESS, PRIO_DARWIN_THREAD, TMP_MAX,
};

#[cfg(target_os = "linux")]
pub use libc::PIDFD_NONBLOCK;

#[cfg(any(target_os = "android", target_os = "linux"))]
pub use libc::{
    CLONE_FILES, CLONE_FS, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS, CLONE_NEWPID,
    CLONE_NEWUSER, CLONE_NEWUTS, CLONE_SIGHAND, CLONE_SYSVSEM, CLONE_THREAD, CLONE_VM,
    MFD_HUGE_SHIFT, P_PIDFD, SCHED_BATCH, SCHED_DEADLINE, SCHED_IDLE, SCHED_NORMAL,
    SCHED_RESET_ON_FORK, SPLICE_F_MORE, SPLICE_F_MOVE, SPLICE_F_NONBLOCK,
};

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "netbsd"))]
pub use libc::{XATTR_CREATE, XATTR_REPLACE};

#[cfg(any(target_os = "android", target_os = "freebsd", target_os = "linux"))]
pub use libc::{
    MFD_ALLOW_SEALING, MFD_CLOEXEC, MFD_HUGE_MASK, MFD_HUGETLB, POSIX_FADV_DONTNEED,
    POSIX_FADV_NOREUSE, POSIX_FADV_NORMAL, POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL,
    POSIX_FADV_WILLNEED,
};

#[cfg(any(target_os = "android", target_os = "linux", target_os = "redox", unix))]
pub use libc::{RTLD_LAZY, RTLD_NOW, WNOHANG};

#[cfg(any(target_os = "android", target_os = "macos", target_os = "redox", unix))]
pub use libc::RTLD_GLOBAL;

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "netbsd"
))]
pub use libc::{
    EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, TFD_CLOEXEC, TFD_NONBLOCK, TFD_TIMER_ABSTIME,
    TFD_TIMER_CANCEL_ON_SET,
};

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "linux",
    target_os = "netbsd"
))]
pub use libc::{GRND_NONBLOCK, GRND_RANDOM};

#[cfg(any(
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos",
    target_os = "netbsd"
))]
pub use libc::SCHED_OTHER;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos"
))]
pub use libc::{RTLD_NODELETE, SEEK_DATA, SEEK_HOLE};

#[cfg(any(
    target_os = "android",
    target_os = "linux",
    target_os = "macos",
    target_os = "netbsd",
    target_os = "redox",
    unix
))]
pub use libc::RTLD_LOCAL;

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "netbsd",
    target_os = "redox",
    unix
))]
pub use libc::WUNTRACED;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos",
    target_os = "netbsd"
))]
pub use libc::{
    CLD_CONTINUED, CLD_DUMPED, CLD_EXITED, CLD_KILLED, CLD_STOPPED, CLD_TRAPPED, P_ALL, P_PGID,
    P_PID, SCHED_FIFO, SCHED_RR,
};

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos",
    target_os = "netbsd",
    target_os = "redox"
))]
pub use libc::{RTLD_NOLOAD, WEXITED, WNOWAIT, WSTOPPED};

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos",
    target_os = "netbsd",
    target_os = "redox",
    unix
))]
pub use libc::WCONTINUED;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use libc::RTLD_DEEPBIND;

#[cfg(unix)]
pub use libc::{UTIME_NOW, UTIME_OMIT};

#[cfg(target_os = "freebsd")]
pub use libc::{SF_MNOWAIT, SF_NOCACHE, SF_NODISKIO, SF_SYNC};

/// `pathconf` / `sysconf` names. The VM enum discriminants still took these
/// from `libc`.
#[cfg(unix)]
pub use libc::{
    _PC_CHOWN_RESTRICTED, _PC_LINK_MAX, _PC_MAX_CANON, _PC_MAX_INPUT, _PC_NAME_MAX, _PC_NO_TRUNC,
    _PC_PATH_MAX, _PC_PIPE_BUF, _PC_VDISABLE, _SC_ARG_MAX, _SC_CHILD_MAX, _SC_CLK_TCK,
    _SC_LOGIN_NAME_MAX, _SC_NGROUPS_MAX, _SC_OPEN_MAX, _SC_PAGE_SIZE, _SC_RE_DUP_MAX,
    _SC_STREAM_MAX, _SC_TTY_NAME_MAX, _SC_TZNAME_MAX, _SC_VERSION,
};

#[cfg(any(
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "redox"
))]
pub use libc::_PC_FILESIZEBITS;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "illumos",
    target_os = "linux",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "redox",
    target_os = "solaris"
))]
pub use libc::_PC_2_SYMLINKS;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "openbsd",
    target_os = "redox"
))]
pub use libc::_PC_ALLOC_SIZE_MIN;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "openbsd"
))]
pub use libc::_PC_REC_INCR_XFER_SIZE;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "openbsd",
    target_os = "redox"
))]
pub use libc::{_PC_REC_MAX_XFER_SIZE, _PC_REC_MIN_XFER_SIZE, _PC_REC_XFER_ALIGN};

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "illumos",
    target_os = "linux",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "redox",
    target_os = "solaris"
))]
pub use libc::_PC_SYMLINK_MAX;

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "illumos",
    target_os = "linux",
    target_os = "openbsd",
    target_os = "redox",
    target_os = "solaris"
))]
pub use libc::{_PC_ASYNC_IO, _PC_PRIO_IO};

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "illumos",
    target_os = "linux",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "redox",
    target_os = "solaris"
))]
pub use libc::_PC_SYNC_IO;

#[cfg(any(target_os = "dragonfly", target_os = "openbsd"))]
pub use libc::_PC_TIMESTAMP_RESOLUTION;

#[cfg(all(unix, not(target_os = "redox")))]
pub use libc::{
    _SC_2_C_BIND, _SC_2_C_DEV, _SC_2_CHAR_TERM, _SC_2_FORT_DEV, _SC_2_FORT_RUN, _SC_2_LOCALEDEF,
    _SC_2_SW_DEV, _SC_2_UPE, _SC_2_VERSION, _SC_AIO_LISTIO_MAX, _SC_AIO_MAX,
    _SC_AIO_PRIO_DELTA_MAX, _SC_ASYNCHRONOUS_IO, _SC_ATEXIT_MAX, _SC_BC_BASE_MAX, _SC_BC_DIM_MAX,
    _SC_BC_SCALE_MAX, _SC_BC_STRING_MAX, _SC_COLL_WEIGHTS_MAX, _SC_DELAYTIMER_MAX,
    _SC_EXPR_NEST_MAX, _SC_FSYNC, _SC_GETGR_R_SIZE_MAX, _SC_GETPW_R_SIZE_MAX, _SC_IOV_MAX,
    _SC_JOB_CONTROL, _SC_LINE_MAX, _SC_MAPPED_FILES, _SC_MEMLOCK, _SC_MEMLOCK_RANGE,
    _SC_MEMORY_PROTECTION, _SC_MESSAGE_PASSING, _SC_MQ_OPEN_MAX, _SC_MQ_PRIO_MAX,
    _SC_NPROCESSORS_CONF, _SC_NPROCESSORS_ONLN, _SC_PHYS_PAGES, _SC_PRIORITIZED_IO,
    _SC_PRIORITY_SCHEDULING, _SC_REALTIME_SIGNALS, _SC_RTSIG_MAX, _SC_SAVED_IDS, _SC_SEM_NSEMS_MAX,
    _SC_SEM_VALUE_MAX, _SC_SEMAPHORES, _SC_SHARED_MEMORY_OBJECTS, _SC_SIGQUEUE_MAX,
    _SC_SYNCHRONIZED_IO, _SC_THREAD_ATTR_STACKADDR, _SC_THREAD_ATTR_STACKSIZE,
    _SC_THREAD_DESTRUCTOR_ITERATIONS, _SC_THREAD_KEYS_MAX, _SC_THREAD_PRIO_INHERIT,
    _SC_THREAD_PRIO_PROTECT, _SC_THREAD_PRIORITY_SCHEDULING, _SC_THREAD_PROCESS_SHARED,
    _SC_THREAD_SAFE_FUNCTIONS, _SC_THREAD_STACK_MIN, _SC_THREAD_THREADS_MAX, _SC_THREADS,
    _SC_TIMER_MAX, _SC_TIMERS, _SC_XOPEN_CRYPT, _SC_XOPEN_ENH_I18N, _SC_XOPEN_LEGACY,
    _SC_XOPEN_REALTIME, _SC_XOPEN_REALTIME_THREADS, _SC_XOPEN_SHM, _SC_XOPEN_UNIX,
    _SC_XOPEN_VERSION, _SC_XOPEN_XCU_VERSION,
};

#[cfg(any(
    target_os = "linux",
    target_vendor = "apple",
    target_os = "netbsd",
    target_os = "fuchsia"
))]
pub use libc::{
    _SC_PASS_MAX, _SC_XBS5_ILP32_OFF32, _SC_XBS5_ILP32_OFFBIG, _SC_XBS5_LP64_OFF64,
    _SC_XBS5_LPBIG_OFFBIG,
};

#[cfg(target_os = "redox")]
pub use libc::{_SC_HOST_NAME_MAX, _SC_SYMLOOP_MAX};

pub struct UnameInfo {
    pub sysname: String,
    pub nodename: String,
    pub release: String,
    pub version: String,
    pub machine: String,
}

#[derive(Debug)]
pub struct UnameDecodeError {
    pub bytes: Vec<u8>,
    pub error: core::str::Utf8Error,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug)]
pub struct StatVfsInfo {
    pub f_bsize: libc::c_ulong,
    pub f_frsize: libc::c_ulong,
    pub f_blocks: libc::fsblkcnt_t,
    pub f_bfree: libc::fsblkcnt_t,
    pub f_bavail: libc::fsblkcnt_t,
    pub f_files: libc::fsfilcnt_t,
    pub f_ffree: libc::fsfilcnt_t,
    pub f_favail: libc::fsfilcnt_t,
    pub f_flag: libc::c_ulong,
    pub f_namemax: libc::c_ulong,
    pub f_fsid: libc::c_ulong,
}

#[cfg(unix)]
#[derive(Clone, Debug)]
pub struct RawDirEntry {
    pub name: Vec<u8>,
    pub d_type: Option<u8>,
    pub ino: u64,
}

#[cfg(unix)]
pub struct FdDirStream(NonNull<libc::DIR>);

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub type PriorityWhichType = libc::__priority_which_t;
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub type PriorityWhichType = libc::c_int;

#[cfg(target_os = "freebsd")]
pub type PriorityWhoType = i32;
#[cfg(not(target_os = "freebsd"))]
pub type PriorityWhoType = u32;

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
#[derive(Clone, Debug)]
pub enum PosixSpawnFileAction {
    Open {
        fd: i32,
        path: CString,
        oflag: i32,
        mode: u32,
    },
    Close {
        fd: i32,
    },
    Dup2 {
        fd: i32,
        newfd: i32,
    },
}

#[cfg(all(
    any(target_os = "linux", target_os = "freebsd", target_os = "android"),
    not(target_env = "musl")
))]
pub struct PosixSpawnScheduler {
    pub policy: Option<i32>,
    pub param: libc::sched_param,
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub struct PosixSpawnConfig<'a> {
    pub path: &'a CStr,
    pub args: &'a [CString],
    pub env: &'a [CString],
    pub file_actions: &'a [PosixSpawnFileAction],
    pub setsigdef: Option<&'a [i32]>,
    pub setpgroup: Option<libc::pid_t>,
    pub resetids: bool,
    pub setsid: bool,
    pub setsigmask: Option<&'a [i32]>,
    pub spawnp: bool,
    #[cfg(all(
        any(target_os = "linux", target_os = "freebsd", target_os = "android"),
        not(target_env = "musl")
    ))]
    pub scheduler: Option<PosixSpawnScheduler>,
}

pub use crate::fcntl::set_inheritable_raw;

pub fn set_inheritable(fd: BorrowedFd<'_>, inheritable: bool) -> std::io::Result<()> {
    set_inheritable_raw(fd.as_raw_fd(), inheritable)
}

pub fn is_session_leader() -> bool {
    unsafe { libc::getsid(0) == libc::getpid() }
}

pub fn getpid() -> libc::pid_t {
    unsafe { libc::getpid() }
}

#[cfg(all(unix, not(target_os = "redox")))]
pub fn dup_fd(fd: BorrowedFd<'_>) -> std::io::Result<std::os::fd::OwnedFd> {
    nix::unistd::dup(fd).map_err(std::io::Error::from)
}

#[cfg(not(target_os = "redox"))]
pub fn symlinkat(src: &CStr, dir_fd: BorrowedFd<'_>, dst: &CStr) -> std::io::Result<()> {
    nix::unistd::symlinkat(src, dir_fd, dst).map_err(std::io::Error::from)
}

#[cfg(target_os = "redox")]
pub fn symlinkat(src: &CStr, dir_fd: BorrowedFd<'_>, dst: &CStr) -> std::io::Result<()> {
    // TODO: https://github.com/nix-rust/nix/pull/2898
    let ret = unsafe { libc::symlinkat(src.as_ptr(), dir_fd.as_raw_fd(), dst.as_ptr()) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "redox"))]
pub fn chroot(path: &Path) -> std::io::Result<()> {
    nix::unistd::chroot(path).map_err(std::io::Error::from)
}

#[cfg(all(unix, not(target_os = "redox")))]
pub fn fchmodat(dirfd: i32, path: &CStr, mode: libc::mode_t, flags: i32) -> std::io::Result<()> {
    let ret = unsafe { libc::fchmodat(dirfd, path.as_ptr(), mode, flags) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd"))]
pub fn lchmod(path: &CStr, mode: libc::mode_t) -> std::io::Result<()> {
    unsafe extern "C" {
        fn lchmod(path: *const libc::c_char, mode: libc::mode_t) -> libc::c_int;
    }
    if unsafe { lchmod(path.as_ptr(), mode) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_os = "macos")]
pub fn fcopyfile(in_fd: i32, out_fd: i32, flags: u32) -> std::io::Result<()> {
    unsafe extern "C" {
        fn fcopyfile(
            in_fd: libc::c_int,
            out_fd: libc::c_int,
            state: *mut libc::c_void,
            flags: u32,
        ) -> libc::c_int;
    }
    let ret = unsafe { fcopyfile(in_fd, out_fd, core::ptr::null_mut(), flags) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
pub fn link_paths(
    src_dir_fd: i32,
    src: &CStr,
    dst_dir_fd: i32,
    dst: &CStr,
    follow_symlinks: bool,
) -> std::io::Result<()> {
    let flags = if follow_symlinks {
        libc::AT_SYMLINK_FOLLOW
    } else {
        0
    };
    let ret = unsafe { libc::linkat(src_dir_fd, src.as_ptr(), dst_dir_fd, dst.as_ptr(), flags) };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(all(unix, not(target_os = "redox")))]
fn statvfs_info_from_raw(st: libc::statvfs) -> StatVfsInfo {
    let f_fsid = {
        let ptr = core::ptr::addr_of!(st.f_fsid) as *const u8;
        let size = core::mem::size_of_val(&st.f_fsid);
        if size >= 8 {
            let bytes = unsafe { core::slice::from_raw_parts(ptr, 8) };
            u64::from_ne_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]) as libc::c_ulong
        } else if size >= 4 {
            let bytes = unsafe { core::slice::from_raw_parts(ptr, 4) };
            u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as libc::c_ulong
        } else {
            0
        }
    };

    StatVfsInfo {
        f_bsize: st.f_bsize,
        f_frsize: st.f_frsize,
        f_blocks: st.f_blocks,
        f_bfree: st.f_bfree,
        f_bavail: st.f_bavail,
        f_files: st.f_files,
        f_ffree: st.f_ffree,
        f_favail: st.f_favail,
        f_flag: st.f_flag,
        f_namemax: st.f_namemax,
        f_fsid,
    }
}

#[cfg(all(unix, not(target_os = "redox")))]
pub fn statvfs_path(path: &CStr) -> std::io::Result<StatVfsInfo> {
    let mut st: libc::statvfs = unsafe { core::mem::zeroed() };
    let ret = unsafe { libc::statvfs(path.as_ptr(), &mut st) };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(statvfs_info_from_raw(st))
    }
}

#[cfg(all(unix, not(target_os = "redox")))]
pub fn statvfs_fd(fd: i32) -> std::io::Result<StatVfsInfo> {
    let mut st: libc::statvfs = unsafe { core::mem::zeroed() };
    let ret = unsafe { libc::fstatvfs(fd, &mut st) };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(statvfs_info_from_raw(st))
    }
}

#[cfg(not(target_os = "redox"))]
pub fn mkfifo(path: &CStr, mode: libc::mode_t) -> std::io::Result<()> {
    let ret = unsafe { libc::mkfifo(path.as_ptr(), mode) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(target_vendor = "apple")]
type MkfifoAt = unsafe extern "C" fn(libc::c_int, *const libc::c_char, libc::mode_t) -> libc::c_int;

#[cfg(target_vendor = "apple")]
fn mkfifoat_symbol() -> Option<MkfifoAt> {
    static MKFIFOAT: std::sync::OnceLock<Option<MkfifoAt>> = std::sync::OnceLock::new();
    *MKFIFOAT.get_or_init(|| {
        // mkfifoat was added in macOS 13 / iOS 16. Resolve it at runtime so
        // ordinary mkfifo remains usable on older Apple systems.
        let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"mkfifoat".as_ptr()) };
        if symbol.is_null() {
            None
        } else {
            // SAFETY: the system symbol has the MkfifoAt signature and stays
            // loaded for the lifetime of the process.
            Some(unsafe { core::mem::transmute::<*mut libc::c_void, MkfifoAt>(symbol) })
        }
    })
}

#[cfg(not(target_os = "redox"))]
pub fn has_mkfifoat() -> bool {
    #[cfg(target_vendor = "apple")]
    {
        mkfifoat_symbol().is_some()
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        !cfg!(target_os = "android")
    }
}

#[cfg(not(any(target_os = "redox", target_os = "android")))]
pub fn mkfifoat(dir_fd: i32, path: &CStr, mode: libc::mode_t) -> std::io::Result<()> {
    #[cfg(target_vendor = "apple")]
    let mkfifoat = mkfifoat_symbol().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "mkfifoat unavailable on this platform",
        )
    })?;
    #[cfg(not(target_vendor = "apple"))]
    let mkfifoat = libc::mkfifoat;
    let ret = unsafe { mkfifoat(dir_fd, path.as_ptr(), mode) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "redox"))]
pub fn mknod(path: &CStr, mode: libc::mode_t, device: libc::dev_t) -> std::io::Result<()> {
    let ret = unsafe { libc::mknod(path.as_ptr(), mode, device) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(all(not(target_os = "redox"), not(target_vendor = "apple")))]
pub fn mknodat(
    dir_fd: i32,
    path: &CStr,
    mode: libc::mode_t,
    device: libc::dev_t,
) -> std::io::Result<()> {
    let ret = unsafe { libc::mknodat(dir_fd, path.as_ptr(), mode, device) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn uid_from_raw(uid: u32) -> nix::unistd::Uid {
    nix::unistd::Uid::from_raw(uid)
}

fn gid_from_raw(gid: u32) -> nix::unistd::Gid {
    nix::unistd::Gid::from_raw(gid)
}

pub fn fchown(fd: BorrowedFd<'_>, uid: Option<u32>, gid: Option<u32>) -> std::io::Result<()> {
    nix::unistd::fchown(fd, uid.map(uid_from_raw), gid.map(gid_from_raw))
        .map_err(std::io::Error::from)
}

#[cfg(not(windows))]
pub fn stat_fd(fd: crate::crt_fd::Borrowed<'_>) -> std::io::Result<crate::fileutils::StatStruct> {
    crate::fileutils::fstat(fd)
}

#[cfg(not(target_os = "redox"))]
pub fn fchdir(fd: i32) -> std::io::Result<()> {
    let ret = unsafe { libc::fchdir(fd) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub fn fork() -> std::io::Result<libc::pid_t> {
    let pid = unsafe { libc::fork() };
    if pid == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(pid)
    }
}

pub fn write_fd(fd: BorrowedFd<'_>, buf: &[u8]) -> std::io::Result<usize> {
    write_fd_raw(fd.as_raw_fd(), buf)
}

/// Write through an integer descriptor, reporting invalid descriptors as OS errors.
pub fn write_fd_raw(fd: i32, buf: &[u8]) -> std::io::Result<usize> {
    let ret = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
    nix::errno::Errno::result(ret)
        .map(|n| n as usize)
        .map_err(std::io::Error::from)
}

pub fn fchownat(
    dir_fd: BorrowedFd<'_>,
    path: &OsStr,
    uid: Option<u32>,
    gid: Option<u32>,
    follow_symlinks: bool,
) -> std::io::Result<()> {
    let flag = if follow_symlinks {
        nix::fcntl::AtFlags::empty()
    } else {
        nix::fcntl::AtFlags::AT_SYMLINK_NOFOLLOW
    };
    nix::unistd::fchownat(
        dir_fd,
        path,
        uid.map(uid_from_raw),
        gid.map(gid_from_raw),
        flag,
    )
    .map_err(std::io::Error::from)
}

pub fn uname_info() -> Result<UnameInfo, UnameDecodeError> {
    fn decode(value: &CStr) -> Result<String, UnameDecodeError> {
        core::str::from_utf8(value.to_bytes())
            .map(str::to_owned)
            .map_err(|error| UnameDecodeError {
                bytes: value.to_bytes().to_vec(),
                error,
            })
    }

    let info = rustix::system::uname();
    Ok(UnameInfo {
        sysname: decode(info.sysname())?,
        nodename: decode(info.nodename())?,
        release: decode(info.release())?,
        version: decode(info.version())?,
        machine: decode(info.machine())?,
    })
}

#[cfg(any(
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "android",
    target_os = "netbsd",
    target_os = "openbsd"
))]
pub fn pipe2(flags: libc::c_int) -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    nix::unistd::pipe2(nix::fcntl::OFlag::from_bits_truncate(flags)).map_err(std::io::Error::from)
}

#[cfg(not(target_os = "redox"))]
pub fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let (rfd, wfd) = nix::unistd::pipe().map_err(std::io::Error::from)?;
    set_inheritable(rfd.as_fd(), false)?;
    set_inheritable(wfd.as_fd(), false)?;
    Ok((rfd, wfd))
}

pub fn sched_yield() -> std::io::Result<()> {
    nix::sched::sched_yield().map_err(std::io::Error::from)
}

#[cfg(not(target_os = "redox"))]
pub fn nice(increment: i32) -> std::io::Result<i32> {
    crate::os::clear_errno();
    let res = unsafe { libc::nice(increment) };
    if res == -1 && crate::os::get_errno() != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(res)
    }
}

#[cfg(not(target_os = "redox"))]
pub fn sched_get_priority_max(policy: i32) -> std::io::Result<i32> {
    let max = unsafe { libc::sched_get_priority_max(policy) };
    if max == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(max)
    }
}

#[cfg(not(target_os = "redox"))]
pub fn sched_get_priority_min(policy: i32) -> std::io::Result<i32> {
    let min = unsafe { libc::sched_get_priority_min(policy) };
    if min == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(min)
    }
}

#[cfg(not(target_os = "redox"))]
pub fn fchmod(fd: BorrowedFd<'_>, mode: u32) -> std::io::Result<()> {
    nix::sys::stat::fchmod(
        fd,
        nix::sys::stat::Mode::from_bits_truncate(mode as libc::mode_t),
    )
    .map_err(std::io::Error::from)
}

#[cfg(target_os = "redox")]
pub fn utimes(
    path: &Path,
    acc: crate::os::FileTime,
    modif: crate::os::FileTime,
) -> std::io::Result<()> {
    let tv = |time: crate::os::FileTime| libc::timeval {
        tv_sec: time.seconds,
        tv_usec: (time.nanoseconds / 1_000) as _,
    };
    nix::sys::stat::utimes(path, &tv(acc).into(), &tv(modif).into()).map_err(std::io::Error::from)
}

#[cfg(target_os = "macos")]
#[must_use]
pub fn get_number_of_os_threads() -> isize {
    type MachPortT = libc::c_uint;
    type KernReturnT = libc::c_int;
    type MachMsgTypeNumberT = libc::c_uint;
    type ThreadActArrayT = *mut MachPortT;
    const KERN_SUCCESS: KernReturnT = 0;
    unsafe extern "C" {
        fn mach_task_self() -> MachPortT;
        fn task_for_pid(
            task: MachPortT,
            pid: libc::c_int,
            target_task: *mut MachPortT,
        ) -> KernReturnT;
        fn task_threads(
            target_task: MachPortT,
            act_list: *mut ThreadActArrayT,
            act_list_cnt: *mut MachMsgTypeNumberT,
        ) -> KernReturnT;
        fn vm_deallocate(
            target_task: MachPortT,
            address: libc::uintptr_t,
            size: libc::uintptr_t,
        ) -> KernReturnT;
    }

    let self_task = unsafe { mach_task_self() };
    let mut proc_task: MachPortT = 0;
    if unsafe { task_for_pid(self_task, libc::getpid(), &mut proc_task) } == KERN_SUCCESS {
        let mut threads: ThreadActArrayT = core::ptr::null_mut();
        let mut n_threads: MachMsgTypeNumberT = 0;
        if unsafe { task_threads(proc_task, &mut threads, &mut n_threads) } == KERN_SUCCESS {
            if !threads.is_null() {
                let _ = unsafe {
                    vm_deallocate(
                        self_task,
                        threads as libc::uintptr_t,
                        (n_threads as usize * core::mem::size_of::<MachPortT>()) as libc::uintptr_t,
                    )
                };
            }
            return n_threads as isize;
        }
    }
    0
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn get_number_of_os_threads() -> isize {
    use std::io::Read as _;

    let mut file = match crate::fs::open("/proc/self/stat") {
        Ok(f) => f,
        Err(_) => return 0,
    };
    let mut buf = [0u8; 160];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return 0,
    };
    let line = match core::str::from_utf8(&buf[..n]) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    if let Some(field) = line.split_whitespace().nth(19) {
        return field.parse::<isize>().unwrap_or(0);
    }
    0
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[must_use]
pub fn get_number_of_os_threads() -> isize {
    0
}

#[cfg(any(target_os = "espidf", target_os = "horizon", target_os = "vita",))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Permissions {
    pub is_readable: bool,
    pub is_writable: bool,
    pub is_executable: bool,
}

#[cfg(any(target_os = "espidf", target_os = "horizon", target_os = "vita",))]
const fn get_permissions(mode: u32) -> Permissions {
    Permissions {
        is_readable: mode & 4 != 0,
        is_writable: mode & 2 != 0,
        is_executable: mode & 1 != 0,
    }
}

#[cfg(any(target_os = "espidf", target_os = "horizon", target_os = "vita",))]
pub fn get_right_permission(
    mode: u32,
    file_owner: u32,
    file_group: u32,
) -> std::io::Result<Permissions> {
    let owner_mode = (mode & 0o700) >> 6;
    let owner_permissions = get_permissions(owner_mode);

    let group_mode = (mode & 0o070) >> 3;
    let group_permissions = get_permissions(group_mode);

    let others_mode = mode & 0o007;
    let others_permissions = get_permissions(others_mode);

    let user_id = nix::unistd::getuid().as_raw();
    let groups_ids = getgroups()?;

    if file_owner == user_id {
        Ok(owner_permissions)
    } else if groups_ids.contains(&file_group) {
        Ok(group_permissions)
    } else {
        Ok(others_permissions)
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn getgroups() -> std::io::Result<Vec<u32>> {
    use core::ptr;
    use libc::{c_int, gid_t};
    use nix::errno::Errno;

    let ret = unsafe { libc::getgroups(0, ptr::null_mut()) };
    let mut groups =
        Vec::<gid_t>::with_capacity(Errno::result(ret).map_err(std::io::Error::from)? as usize);
    let ret = unsafe { libc::getgroups(groups.capacity() as c_int, groups.as_mut_ptr()) };

    Errno::result(ret).map_err(std::io::Error::from).map(|s| {
        unsafe { groups.set_len(s as usize) };
        groups.into_iter().collect()
    })
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub fn getgroups() -> std::io::Result<Vec<u32>> {
    nix::unistd::getgroups()
        .map(|groups| groups.into_iter().map(|gid| gid.as_raw()).collect())
        .map_err(std::io::Error::from)
}

#[cfg(any(target_os = "espidf", target_os = "horizon", target_os = "vita",))]
pub fn check_access(
    dir_fd: Option<crt_fd::Borrowed<'_>>,
    path: &Path,
    mode: libc::c_int,
    effective_ids: bool,
    follow_symlinks: bool,
) -> bool {
    use std::os::unix::fs::MetadataExt;

    let Some(mode) = u8::try_from(mode).ok().and_then(AccessMode::from_bits) else {
        return false;
    };

    let Ok(metadata) = crate::fs::metadata(path) else {
        return false;
    };

    if mode.is_empty() {
        return true;
    }

    let Ok(perm) = get_right_permission(metadata.mode(), metadata.uid(), metadata.gid()) else {
        return false;
    };

    let r_ok = !mode.contains(&crate::os::AccessFlag::R) || perm.is_readable;
    let w_ok = !mode.contains(&crate::os::AccessFlag::W) || perm.is_writable;
    let x_ok = !mode.contains(&crate::os::AccessFlag::X) || perm.is_executable;

    r_ok && w_ok && x_ok
}

pub fn close_fds(above: i32, keep: &[BorrowedFd<'_>]) {
    close_fds_impl(above, keep)
}

/// Close child descriptors using a sorted list of integer descriptors to keep.
/// No validity or ownership is inferred from the integers.
pub fn close_fds_raw(above: i32, keep: &[i32]) {
    close_fds_impl(above, keep)
}

fn close_fds_impl<Fd: AsRawFd>(above: i32, keep: &[Fd]) {
    #[cfg(not(target_os = "redox"))]
    if close_dir_fds(above, keep).is_ok() {
        return;
    }
    #[cfg(target_os = "redox")]
    if close_filetable_fds(above, keep).is_ok() {
        return;
    }
    close_fds_brute_force(above, keep)
}

#[allow(clippy::too_many_arguments)]
pub fn setup_child_fds(
    fds_to_keep: &[BorrowedFd<'_>],
    errpipe_write: BorrowedFd<'_>,
    p2cread: i32,
    p2cwrite: i32,
    c2pread: i32,
    c2pwrite: i32,
    errread: i32,
    errwrite: i32,
    errpipe_read: i32,
) -> std::io::Result<()> {
    setup_child_fds_impl(
        fds_to_keep,
        errpipe_write.as_raw_fd(),
        p2cread,
        p2cwrite,
        c2pread,
        c2pwrite,
        errread,
        errwrite,
        errpipe_read,
    )
}

/// Prepare child descriptors without borrowing user-supplied descriptor integers.
#[allow(clippy::too_many_arguments)]
pub fn setup_child_fds_raw(
    fds_to_keep: &[i32],
    errpipe_write: i32,
    p2cread: i32,
    p2cwrite: i32,
    c2pread: i32,
    c2pwrite: i32,
    errread: i32,
    errwrite: i32,
    errpipe_read: i32,
) -> std::io::Result<()> {
    setup_child_fds_impl(
        fds_to_keep,
        errpipe_write,
        p2cread,
        p2cwrite,
        c2pread,
        c2pwrite,
        errread,
        errwrite,
        errpipe_read,
    )
}

#[allow(clippy::too_many_arguments)]
fn setup_child_fds_impl<Fd: AsRawFd>(
    fds_to_keep: &[Fd],
    errpipe_write: i32,
    p2cread: i32,
    p2cwrite: i32,
    c2pread: i32,
    c2pwrite: i32,
    errread: i32,
    errwrite: i32,
    errpipe_read: i32,
) -> std::io::Result<()> {
    for fd in fds_to_keep {
        if fd.as_raw_fd() != errpipe_write {
            set_inheritable_raw(fd.as_raw_fd(), true)?;
        }
    }

    for fd in [p2cwrite, c2pread, errread] {
        if fd >= 0 {
            nix::unistd::close(fd).map_err(std::io::Error::from)?;
        }
    }
    nix::unistd::close(errpipe_read).map_err(std::io::Error::from)?;

    let c2pwrite = if c2pwrite == 0 {
        let dup = dup_raw(c2pwrite)?;
        set_inheritable(dup.as_fd(), true)?;
        dup.into_raw_fd()
    } else {
        c2pwrite
    };

    let mut errwrite = errwrite;
    while errwrite == 0 || errwrite == 1 {
        let dup = dup_raw(errwrite)?;
        set_inheritable(dup.as_fd(), true)?;
        errwrite = dup.into_raw_fd();
    }

    dup_into_stdio(p2cread, 0)?;
    dup_into_stdio(c2pwrite, 1)?;
    dup_into_stdio(errwrite, 2)?;
    Ok(())
}

fn dup_raw(fd: i32) -> std::io::Result<OwnedFd> {
    let duplicate = nix::errno::Errno::result(unsafe { libc::dup(fd) })?;
    // SAFETY: a successful dup returns a new, owned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(duplicate) })
}

fn dup_into_stdio(fd: i32, io_fd: i32) -> std::io::Result<()> {
    if fd < 0 {
        return Ok(());
    }
    if fd == io_fd {
        set_inheritable_raw(fd, true)
    } else {
        debug_assert!((0..=2).contains(&io_fd));
        nix::errno::Errno::result(unsafe { libc::dup2(fd, io_fd) })
            .map(drop)
            .map_err(std::io::Error::from)
    }
}

pub fn chdir(cwd: &CStr) -> nix::Result<()> {
    nix::unistd::chdir(cwd)
}

pub fn set_umask(child_umask: i32) {
    if child_umask >= 0 {
        unsafe { libc::umask(child_umask as libc::mode_t) };
    }
}

pub fn umask(mask: libc::mode_t) -> libc::mode_t {
    unsafe { libc::umask(mask) }
}

#[cfg(not(any(target_os = "redox", target_os = "android")))]
pub fn sync() {
    unsafe { libc::sync() };
}

pub fn getlogin() -> std::io::Result<CString> {
    let old_errno = crate::os::get_errno();
    crate::os::clear_errno();
    let ptr = unsafe { libc::getlogin() };
    let result = if ptr.is_null() {
        let errno = crate::os::get_errno();
        Err(if errno == 0 {
            std::io::Error::other("unable to determine login name")
        } else {
            std::io::Error::from_raw_os_error(errno)
        })
    } else {
        Ok(unsafe { CStr::from_ptr(ptr) }.to_owned())
    };
    crate::os::set_errno(old_errno);
    result
}

pub fn restore_signals() {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::signal(libc::SIGXFSZ, libc::SIG_DFL);
    }
}

pub fn setsid_if_needed(call_setsid: bool) -> nix::Result<()> {
    if call_setsid {
        nix::unistd::setsid()?;
    }
    Ok(())
}

pub fn setpgid_if_needed(pgid_to_set: libc::pid_t) -> nix::Result<()> {
    if pgid_to_set > -1 {
        nix::unistd::setpgid(
            nix::unistd::Pid::from_raw(0),
            nix::unistd::Pid::from_raw(pgid_to_set),
        )?;
    }
    Ok(())
}

pub fn setgroups_if_needed(
    #[cfg_attr(any(target_os = "ios", target_os = "redox"), expect(unused_variables))]
    groups: Option<&[u32]>,
) -> nix::Result<()> {
    #[cfg(not(any(target_os = "ios", target_os = "redox")))]
    if let Some(groups) = groups {
        // The caller prepares this array before fork.  Call libc directly so
        // macOS performs the requested operation too, and so the child does
        // not allocate a second array between fork and exec.
        let ret =
            unsafe { libc::setgroups(groups.len() as _, groups.as_ptr().cast::<libc::gid_t>()) };
        nix::Error::result(ret)?;
    }
    Ok(())
}

pub fn setregid_if_needed(gid: Option<u32>) -> nix::Result<()> {
    if let Some(gid) = gid.filter(|&x| x != u32::MAX) {
        let ret = unsafe { libc::setregid(gid as libc::gid_t, gid as libc::gid_t) };
        nix::Error::result(ret)?;
    }
    Ok(())
}

pub fn setreuid_if_needed(uid: Option<u32>) -> nix::Result<()> {
    if let Some(uid) = uid.filter(|&x| x != u32::MAX) {
        let ret = unsafe { libc::setreuid(uid as libc::uid_t, uid as libc::uid_t) };
        nix::Error::result(ret)?;
    }
    Ok(())
}

pub fn getppid() -> libc::pid_t {
    nix::unistd::getppid().as_raw()
}

pub fn getgid() -> u32 {
    nix::unistd::getgid().as_raw()
}

pub fn getegid() -> u32 {
    nix::unistd::getegid().as_raw()
}

pub fn getpgid(pid: libc::pid_t) -> std::io::Result<libc::pid_t> {
    nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid)))
        .map(nix::unistd::Pid::as_raw)
        .map_err(std::io::Error::from)
}

pub fn getpgrp() -> libc::pid_t {
    nix::unistd::getpgrp().as_raw()
}

#[cfg(not(target_os = "redox"))]
pub fn getsid(pid: libc::pid_t) -> std::io::Result<libc::pid_t> {
    nix::unistd::getsid(Some(nix::unistd::Pid::from_raw(pid)))
        .map(nix::unistd::Pid::as_raw)
        .map_err(std::io::Error::from)
}

pub fn getuid() -> u32 {
    nix::unistd::getuid().as_raw()
}

pub fn geteuid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

#[cfg(not(any(target_os = "wasi", target_os = "android")))]
pub fn setgid(gid: u32) -> std::io::Result<()> {
    nix::unistd::setgid(gid_from_raw(gid)).map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
pub fn setegid(egid: u32) -> std::io::Result<()> {
    nix::unistd::setegid(gid_from_raw(egid)).map_err(std::io::Error::from)
}

pub fn setpgid(pid: libc::pid_t, pgid: libc::pid_t) -> std::io::Result<()> {
    nix::unistd::setpgid(
        nix::unistd::Pid::from_raw(pid),
        nix::unistd::Pid::from_raw(pgid),
    )
    .map_err(std::io::Error::from)
}

pub fn setpgrp() -> std::io::Result<()> {
    nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0))
        .map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "redox")))]
pub fn setsid() -> std::io::Result<()> {
    nix::unistd::setsid()
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "redox")))]
pub fn tcgetpgrp(fd: libc::c_int) -> std::io::Result<libc::pid_t> {
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    if pgid < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(pgid)
    }
}

#[cfg(not(any(target_os = "wasi", target_os = "redox")))]
pub fn tcsetpgrp(fd: libc::c_int, pgid: libc::pid_t) -> std::io::Result<()> {
    if unsafe { libc::tcsetpgrp(fd, pgid) } < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "redox"))]
#[allow(
    clippy::unnecessary_cast,
    reason = "libc priority argument types vary by target"
)]
fn libc_priority_args(
    which: libc::c_int,
    who: libc::c_int,
) -> (PriorityWhichType, PriorityWhoType) {
    (which as PriorityWhichType, who as PriorityWhoType)
}

#[cfg(not(target_os = "redox"))]
pub fn getpriority(which: libc::c_int, who: libc::c_int) -> std::io::Result<i32> {
    let (which, who) = libc_priority_args(which, who);
    crate::os::clear_errno();
    let retval = unsafe { libc::getpriority(which, who) };
    if crate::os::get_errno() != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(retval)
    }
}

#[cfg(not(target_os = "redox"))]
pub fn setpriority(
    which: libc::c_int,
    who: libc::c_int,
    priority: libc::c_int,
) -> std::io::Result<()> {
    let (which, who) = libc_priority_args(which, who);
    let retval = unsafe { libc::setpriority(which, who, priority) };
    if retval == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn waitpid(pid: libc::pid_t, status: &mut i32, opt: i32) -> std::io::Result<libc::pid_t> {
    let res = unsafe { libc::waitpid(pid, status, opt) };
    if res == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(res)
    }
}

/// `wait3(2)` is `wait4(-1, ...)`.
pub fn wait3(options: i32) -> std::io::Result<(libc::pid_t, i32, crate::resource::RUsage)> {
    wait4(-1, options)
}

/// `wait4(2)`. `rusage` is zeroed when `pid == 0` (WNOHANG, no child ready).
pub fn wait4(
    pid: libc::pid_t,
    options: i32,
) -> std::io::Result<(libc::pid_t, i32, crate::resource::RUsage)> {
    let mut status = 0;
    let mut ru = core::mem::MaybeUninit::<libc::rusage>::zeroed();
    let res = unsafe { libc::wait4(pid, &mut status, options, ru.as_mut_ptr()) };
    if res == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let ru = if res == 0 {
        unsafe { core::mem::zeroed() }
    } else {
        unsafe { ru.assume_init() }
    };
    Ok((res, status, ru.into()))
}

pub fn kill(pid: i32, sig: i32) -> std::io::Result<()> {
    let ret = unsafe { libc::kill(pid, sig) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `killpg(2)`: signal every process in a process group.
///
/// Not `kill(-pgid, sig)`: that spelling reads a negative pid, and `kill`
/// takes its argument from Python where a caller can already pass one, so the
/// two are not interchangeable at this layer.
pub fn killpg(pgid: i32, sig: i32) -> std::io::Result<()> {
    let ret = unsafe { libc::killpg(pgid, sig) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "wasi", target_os = "android")))]
pub fn setuid(uid: u32) -> std::io::Result<()> {
    nix::unistd::setuid(uid_from_raw(uid)).map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
pub fn seteuid(euid: u32) -> std::io::Result<()> {
    nix::unistd::seteuid(uid_from_raw(euid)).map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
pub fn setreuid(ruid: u32, euid: u32) -> std::io::Result<()> {
    let ret = unsafe { libc::setreuid(ruid as libc::uid_t, euid as libc::uid_t) };
    nix::Error::result(ret)
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "openbsd"
))]
pub fn setresuid(ruid: u32, euid: u32, suid: u32) -> std::io::Result<()> {
    let ret = unsafe {
        libc::setresuid(
            ruid as libc::uid_t,
            euid as libc::uid_t,
            suid as libc::uid_t,
        )
    };
    nix::Error::result(ret)
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "solaris", target_os = "illumos")))]
pub fn login_tty(fd: i32) -> std::io::Result<()> {
    let ret = unsafe { libc::login_tty(fd) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(any(target_os = "solaris", target_os = "illumos"))]
pub fn login_tty(fd: i32) -> std::io::Result<()> {
    if unsafe { libc::setsid() } < 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EPERM) {
            return Err(err);
        }
    }
    if unsafe { libc::ioctl(fd, libc::TIOCSCTTY, core::ptr::null::<libc::c_char>()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::dup2(fd, 0) } < 0
        || unsafe { libc::dup2(fd, 1) } < 0
        || unsafe { libc::dup2(fd, 2) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    if fd > 2 {
        let _ = unsafe { libc::close(fd) };
    }
    Ok(())
}

#[cfg(not(target_os = "redox"))]
pub fn openpty() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let pty = nix::pty::openpty(None, None).map_err(std::io::Error::from)?;
    set_inheritable(pty.master.as_fd(), false)?;
    set_inheritable(pty.slave.as_fd(), false)?;
    Ok((pty.master, pty.slave))
}

/// `forkpty(3)`. The child is a session leader with the slave as its
/// controlling terminal. The parent receives the master fd. The child may
/// see `master_fd == -1` (Apple's `forkpty`); that is returned as `-1`.
///
/// rustix has no `forkpty`. `nix::pty::forkpty` wraps the master in
/// `OwnedFd`, which panics on Apple's child `-1`, and its `Child` arm
/// drops the master fd the caller returns as the second item.
#[cfg(not(any(target_os = "redox", target_os = "wasi")))]
pub fn forkpty() -> std::io::Result<(pid_t, i32)> {
    let mut master_fd: libc::c_int = -1;
    let pid = unsafe {
        libc::forkpty(
            &mut master_fd,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        )
    };
    if pid < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if pid != 0 && master_fd >= 0 {
        let fd = unsafe { BorrowedFd::borrow_raw(master_fd) };
        set_inheritable(fd, false)?;
    }
    Ok((pid, master_fd))
}

pub fn ttyname(fd: BorrowedFd<'_>) -> std::io::Result<OsString> {
    nix::unistd::ttyname(fd)
        .map(std::path::PathBuf::into_os_string)
        .map_err(std::io::Error::from)
}

pub fn execv(path: &CStr, argv: &[&CStr]) -> std::io::Result<()> {
    match nix::unistd::execv(path, argv) {
        Ok(never) => match never {},
        Err(err) => Err(err.into()),
    }
}

pub fn execve(path: &CStr, argv: &[&CStr], env: &[&CStr]) -> std::io::Result<()> {
    match nix::unistd::execve(path, argv, env) {
        Ok(never) => match never {},
        Err(err) => Err(err.into()),
    }
}

#[cfg(any(target_os = "android", target_os = "linux", target_os = "openbsd"))]
pub fn getresuid() -> std::io::Result<(u32, u32, u32)> {
    let ret = nix::unistd::getresuid().map_err(std::io::Error::from)?;
    Ok((
        ret.real.as_raw(),
        ret.effective.as_raw(),
        ret.saved.as_raw(),
    ))
}

#[cfg(any(target_os = "android", target_os = "linux", target_os = "openbsd"))]
pub fn getresgid() -> std::io::Result<(u32, u32, u32)> {
    let ret = nix::unistd::getresgid().map_err(std::io::Error::from)?;
    Ok((
        ret.real.as_raw(),
        ret.effective.as_raw(),
        ret.saved.as_raw(),
    ))
}

#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "openbsd"))]
pub fn setresgid(rgid: u32, egid: u32, sgid: u32) -> std::io::Result<()> {
    let ret = unsafe {
        libc::setresgid(
            rgid as libc::gid_t,
            egid as libc::gid_t,
            sgid as libc::gid_t,
        )
    };
    nix::Error::result(ret)
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
pub fn setregid(rgid: u32, egid: u32) -> std::io::Result<()> {
    let ret = unsafe { libc::setregid(rgid as libc::gid_t, egid as libc::gid_t) };
    nix::Error::result(ret)
        .map(drop)
        .map_err(std::io::Error::from)
}

#[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "openbsd"))]
pub fn initgroups(user: &CStr, gid: u32) -> std::io::Result<()> {
    nix::unistd::initgroups(user, gid_from_raw(gid)).map_err(std::io::Error::from)
}

#[cfg(not(any(target_os = "ios", target_os = "macos", target_os = "redox")))]
pub fn setgroups_raw(groups: &[u32]) -> std::io::Result<()> {
    let gids = groups.iter().copied().map(gid_from_raw).collect::<Vec<_>>();
    nix::unistd::setgroups(&gids).map_err(std::io::Error::from)
}

pub fn dup_noninheritable(fd: BorrowedFd<'_>) -> std::io::Result<OwnedFd> {
    let fd = nix::unistd::dup(fd).map_err(std::io::Error::from)?;
    set_inheritable(fd.as_fd(), false)?;
    Ok(fd)
}

pub fn dup2(fd: BorrowedFd<'_>, fd2: OwnedFd, inheritable: bool) -> std::io::Result<OwnedFd> {
    let mut fd2 = core::mem::ManuallyDrop::new(fd2);
    nix::unistd::dup2(fd, &mut fd2).map_err(std::io::Error::from)?;
    let fd2 = core::mem::ManuallyDrop::into_inner(fd2);
    if !inheritable {
        set_inheritable(fd2.as_fd(), false)?;
    }
    Ok(fd2)
}

#[cfg(all(unix, not(target_os = "redox")))]
impl FdDirStream {
    pub fn from_fd(fd: BorrowedFd<'_>) -> std::io::Result<Self> {
        let new_fd = dup_fd(fd)?;
        let raw_fd = new_fd.into_raw_fd();
        let ptr = unsafe { libc::fdopendir(raw_fd) };
        match NonNull::new(ptr) {
            Some(ptr) => Ok(Self(ptr)),
            None => {
                unsafe { libc::close(raw_fd) };
                Err(std::io::Error::last_os_error())
            }
        }
    }

    pub fn next_entry(&mut self) -> std::io::Result<Option<RawDirEntry>> {
        loop {
            crate::os::clear_errno();
            let ptr = unsafe { libc::readdir(self.0.as_ptr()) };
            if ptr.is_null() {
                let err = crate::os::get_errno();
                return if err == 0 {
                    Ok(None)
                } else {
                    Err(std::io::Error::from_raw_os_error(err))
                };
            }

            let entry = unsafe { &*ptr };
            let name = unsafe { CStr::from_ptr(entry.d_name.as_ptr()) }.to_bytes();
            if name == b"." || name == b".." {
                continue;
            }
            #[cfg(target_os = "freebsd")]
            let ino = entry.d_fileno as u64;
            #[cfg(not(target_os = "freebsd"))]
            let ino = entry.d_ino as u64;

            return Ok(Some(RawDirEntry {
                name: name.to_vec(),
                d_type: (entry.d_type != libc::DT_UNKNOWN).then_some(entry.d_type),
                ino,
            }));
        }
    }
}

#[cfg(all(unix, not(target_os = "redox")))]
impl Drop for FdDirStream {
    fn drop(&mut self) {
        unsafe {
            libc::rewinddir(self.0.as_ptr());
            libc::closedir(self.0.as_ptr());
        }
    }
}

#[cfg(all(unix, not(target_os = "redox")))]
impl core::fmt::Debug for FdDirStream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("FdDirStream").field(&self.0).finish()
    }
}

#[cfg(all(unix, not(target_os = "redox")))]
unsafe impl Send for FdDirStream {}
#[cfg(all(unix, not(target_os = "redox")))]
unsafe impl Sync for FdDirStream {}

pub fn get_terminal_size(fd: libc::c_int) -> std::io::Result<(u16, u16)> {
    let mut w = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let ret = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut w) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok((w.ws_col, w.ws_row))
    }
}

#[cfg(target_os = "macos")]
pub fn full_fsync(fd: BorrowedFd<'_>) -> std::io::Result<()> {
    let ret = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_FULLFSYNC) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
pub fn madvise(addr: usize, len: usize, advice: i32) -> std::io::Result<()> {
    let ret = unsafe { libc::madvise(addr as *mut libc::c_void, len, advice) };
    if ret != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn pathconf(path: &CStr, name: i32) -> std::io::Result<Option<libc::c_long>> {
    crate::os::clear_errno();
    debug_assert_eq!(crate::os::get_errno(), 0);
    let raw = unsafe { libc::pathconf(path.as_ptr(), name) };
    if raw == -1 {
        if crate::os::get_errno() == 0 {
            Ok(None)
        } else {
            Err(std::io::Error::last_os_error())
        }
    } else {
        Ok(Some(raw))
    }
}

pub fn fpathconf(fd: i32, name: i32) -> std::io::Result<Option<libc::c_long>> {
    crate::os::clear_errno();
    debug_assert_eq!(crate::os::get_errno(), 0);
    let raw = unsafe { libc::fpathconf(fd, name) };
    if raw == -1 {
        if crate::os::get_errno() == 0 {
            Ok(None)
        } else {
            Err(std::io::Error::last_os_error())
        }
    } else {
        Ok(Some(raw))
    }
}

// Configuration-name additions from CPython's POSIX tables for glibc.
// _SC_MINSIGSTKSZ is a fixed glibc ABI value in <unistd.h>, not yet
// exported by the Rust libc crate.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub const GLIBC_SYSCONF_ADDITIONAL_NAMES: &[(&str, i32)] = &[
    ("SC_2_C_VERSION", libc::_SC_2_C_VERSION),
    ("SC_AVPHYS_PAGES", libc::_SC_AVPHYS_PAGES),
    ("SC_CHARCLASS_NAME_MAX", libc::_SC_CHARCLASS_NAME_MAX),
    ("SC_CHAR_BIT", libc::_SC_CHAR_BIT),
    ("SC_CHAR_MAX", libc::_SC_CHAR_MAX),
    ("SC_CHAR_MIN", libc::_SC_CHAR_MIN),
    ("SC_EQUIV_CLASS_MAX", libc::_SC_EQUIV_CLASS_MAX),
    ("SC_INT_MAX", libc::_SC_INT_MAX),
    ("SC_INT_MIN", libc::_SC_INT_MIN),
    ("SC_LONG_BIT", libc::_SC_LONG_BIT),
    ("SC_MB_LEN_MAX", libc::_SC_MB_LEN_MAX),
    ("SC_MINSIGSTKSZ", 249),
    ("SC_NL_ARGMAX", libc::_SC_NL_ARGMAX),
    ("SC_NL_LANGMAX", libc::_SC_NL_LANGMAX),
    ("SC_NL_MSGMAX", libc::_SC_NL_MSGMAX),
    ("SC_NL_NMAX", libc::_SC_NL_NMAX),
    ("SC_NL_SETMAX", libc::_SC_NL_SETMAX),
    ("SC_NL_TEXTMAX", libc::_SC_NL_TEXTMAX),
    ("SC_NZERO", libc::_SC_NZERO),
    ("SC_PII", libc::_SC_PII),
    ("SC_PII_INTERNET", libc::_SC_PII_INTERNET),
    ("SC_PII_INTERNET_DGRAM", libc::_SC_PII_INTERNET_DGRAM),
    ("SC_PII_INTERNET_STREAM", libc::_SC_PII_INTERNET_STREAM),
    ("SC_PII_OSI", libc::_SC_PII_OSI),
    ("SC_PII_OSI_CLTS", libc::_SC_PII_OSI_CLTS),
    ("SC_PII_OSI_COTS", libc::_SC_PII_OSI_COTS),
    ("SC_PII_OSI_M", libc::_SC_PII_OSI_M),
    ("SC_PII_SOCKET", libc::_SC_PII_SOCKET),
    ("SC_PII_XTI", libc::_SC_PII_XTI),
    ("SC_POLL", libc::_SC_POLL),
    ("SC_SCHAR_MAX", libc::_SC_SCHAR_MAX),
    ("SC_SCHAR_MIN", libc::_SC_SCHAR_MIN),
    ("SC_SELECT", libc::_SC_SELECT),
    ("SC_SHRT_MAX", libc::_SC_SHRT_MAX),
    ("SC_SHRT_MIN", libc::_SC_SHRT_MIN),
    ("SC_SSIZE_MAX", libc::_SC_SSIZE_MAX),
    ("SC_T_IOV_MAX", libc::_SC_T_IOV_MAX),
    ("SC_UCHAR_MAX", libc::_SC_UCHAR_MAX),
    ("SC_UINT_MAX", libc::_SC_UINT_MAX),
    ("SC_UIO_MAXIOV", libc::_SC_UIO_MAXIOV),
    ("SC_ULONG_MAX", libc::_SC_ULONG_MAX),
    ("SC_USHRT_MAX", libc::_SC_USHRT_MAX),
    ("SC_WORD_BIT", libc::_SC_WORD_BIT),
    ("SC_XOPEN_XPG2", libc::_SC_XOPEN_XPG2),
    ("SC_XOPEN_XPG3", libc::_SC_XOPEN_XPG3),
    ("SC_XOPEN_XPG4", libc::_SC_XOPEN_XPG4),
];

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub use libc::_PC_SOCK_MAXBUF;

// Glibc's <unistd.h> also defines legacy LFS and XBS5 names that the
// Rust libc crate does not bind.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub const CONFSTR_NAMES: &[(&str, i32)] = &[
    ("CS_GNU_LIBC_VERSION", libc::_CS_GNU_LIBC_VERSION),
    (
        "CS_GNU_LIBPTHREAD_VERSION",
        libc::_CS_GNU_LIBPTHREAD_VERSION,
    ),
    ("CS_LFS64_CFLAGS", 1004),
    ("CS_LFS64_LDFLAGS", 1005),
    ("CS_LFS64_LIBS", 1006),
    ("CS_LFS64_LINTFLAGS", 1007),
    ("CS_LFS_CFLAGS", 1000),
    ("CS_LFS_LDFLAGS", 1001),
    ("CS_LFS_LIBS", 1002),
    ("CS_LFS_LINTFLAGS", 1003),
    ("CS_PATH", libc::_CS_PATH),
    ("CS_XBS5_ILP32_OFF32_CFLAGS", 1100),
    ("CS_XBS5_ILP32_OFF32_LDFLAGS", 1101),
    ("CS_XBS5_ILP32_OFF32_LIBS", 1102),
    ("CS_XBS5_ILP32_OFF32_LINTFLAGS", 1103),
    ("CS_XBS5_ILP32_OFFBIG_CFLAGS", 1104),
    ("CS_XBS5_ILP32_OFFBIG_LDFLAGS", 1105),
    ("CS_XBS5_ILP32_OFFBIG_LIBS", 1106),
    ("CS_XBS5_ILP32_OFFBIG_LINTFLAGS", 1107),
    ("CS_XBS5_LP64_OFF64_CFLAGS", 1108),
    ("CS_XBS5_LP64_OFF64_LDFLAGS", 1109),
    ("CS_XBS5_LP64_OFF64_LIBS", 1110),
    ("CS_XBS5_LP64_OFF64_LINTFLAGS", 1111),
    ("CS_XBS5_LPBIG_OFFBIG_CFLAGS", 1112),
    ("CS_XBS5_LPBIG_OFFBIG_LDFLAGS", 1113),
    ("CS_XBS5_LPBIG_OFFBIG_LIBS", 1114),
    ("CS_XBS5_LPBIG_OFFBIG_LINTFLAGS", 1115),
];

/// `confstr` names from `<unistd.h>`. The `libc` crate does not bind `_CS_XBS5_*`.
#[cfg(target_os = "macos")]
pub const CONFSTR_NAMES: &[(&str, i32)] = &[
    ("CS_PATH", libc::_CS_PATH),
    ("CS_XBS5_ILP32_OFF32_CFLAGS", 20),
    ("CS_XBS5_ILP32_OFF32_LDFLAGS", 21),
    ("CS_XBS5_ILP32_OFF32_LIBS", 22),
    ("CS_XBS5_ILP32_OFF32_LINTFLAGS", 23),
    ("CS_XBS5_ILP32_OFFBIG_CFLAGS", 24),
    ("CS_XBS5_ILP32_OFFBIG_LDFLAGS", 25),
    ("CS_XBS5_ILP32_OFFBIG_LIBS", 26),
    ("CS_XBS5_ILP32_OFFBIG_LINTFLAGS", 27),
    ("CS_XBS5_LP64_OFF64_CFLAGS", 28),
    ("CS_XBS5_LP64_OFF64_LDFLAGS", 29),
    ("CS_XBS5_LP64_OFF64_LIBS", 30),
    ("CS_XBS5_LP64_OFF64_LINTFLAGS", 31),
    ("CS_XBS5_LPBIG_OFFBIG_CFLAGS", 32),
    ("CS_XBS5_LPBIG_OFFBIG_LDFLAGS", 33),
    ("CS_XBS5_LPBIG_OFFBIG_LIBS", 34),
    ("CS_XBS5_LPBIG_OFFBIG_LINTFLAGS", 35),
];

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
pub fn confstr(name: i32) -> std::io::Result<Option<CString>> {
    crate::os::clear_errno();
    let len = unsafe { libc::confstr(name, core::ptr::null_mut(), 0) };
    if len == 0 {
        // Without an error, the variable is known but has no value.
        return if crate::os::get_errno() == 0 {
            Ok(None)
        } else {
            Err(std::io::Error::last_os_error())
        };
    }
    let mut value = vec![0u8; len];
    if unsafe { libc::confstr(name, value.as_mut_ptr().cast(), len) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(CStr::from_bytes_until_nul(&value).ok().map(CStr::to_owned))
}

pub fn sysconf(name: i32) -> std::io::Result<libc::c_long> {
    crate::os::set_errno(0);
    let raw = unsafe { libc::sysconf(name) };
    if raw == -1 && crate::os::get_errno() != 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(raw)
    }
}

#[cfg(target_os = "linux")]
/// # Safety
///
/// `buf` must be valid for writes of `buflen` bytes.
pub unsafe fn getrandom(
    buf: *mut libc::c_void,
    buflen: usize,
    flags: u32,
) -> std::io::Result<usize> {
    let len = unsafe { libc::syscall(libc::SYS_getrandom, buf, buflen, flags as usize) as isize };
    if len < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(len as usize)
    }
}

pub fn wcoredump(status: i32) -> bool {
    libc::WCOREDUMP(status)
}

pub fn wifcontinued(status: i32) -> bool {
    libc::WIFCONTINUED(status)
}

pub fn wifstopped(status: i32) -> bool {
    libc::WIFSTOPPED(status)
}

pub fn wifsignaled(status: i32) -> bool {
    libc::WIFSIGNALED(status)
}

pub fn wifexited(status: i32) -> bool {
    libc::WIFEXITED(status)
}

pub fn wexitstatus(status: i32) -> i32 {
    libc::WEXITSTATUS(status)
}

pub fn wstopsig(status: i32) -> i32 {
    libc::WSTOPSIG(status)
}

pub fn wtermsig(status: i32) -> i32 {
    libc::WTERMSIG(status)
}

#[cfg(target_os = "linux")]
pub fn pidfd_open(pid: libc::pid_t, flags: u32) -> std::io::Result<OwnedFd> {
    // Like CPython, pass the signed PID through so the kernel can report
    // ENOSYS or a sandbox denial even for a nonpositive PID.
    // SAFETY: pidfd_open takes two scalar arguments and no pointers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, flags) };
    if fd == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        // SAFETY: a successful pidfd_open returns a new owned descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
    }
}

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "openbsd"
))]
pub fn getgrouplist(user: &CStr, gid: u32) -> std::io::Result<Vec<u32>> {
    nix::unistd::getgrouplist(user, gid_from_raw(gid))
        .map(|groups| groups.into_iter().map(|gid| gid.as_raw()).collect())
        .map_err(std::io::Error::from)
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub fn validate_posix_spawn_signal(sig: i32) -> bool {
    nix::sys::signal::Signal::try_from(sig).is_ok()
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub const fn supports_posix_spawn_setsid() -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "haiku",
        target_os = "solaris",
        target_os = "illumos",
        target_os = "hurd",
    ))
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn build_posix_spawn_file_actions(
    actions: &[PosixSpawnFileAction],
) -> std::io::Result<nix::spawn::PosixSpawnFileActions> {
    let mut file_actions =
        nix::spawn::PosixSpawnFileActions::init().map_err(std::io::Error::from)?;
    for action in actions {
        match action {
            PosixSpawnFileAction::Open {
                fd,
                path,
                oflag,
                mode,
            } => file_actions
                .add_open(
                    *fd,
                    path.as_c_str(),
                    nix::fcntl::OFlag::from_bits_retain(*oflag),
                    nix::sys::stat::Mode::from_bits_retain(*mode as libc::mode_t),
                )
                .map_err(std::io::Error::from)?,
            PosixSpawnFileAction::Close { fd } => {
                file_actions.add_close(*fd).map_err(std::io::Error::from)?
            }
            PosixSpawnFileAction::Dup2 { fd, newfd } => file_actions
                .add_dup2(*fd, *newfd)
                .map_err(std::io::Error::from)?,
        }
    }
    Ok(file_actions)
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn build_sigset(signals: &[i32]) -> nix::sys::signal::SigSet {
    let mut set = nix::sys::signal::SigSet::empty();
    for &sig in signals {
        let sig = nix::sys::signal::Signal::try_from(sig).expect("validated signal");
        set.add(sig);
    }
    set
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
fn build_posix_spawn_attrs(
    config: &PosixSpawnConfig<'_>,
) -> std::io::Result<nix::spawn::PosixSpawnAttr> {
    let mut attrp = nix::spawn::PosixSpawnAttr::init().map_err(std::io::Error::from)?;
    let mut flags = nix::spawn::PosixSpawnFlags::empty();

    if let Some(sigs) = config.setsigdef {
        let set = build_sigset(sigs);
        attrp.set_sigdefault(&set).map_err(std::io::Error::from)?;
        flags.insert(nix::spawn::PosixSpawnFlags::POSIX_SPAWN_SETSIGDEF);
    }

    if let Some(pgid) = config.setpgroup {
        attrp
            .set_pgroup(nix::unistd::Pid::from_raw(pgid))
            .map_err(std::io::Error::from)?;
        flags.insert(nix::spawn::PosixSpawnFlags::POSIX_SPAWN_SETPGROUP);
    }

    if config.resetids {
        flags.insert(nix::spawn::PosixSpawnFlags::POSIX_SPAWN_RESETIDS);
    }

    if config.setsid {
        #[cfg(any(
            target_os = "linux",
            target_os = "haiku",
            target_os = "solaris",
            target_os = "illumos",
            target_os = "hurd",
        ))]
        {
            #[allow(clippy::useless_conversion)]
            flags.insert(nix::spawn::PosixSpawnFlags::from_bits_retain(
                libc::POSIX_SPAWN_SETSID.into(),
            ));
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "haiku",
            target_os = "solaris",
            target_os = "illumos",
            target_os = "hurd",
        )))]
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "setsid parameter is not supported on this platform",
            ));
        }
    }

    if let Some(sigs) = config.setsigmask {
        let set = build_sigset(sigs);
        attrp.set_sigmask(&set).map_err(std::io::Error::from)?;
        flags.insert(nix::spawn::PosixSpawnFlags::POSIX_SPAWN_SETSIGMASK);
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "freebsd", target_os = "android"),
        not(target_env = "musl")
    ))]
    if let Some(scheduler) = &config.scheduler {
        // nix does not wrap these yet; the attr type is transparent over
        // posix_spawnattr_t.
        let attr_ptr = (&raw mut attrp).cast::<libc::posix_spawnattr_t>();
        if let Some(policy) = scheduler.policy {
            let err = unsafe { libc::posix_spawnattr_setschedpolicy(attr_ptr, policy) };
            if err != 0 {
                return Err(std::io::Error::from_raw_os_error(err));
            }
            flags.insert(nix::spawn::PosixSpawnFlags::from_bits_retain(
                libc::POSIX_SPAWN_SETSCHEDULER,
            ));
        }
        let err = unsafe { libc::posix_spawnattr_setschedparam(attr_ptr, &scheduler.param) };
        if err != 0 {
            return Err(std::io::Error::from_raw_os_error(err));
        }
        flags.insert(nix::spawn::PosixSpawnFlags::from_bits_retain(
            libc::POSIX_SPAWN_SETSCHEDPARAM,
        ));
    }

    if !flags.is_empty() {
        attrp.set_flags(flags).map_err(std::io::Error::from)?;
    }

    Ok(attrp)
}

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub fn posix_spawn(config: PosixSpawnConfig<'_>) -> std::io::Result<libc::pid_t> {
    let file_actions = build_posix_spawn_file_actions(config.file_actions)?;
    let attrp = build_posix_spawn_attrs(&config)?;
    let pid = if config.spawnp {
        nix::spawn::posix_spawnp(config.path, &file_actions, &attrp, config.args, config.env)
    } else {
        nix::spawn::posix_spawn(config.path, &file_actions, &attrp, config.args, config.env)
    }
    .map_err(std::io::Error::from)?;
    Ok(pid.into())
}

#[cfg(target_os = "linux")]
pub fn sendfile(
    out_fd: i32,
    in_fd: i32,
    offset: Option<&mut crate::crt_fd::Offset>,
    count: usize,
) -> std::io::Result<usize> {
    let offset = offset.map_or(core::ptr::null_mut(), |offset| offset as *mut _);
    // The syscall validates raw descriptor numbers; no Rust fd lifetime is claimed.
    let result = unsafe { libc::sendfile(out_fd, in_fd, offset, count) };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(result as usize)
    }
}

#[cfg(target_os = "linux")]
/// Send from the input descriptor's current position and update that position.
pub fn sendfile_no_offset(
    out_fd: BorrowedFd<'_>,
    in_fd: BorrowedFd<'_>,
    count: usize,
) -> std::io::Result<usize> {
    nix::sys::sendfile::sendfile(out_fd, in_fd, None, count).map_err(std::io::Error::from)
}

#[cfg(target_os = "macos")]
pub fn sendfile(
    in_fd: i32,
    out_fd: i32,
    offset: crate::crt_fd::Offset,
    written: &mut i64,
    headers: Option<&[&[u8]]>,
    trailers: Option<&[&[u8]]>,
    flags: i32,
) -> std::io::Result<()> {
    let header_count = headers.map_or(0, |buffers| buffers.len());
    let trailer_count = trailers.map_or(0, |buffers| buffers.len());
    let (Ok(header_count), Ok(trailer_count)) =
        (i32::try_from(header_count), i32::try_from(trailer_count))
    else {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    };
    let iovecs = |buffers: Option<&[&[u8]]>| {
        buffers
            .unwrap_or_default()
            .iter()
            .map(|buffer| libc::iovec {
                iov_base: buffer.as_ptr().cast_mut().cast(),
                iov_len: buffer.len(),
            })
            .collect::<Vec<_>>()
    };
    let mut headers = iovecs(headers);
    let mut trailers = iovecs(trailers);
    let mut hdtr = libc::sf_hdtr {
        headers: if headers.is_empty() {
            core::ptr::null_mut()
        } else {
            headers.as_mut_ptr()
        },
        hdr_cnt: header_count,
        trailers: if trailers.is_empty() {
            core::ptr::null_mut()
        } else {
            trailers.as_mut_ptr()
        },
        trl_cnt: trailer_count,
    };
    // The slices and both iovec arrays remain live for this synchronous call.
    let result = unsafe { libc::sendfile(in_fd, out_fd, offset, written, &mut hdtr, flags) };
    if result < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "netbsd"
))]
pub fn sched_getscheduler(pid: libc::pid_t) -> std::io::Result<i32> {
    let policy = unsafe { libc::sched_getscheduler(pid) };
    if policy == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(policy)
    }
}

#[cfg(all(
    not(target_env = "musl"),
    any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "netbsd"
    )
))]
pub fn sched_setscheduler(
    pid: i32,
    policy: i32,
    param: &libc::sched_param,
) -> std::io::Result<i32> {
    let ret = unsafe { libc::sched_setscheduler(pid, policy, param) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

#[cfg(any(
    target_os = "android",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "netbsd"
))]
pub fn sched_getparam(pid: libc::pid_t) -> std::io::Result<libc::sched_param> {
    let mut param = core::mem::MaybeUninit::uninit();
    let ret = unsafe { libc::sched_getparam(pid, param.as_mut_ptr()) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(unsafe { param.assume_init() })
    }
}

#[cfg(all(
    not(target_env = "musl"),
    any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "netbsd"
    )
))]
pub fn sched_setparam(pid: i32, param: &libc::sched_param) -> std::io::Result<i32> {
    let ret = unsafe { libc::sched_setparam(pid, param) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn exec_replace<T: AsRef<CStr>>(
    exec_list: &[T],
    argv: *const *const libc::c_char,
    envp: Option<*const *const libc::c_char>,
) -> nix::errno::Errno {
    let mut first_err = None;
    for exec in exec_list {
        if let Some(envp) = envp {
            unsafe { libc::execve(exec.as_ref().as_ptr(), argv, envp) };
        } else {
            unsafe { libc::execv(exec.as_ref().as_ptr(), argv) };
        }
        let e = nix::errno::Errno::last();
        if e != nix::errno::Errno::ENOENT && e != nix::errno::Errno::ENOTDIR && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    first_err.unwrap_or_else(nix::errno::Errno::last)
}

fn should_keep<Fd: AsRawFd>(above: i32, keep: &[Fd], fd: i32) -> bool {
    fd > above && keep.binary_search_by_key(&fd, AsRawFd::as_raw_fd).is_err()
}

#[cfg(not(target_os = "redox"))]
fn close_dir_fds<Fd: AsRawFd>(above: i32, keep: &[Fd]) -> nix::Result<()> {
    use nix::{dir::Dir, fcntl::OFlag};
    use std::os::fd::AsRawFd;

    #[cfg(any(
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_vendor = "apple",
    ))]
    let fd_dir_name = c"/dev/fd";

    #[cfg(any(target_os = "linux", target_os = "android"))]
    let fd_dir_name = c"/proc/self/fd";

    let mut dir = Dir::open(
        fd_dir_name,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY,
        nix::sys::stat::Mode::empty(),
    )?;
    let dirfd = dir.as_raw_fd();
    'outer: for e in dir.iter() {
        let e = e?;
        let mut parser = IntParser::default();
        for &c in e.file_name().to_bytes() {
            if parser.feed(c).is_err() {
                continue 'outer;
            }
        }
        let fd = parser.num;
        if fd != dirfd && should_keep(above, keep, fd) {
            let _ = nix::unistd::close(fd);
        }
    }
    Ok(())
}

#[cfg(target_os = "redox")]
fn close_filetable_fds<Fd: AsRawFd>(above: i32, keep: &[Fd]) -> nix::Result<()> {
    use nix::fcntl;

    let filetable = fcntl::open(
        c"/scheme/thisproc/current/filetable",
        fcntl::OFlag::O_RDONLY,
        nix::sys::stat::Mode::empty(),
    )?;
    let filetable_fd = filetable.as_fd().as_raw_fd();
    let mut buf = [0u8; 8192];
    let mut parser = IntParser::default();
    let mut has_digits = false;

    loop {
        let nread = nix::unistd::read(filetable.as_fd(), &mut buf)?;
        if nread == 0 {
            break;
        }

        for &byte in &buf[..nread] {
            if parser.feed(byte).is_ok() {
                has_digits = true;
                continue;
            }

            if has_digits {
                let fd = parser.num;
                if fd != filetable_fd && should_keep(above, keep, fd) {
                    let _ = nix::unistd::close(fd);
                }

                parser = IntParser::default();
                has_digits = false;
            }
        }
    }

    Ok(())
}

fn close_fds_brute_force<Fd: AsRawFd>(above: i32, keep: &[Fd]) {
    debug_assert!(
        keep.windows(2)
            .all(|fds| fds[0].as_raw_fd() <= fds[1].as_raw_fd()),
        "close_fds_brute_force requires `keep` to be sorted ascending"
    );

    let max_fd = nix::unistd::sysconf(nix::unistd::SysconfVar::OPEN_MAX)
        .ok()
        .flatten()
        .unwrap_or(256) as i32;

    let mut prev = above;
    for fd in keep
        .iter()
        .map(AsRawFd::as_raw_fd)
        .chain(core::iter::once(max_fd))
    {
        for candidate in prev + 1..fd {
            unsafe { libc::close(candidate) };
        }
        prev = fd;
    }
}

#[derive(Default)]
struct IntParser {
    num: i32,
}

struct NonDigit;

impl IntParser {
    fn feed(&mut self, c: u8) -> Result<(), NonDigit> {
        let digit = (c as char).to_digit(10).ok_or(NonDigit)?;
        self.num *= 10;
        self.num += digit as i32;
        Ok(())
    }
}

#[cfg(test)]
mod subprocess_raw_fd_tests {
    use super::*;

    fn pipe_above_stdio() -> (OwnedFd, OwnedFd) {
        let duplicate = |fd: OwnedFd, minimum| {
            let raw =
                nix::fcntl::fcntl(&fd, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(minimum)).unwrap();
            // SAFETY: F_DUPFD_CLOEXEC returned a fresh descriptor owned by this test.
            unsafe { OwnedFd::from_raw_fd(raw) }
        };
        let (reader, writer) = nix::unistd::pipe().unwrap();
        // pipe() orders endpoints by direction, not descriptor number. Allocate
        // the fixture above stderr and in the order required by the keep list.
        let reader = duplicate(reader, 3);
        let writer = duplicate(writer, reader.as_raw_fd() + 1);
        (reader, writer)
    }

    #[test]
    fn invalid_raw_descriptors_return_ebadf() {
        for err in [
            set_inheritable_raw(-1, true).unwrap_err(),
            write_fd_raw(-1, b"x").unwrap_err(),
            dup_raw(-1).unwrap_err(),
        ] {
            assert_eq!(err.raw_os_error(), Some(libc::EBADF));
        }
    }

    #[test]
    fn invalid_kept_descriptor_stops_before_child_setup() {
        // The first operation fails, before any close or stdio redirection.
        let err = setup_child_fds_raw(&[-1], -2, -1, -1, -1, -1, -1, -1, -1).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn raw_and_borrowed_keep_lists_select_the_same_descriptors() {
        let (reader, writer) = pipe_above_stdio();
        let raw = [reader.as_raw_fd(), writer.as_raw_fd()];
        assert!(raw[0] > 2 && raw[1] > raw[0]);
        let borrowed = [reader.as_fd(), writer.as_fd()];
        for candidate in [2, raw[0], raw[1], raw[1] + 1] {
            assert_eq!(
                should_keep(2, &raw, candidate),
                should_keep(2, &borrowed, candidate)
            );
        }
        assert!(!should_keep(2, &raw, raw[0]));
        assert!(should_keep(2, &raw, raw[1] + 1));
    }

    #[test]
    fn raw_helpers_preserve_pipe_ownership_and_flags() {
        let (reader, writer) = pipe_above_stdio();
        assert!(reader.as_raw_fd() > 2 && writer.as_raw_fd() > 2);
        let high = nix::fcntl::fcntl(&writer, nix::fcntl::FcntlArg::F_DUPFD_CLOEXEC(64)).unwrap();
        // SAFETY: F_DUPFD_CLOEXEC returned a fresh descriptor owned by this test.
        let high = unsafe { OwnedFd::from_raw_fd(high) };
        let fd = high.as_raw_fd();
        assert!(fd >= 64);
        let flags = || nix::fcntl::fcntl(&high, nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert_ne!(flags() & libc::FD_CLOEXEC, 0);
        set_inheritable_raw(fd, true).unwrap();
        assert_eq!(flags() & libc::FD_CLOEXEC, 0);
        set_inheritable(high.as_fd(), false).unwrap();
        assert_ne!(flags() & libc::FD_CLOEXEC, 0);
        assert_eq!(write_fd_raw(fd, b"x").unwrap(), 1);
        let mut buf = [0];
        assert_eq!(nix::unistd::read(&reader, &mut buf).unwrap(), 1);
        assert_eq!(buf, *b"x");
        let duplicate = dup_raw(fd).unwrap();
        assert_eq!(write_fd(duplicate.as_fd(), b"y").unwrap(), 1);
        assert_eq!(nix::unistd::read(&reader, &mut buf).unwrap(), 1);
        assert_eq!(buf, *b"y");
    }
}
