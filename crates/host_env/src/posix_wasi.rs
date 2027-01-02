use core::ffi::CStr;
use std::io;

pub use super::posix_unix_like::*;
use crate::os::CheckLibcResult;
pub use libc::{
    POSIX_FADV_DONTNEED, POSIX_FADV_NOREUSE, POSIX_FADV_NORMAL, POSIX_FADV_RANDOM,
    POSIX_FADV_SEQUENTIAL, POSIX_FADV_WILLNEED,
};

pub fn stat_fd(fd: crate::crt_fd::Borrowed<'_>) -> io::Result<crate::fileutils::StatStruct> {
    crate::fileutils::fstat(fd)
}

pub fn check_access_raw(
    dir_fd: Option<i32>,
    path: &CStr,
    mode: libc::c_int,
    effective_ids: bool,
    follow_symlinks: bool,
) -> bool {
    // Keep the descriptor raw: libc reports inaccessible or invalid paths and
    // descriptors in the same way, and os.access returns false for all of them.
    let result = unsafe {
        if dir_fd.is_none() && !effective_ids && follow_symlinks {
            libc::access(path.as_ptr(), mode)
        } else {
            let flags = if effective_ids { libc::AT_EACCESS } else { 0 }
                | if follow_symlinks {
                    0
                } else {
                    libc::AT_SYMLINK_NOFOLLOW
                };
            libc::faccessat(dir_fd.unwrap_or(libc::AT_FDCWD), path.as_ptr(), mode, flags)
        }
    };
    result == 0
}

/// Return the system identity exposed by wasi-libc.
pub fn uname_info() -> io::Result<UnameInfo> {
    // wasi-libc sys/utsname.h defines six fixed-size char arrays. The Rust
    // libc bindings for WASI do not expose uname or its result type.
    #[repr(C)]
    struct UtsName {
        sysname: [u8; 65],
        nodename: [u8; 65],
        release: [u8; 65],
        version: [u8; 65],
        machine: [u8; 65],
        domainname: [u8; 65],
    }

    unsafe extern "C" {
        fn uname(info: *mut UtsName) -> libc::c_int;
    }

    fn decode(field: &[u8]) -> io::Result<String> {
        CStr::from_bytes_until_nul(field)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?
            .to_str()
            .map(str::to_owned)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    let mut info = UtsName {
        sysname: [0; 65],
        nodename: [0; 65],
        release: [0; 65],
        version: [0; 65],
        machine: [0; 65],
        domainname: [0; 65],
    };
    // SAFETY: info has the layout of wasi-libc's struct utsname and is writable.
    unsafe { uname(&mut info) }.check_libc_neg()?;
    Ok(UnameInfo {
        sysname: decode(&info.sysname)?,
        nodename: decode(&info.nodename)?,
        release: decode(&info.release)?,
        version: decode(&info.version)?,
        machine: decode(&info.machine)?,
    })
}

pub fn symlinkat(src: &CStr, dir_fd: std::os::fd::BorrowedFd<'_>, dst: &CStr) -> io::Result<()> {
    rustix::fs::symlinkat(src, dir_fd, dst).map_err(Into::into)
}
