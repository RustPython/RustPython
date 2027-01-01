use core::ffi::CStr;
use std::io;

pub use super::posix_unix_like::*;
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
