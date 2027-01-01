//! Common POSIX implementations across Unix-likes.

use std::{io, path::Path};

use rustix::{
    fd::AsFd,
    fs::{self, Access, AtFlags},
};

pub use rustix::fs::RawMode;

use crate::{crt_fd, fileutils::StatStruct};

pub struct UnameInfo {
    pub sysname: String,
    pub nodename: String,
    pub release: String,
    pub version: String,
    pub machine: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessError {
    InvalidMode,
    Os(i32),
}

impl From<io::Error> for AccessError {
    fn from(value: io::Error) -> Self {
        Self::Os(value.raw_os_error().unwrap_or(0))
    }
}

/// https://www.man7.org/linux/man-pages/man2/faccessat.2.html
#[cfg(not(any(target_os = "espidf", target_os = "horizon", target_os = "vita")))]
pub fn check_access(
    dir_fd: Option<crt_fd::Borrowed<'_>>,
    path: impl AsRef<Path>,
    access: libc::c_int,
    #[cfg_attr(target_os = "android", expect(unused))] effective_ids: bool,
    follow_symlinks: bool,
) -> bool {
    let dir_fd = dir_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    let access = Access::from_bits_retain(access as _);

    #[cfg(not(target_os = "android"))]
    let flags = if effective_ids {
        AtFlags::EACCESS
    } else {
        AtFlags::empty()
    };
    #[cfg(target_os = "android")]
    let flags = AtFlags::empty();
    let flags = flags.union(if !follow_symlinks {
        AtFlags::SYMLINK_NOFOLLOW
    } else {
        AtFlags::empty()
    });

    // CPython returns false for all error codes.
    fs::accessat(dir_fd, path.as_ref(), access, flags).is_ok()
}

/// https://pubs.opengroup.org/onlinepubs/9799919799/functions/mkdir.html
pub fn make_dir(
    dir_fd: Option<crt_fd::Borrowed<'_>>,
    path: impl AsRef<Path>,
    mode: fs::RawMode,
) -> io::Result<()> {
    let dir_fd = dir_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    fs::mkdirat(dir_fd, path.as_ref(), mode.into()).map_err(Into::into)
}

/// https://pubs.opengroup.org/onlinepubs/9799919799/functions/rename.html
pub fn rename(
    from: impl AsRef<Path>,
    from_fd: Option<crt_fd::Borrowed<'_>>,
    to: impl AsRef<Path>,
    to_fd: Option<crt_fd::Borrowed<'_>>,
) -> io::Result<()> {
    let from = from.as_ref();
    let from_fd = from_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    let to = to.as_ref();
    let to_fd = to_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    fs::renameat(from_fd, from, to_fd, to).map_err(Into::into)
}

/// https://docs.python.org/3/library/os.html#os.replace
///
/// Atomically replace `to` with `from`.
/// POSIX's rename already atomically replaces targets, so this function just forwards to [`rename`].
#[inline]
pub fn replace(
    from: impl AsRef<Path>,
    from_fd: Option<crt_fd::Borrowed<'_>>,
    to: impl AsRef<Path>,
    to_fd: Option<crt_fd::Borrowed<'_>>,
) -> io::Result<()> {
    rename(from, from_fd, to, to_fd)
}

pub fn remove_dir_at(
    dir_fd: Option<crt_fd::Borrowed<'_>>,
    path: impl AsRef<Path>,
) -> io::Result<()> {
    let dir_fd = dir_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    fs::unlinkat(dir_fd, path.as_ref(), AtFlags::REMOVEDIR).map_err(Into::into)
}

pub fn stat_path(
    path: impl AsRef<Path>,
    dir_fd: Option<crt_fd::Borrowed<'_>>,
    follow_symlinks: bool,
) -> io::Result<Option<StatStruct>> {
    let flags = if follow_symlinks {
        AtFlags::empty()
    } else {
        AtFlags::SYMLINK_NOFOLLOW
    };
    let dir_fd = dir_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    fs::statat(dir_fd, path.as_ref(), flags)
        .map(Option::Some)
        .map_err(Into::into)
}

pub fn unlinkat(dir_fd: Option<crt_fd::Borrowed<'_>>, path: impl AsRef<Path>) -> io::Result<()> {
    let dir_fd = dir_fd.as_ref().map_or(fs::CWD, AsFd::as_fd);
    fs::unlinkat(dir_fd, path.as_ref(), AtFlags::empty()).map_err(Into::into)
}

// POSIX file advice and allocation return an error number directly, unlike
// ordinary syscalls. Retain CPython's errno fallback for a -1 return.
#[cfg(any(target_os = "linux", target_os = "wasi"))]
fn posix_file_result(result: libc::c_int) -> io::Result<()> {
    match result {
        0 => Ok(()),
        -1 => Err(io::Error::last_os_error()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

#[cfg(any(target_os = "linux", target_os = "wasi"))]
pub fn posix_fadvise(
    fd: libc::c_int,
    offset: libc::off_t,
    length: libc::off_t,
    advice: libc::c_int,
) -> io::Result<()> {
    posix_file_result(unsafe { libc::posix_fadvise(fd, offset, length, advice) })
}

#[cfg(target_os = "linux")]
pub fn posix_fallocate(
    fd: libc::c_int,
    offset: libc::off_t,
    length: libc::off_t,
) -> io::Result<()> {
    posix_file_result(unsafe { libc::posix_fallocate(fd, offset, length) })
}

pub fn pread(fd: i32, buf: &mut [u8], offset: libc::off_t) -> std::io::Result<usize> {
    let ret = unsafe { libc::pread(fd, buf.as_mut_ptr().cast(), buf.len(), offset) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

pub fn pwrite(fd: i32, buf: &[u8], offset: libc::off_t) -> std::io::Result<usize> {
    let ret = unsafe { libc::pwrite(fd, buf.as_ptr().cast(), buf.len(), offset) };
    if ret == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(ret as usize)
    }
}

#[cfg(not(target_os = "redox"))]
const fn timespec(time: crate::os::FileTime) -> libc::timespec {
    libc::timespec {
        tv_sec: time.seconds,
        tv_nsec: time.nanoseconds as _,
    }
}

#[cfg(not(target_os = "redox"))]
pub fn set_file_times(
    fd: i32,
    access: crate::os::FileTime,
    modified: crate::os::FileTime,
) -> std::io::Result<()> {
    let times = [timespec(access), timespec(modified)];
    let ret = unsafe { libc::futimens(fd, times.as_ptr()) };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(target_os = "redox"))]
pub fn set_file_times_at(
    dir_fd: i32,
    path: &core::ffi::CStr,
    access: crate::os::FileTime,
    modified: crate::os::FileTime,
    follow_symlinks: bool,
) -> std::io::Result<()> {
    let times = [timespec(access), timespec(modified)];
    let ret = unsafe {
        libc::utimensat(
            dir_fd,
            path.as_ptr(),
            times.as_ptr(),
            if follow_symlinks {
                0
            } else {
                libc::AT_SYMLINK_NOFOLLOW
            },
        )
    };
    if ret < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}
