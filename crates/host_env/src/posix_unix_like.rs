//! Common POSIX implementations across Unix-likes.

#[cfg(any(
    target_os = "macos",
    target_os = "wasi",
    all(target_os = "linux", target_env = "gnu")
))]
use alloc::ffi::CString;
use core::ffi::CStr;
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

mod directory {
    use core::ptr::NonNull;
    #[derive(Clone, Debug)]
    pub struct RawDirEntry {
        pub name: Vec<u8>,
        pub d_type: Option<u8>,
        pub ino: u64,
    }

    pub struct FdDirStream(NonNull<libc::DIR>);

    #[cfg(not(target_os = "redox"))]
    impl FdDirStream {
        #[cfg(unix)]
        pub fn from_fd(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<Self> {
            use std::os::fd::IntoRawFd;
            let new_fd = crate::posix::dup_fd(fd)?;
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

        #[cfg(target_os = "wasi")]
        pub fn from_path(path: &core::ffi::CStr) -> std::io::Result<Self> {
            let ptr = unsafe { libc::opendir(path.as_ptr()) };
            NonNull::new(ptr)
                .map(Self)
                .ok_or_else(std::io::Error::last_os_error)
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

                // SAFETY: readdir returned a live NUL-terminated name. On WASI
                // d_name is a flexible array member; use the raw field address
                // instead of borrowing the zero-length Rust array.
                let name =
                    unsafe { core::ffi::CStr::from_ptr(core::ptr::addr_of!((*ptr).d_name).cast()) }
                        .to_bytes();
                let d_type = unsafe { (*ptr).d_type };
                if name == b"." || name == b".." {
                    continue;
                }
                #[cfg(target_os = "freebsd")]
                let ino = unsafe { (*ptr).d_fileno } as u64;
                #[cfg(not(target_os = "freebsd"))]
                let ino = unsafe { (*ptr).d_ino } as u64;

                return Ok(Some(RawDirEntry {
                    name: name.to_vec(),
                    d_type: (d_type != libc::DT_UNKNOWN).then_some(d_type),
                    ino,
                }));
            }
        }
    }

    #[cfg(not(target_os = "redox"))]
    impl Drop for FdDirStream {
        fn drop(&mut self) {
            unsafe {
                // fdopendir's duplicated descriptor shares the original offset.
                #[cfg(unix)]
                libc::rewinddir(self.0.as_ptr());
                libc::closedir(self.0.as_ptr());
            }
        }
    }

    #[cfg(not(target_os = "redox"))]
    impl core::fmt::Debug for FdDirStream {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_tuple("FdDirStream").field(&self.0).finish()
        }
    }

    #[cfg(not(target_os = "redox"))]
    unsafe impl Send for FdDirStream {}
    #[cfg(not(target_os = "redox"))]
    unsafe impl Sync for FdDirStream {}
}

pub use directory::{FdDirStream, RawDirEntry};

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

#[cfg(any(
    target_os = "macos",
    target_os = "wasi",
    all(target_os = "linux", target_env = "gnu")
))]
pub fn confstr(name: i32) -> std::io::Result<Option<CString>> {
    #[cfg(not(target_os = "wasi"))]
    use libc::confstr as libc_confstr;
    // wasi-libc exposes confstr in unistd.h, but the Rust libc binding does not.
    #[cfg(target_os = "wasi")]
    unsafe extern "C" {
        #[link_name = "confstr"]
        fn libc_confstr(name: libc::c_int, buf: *mut libc::c_char, len: usize) -> usize;
    }

    crate::os::clear_errno();
    let len = unsafe { libc_confstr(name, core::ptr::null_mut(), 0) };
    if len == 0 {
        // Without an error, the variable is known but has no value.
        return if crate::os::get_errno() == 0 {
            Ok(None)
        } else {
            Err(std::io::Error::last_os_error())
        };
    }
    let mut value = vec![0u8; len];
    if unsafe { libc_confstr(name, value.as_mut_ptr().cast(), len) } == 0 {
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

pub fn sched_yield() -> std::io::Result<()> {
    use crate::os::CheckLibcResult;
    unsafe { libc::sched_yield() }.check_libc_neg().map(drop)
}
