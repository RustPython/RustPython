use std::io;

#[cfg(unix)]
use std::os::fd::{AsRawFd, BorrowedFd};

#[cfg(not(target_os = "wasi"))]
use rustix::fs::{self, FlockOperation};

use crate::os::CheckLibcResult;

pub use libc::{F_GETFD, F_GETFL, F_SETFD, F_SETFL, FD_CLOEXEC};

#[cfg(any(
    target_os = "android",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "linux",
    target_os = "macos",
    target_os = "netbsd",
    target_os = "redox"
))]
pub use libc::{F_LOCK, F_TEST, F_TLOCK, F_ULOCK};

#[cfg(not(target_os = "wasi"))]
pub use libc::{
    F_DUPFD, F_DUPFD_CLOEXEC, F_GETLK, F_RDLCK, F_SETLK, F_SETLKW, F_UNLCK, F_WRLCK, LOCK_EX,
    LOCK_NB, LOCK_SH, LOCK_UN,
};

#[cfg(not(any(target_os = "wasi", target_os = "redox")))]
pub use libc::{F_GETOWN, F_SETOWN};

#[cfg(target_vendor = "apple")]
pub use libc::{F_FULLFSYNC, F_NOCACHE};

#[cfg(target_os = "freebsd")]
pub use libc::{F_DUP2FD, F_DUP2FD_CLOEXEC};

#[cfg(any(target_os = "android", target_os = "linux", target_vendor = "apple"))]
pub use libc::{F_OFD_GETLK, F_OFD_SETLK, F_OFD_SETLKW};

/// `FASYNC` is what `fcntl.h` calls the flag `O_ASYNC` stands for.
#[cfg(not(target_os = "wasi"))]
pub const FASYNC: libc::c_int = libc::O_ASYNC;

#[cfg(target_vendor = "apple")]
pub use libc::F_RDAHEAD;

/// The commands `fcntl.h` carries that libc does not name.
#[cfg(target_vendor = "apple")]
mod darwin_fcntl {
    pub const F_SETNOSIGPIPE: libc::c_int = 73;
    pub const F_GETNOSIGPIPE: libc::c_int = 74;
    pub const F_SETLEASE: libc::c_int = 106;
    pub const F_GETLEASE: libc::c_int = 107;
}

#[cfg(target_vendor = "apple")]
pub use darwin_fcntl::{F_GETLEASE, F_GETNOSIGPIPE, F_SETLEASE, F_SETNOSIGPIPE};

#[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
pub use libc::{
    F_ADD_SEALS, F_GET_SEALS, F_GETLEASE, F_GETPIPE_SZ, F_NOTIFY, F_SEAL_GROW, F_SEAL_SEAL,
    F_SEAL_SHRINK, F_SEAL_WRITE, F_SETLEASE, F_SETPIPE_SZ,
};

#[cfg(any(target_os = "dragonfly", target_os = "netbsd", target_vendor = "apple"))]
pub use libc::F_GETPATH;

#[cfg(target_os = "linux")]
pub use libc::{FICLONE, FICLONERANGE};

pub fn fcntl_int(fd: i32, cmd: i32, arg: i32) -> io::Result<i32> {
    unsafe { libc::fcntl(fd, cmd, arg) }.check_libc_neg()
}

pub fn validate_fd(fd: i32) -> io::Result<()> {
    fcntl_int(fd, libc::F_GETFD, 0).map(|_| ())
}

#[cfg(unix)]
pub fn get_inheritable(fd: BorrowedFd<'_>) -> io::Result<bool> {
    get_inheritable_raw(fd.as_raw_fd())
}

pub fn get_inheritable_raw(fd: libc::c_int) -> io::Result<bool> {
    let flags = fcntl_int(fd, F_GETFD, 0)?;
    Ok(flags & FD_CLOEXEC == 0)
}

/// Set inheritance without taking ownership or constructing a borrowed descriptor.
///
/// On WASI, wasi-libc supplies the same close-on-exec semantics as CPython:
/// descriptors report FD_CLOEXEC, and clearing it does not enable inheritance.
pub fn set_inheritable_raw(fd: libc::c_int, inheritable: bool) -> io::Result<()> {
    let flags = fcntl_int(fd, F_GETFD, 0)?;
    let new_flags = if inheritable {
        flags & !FD_CLOEXEC
    } else {
        flags | FD_CLOEXEC
    };
    if flags != new_flags {
        fcntl_int(fd, F_SETFD, new_flags)?;
    }
    Ok(())
}

#[cfg(unix)]
pub fn get_blocking(fd: BorrowedFd<'_>) -> io::Result<bool> {
    get_blocking_raw(fd.as_raw_fd())
}

pub fn get_blocking_raw(fd: libc::c_int) -> io::Result<bool> {
    let flags = fcntl_int(fd, F_GETFL, 0)?;
    Ok(flags & libc::O_NONBLOCK == 0)
}

#[cfg(unix)]
pub fn set_blocking(fd: BorrowedFd<'_>, blocking: bool) -> io::Result<()> {
    set_blocking_raw(fd.as_raw_fd(), blocking)
}

pub fn set_blocking_raw(fd: libc::c_int, blocking: bool) -> io::Result<()> {
    let flags = fcntl_int(fd, F_GETFL, 0)?;
    let new_flags = if blocking {
        flags & !libc::O_NONBLOCK
    } else {
        flags | libc::O_NONBLOCK
    };
    // CPython's WASI fcntl fallback issues F_SETFL even for an unchanged mode.
    // The runtime may permit reading the flags but reject updating them.
    if cfg!(target_os = "wasi") || flags != new_flags {
        fcntl_int(fd, F_SETFL, new_flags)?;
    }
    Ok(())
}

pub fn fcntl_with_bytes(fd: i32, cmd: i32, arg: &mut [u8]) -> io::Result<i32> {
    unsafe { libc::fcntl(fd, cmd, arg.as_mut_ptr()) }.check_libc_neg()
}

/// # Safety
///
/// `arg` must be a valid pointer for the `request` passed to `ioctl` and must
/// satisfy the platform ABI requirements for that request.
pub unsafe fn ioctl_ptr(
    fd: i32,
    request: libc::c_ulong,
    arg: *mut libc::c_void,
) -> io::Result<i32> {
    unsafe { libc::ioctl(fd, request as _, arg) }.check_libc_neg()
}

pub fn ioctl_int(fd: i32, request: libc::c_ulong, arg: i32) -> io::Result<i32> {
    unsafe { libc::ioctl(fd, request as _, arg) }.check_libc_neg()
}

#[cfg(not(target_os = "wasi"))]
pub fn flock(fd: &BorrowedFd<'_>, operation: i32) -> io::Result<()> {
    let operation = match operation {
        libc::LOCK_SH => FlockOperation::LockShared,
        libc::LOCK_EX => FlockOperation::LockExclusive,
        libc::LOCK_UN => FlockOperation::Unlock,
        f if f == (libc::LOCK_SH | libc::LOCK_NB) => FlockOperation::NonBlockingLockShared,
        f if f == (libc::LOCK_EX | libc::LOCK_NB) => FlockOperation::NonBlockingLockExclusive,
        f if f == (libc::LOCK_UN | libc::LOCK_NB) => FlockOperation::NonBlockingUnlock,
        _ => return Err(std::io::Error::from_raw_os_error(libc::EINVAL)),
    };

    fs::flock(fd, operation).map_err(Into::into)
}

#[cfg(not(target_os = "wasi"))]
pub enum LockfError {
    InvalidCmd,
    Overflow(String),
    Io(io::Error),
}

#[cfg(not(target_os = "wasi"))]
pub fn lockf_type(cmd: i32) -> Result<libc::c_int, LockfError> {
    let l_type = if cmd == libc::LOCK_UN {
        libc::F_UNLCK
    } else if (cmd & libc::LOCK_SH) != 0 {
        libc::F_RDLCK
    } else if (cmd & libc::LOCK_EX) != 0 {
        libc::F_WRLCK
    } else {
        return Err(LockfError::InvalidCmd);
    };

    // Lock constants are c_short on BSD-family targets and c_int on Linux.
    #[allow(clippy::unnecessary_cast)]
    Ok(l_type as libc::c_int)
}

#[cfg(not(target_os = "wasi"))]
pub fn lockf(fd: i32, cmd: i32, len: i64, start: i64, whence: i32) -> Result<i32, LockfError> {
    fn convert_field<T, U>(value: T) -> Result<U, LockfError>
    where
        T: TryInto<U>,
        T::Error: core::fmt::Display,
    {
        value
            .try_into()
            .map_err(|err| LockfError::Overflow(err.to_string()))
    }

    let l_type = lockf_type(cmd)?;

    let lock = libc::flock {
        l_type: convert_field(l_type)?,
        l_whence: whence as _,
        l_start: convert_field(start)?,
        l_len: convert_field(len)?,
        ..unsafe { core::mem::zeroed() }
    };

    unsafe {
        libc::fcntl(
            fd,
            if (cmd & libc::LOCK_NB) != 0 {
                libc::F_SETLK
            } else {
                libc::F_SETLKW
            },
            &lock,
        )
    }
    .check_libc_neg()
    .map_err(LockfError::Io)
}
