// spell-checker:disable

pub(crate) use module::module_def;

pub use rustpython_host_env::posix::set_inheritable;
#[cfg(target_os = "linux")]
mod xattr;

#[pymodule(name = "posix", with(
    super::os::_os,
    super::posix_unix_like::_posix_unix_like,
    #[cfg(target_os = "linux")]
    xattr::_xattr,
    #[cfg(any(
        target_os = "linux",
        target_os = "netbsd",
        target_os = "freebsd",
        target_os = "android"
    ))]
    posix_sched
))]
pub mod module {
    use crate::{
        AsObject, Py, PyObjectRef, PyResult, VirtualMachine,
        builtins::{PyBytesRef, PyDictRef, PyListRef, PyModule, PyStr, PyTuple, PyTupleRef},
        convert::{IntoPyException, ToPyObject, TryFromObject},
        exceptions::{OSErrorBuilder, ToOSErrorBuilder},
        function::{ArgBytesLike, ArgCInt, ArgIntoBool, ArgMapping, Either, OptionalArg, PySsize},
        ospath::{OsPath, OsPathOrFd, PathConverter},
        stdlib::_io::Fildes,
        stdlib::os::{
            _os, AccessArgs, DirFd, SupportFunc, SymlinkArgs, fs_metadata, warn_if_bool_fd,
        },
    };
    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "openbsd"
    ))]
    use crate::{builtins::PyUtf8StrRef, utils::ToCString};
    use alloc::ffi::CString;
    use core::ffi::CStr;
    use rustpython_host_env::os::{AT_FDCWD, ffi::OsStringExt};
    use rustpython_host_env::posix as host_posix;
    use std::{
        fs, io,
        os::fd::{AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd},
    };
    use strum::IntoEnumIterator;
    use strum_macros::{EnumIter, EnumString};

    #[cfg(target_os = "linux")]
    #[pyattr]
    use rustpython_host_env::posix::PIDFD_NONBLOCK;

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[pyattr]
    use rustpython_host_env::posix::NODEV;

    #[cfg(target_os = "macos")]
    #[pyattr]
    use rustpython_host_env::posix::{
        COPYFILE_DATA as _COPYFILE_DATA, PRIO_DARWIN_BG, PRIO_DARWIN_NONUI, PRIO_DARWIN_PROCESS,
        PRIO_DARWIN_THREAD,
    };

    #[cfg(target_os = "macos")]
    #[pyattr]
    use rustpython_host_env::os::{O_EVTONLY, O_NOFOLLOW_ANY};

    #[cfg(target_os = "freebsd")]
    #[pyattr]
    use rustpython_host_env::posix::{SF_MNOWAIT, SF_NOCACHE, SF_NODISKIO, SF_SYNC};

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[pyattr]
    use rustpython_host_env::posix::{
        CLONE_FILES, CLONE_FS, CLONE_NEWCGROUP, CLONE_NEWIPC, CLONE_NEWNET, CLONE_NEWNS,
        CLONE_NEWPID, CLONE_NEWUSER, CLONE_NEWUTS, CLONE_SIGHAND, CLONE_SYSVSEM, CLONE_THREAD,
        CLONE_VM, MFD_HUGE_SHIFT, P_PIDFD, SCHED_BATCH, SCHED_DEADLINE, SCHED_IDLE, SCHED_NORMAL,
        SCHED_RESET_ON_FORK, SPLICE_F_MORE, SPLICE_F_MOVE, SPLICE_F_NONBLOCK,
    };

    #[cfg(any(target_os = "android", target_os = "linux"))]
    #[pyattr]
    use rustpython_host_env::os::{O_NOATIME, O_TMPFILE};

    #[cfg(any(target_os = "macos", target_os = "redox"))]
    #[pyattr]
    use rustpython_host_env::os::O_SYMLINK;

    #[cfg(any(target_os = "android", target_os = "redox", unix))]
    #[pyattr]
    use rustpython_host_env::posix::{PRIO_PGRP, PRIO_PROCESS, PRIO_USER};

    #[cfg(any(target_os = "android", target_os = "redox", unix))]
    #[pyattr]
    use rustpython_host_env::os::O_NOFOLLOW;

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "netbsd"))]
    #[pyattr]
    use rustpython_host_env::posix::{XATTR_CREATE, XATTR_REPLACE};

    #[cfg(any(target_os = "android", target_os = "linux", target_os = "netbsd"))]
    #[pyattr]
    use rustpython_host_env::os::O_RSYNC;

    #[cfg(any(target_os = "android", target_os = "freebsd", target_os = "linux"))]
    #[pyattr]
    use rustpython_host_env::posix::{
        MFD_ALLOW_SEALING, MFD_CLOEXEC, MFD_HUGE_MASK, MFD_HUGETLB, POSIX_FADV_DONTNEED,
        POSIX_FADV_NOREUSE, POSIX_FADV_NORMAL, POSIX_FADV_RANDOM, POSIX_FADV_SEQUENTIAL,
        POSIX_FADV_WILLNEED,
    };

    #[cfg(any(target_os = "android", target_os = "linux", target_os = "redox", unix))]
    #[pyattr]
    use rustpython_host_env::posix::{RTLD_LAZY, RTLD_NOW, WNOHANG};

    #[cfg(any(target_os = "android", target_os = "macos", target_os = "redox", unix))]
    #[pyattr]
    use rustpython_host_env::posix::RTLD_GLOBAL;

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "redox"
    ))]
    #[pyattr]
    use rustpython_host_env::os::O_PATH;

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::posix::{
        EFD_CLOEXEC, EFD_NONBLOCK, EFD_SEMAPHORE, TFD_CLOEXEC, TFD_NONBLOCK, TFD_TIMER_ABSTIME,
        TFD_TIMER_CANCEL_ON_SET,
    };

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "linux",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::posix::{GRND_NONBLOCK, GRND_RANDOM};

    #[cfg(any(
        target_os = "android",
        target_os = "linux",
        target_os = "macos",
        target_os = "redox",
        unix
    ))]
    #[pyattr]
    use rustpython_host_env::os::{F_OK, R_OK, W_OK, X_OK};

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "redox",
        unix
    ))]
    #[pyattr]
    use rustpython_host_env::os::O_NONBLOCK;

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::os::O_DSYNC;

    #[cfg(any(
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::posix::SCHED_OTHER;

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos"
    ))]
    #[pyattr]
    use rustpython_host_env::posix::{RTLD_NODELETE, SEEK_DATA, SEEK_HOLE};

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::os::O_DIRECT;

    #[cfg(any(
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "redox"
    ))]
    #[pyattr]
    use rustpython_host_env::os::{O_EXLOCK, O_FSYNC, O_SHLOCK};

    #[cfg(any(
        target_os = "android",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "redox",
        unix
    ))]
    #[pyattr]
    use rustpython_host_env::posix::RTLD_LOCAL;

    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "netbsd",
        target_os = "redox",
        unix
    ))]
    #[pyattr]
    use rustpython_host_env::posix::WUNTRACED;

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::posix::{
        CLD_CONTINUED, CLD_DUMPED, CLD_EXITED, CLD_KILLED, CLD_STOPPED, CLD_TRAPPED, P_ALL, P_PGID,
        P_PID, SCHED_FIFO, SCHED_RR,
    };

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd"
    ))]
    #[pyattr]
    use rustpython_host_env::os::O_SYNC;

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "redox",
        unix
    ))]
    #[pyattr]
    use rustpython_host_env::os::O_DIRECTORY;

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "redox"
    ))]
    #[pyattr]
    use rustpython_host_env::fcntl::{F_LOCK, F_TEST, F_TLOCK, F_ULOCK};
    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "redox"
    ))]
    #[pyattr]
    use rustpython_host_env::posix::{RTLD_NOLOAD, WEXITED, WNOWAIT, WSTOPPED};

    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "macos",
        target_os = "netbsd",
        target_os = "redox"
    ))]
    #[pyattr]
    use rustpython_host_env::os::{O_ASYNC, O_NDELAY, O_NOCTTY};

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
    #[pyattr]
    use rustpython_host_env::posix::WCONTINUED;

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
    #[pyattr]
    use rustpython_host_env::os::O_CLOEXEC;

    #[pyattr]
    use rustpython_host_env::posix::{
        EX_CANTCREAT, EX_CONFIG, EX_DATAERR, EX_IOERR, EX_NOHOST, EX_NOINPUT, EX_NOPERM, EX_NOUSER,
        EX_OK, EX_OSERR, EX_OSFILE, EX_PROTOCOL, EX_SOFTWARE, EX_TEMPFAIL, EX_UNAVAILABLE,
        EX_USAGE,
    };

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[pyattr]
    const POSIX_SPAWN_OPEN: i32 = PosixSpawnFileActionIdentifier::Open as i32;

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[pyattr]
    const POSIX_SPAWN_CLOSE: i32 = PosixSpawnFileActionIdentifier::Close as i32;

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[pyattr]
    const POSIX_SPAWN_DUP2: i32 = PosixSpawnFileActionIdentifier::Dup2 as i32;

    impl TryFromObject for BorrowedFd<'_> {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            crate::stdlib::os::warn_if_bool_fd(&obj, vm)?;
            let fd = i32::try_from_object(vm, obj)?;
            if fd == -1 {
                return Err(io::Error::from_raw_os_error(libc::EBADF).into_pyexception(vm));
            }
            // SAFETY: none, really. but, python's os api of passing around file descriptors
            //         everywhere isn't really io-safe anyway, so, this is passed to the user.
            Ok(unsafe { BorrowedFd::borrow_raw(fd) })
        }
    }

    impl TryFromObject for OwnedFd {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            let fd = i32::try_from_object(vm, obj)?;
            if fd == -1 {
                return Err(io::Error::from_raw_os_error(libc::EBADF).into_pyexception(vm));
            }
            // SAFETY: none, really. but, python's os api of passing around file descriptors
            //         everywhere isn't really io-safe anyway, so, this is passed to the user.
            Ok(unsafe { Self::from_raw_fd(fd) })
        }
    }

    impl ToPyObject for OwnedFd {
        fn to_pyobject(self, vm: &VirtualMachine) -> PyObjectRef {
            self.into_raw_fd().to_pyobject(vm)
        }
    }

    #[pyfunction]
    fn getgroups(vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        let group_ids =
            rustpython_host_env::posix::getgroups().map_err(|e| e.into_pyexception(vm))?;
        Ok(group_ids
            .into_iter()
            .map(|gid| vm.ctx.new_int(gid).into())
            .collect())
    }

    #[allow(clippy::unnecessary_wraps)]
    #[pyfunction]
    pub(super) fn access(
        args: AccessArgs<'_>,
        #[allow(unused_variables)] vm: &VirtualMachine,
    ) -> PyResult<bool> {
        #[cfg(any(
            target_os = "android",
            target_os = "espidf",
            target_os = "horizon",
            target_os = "vita",
        ))]
        if args.effective_ids.into_bool() {
            return Err(
                vm.new_not_implemented_error("access: effective_ids unavailable on this platform")
            );
        }
        #[cfg(any(target_os = "espidf", target_os = "horizon", target_os = "vita",))]
        if !args.follow_symlinks.into_bool() {
            return Err(vm.new_not_implemented_error(
                "access: follow_symlinks unavailable on this platform",
            ));
        }

        #[cfg(all(
            unix,
            not(any(
                target_os = "android",
                target_os = "espidf",
                target_os = "horizon",
                target_os = "vita",
            )),
        ))]
        let dir_fd = args.dir_fd.get_opt();
        #[cfg(not(all(
            unix,
            not(any(
                target_os = "android",
                target_os = "espidf",
                target_os = "horizon",
                target_os = "vita",
            )),
        )))]
        let dir_fd = None;

        Ok(rustpython_host_env::posix::check_access(
            dir_fd,
            args.path.0.as_ref(),
            args.mode.into_primitive(),
            args.effective_ids.into_bool(),
            args.follow_symlinks.into_bool(),
        ))
    }

    #[pyfunction]
    fn _create_environ(vm: &VirtualMachine) -> PyDictRef {
        let environ = vm.ctx.new_dict();
        for (key, value) in crate::host_env::os::vars_os() {
            let key: PyObjectRef = vm.ctx.new_bytes(key.into_vec()).into();
            let value: PyObjectRef = vm.ctx.new_bytes(value.into_vec()).into();
            environ.set_item(&*key, value, vm).unwrap();
        }
        environ
    }

    #[pyfunction]
    pub(super) fn symlink(args: SymlinkArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        if args.src.path.len() >= libc::PATH_MAX as usize
            || args.dst.path.len() >= libc::PATH_MAX as usize
        {
            return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG).into_pyexception(vm));
        }

        let mut src_buf = [0u8; libc::PATH_MAX as usize];
        src_buf[..args.src.path.len()].copy_from_slice(args.src.path.as_encoded_bytes());
        let src = CStr::from_bytes_with_nul(&src_buf[..=args.src.path.len()])
            .map_err(|err| err.into_pyexception(vm))?;

        let mut dst_buf = [0u8; libc::PATH_MAX as usize];
        dst_buf[..args.dst.path.len()].copy_from_slice(args.dst.path.as_encoded_bytes());
        let dst = CStr::from_bytes_with_nul(&dst_buf[..=args.dst.path.len()])
            .map_err(|err| err.into_pyexception(vm))?;

        rustpython_host_env::posix::symlinkat(src, args.dir_fd.get().into(), dst)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct FchdirArgs {
        #[pyarg(any)]
        fd: PyObjectRef,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn fchdir(args: FchdirArgs, vm: &VirtualMachine) -> PyResult<()> {
        // `args` keeps an object that owns the descriptor open for the call.
        let Fildes(fd) = (*args.fd).to_owned().try_into_value(vm)?;
        rustpython_host_env::posix::fchdir(fd).map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct ChrootArgs {
        #[pyarg(any)]
        path: OsPath,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn chroot(path: ChrootArgs, vm: &VirtualMachine) -> PyResult<()> {
        use crate::exceptions::OSErrorBuilder;

        let path = path.path;
        rustpython_host_env::posix::chroot(std::path::Path::new(&path.path))
            .map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))
    }

    fn chown_inner(
        path: OsPathOrFd<'_>,
        uid: RawUid,
        gid: RawGid,
        dir_fd: DirFd<'_, 1>,
        follow_symlinks: bool,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let uid = (uid.0 != u32::MAX).then_some(uid.0);
        let gid = (gid.0 != u32::MAX).then_some(gid.0);

        match path {
            OsPathOrFd::Path(ref p) => rustpython_host_env::posix::fchownat(
                dir_fd.get().into(),
                p.path.as_os_str(),
                uid,
                gid,
                follow_symlinks,
            ),
            OsPathOrFd::Fd(fd) => rustpython_host_env::posix::fchown(fd.into(), uid, gid),
        }
        .map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))
    }

    #[derive(FromArgs)]
    struct ChownArgs<'a> {
        #[pyarg(any)]
        path: OsPathOrFd<'a>,
        #[pyarg(any)]
        uid: RawUid,
        #[pyarg(any)]
        gid: RawGid,
        #[pyarg(flatten)]
        dir_fd: DirFd<'a, 1>,
        #[pyarg(named, default = ArgIntoBool::TRUE)]
        follow_symlinks: ArgIntoBool,
    }

    #[pyfunction]
    fn chown(args: ChownArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let follow_symlinks = args.follow_symlinks.into_bool();
        if matches!(args.path, OsPathOrFd::Fd(_)) {
            if args.dir_fd.get_opt().is_some() {
                return Err(vm.new_value_error("chown: can't specify both dir_fd and fd"));
            }
            if !follow_symlinks {
                return Err(vm.new_value_error("chown: cannot use fd and follow_symlinks together"));
            }
        }
        chown_inner(
            args.path,
            args.uid,
            args.gid,
            args.dir_fd,
            follow_symlinks,
            vm,
        )
    }

    #[derive(FromArgs)]
    struct LchownArgs {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(any)]
        uid: RawUid,
        #[pyarg(any)]
        gid: RawGid,
    }

    #[pyfunction]
    fn lchown(args: LchownArgs, vm: &VirtualMachine) -> PyResult<()> {
        let LchownArgs { path, uid, gid } = args;
        chown_inner(
            OsPathOrFd::Path(path),
            uid,
            gid,
            DirFd::default(),
            false,
            vm,
        )
    }

    #[derive(FromArgs)]
    struct FchownArgs<'a> {
        #[pyarg(any)]
        fd: BorrowedFd<'a>,
        #[pyarg(any)]
        uid: RawUid,
        #[pyarg(any)]
        gid: RawGid,
    }

    #[pyfunction]
    fn fchown(args: FchownArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let FchownArgs { fd, uid, gid } = args;
        chown_inner(
            OsPathOrFd::Fd(fd.into()),
            uid,
            gid,
            DirFd::default(),
            true,
            vm,
        )
    }

    #[derive(FromArgs)]
    struct RegisterAtForkArgs {
        #[pyarg(named, optional)]
        before: OptionalArg<PyObjectRef>,
        #[pyarg(named, optional)]
        after_in_child: OptionalArg<PyObjectRef>,
        #[pyarg(named, optional)]
        after_in_parent: OptionalArg<PyObjectRef>,
    }

    impl RegisterAtForkArgs {
        fn into_validated(
            self,
            vm: &VirtualMachine,
        ) -> PyResult<(
            Option<PyObjectRef>,
            Option<PyObjectRef>,
            Option<PyObjectRef>,
        )> {
            fn into_option(
                arg: OptionalArg<PyObjectRef>,
                vm: &VirtualMachine,
            ) -> PyResult<Option<PyObjectRef>> {
                match arg {
                    OptionalArg::Present(obj) => {
                        if !obj.is_callable() {
                            return Err(vm.new_type_error("Args must be callable"));
                        }
                        Ok(Some(obj))
                    }
                    OptionalArg::Missing => Ok(None),
                }
            }
            let before = into_option(self.before, vm)?;
            let after_in_parent = into_option(self.after_in_parent, vm)?;
            let after_in_child = into_option(self.after_in_child, vm)?;
            if before.is_none() && after_in_parent.is_none() && after_in_child.is_none() {
                return Err(vm.new_type_error("At least one arg must be present"));
            }
            Ok((before, after_in_parent, after_in_child))
        }
    }

    #[pyfunction]
    fn register_at_fork(args: RegisterAtForkArgs, vm: &VirtualMachine) -> PyResult<()> {
        let (before, after_in_parent, after_in_child) = args.into_validated(vm)?;

        if let Some(before) = before {
            vm.state.before_forkers.lock().push(before);
        }
        if let Some(after_in_parent) = after_in_parent {
            vm.state.after_forkers_parent.lock().push(after_in_parent);
        }
        if let Some(after_in_child) = after_in_child {
            vm.state.after_forkers_child.lock().push(after_in_child);
        }
        Ok(())
    }

    fn run_at_forkers(mut funcs: Vec<PyObjectRef>, reversed: bool, vm: &VirtualMachine) {
        if !funcs.is_empty() {
            if reversed {
                funcs.reverse();
            }
            for func in funcs {
                if let Err(e) = func.call((), vm) {
                    let exit = e.fast_isinstance(vm.ctx.exceptions.system_exit);
                    vm.run_unraisable(e, Some("Exception ignored in".to_owned()), func);
                    if exit {
                        // Do nothing!
                    }
                }
            }
        }
    }

    #[cfg(feature = "threading")]
    use crate::vm::stop_the_world::ForkStopTheWorld;
    #[cfg(not(feature = "threading"))]
    pub struct ForkStopTheWorld;

    /// `PyOS_BeforeFork`. Pass the result to the after-fork call of each process.
    pub fn py_os_before_fork(vm: &VirtualMachine) -> ForkStopTheWorld {
        let before_forkers: Vec<PyObjectRef> = vm.state.before_forkers.lock().clone();
        // functions must be executed in reversed order as they are registered
        // only for before_forkers, refer: test_register_at_fork in test_posix

        run_at_forkers(before_forkers, true, vm);

        #[cfg(feature = "threading")]
        crate::stdlib::_imp::acquire_imp_lock_for_fork(vm);

        #[cfg(feature = "threading")]
        {
            ForkStopTheWorld::new()
        }
        #[cfg(not(feature = "threading"))]
        {
            ForkStopTheWorld
        }
    }

    /// `PyOS_AfterFork_Child`.
    ///
    /// # Safety
    /// Call only in the child, right after the `fork()` that `_stopped` was
    /// made for, while the calling thread is the only one.
    pub unsafe fn py_os_after_fork_child(vm: &VirtualMachine, _stopped: &mut ForkStopTheWorld) {
        #[cfg(feature = "threading")]
        unsafe {
            _stopped.begin_child_repair();
        }

        // The interpreter registry is reachable from every thread, so repair it
        // before anything enumerates interpreters.
        #[cfg(all(unix, feature = "threading"))]
        unsafe {
            crate::vm::runtime::reinit_after_fork()
        };

        #[cfg(feature = "threading")]
        vm.state.stop_the_world.reset_after_fork();

        // Phase 1: Reset all internal locks FIRST.
        // After fork(), locks held by dead parent threads would deadlock
        // if we try to acquire them. This must happen before anything else.
        #[cfg(feature = "threading")]
        reinit_locks_after_fork(vm);
        #[cfg(feature = "threading")]
        _stopped.retain_thread_slots(&vm.state);

        // Interpreters other than the forking one must be repaired too;
        // otherwise the child waits for threads that did not survive the fork
        // the first time it stops one of them.
        #[cfg(all(unix, feature = "threading"))]
        reinit_other_interpreters_after_fork(vm, _stopped);

        // Phase 2: Reset low-level atomic state (no locks needed).
        crate::signal::clear_after_fork();
        crate::stdlib::_signal::_signal::clear_wakeup_fd_after_fork();

        #[cfg(any(
            target_os = "macos",
            target_os = "ios",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
        ))]
        rustpython_host_env::select::kqueue::mark_closed_after_fork();

        // Reset weakref stripe locks that may have been held during fork.
        #[cfg(feature = "threading")]
        crate::object::reset_weakref_locks_after_fork();

        // Repair any type-cache entries left mid-update at fork time.
        // Fork copies every interpreter, so repair each cache.
        for state in crate::vm::runtime::live_interpreter_states() {
            unsafe { state.types.cache.after_fork() };
        }

        // Reset QSBR: dead parent threads' slots would stall reclamation
        // forever, and retired memory can be freed immediately in the
        // single-threaded child.
        #[cfg(feature = "threading")]
        unsafe {
            crate::object::qsbr::QSBR.reset_after_fork()
        };

        vm.state.reinit_running_main();

        // Phase 3: Clean up thread state. Locks are now reinit'd so we can
        // acquire them normally instead of using try_lock().
        #[cfg(feature = "threading")]
        crate::stdlib::_thread::after_fork_child(vm);

        // Reinit import lock ownership metadata in child and release the lock
        // acquired before fork.
        #[cfg(feature = "threading")]
        unsafe {
            crate::stdlib::_imp::after_fork_child_imp_lock_release()
        };

        #[cfg(feature = "threading")]
        _stopped.finish_child_repair();

        // Reinit per-object IO buffer locks on std streams.
        // BufferedReader/Writer/TextIOWrapper use PyThreadMutex which can be
        // held by dead parent threads, causing deadlocks on any IO in the child.
        // Lookup can call Python (for example sys.__getattr__), so core repair
        // and releasing the stop-the-world permit must precede it. Such hooks
        // must still avoid using inherited IO locks before this existing repair
        // completes.
        #[cfg(feature = "threading")]
        unsafe {
            crate::stdlib::_io::reinit_std_streams_after_fork(vm)
        };

        // Phase 4: Run Python-level at-fork callbacks.
        let after_forkers_child: Vec<PyObjectRef> = vm.state.after_forkers_child.lock().clone();
        run_at_forkers(after_forkers_child, false, vm);
    }

    /// Reset all parking_lot-based locks in the interpreter state after fork().
    ///
    /// After fork(), only the calling thread survives. Any locks held by other
    /// (now-dead) threads would cause deadlocks. We unconditionally reset them
    /// to unlocked by zeroing the raw lock bytes.
    #[cfg(all(unix, feature = "threading"))]
    fn reinit_locks_after_fork(vm: &VirtualMachine) {
        use rustpython_common::lock::reinit_mutex_after_fork;

        unsafe {
            // PyGlobalState PyMutex locks
            reinit_mutex_after_fork(&vm.state.before_forkers);
            reinit_mutex_after_fork(&vm.state.after_forkers_child);
            reinit_mutex_after_fork(&vm.state.after_forkers_parent);
            reinit_mutex_after_fork(&vm.state.atexit_funcs);
            reinit_mutex_after_fork(&vm.state.global_trace_func);
            reinit_mutex_after_fork(&vm.state.global_profile_func);
            reinit_mutex_after_fork(&vm.state.type_mutex);
            reinit_mutex_after_fork(&vm.state.monitoring);
            reinit_mutex_after_fork(&vm.state.signal_handlers);

            // PyGlobalState parking_lot::Mutex locks
            reinit_mutex_after_fork(&vm.state.thread_frames);
            reinit_mutex_after_fork(&vm.state.thread_handles);
            reinit_mutex_after_fork(&vm.state.shutdown_handles);

            // Context-level RwLock
            vm.ctx.string_pool.reinit_after_fork();

            // Codec registry RwLock
            vm.state.codec_registry.reinit_after_fork();

            // GC state (multiple Mutex + RwLock): the lists no interpreter
            // holds, and this interpreter's own.
            crate::gc_state::reinit_lists_after_fork();
            vm.state.gc.reinit_after_fork();

            // Import lock (RawReentrantMutex<RawMutex, RawThreadId>)
            crate::stdlib::_imp::reinit_imp_lock_after_fork();
        }
    }

    /// Repair every live interpreter other than the forking one after `fork()`.
    ///
    /// Only the forking thread survives, so each other interpreter is left with
    /// slots for threads that no longer exist (still ATTACHED if they were
    /// running bytecode) and possibly locks or stop-the-world flags held by
    /// them. That state would hang the child's first collection in such an
    /// interpreter, and its first fork.
    ///
    /// # Safety
    /// Must only be called after `fork()` in the child, when no other threads exist.
    #[cfg(all(unix, feature = "threading"))]
    fn reinit_other_interpreters_after_fork(vm: &VirtualMachine, stopped: &mut ForkStopTheWorld) {
        use rustpython_common::lock::reinit_mutex_after_fork;

        for state in crate::vm::runtime::live_interpreter_states() {
            if state.interpreter_id == vm.state.interpreter_id {
                continue;
            }

            unsafe {
                reinit_mutex_after_fork(&state.before_forkers);
                reinit_mutex_after_fork(&state.after_forkers_child);
                reinit_mutex_after_fork(&state.after_forkers_parent);
                reinit_mutex_after_fork(&state.atexit_funcs);
                reinit_mutex_after_fork(&state.global_trace_func);
                reinit_mutex_after_fork(&state.global_profile_func);
                reinit_mutex_after_fork(&state.type_mutex);
                reinit_mutex_after_fork(&state.monitoring);
                reinit_mutex_after_fork(&state.signal_handlers);
                reinit_mutex_after_fork(&state.thread_frames);
                reinit_mutex_after_fork(&state.thread_handles);
                reinit_mutex_after_fork(&state.shutdown_handles);

                state.codec_registry.reinit_after_fork();
                state.gc.reinit_after_fork();
            }

            state.stop_the_world.reset_after_fork();
            stopped.retain_thread_slots(&state);

            // Every thread registered here belongs to the parent, including any
            // slot the forking thread itself registered before the fork.
            state.thread_frames.lock().clear();
            state.thread_handles.lock().clear();
            state.shutdown_handles.lock().clear();
        }

        crate::vm::thread::purge_other_interpreter_slots_after_fork(vm.state.interpreter_id);
    }

    /// `PyOS_AfterFork_Parent`. Call also when `fork()` failed.
    pub fn py_os_after_fork_parent(vm: &VirtualMachine, _stopped: &mut ForkStopTheWorld) {
        #[cfg(feature = "threading")]
        _stopped.restart();

        #[cfg(feature = "threading")]
        crate::stdlib::_imp::release_imp_lock_after_fork_parent();

        let after_forkers_parent: Vec<PyObjectRef> = vm.state.after_forkers_parent.lock().clone();
        run_at_forkers(after_forkers_parent, false, vm);
    }

    /// Best-effort number of OS threads in this process.
    /// Returns <= 0 when unavailable.
    fn get_number_of_os_threads() -> isize {
        rustpython_host_env::posix::get_number_of_os_threads()
    }

    /// Warn if forking from a multi-threaded process.
    /// `num_os_threads` should be captured before parent after-fork hooks run.
    fn warn_if_multi_threaded(
        name: &str,
        num_os_threads: isize,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let num_threads = if num_os_threads > 0 {
            num_os_threads as usize
        } else {
            // CPython fallback: if OS-level count isn't available, use the
            // threading module's active+limbo view.
            // Only check threading if it was already imported. Avoid vm.import()
            // which can execute arbitrary Python code in the fork path.
            let threading = match vm
                .sys_module
                .get_attr("modules", vm)
                .and_then(|m| m.get_item("threading", vm))
            {
                Ok(m) => m,
                Err(_) => return Ok(()),
            };
            let active = threading.get_attr("_active", vm).ok();
            let limbo = threading.get_attr("_limbo", vm).ok();

            // Match threading module internals and avoid sequence overcounting:
            // count only dict-backed _active/_limbo containers.
            let count_dict = |obj: Option<crate::PyObjectRef>| -> usize {
                obj.and_then(|o| {
                    o.downcast_ref::<crate::builtins::PyDict>()
                        .map(|d| d.__len__())
                })
                .unwrap_or(0)
            };

            count_dict(active) + count_dict(limbo)
        };

        if num_threads > 1 {
            let pid = rustpython_host_env::posix::getpid();
            let msg = format!(
                "This process (pid={pid}) is multi-threaded, use of {name}() may lead to deadlocks in the child."
            );

            // Match PyErr_WarnFormat(..., stacklevel=1) in CPython.
            crate::stdlib::_warnings::warn(vm.ctx.exceptions.deprecation_warning, msg, 1, vm)?;
        }
        Ok(())
    }

    #[pyfunction]
    fn fork(vm: &VirtualMachine) -> PyResult<i32> {
        if vm
            .state
            .finalizing
            .load(core::sync::atomic::Ordering::Acquire)
        {
            return Err(vm.new_exception_msg(
                vm.ctx.exceptions.python_finalization_error.to_owned(),
                "can't fork at interpreter shutdown".into(),
            ));
        }
        if !vm.state.allow_fork() {
            return Err(
                vm.new_runtime_error("fork not supported for isolated subinterpreters".to_owned())
            );
        }

        vm.audit("os.fork", || ())?;

        let mut stopped = py_os_before_fork(vm);
        let pid = rustpython_host_env::posix::fork();

        match pid {
            Ok(0) => {
                // SAFETY: this is the child of the fork above.
                unsafe { py_os_after_fork_child(vm, &mut stopped) };
                Ok(0)
            }
            Ok(pid) => {
                // Capture this before parent after-fork hooks in case those
                // hooks start threads.
                let num_os_threads = get_number_of_os_threads();
                py_os_after_fork_parent(vm, &mut stopped);
                // Warn only after parent callback path resumes the world.
                warn_if_multi_threaded("fork", num_os_threads, vm)?;
                Ok(pid)
            }
            Err(err) => {
                py_os_after_fork_parent(vm, &mut stopped);
                Err(err.into_pyexception(vm))
            }
        }
    }

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    #[pyfunction]
    fn forkpty(vm: &VirtualMachine) -> PyResult<(i32, i32)> {
        if vm
            .state
            .finalizing
            .load(core::sync::atomic::Ordering::Acquire)
        {
            return Err(vm.new_exception_msg(
                vm.ctx.exceptions.python_finalization_error.to_owned(),
                "can't fork at interpreter shutdown".into(),
            ));
        }
        if !vm.state.allow_fork() {
            return Err(
                vm.new_runtime_error("fork not supported for isolated subinterpreters".to_owned())
            );
        }

        vm.audit("os.forkpty", || ())?;

        let mut stopped = py_os_before_fork(vm);
        let result = rustpython_host_env::posix::forkpty();

        match result {
            Ok((0, master)) => {
                // SAFETY: this is the child of the fork above.
                unsafe { py_os_after_fork_child(vm, &mut stopped) };
                Ok((0, master))
            }
            Ok((pid, master)) => {
                let num_os_threads = get_number_of_os_threads();
                py_os_after_fork_parent(vm, &mut stopped);
                warn_if_multi_threaded("forkpty", num_os_threads, vm)?;
                Ok((pid, master))
            }
            Err(err) => {
                py_os_after_fork_parent(vm, &mut stopped);
                Err(err.into_pyexception(vm))
            }
        }
    }

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    struct MkfifoPath(OsPath);

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    impl TryFromObject for MkfifoPath {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            crate::ospath::PathConverter::new()
                .function("mkfifo")
                .try_path(obj, vm)
                .map(Self)
        }
    }

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    struct MkfifoMode(i32);

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    impl TryFromObject for MkfifoMode {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            let mode = obj.try_index(vm)?;
            i32::try_from(mode.as_bigint())
                .map(Self)
                .map_err(|_| vm.new_overflow_error("Python int too large to convert to C int"))
        }
    }

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    #[derive(FromArgs)]
    struct MkfifoArgs {
        #[pyarg(any)]
        path: MkfifoPath,
        #[pyarg(any, default = MkfifoMode(0o666), py_default = "438")]
        mode: MkfifoMode,
        #[pyarg(named, default = None)]
        dir_fd: Option<PyObjectRef>,
    }

    #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
    #[pyfunction]
    fn mkfifo(args: MkfifoArgs, vm: &VirtualMachine) -> PyResult<()> {
        let c_path = args.path.0.into_cstring(vm)?;
        let mode = args.mode.0 as libc::mode_t;
        // Keep a raw C int: even -1 is valid with an absolute path, for which
        // mkfifoat ignores dir_fd. BorrowedFd cannot represent that value.
        let dir_fd = match args.dir_fd {
            Some(fd) => {
                warn_if_bool_fd(&fd, vm)?;
                let fd = fd.try_index_opt(vm).unwrap_or_else(|| {
                    Err(vm.new_type_error(format!(
                        "argument should be integer or None, not {}",
                        fd.class().name()
                    )))
                })?;
                let fd = i32::try_from(fd.as_bigint()).map_err(|_| {
                    let message = if fd.as_bigint().sign() == rustpython_bigint::Sign::Minus {
                        "fd is less than minimum"
                    } else {
                        "fd is greater than maximum"
                    };
                    vm.new_overflow_error(message)
                })?;
                (fd != rustpython_host_env::os::AT_FDCWD).then_some(fd)
            }
            None => None,
        };
        if dir_fd.is_some() && !host_posix::has_mkfifoat() {
            return Err(vm.new_not_implemented_error("dir_fd unavailable on this platform"));
        }

        loop {
            let result = vm.allow_threads(|| {
                #[cfg(not(target_os = "android"))]
                if let Some(dir_fd) = dir_fd {
                    return host_posix::mkfifoat(dir_fd, &c_path, mode);
                }
                host_posix::mkfifo(&c_path, mode)
            });
            match result {
                Ok(()) => return Ok(()),
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => vm.check_signals()?,
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[cfg(not(target_os = "redox"))]
    const MKNOD_DIR_FD: bool = cfg!(not(target_vendor = "apple"));

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct MknodArgs<'fd> {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(any, default = 0o600)]
        mode: libc::mode_t,
        #[pyarg(any, default = 0)]
        device: libc::dev_t,
        #[pyarg(flatten)]
        dir_fd: DirFd<'fd, { MKNOD_DIR_FD as usize }>,
    }

    #[cfg(not(target_os = "redox"))]
    impl MknodArgs<'_> {
        #[cfg(not(target_vendor = "apple"))]
        fn mknod(self, vm: &VirtualMachine) -> PyResult<()> {
            let c_path = self.path.clone().into_cstring(vm)?;
            match self.dir_fd.raw_opt() {
                None => rustpython_host_env::posix::mknod(&c_path, self.mode, self.device),
                Some(non_default_fd) => rustpython_host_env::posix::mknodat(
                    non_default_fd,
                    &c_path,
                    self.mode,
                    self.device,
                ),
            }
            .map_err(|err| err.into_pyexception(vm))
        }

        #[cfg(target_vendor = "apple")]
        fn mknod(self, vm: &VirtualMachine) -> PyResult<()> {
            let [] = self.dir_fd.0;
            let c_path = self.path.clone().into_cstring(vm)?;
            rustpython_host_env::posix::mknod(&c_path, self.mode, self.device)
                .map_err(|err| err.into_pyexception(vm))
        }
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn mknod(args: MknodArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        args.mknod(vm)
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn nice(increment: ArgCInt, vm: &VirtualMachine) -> PyResult<i32> {
        rustpython_host_env::posix::nice(increment.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct SchedPolicyArgs {
        #[pyarg(any)]
        policy: i32,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn sched_get_priority_max(policy: SchedPolicyArgs, vm: &VirtualMachine) -> PyResult<i32> {
        rustpython_host_env::posix::sched_get_priority_max(policy.policy)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn sched_get_priority_min(policy: SchedPolicyArgs, vm: &VirtualMachine) -> PyResult<i32> {
        rustpython_host_env::posix::sched_get_priority_min(policy.policy)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn sched_yield(vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::sched_yield().map_err(|e| e.into_pyexception(vm))
    }

    #[pyfunction]
    fn get_inheritable(fd: ArgCInt, vm: &VirtualMachine) -> PyResult<bool> {
        rustpython_host_env::fcntl::get_inheritable_raw(fd.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn set_inheritable(fd: ArgCInt, inheritable: ArgCInt, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::set_inheritable_raw(
            fd.into_primitive(),
            inheritable.into_primitive() != 0,
        )
        .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn get_blocking(fd: ArgCInt, vm: &VirtualMachine) -> PyResult<bool> {
        rustpython_host_env::fcntl::get_blocking_raw(fd.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn set_blocking(fd: ArgCInt, blocking: ArgIntoBool, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::fcntl::set_blocking_raw(fd.into_primitive(), blocking.into_bool())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn pread(
        fd: i32,
        length: PySsize,
        offset: libc::off_t,
        vm: &VirtualMachine,
    ) -> PyResult<PyBytesRef> {
        let (fd, n, offset) = (fd, length, offset);
        if n < 0 {
            return Err(io::Error::from_raw_os_error(libc::EINVAL).into_pyexception(vm));
        }
        let mut buffer = vm.new_zeroed_bytes(n as usize)?;
        loop {
            match vm.allow_threads(|| rustpython_host_env::posix::pread(fd, &mut buffer, offset)) {
                Ok(n) => {
                    buffer.truncate(n);
                    buffer.shrink_to_fit();
                    return Ok(vm.ctx.new_bytes(buffer));
                }
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[pyfunction]
    fn pwrite(
        fd: i32,
        buffer: ArgBytesLike,
        offset: libc::off_t,
        vm: &VirtualMachine,
    ) -> PyResult<usize> {
        // Avoid holding a buffer lock across blocking I/O,
        // which can prevent other threads from reaching GC safepoints.
        let data = buffer.borrow_buf_unlocked(vm)?;
        loop {
            match vm.allow_threads(|| rustpython_host_env::posix::pwrite(fd, &data, offset)) {
                Ok(n) => return Ok(n),
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[pyfunction]
    fn pipe(vm: &VirtualMachine) -> PyResult<(OwnedFd, OwnedFd)> {
        rustpython_host_env::posix::pipe().map_err(|err| err.into_pyexception(vm))
    }

    // cfg from nix
    #[cfg(any(
        target_os = "android",
        target_os = "dragonfly",
        target_os = "emscripten",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    #[pyfunction]
    fn pipe2(flags: libc::c_int, vm: &VirtualMachine) -> PyResult<(OwnedFd, OwnedFd)> {
        rustpython_host_env::posix::pipe2(flags).map_err(|err| err.into_pyexception(vm))
    }

    fn _chmod(
        path: OsPath,
        dir_fd: i32,
        mode: u32,
        follow_symlinks: bool,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        #[cfg(target_os = "redox")]
        let _ = dir_fd;
        #[cfg(not(target_os = "redox"))]
        if dir_fd != AT_FDCWD || !follow_symlinks {
            let err_path = path.clone();
            let c_path = path.into_cstring(vm)?;
            let flags = if follow_symlinks {
                0
            } else {
                libc::AT_SYMLINK_NOFOLLOW
            };
            return rustpython_host_env::posix::fchmodat(
                dir_fd,
                &c_path,
                mode as libc::mode_t,
                flags,
            )
            .map_err(|err| {
                let enotsup = err.raw_os_error() == Some(libc::EOPNOTSUPP)
                    || err.raw_os_error() == Some(libc::ENOTSUP);
                if !follow_symlinks && enotsup {
                    if dir_fd != AT_FDCWD {
                        vm.new_value_error("chmod: cannot use dir_fd and follow_symlinks together")
                    } else {
                        vm.new_not_implemented_error(
                            "chmod: follow_symlinks unavailable on this platform".to_owned(),
                        )
                    }
                } else {
                    OSErrorBuilder::with_filename(&err, err_path, vm)
                }
            });
        }
        let err_path = path.clone();
        let body = move || {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs_metadata(&path, follow_symlinks)?;
            let mut permissions = meta.permissions();
            permissions.set_mode(mode);
            fs::set_permissions(&path, permissions)
        };
        body().map_err(|err| OSErrorBuilder::with_filename(&err, err_path, vm))
    }

    #[cfg(not(target_os = "redox"))]
    fn _fchmod(fd: BorrowedFd<'_>, mode: u32, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::fchmod(fd, mode).map_err(|err| err.into_pyexception(vm))
    }

    // Absolute paths ignore dir_fd, so even -1 must reach fchmodat unchanged.
    #[cfg(not(target_os = "redox"))]
    struct ChmodDirFd(i32);

    #[cfg(not(target_os = "redox"))]
    impl TryFromObject for ChmodDirFd {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            warn_if_bool_fd(&obj, vm)?;
            let fd = obj.try_index_opt(vm).unwrap_or_else(|| {
                Err(vm.new_type_error(format!(
                    "argument should be integer or None, not {}",
                    obj.class().name()
                )))
            })?;
            i32::try_from(fd.as_bigint()).map(Self).map_err(|_| {
                let message = if fd.as_bigint().sign() == rustpython_bigint::Sign::Minus {
                    "fd is less than minimum"
                } else {
                    "fd is greater than maximum"
                };
                vm.new_overflow_error(message)
            })
        }
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct ChmodArgs<'fd> {
        #[pyarg(any)]
        path: OsPathOrFd<'fd>,
        #[pyarg(any)]
        mode: ArgCInt,
        #[pyarg(named, default = None)]
        dir_fd: Option<ChmodDirFd>,
        // CPython writes the platform expression; on posix it is always true.
        #[pyarg(named, default = ArgIntoBool::TRUE, py_default = "(os.name != 'nt')")]
        follow_symlinks: ArgIntoBool,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn chmod(args: ChmodArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let ChmodArgs {
            path,
            mode,
            dir_fd,
            follow_symlinks,
        } = args;
        let dir_fd = dir_fd.map_or(AT_FDCWD, |fd| fd.0);
        let follow_symlinks = follow_symlinks.into_bool();
        match path {
            OsPathOrFd::Path(path) => {
                #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd",))]
                if !follow_symlinks && dir_fd == AT_FDCWD {
                    return lchmod(LchmodArgs { path, mode }, vm);
                }
                _chmod(
                    path,
                    dir_fd,
                    mode.into_primitive() as u32,
                    follow_symlinks,
                    vm,
                )
            }
            OsPathOrFd::Fd(fd) => _fchmod(fd.into(), mode.into_primitive() as u32, vm),
        }
    }

    #[cfg(target_os = "redox")]
    #[derive(FromArgs)]
    struct ChmodArgs {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(any)]
        mode: ArgCInt,
        #[pyarg(flatten)]
        dir_fd: DirFd<'static, 0>,
        // CPython writes the platform expression; on posix it is always true.
        #[pyarg(named, default = ArgIntoBool::TRUE, py_default = "(os.name != 'nt')")]
        follow_symlinks: ArgIntoBool,
    }

    #[cfg(target_os = "redox")]
    #[pyfunction]
    fn chmod(args: ChmodArgs, vm: &VirtualMachine) -> PyResult<()> {
        let ChmodArgs {
            path,
            mode,
            dir_fd,
            follow_symlinks,
        } = args;
        let [] = dir_fd.0;
        _chmod(
            path,
            AT_FDCWD,
            mode.into_primitive() as u32,
            follow_symlinks.into_bool(),
            vm,
        )
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct FchmodArgs<'a> {
        #[pyarg(any)]
        fd: BorrowedFd<'a>,
        #[pyarg(any)]
        mode: ArgCInt,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn fchmod(args: FchmodArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        _fchmod(args.fd, args.mode.into_primitive() as u32, vm)
    }

    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd",))]
    #[derive(FromArgs)]
    struct LchmodArgs {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(any)]
        mode: ArgCInt,
    }

    #[cfg(any(target_os = "macos", target_os = "freebsd", target_os = "netbsd",))]
    #[pyfunction]
    fn lchmod(args: LchmodArgs, vm: &VirtualMachine) -> PyResult<()> {
        let LchmodArgs { path, mode } = args;
        let c_path = path.clone().into_cstring(vm)?;
        rustpython_host_env::posix::lchmod(&c_path, mode.into_primitive() as libc::mode_t)
            .map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))
    }

    #[pyfunction]
    fn execv(
        path: OsPath,
        argv: Either<PyListRef, PyTupleRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        if !vm.state.allow_exec() {
            return Err(
                vm.new_runtime_error("exec not supported for isolated subinterpreters".to_owned())
            );
        }
        let path = path.into_cstring(vm)?;

        let argv = vm.extract_elements_with(argv.as_ref(), |obj| {
            OsPath::try_from_object(vm, obj)?.into_cstring(vm)
        })?;
        let argv: Vec<&CStr> = argv.iter().map(|entry| entry.as_c_str()).collect();

        let first = argv
            .first()
            .ok_or_else(|| vm.new_value_error("execv() arg 2 must not be empty"))?;
        if first.to_bytes().is_empty() {
            return Err(vm.new_value_error("execv() arg 2 first element cannot be empty"));
        }

        rustpython_host_env::posix::execv(&path, &argv).map_err(|err| err.into_pyexception(vm))
    }

    #[derive(FromArgs)]
    struct ExecveArgs {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(any)]
        argv: Either<PyListRef, PyTupleRef>,
        #[pyarg(any)]
        env: ArgMapping,
    }

    fn execve_environment(env: &ArgMapping, vm: &VirtualMachine) -> PyResult<Vec<CString>> {
        fn make_entry(
            key: PyObjectRef,
            value: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<CString> {
            let key_bytes = OsPath::try_from_object(vm, key.clone())?.into_bytes();
            let value_bytes = OsPath::try_from_object(vm, value.clone())?.into_bytes();
            if key_bytes.is_empty() || memchr::memchr(b'=', &key_bytes).is_some() {
                return Err(vm.new_value_error("illegal environment variable name"));
            }
            let mut entry = key_bytes;
            entry.push(b'=');
            entry.extend_from_slice(&value_bytes);
            let entry = CString::new(entry).map_err(|err| err.into_pyexception(vm));
            drop((key, value));
            entry
        }

        if let Some(dict) = crate::stdlib::os::envobj_fast_dict(env, vm) {
            // Snapshot references before any path conversion can mutate the mapping.
            #[allow(clippy::needless_collect, reason = "the snapshot is intentional")]
            let pairs: Vec<_> = dict.into_iter().collect();
            return pairs
                .into_iter()
                .map(|(key, value)| make_entry(key, value, vm))
                .collect();
        }

        // CPython obtains length, keys and values separately, rather than
        // looking up each key. Exact lists returned by user code remain live.
        let len = env.mapping().length(vm)?;
        let keys = PyListRef::try_from_object(vm, env.mapping().keys(vm)?)?;
        let values = PyListRef::try_from_object(vm, env.mapping().values(vm)?)?;
        let mut result = Vec::new();
        for index in 0..len {
            // Acquire owned references before __fspath__ can mutate either list.
            let key = { keys.borrow_vec().get(index).cloned() }
                .ok_or_else(|| vm.new_index_error("list index out of range"))?;
            let value = { values.borrow_vec().get(index).cloned() }
                .ok_or_else(|| vm.new_index_error("list index out of range"))?;
            result.push(make_entry(key, value, vm)?);
        }
        Ok(result)
    }

    #[pyfunction]
    fn execve(args: ExecveArgs, vm: &VirtualMachine) -> PyResult<()> {
        let ExecveArgs { path, argv, env } = args;
        if !vm.state.allow_exec() {
            return Err(
                vm.new_runtime_error("exec not supported for isolated subinterpreters".to_owned())
            );
        }
        let path = path.into_cstring(vm)?;

        let argv = vm.extract_elements_with(argv.as_ref(), |obj| {
            OsPath::try_from_object(vm, obj)?.into_cstring(vm)
        })?;
        let argv: Vec<&CStr> = argv.iter().map(|entry| entry.as_c_str()).collect();

        let first = argv
            .first()
            .ok_or_else(|| vm.new_value_error("execve() arg 2 must not be empty"))?;

        if first.to_bytes().is_empty() {
            return Err(vm.new_value_error("execve() arg 2 first element cannot be empty"));
        }

        let env = execve_environment(&env, vm)?;

        let env: Vec<&CStr> = env.iter().map(|entry| entry.as_c_str()).collect();

        rustpython_host_env::posix::execve(&path, &argv, &env)
            .map_err(|err| err.into_pyexception(vm))?;
        Ok(())
    }

    #[pyfunction]
    fn getppid(vm: &VirtualMachine) -> PyObjectRef {
        let ppid = rustpython_host_env::posix::getppid();
        vm.ctx.new_int(ppid).into()
    }

    #[pyfunction]
    fn getgid(vm: &VirtualMachine) -> PyObjectRef {
        let gid = rustpython_host_env::posix::getgid();
        vm.ctx.new_int(gid).into()
    }

    #[pyfunction]
    fn getegid(vm: &VirtualMachine) -> PyObjectRef {
        let egid = rustpython_host_env::posix::getegid();
        vm.ctx.new_int(egid).into()
    }

    #[derive(FromArgs)]
    struct GetPgidArgs {
        #[pyarg(any)]
        pid: ArgCInt,
    }

    #[pyfunction]
    fn getpgid(pid: GetPgidArgs, vm: &VirtualMachine) -> PyResult {
        let pid = pid.pid.into_primitive();
        let pgid = rustpython_host_env::posix::getpgid(pid).map_err(|e| e.into_pyexception(vm))?;
        Ok(vm.new_pyobj(pgid))
    }

    #[pyfunction]
    fn getpgrp(vm: &VirtualMachine) -> PyObjectRef {
        vm.ctx.new_int(rustpython_host_env::posix::getpgrp()).into()
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn getsid(pid: ArgCInt, vm: &VirtualMachine) -> PyResult {
        let sid = rustpython_host_env::posix::getsid(pid.into_primitive())
            .map_err(|e| e.into_pyexception(vm))?;
        Ok(vm.new_pyobj(sid))
    }

    #[pyfunction]
    fn getuid(vm: &VirtualMachine) -> PyObjectRef {
        let uid = rustpython_host_env::posix::getuid();
        vm.ctx.new_int(uid).into()
    }

    #[pyfunction]
    fn geteuid(vm: &VirtualMachine) -> PyObjectRef {
        let euid = rustpython_host_env::posix::geteuid();
        vm.ctx.new_int(euid).into()
    }

    #[cfg(not(any(target_os = "wasi", target_os = "android")))]
    #[pyfunction]
    fn setgid(gid: RawGid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setgid(gid.0).map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
    #[pyfunction]
    fn setegid(egid: RawGid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setegid(egid.0).map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn setpgid(pid: ArgCInt, pgrp: ArgCInt, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setpgid(pid.into_primitive(), pgrp.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn setpgrp(vm: &VirtualMachine) -> PyResult<()> {
        // setpgrp() is equivalent to setpgid(0, 0)
        rustpython_host_env::posix::setpgrp().map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "redox")))]
    #[pyfunction]
    fn setsid(vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setsid().map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "redox")))]
    #[pyfunction]
    fn tcgetpgrp(fd: ArgCInt, vm: &VirtualMachine) -> PyResult<libc::pid_t> {
        rustpython_host_env::posix::tcgetpgrp(fd.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "redox")))]
    #[pyfunction]
    fn tcsetpgrp(fd: ArgCInt, pgid: ArgCInt, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::tcsetpgrp(fd.into_primitive(), pgid.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    fn try_from_id(vm: &VirtualMachine, obj: PyObjectRef, typ_name: &str) -> PyResult<u32> {
        let index = crate::function::ArgIndex::try_from_object(vm, obj.clone()).map_err(|_| {
            let name = obj.class().slot_name().to_string();
            let name = &name[..name.floor_char_boundary(200.min(name.len()))];
            vm.new_type_error(format!("{typ_name} should be integer, not {name}"))
        })?;
        let index = index.into_int_ref();
        let value = index.as_bigint();
        // CPython first converts through C long, including its -1 sentinel.
        // Truncation in this branch is reported as underflow, even for positives.
        if let Ok(value) = libc::c_long::try_from(value) {
            if value == -1 {
                // -1 means does not change the value
                // In CPython, this is `(uid_t) -1`, rustc gets mad when we try to declare
                // a negative unsigned integer :).
                return Ok(u32::MAX);
            }
            return u32::try_from(value)
                .map_err(|_| vm.new_overflow_error(format!("{typ_name} is less than minimum")));
        }
        if value < &0.into() {
            return Err(vm.new_overflow_error(format!("{typ_name} is less than minimum")));
        }
        // A positive value outside signed long may still fit unsigned long,
        // but must not become the sentinel or be truncated to the ID width.
        libc::c_ulong::try_from(value)
            .ok()
            .and_then(|value| u32::try_from(value).ok())
            .filter(|&value| value != u32::MAX)
            .ok_or_else(|| vm.new_overflow_error(format!("{typ_name} is greater than maximum")))
    }

    #[derive(Clone, Copy)]
    pub struct RawUid(pub u32);

    #[derive(Clone, Copy)]
    pub struct RawGid(pub u32);

    impl TryFromObject for RawUid {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            try_from_id(vm, obj, "uid").map(Self)
        }
    }

    impl TryFromObject for RawGid {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            try_from_id(vm, obj, "gid").map(Self)
        }
    }

    #[cfg(not(any(target_os = "wasi", target_os = "android")))]
    #[pyfunction]
    fn setuid(uid: RawUid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setuid(uid.0).map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
    #[pyfunction]
    fn seteuid(euid: RawUid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::seteuid(euid.0).map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
    #[pyfunction]
    fn setreuid(ruid: RawUid, euid: RawUid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setreuid(ruid.0, euid.0).map_err(|err| err.into_pyexception(vm))
    }

    // cfg from nix
    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "openbsd"
    ))]
    #[pyfunction]
    fn setresuid(ruid: RawUid, euid: RawUid, suid: RawUid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setresuid(ruid.0, euid.0, suid.0)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "wasi"))]
    #[pyfunction]
    fn login_tty(fd: BorrowedFd<'_>, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::login_tty(fd.as_raw_fd())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn openpty(vm: &VirtualMachine) -> PyResult<(OwnedFd, OwnedFd)> {
        rustpython_host_env::posix::openpty().map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn ttyname(fd: BorrowedFd<'_>, vm: &VirtualMachine) -> PyResult {
        let name = rustpython_host_env::posix::ttyname(fd).map_err(|e| e.into_pyexception(vm))?;
        let name = name.into_string().unwrap();
        Ok(vm.ctx.new_str(name).into())
    }

    #[pyfunction]
    fn umask(mask: ArgCInt) -> libc::mode_t {
        rustpython_host_env::posix::umask(mask.into_primitive() as libc::mode_t)
    }

    #[pyfunction]
    fn uname(vm: &VirtualMachine) -> PyResult<_os::UnameResultData> {
        let info = rustpython_host_env::posix::uname_info().map_err(|err| {
            let start = err.error.valid_up_to();
            let end = err
                .error
                .error_len()
                .map_or(err.bytes.len(), |len| start + len);
            vm.new_unicode_decode_error(
                vm.ctx.new_str("utf-8"),
                vm.ctx.new_bytes(err.bytes),
                start,
                end,
                vm.ctx.new_str(err.error.to_string()),
            )
        })?;
        Ok(_os::UnameResultData {
            sysname: info.sysname,
            nodename: info.nodename,
            release: info.release,
            version: info.version,
            machine: info.machine,
        })
    }

    #[pyfunction]
    fn sync() {
        #[cfg(not(any(target_os = "redox", target_os = "android")))]
        rustpython_host_env::posix::sync();
    }

    // cfg from nix
    #[cfg(any(target_os = "android", target_os = "linux", target_os = "openbsd"))]
    #[pyfunction]
    fn getresuid(vm: &VirtualMachine) -> PyResult<(u32, u32, u32)> {
        rustpython_host_env::posix::getresuid().map_err(|err| err.into_pyexception(vm))
    }

    // cfg from nix
    #[cfg(any(target_os = "android", target_os = "linux", target_os = "openbsd"))]
    #[pyfunction]
    fn getresgid(vm: &VirtualMachine) -> PyResult<(u32, u32, u32)> {
        rustpython_host_env::posix::getresgid().map_err(|err| err.into_pyexception(vm))
    }

    // cfg from nix
    #[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "openbsd"))]
    #[pyfunction]
    fn setresgid(rgid: RawGid, egid: RawGid, sgid: RawGid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setresgid(rgid.0, egid.0, sgid.0)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(any(target_os = "wasi", target_os = "android", target_os = "redox")))]
    #[pyfunction]
    fn setregid(rgid: RawGid, egid: RawGid, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::setregid(rgid.0, egid.0).map_err(|err| err.into_pyexception(vm))
    }

    // cfg from nix
    #[cfg(any(target_os = "freebsd", target_os = "linux", target_os = "openbsd"))]
    #[pyfunction]
    fn initgroups(username: PyUtf8StrRef, gid: RawGid, vm: &VirtualMachine) -> PyResult<()> {
        let user = username.to_cstring(vm)?;
        rustpython_host_env::posix::initgroups(&user, gid.0).map_err(|err| err.into_pyexception(vm))
    }

    // cfg from nix
    #[cfg(not(any(target_os = "ios", target_os = "macos", target_os = "redox")))]
    #[pyfunction]
    fn setgroups(groups: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        groups
            .try_sequence(vm)
            .map_err(|_| vm.new_type_error("setgroups argument must be a sequence"))?;
        let gids = vm.extract_elements_with(&groups, |gid| {
            RawGid::try_from_object(vm, gid).map(|gid| gid.0)
        })?;
        rustpython_host_env::posix::setgroups_raw(&gids).map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    fn envp_from_dict(
        env: crate::function::ArgMapping,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<CString>> {
        let items = env.mapping().items(vm)?;

        // Convert items to list if it isn't already
        let items = vm.ctx.new_list(
            items
                .get_iter(vm)?
                .iter(vm)?
                .collect::<PyResult<Vec<_>>>()?,
        );

        items
            .borrow_vec()
            .iter()
            .map(|item| {
                let tuple = item
                    .downcast_ref::<crate::builtins::PyTuple>()
                    .ok_or_else(|| vm.new_type_error("items() should return tuples"))?;
                let tuple_items = tuple.as_slice();
                if tuple_items.len() != 2 {
                    return Err(vm.new_value_error("items() tuples should have exactly 2 elements"));
                }
                Ok((tuple_items[0].clone(), tuple_items[1].clone()))
            })
            .collect::<PyResult<Vec<_>>>()?
            .into_iter()
            .map(|(k, v)| {
                let k = OsPath::try_from_object(vm, k)?.into_bytes();
                let v = OsPath::try_from_object(vm, v)?.into_bytes();
                if k.contains(&0) {
                    return Err(vm.new_value_error("envp dict key cannot contain a nul byte"));
                }
                if k.contains(&b'=') {
                    return Err(vm.new_value_error("envp dict key cannot contain a '=' character"));
                }
                if v.contains(&0) {
                    return Err(vm.new_value_error("envp dict value cannot contain a nul byte"));
                }
                let mut env = k;
                env.push(b'=');
                env.extend(v);
                Ok(unsafe { CString::from_vec_unchecked(env) })
            })
            .collect()
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[derive(FromArgs)]
    pub(super) struct PosixSpawnArgs {
        #[pyarg(positional)]
        path: OsPath,
        #[pyarg(positional)]
        argv: PyObjectRef,
        #[pyarg(positional)]
        env: Option<crate::function::ArgMapping>,
        #[pyarg(named, default, py_default = "()")]
        file_actions: Option<crate::function::ArgIterable<PyTupleRef>>,
        #[pyarg(named, optional)]
        setpgroup: Option<libc::pid_t>,
        #[pyarg(named, default)]
        resetids: bool,
        #[pyarg(named, default)]
        setsid: bool,
        #[pyarg(named, default, py_default = "()")]
        setsigmask: Option<crate::function::ArgIterable<i32>>,
        #[pyarg(named, default, py_default = "()")]
        setsigdef: Option<crate::function::ArgIterable<i32>>,
        #[pyarg(named, optional)]
        scheduler: Option<PyObjectRef>,
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[derive(num_enum::IntoPrimitive, num_enum::TryFromPrimitive)]
    #[repr(i32)]
    enum PosixSpawnFileActionIdentifier {
        Open,
        Close,
        Dup2,
    }

    #[cfg(all(
        any(target_os = "linux", target_os = "freebsd", target_os = "android"),
        not(target_env = "musl")
    ))]
    fn parse_posix_spawn_scheduler(
        scheduler: Option<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<Option<rustpython_host_env::posix::PosixSpawnScheduler>> {
        let Some(obj) = scheduler else {
            return Ok(None);
        };
        if obj.is(&vm.ctx.none()) {
            return Ok(None);
        }
        let Some(tuple) = obj.downcast_ref::<PyTuple>() else {
            return Err(vm.new_type_error("scheduler must be a tuple or None"));
        };
        if tuple.as_slice().len() != 2 {
            return Err(vm.new_type_error("A scheduler tuple must have two elements"));
        }
        let policy = if tuple.as_slice()[0].is(&vm.ctx.none()) {
            None
        } else {
            Some(i32::try_from_object(vm, tuple.as_slice()[0].clone())?)
        };
        let param = super::posix_sched::convert_sched_param(&tuple.as_slice()[1], vm)?;
        Ok(Some(rustpython_host_env::posix::PosixSpawnScheduler {
            policy,
            param,
        }))
    }

    #[cfg(any(target_os = "macos", target_env = "musl"))]
    fn parse_posix_spawn_scheduler(
        scheduler: Option<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let Some(obj) = scheduler else {
            return Ok(());
        };
        if obj.is(&vm.ctx.none()) {
            return Ok(());
        }
        let Some(tuple) = obj.downcast_ref::<PyTuple>() else {
            return Err(vm.new_type_error("scheduler must be a tuple or None"));
        };
        if tuple.as_slice().len() != 2 {
            return Err(vm.new_type_error("A scheduler tuple must have two elements"));
        }
        Err(vm.new_not_implemented_error("The scheduler option is not supported in this system."))
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    impl PosixSpawnArgs {
        fn spawn(self, spawnp: bool, vm: &VirtualMachine) -> PyResult<libc::pid_t> {
            use crate::TryFromBorrowedObject;

            let path = self
                .path
                .clone()
                .into_cstring(vm)
                .map_err(|_| vm.new_value_error("path should not have nul bytes"))?;

            let function_name = if spawnp {
                "posix_spawnp"
            } else {
                "posix_spawn"
            };
            if !self.argv.fast_isinstance(vm.ctx.types.list_type)
                && !self.argv.fast_isinstance(vm.ctx.types.tuple_type)
            {
                return Err(
                    vm.new_type_error(format!("{function_name}: argv must be a tuple or list"))
                );
            }

            let mut file_actions = Vec::new();
            if let Some(it) = self.file_actions {
                for action in it.iter(vm)? {
                    let action = action?;
                    let (id, args) = action.as_slice().split_first().ok_or_else(|| {
                        vm.new_type_error("Each file_actions element must be a non-empty tuple")
                    })?;
                    let id = i32::try_from_borrowed_object(vm, id)?;
                    let id = PosixSpawnFileActionIdentifier::try_from(id)
                        .map_err(|_| vm.new_type_error("Unknown file_actions identifier"))?;
                    let args: crate::function::FuncArgs = args.to_vec().into();
                    let parsed = match id {
                        PosixSpawnFileActionIdentifier::Open => {
                            let (fd, path, oflag, mode): (_, OsPath, _, _) = args.bind(vm)?;
                            let path = CString::new(path.into_bytes()).map_err(|_| {
                                vm.new_value_error(
                                    "POSIX_SPAWN_OPEN path should not have nul bytes",
                                )
                            })?;
                            rustpython_host_env::posix::PosixSpawnFileAction::Open {
                                fd,
                                path,
                                oflag,
                                mode,
                            }
                        }
                        PosixSpawnFileActionIdentifier::Close => {
                            let (fd,) = args.bind(vm)?;
                            rustpython_host_env::posix::PosixSpawnFileAction::Close { fd }
                        }
                        PosixSpawnFileActionIdentifier::Dup2 => {
                            let (fd, newfd) = args.bind(vm)?;
                            rustpython_host_env::posix::PosixSpawnFileAction::Dup2 { fd, newfd }
                        }
                    };
                    file_actions.push(parsed);
                }
            }

            let collect_signals = |sigs: crate::function::ArgIterable<i32>| {
                let mut collected = Vec::new();
                for sig in sigs.iter(vm)? {
                    let sig = sig?;
                    if !rustpython_host_env::posix::validate_posix_spawn_signal(sig) {
                        return Err(vm.new_value_error(format!("signal number {sig} out of range")));
                    }
                    if !collected.contains(&sig) {
                        collected.push(sig);
                    }
                }
                Ok(collected)
            };

            let setsigdef = self.setsigdef.map(collect_signals).transpose()?;

            #[cfg(all(
                any(target_os = "linux", target_os = "freebsd", target_os = "android"),
                not(target_env = "musl")
            ))]
            let scheduler = parse_posix_spawn_scheduler(self.scheduler, vm)?;
            #[cfg(any(target_os = "macos", target_env = "musl"))]
            parse_posix_spawn_scheduler(self.scheduler, vm)?;

            if self.setsid && !rustpython_host_env::posix::supports_posix_spawn_setsid() {
                return Err(vm.new_not_implemented_error(
                    "setsid parameter is not supported on this platform",
                ));
            }

            let setsigmask = self.setsigmask.map(collect_signals).transpose()?;

            let args = vm.extract_elements_with(&self.argv, |arg| {
                CString::new(OsPath::try_from_object(vm, arg)?.into_bytes())
                    .map_err(|_| vm.new_value_error("path should not have nul bytes"))
            })?;
            let env = if let Some(env_dict) = self.env {
                envp_from_dict(env_dict, vm)?
            } else {
                // env=None means use the current environment

                crate::host_env::os::vars_os()
                    .map(|(k, v)| {
                        let mut entry = k.into_vec();
                        entry.push(b'=');
                        entry.extend(v.into_vec());
                        CString::new(entry).map_err(|_| {
                            vm.new_value_error("environment string contains null byte")
                        })
                    })
                    .collect::<PyResult<Vec<_>>>()?
            };

            let config = rustpython_host_env::posix::PosixSpawnConfig {
                path: &path,
                args: &args,
                env: &env,
                file_actions: &file_actions,
                setsigdef: setsigdef.as_deref(),
                setpgroup: self.setpgroup,
                resetids: self.resetids,
                setsid: self.setsid,
                setsigmask: setsigmask.as_deref(),
                spawnp,
                #[cfg(all(
                    any(target_os = "linux", target_os = "freebsd", target_os = "android"),
                    not(target_env = "musl")
                ))]
                scheduler,
            };
            vm.allow_threads(|| rustpython_host_env::posix::posix_spawn(config))
                .map_err(|err| OSErrorBuilder::with_filename(&err, self.path, vm))
        }
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[pyfunction]
    fn posix_spawn(args: PosixSpawnArgs, vm: &VirtualMachine) -> PyResult<libc::pid_t> {
        args.spawn(false, vm)
    }

    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
    #[pyfunction]
    fn posix_spawnp(args: PosixSpawnArgs, vm: &VirtualMachine) -> PyResult<libc::pid_t> {
        args.spawn(true, vm)
    }

    #[derive(FromArgs)]
    struct StatusArg {
        #[pyarg(any)]
        status: ArgCInt,
    }

    #[pyfunction(name = "WCOREDUMP")]
    fn wcoredump(status: ArgCInt) -> bool {
        rustpython_host_env::posix::wcoredump(status.into_primitive())
    }

    #[pyfunction(name = "WIFCONTINUED")]
    fn wifcontinued(status: StatusArg) -> bool {
        rustpython_host_env::posix::wifcontinued(status.status.into_primitive())
    }

    #[pyfunction(name = "WIFSTOPPED")]
    fn wifstopped(status: StatusArg) -> bool {
        rustpython_host_env::posix::wifstopped(status.status.into_primitive())
    }

    #[pyfunction(name = "WIFSIGNALED")]
    fn wifsignaled(status: StatusArg) -> bool {
        rustpython_host_env::posix::wifsignaled(status.status.into_primitive())
    }

    #[pyfunction(name = "WIFEXITED")]
    fn wifexited(status: StatusArg) -> bool {
        rustpython_host_env::posix::wifexited(status.status.into_primitive())
    }

    #[pyfunction(name = "WEXITSTATUS")]
    fn wexitstatus(status: StatusArg) -> i32 {
        rustpython_host_env::posix::wexitstatus(status.status.into_primitive())
    }

    #[pyfunction(name = "WSTOPSIG")]
    fn wstopsig(status: StatusArg) -> i32 {
        rustpython_host_env::posix::wstopsig(status.status.into_primitive())
    }

    #[pyfunction(name = "WTERMSIG")]
    fn wtermsig(status: StatusArg) -> i32 {
        rustpython_host_env::posix::wtermsig(status.status.into_primitive())
    }

    #[cfg(target_os = "linux")]
    #[derive(FromArgs)]
    struct PidfdOpenArgs {
        #[pyarg(any)]
        pid: libc::pid_t,
        #[pyarg(any, default)]
        flags: u32,
    }

    #[cfg(target_os = "linux")]
    #[pyfunction]
    fn pidfd_open(
        PidfdOpenArgs { pid, flags }: PidfdOpenArgs,
        vm: &VirtualMachine,
    ) -> PyResult<OwnedFd> {
        rustpython_host_env::posix::pidfd_open(pid, flags).map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn waitpid(
        pid: libc::pid_t,
        options: i32,
        vm: &VirtualMachine,
    ) -> PyResult<(libc::pid_t, i32)> {
        let mut status = 0;
        loop {
            let res =
                vm.allow_threads(|| rustpython_host_env::posix::waitpid(pid, &mut status, options));
            match res {
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(err) => return Err(err.into_pyexception(vm)),
                Ok(res) => return Ok((res, status)),
            }
        }
    }

    #[pyfunction]
    fn wait(vm: &VirtualMachine) -> PyResult<(libc::pid_t, i32)> {
        waitpid(-1, 0, vm)
    }

    fn rusage_to_py(
        ru: rustpython_host_env::resource::RUsage,
        vm: &VirtualMachine,
    ) -> PyResult<PyObjectRef> {
        let resource = vm.import("resource", 0)?;
        let struct_rusage = resource.get_attr("struct_rusage", vm)?;
        let tv = |t: rustpython_host_env::resource::timeval| {
            t.tv_sec as f64 + (t.tv_usec as f64 / 1_000_000.0)
        };
        let fields = vm.ctx.new_tuple(vec![
            vm.ctx.new_float(tv(ru.ru_utime)).into(),
            vm.ctx.new_float(tv(ru.ru_stime)).into(),
            vm.ctx.new_int(ru.ru_maxrss).into(),
            vm.ctx.new_int(ru.ru_ixrss).into(),
            vm.ctx.new_int(ru.ru_idrss).into(),
            vm.ctx.new_int(ru.ru_isrss).into(),
            vm.ctx.new_int(ru.ru_minflt).into(),
            vm.ctx.new_int(ru.ru_majflt).into(),
            vm.ctx.new_int(ru.ru_nswap).into(),
            vm.ctx.new_int(ru.ru_inblock).into(),
            vm.ctx.new_int(ru.ru_oublock).into(),
            vm.ctx.new_int(ru.ru_msgsnd).into(),
            vm.ctx.new_int(ru.ru_msgrcv).into(),
            vm.ctx.new_int(ru.ru_nsignals).into(),
            vm.ctx.new_int(ru.ru_nvcsw).into(),
            vm.ctx.new_int(ru.ru_nivcsw).into(),
        ]);
        struct_rusage.call((fields,), vm)
    }

    fn wait_with_rusage<F>(vm: &VirtualMachine, wait: F) -> PyResult<PyTupleRef>
    where
        F: Fn() -> std::io::Result<(libc::pid_t, i32, rustpython_host_env::resource::RUsage)>,
    {
        loop {
            match vm.allow_threads(&wait) {
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(err) => return Err(err.into_pyexception(vm)),
                Ok((pid, status, ru)) => {
                    let rusage = rusage_to_py(ru, vm)?;
                    return Ok(vm.new_tuple((pid, status, rusage)));
                }
            }
        }
    }

    #[derive(FromArgs)]
    struct Wait3Args {
        #[pyarg(any)]
        options: i32,
    }

    #[pyfunction]
    fn wait3(options: Wait3Args, vm: &VirtualMachine) -> PyResult<PyTupleRef> {
        let options = options.options;
        wait_with_rusage(vm, || rustpython_host_env::posix::wait3(options))
    }

    #[derive(FromArgs)]
    struct Wait4Args {
        #[pyarg(any)]
        pid: libc::pid_t,
        #[pyarg(any)]
        options: i32,
    }

    #[pyfunction]
    fn wait4(args: Wait4Args, vm: &VirtualMachine) -> PyResult<PyTupleRef> {
        wait_with_rusage(vm, || {
            rustpython_host_env::posix::wait4(args.pid, args.options)
        })
    }

    #[pyfunction]
    fn kill(pid: i32, signal: isize, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::kill(pid, signal as i32).map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn killpg(pgid: i32, signal: isize, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::killpg(pgid, signal as i32)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn get_terminal_size(
        fd: OptionalArg<ArgCInt>,
        vm: &VirtualMachine,
    ) -> PyResult<_os::TerminalSizeData> {
        let (columns, lines) = rustpython_host_env::posix::get_terminal_size(
            fd.map(ArgCInt::into_primitive)
                .unwrap_or(libc::STDOUT_FILENO),
        )
        .map(|(columns, lines)| (columns.into(), lines.into()))
        .map_err(|err| err.into_pyexception(vm))?;
        Ok(_os::TerminalSizeData { columns, lines })
    }

    #[cfg(target_os = "macos")]
    #[pyfunction]
    fn _fcopyfile(in_fd: i32, out_fd: i32, flags: i32, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::fcopyfile(in_fd, out_fd, flags as u32)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn dup(fd: BorrowedFd<'_>, vm: &VirtualMachine) -> PyResult<OwnedFd> {
        rustpython_host_env::posix::dup_noninheritable(fd).map_err(|e| e.into_pyexception(vm))
    }

    #[derive(FromArgs)]
    struct Dup2Args<'fd> {
        #[pyarg(any)]
        fd: BorrowedFd<'fd>,
        #[pyarg(any)]
        fd2: OwnedFd,
        #[pyarg(any, default = ArgIntoBool::TRUE)]
        inheritable: ArgIntoBool,
    }

    #[pyfunction]
    fn dup2(args: Dup2Args<'_>, vm: &VirtualMachine) -> PyResult<OwnedFd> {
        rustpython_host_env::posix::dup2(args.fd, args.fd2, args.inheritable.into_bool())
            .map_err(|e| e.into_pyexception(vm))
    }

    pub(crate) fn support_funcs() -> Vec<SupportFunc> {
        vec![
            SupportFunc::new(
                "chmod",
                Some(cfg!(not(target_os = "redox"))),
                Some(cfg!(not(target_os = "redox"))),
                Some(cfg!(any(
                    target_os = "macos",
                    target_os = "freebsd",
                    target_os = "netbsd"
                ))),
            ),
            #[cfg(not(target_os = "redox"))]
            SupportFunc::new("chroot", Some(false), None, None),
            SupportFunc::new("chown", Some(true), Some(true), Some(true)),
            SupportFunc::new("lchown", None, None, None),
            SupportFunc::new("fchown", Some(true), None, Some(true)),
            #[cfg(not(any(target_os = "redox", target_os = "wasi")))]
            SupportFunc::new(
                "mkfifo",
                Some(false),
                Some(host_posix::has_mkfifoat()),
                Some(false),
            ),
            #[cfg(not(target_os = "redox"))]
            SupportFunc::new("mknod", Some(true), Some(MKNOD_DIR_FD), Some(false)),
            SupportFunc::new("umask", Some(false), Some(false), Some(false)),
            SupportFunc::new("execv", None, None, None),
            SupportFunc::new("pathconf", Some(true), None, None),
            SupportFunc::new("fpathconf", Some(true), None, None),
            SupportFunc::new("fchdir", Some(true), None, None),
        ]
    }

    #[pyfunction]
    fn getlogin(vm: &VirtualMachine) -> PyResult<crate::builtins::PyStrRef> {
        let login =
            rustpython_host_env::posix::getlogin().map_err(|err| err.into_pyexception(vm))?;
        vm.fsdecode(std::ffi::OsString::from_vec(login.into_bytes()))
    }

    // cfg from nix
    #[cfg(any(
        target_os = "android",
        target_os = "freebsd",
        target_os = "linux",
        target_os = "openbsd"
    ))]
    #[pyfunction]
    fn getgrouplist(
        user: PyUtf8StrRef,
        group: u32,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<PyObjectRef>> {
        let user = user.to_cstring(vm)?;
        let group_ids = rustpython_host_env::posix::getgrouplist(&user, group)
            .map_err(|err| err.into_pyexception(vm))?;
        Ok(group_ids.into_iter().map(|gid| vm.new_pyobj(gid)).collect())
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct GetPriorityArgs {
        #[pyarg(any)]
        which: ArgCInt,
        #[pyarg(any)]
        who: ArgCInt,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn getpriority(args: GetPriorityArgs, vm: &VirtualMachine) -> PyResult {
        let GetPriorityArgs { which, who } = args;
        rustpython_host_env::posix::getpriority(which.into_primitive(), who.into_primitive())
            .map(|retval| vm.ctx.new_int(retval).into())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(FromArgs)]
    struct SetPriorityArgs {
        #[pyarg(any)]
        which: ArgCInt,
        #[pyarg(any)]
        who: ArgCInt,
        #[pyarg(any)]
        priority: ArgCInt,
    }

    #[cfg(not(target_os = "redox"))]
    #[pyfunction]
    fn setpriority(args: SetPriorityArgs, vm: &VirtualMachine) -> PyResult<()> {
        let SetPriorityArgs {
            which,
            who,
            priority,
        } = args;
        rustpython_host_env::posix::setpriority(
            which.into_primitive(),
            who.into_primitive(),
            priority.into_primitive(),
        )
        .map_err(|err| err.into_pyexception(vm))
    }

    // CPython's conv_confname looks up the current module table before
    // converting its value with PyLong_AsInt.
    fn confname(
        module: &Py<PyModule>,
        name: PyObjectRef,
        table: &'static str,
        vm: &VirtualMachine,
    ) -> PyResult<i32> {
        let name = if name.downcast_ref::<PyStr>().is_some() {
            module
                .get_attr(table, vm)?
                .get_item(name.as_object(), vm)
                .map_err(|_| vm.new_value_error("unrecognized configuration name"))?
        } else {
            name
        };
        let index = name.try_index_opt(vm).ok_or_else(|| {
            vm.new_type_error("configuration names must be strings or integers")
        })??;
        ArgCInt::try_from_object(vm, index.into()).map(ArgCInt::into_primitive)
    }

    // Mirror the libc pathconf constants as Python-facing names.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, EnumIter, EnumString)]
    #[repr(i32)]
    #[allow(non_camel_case_types)]
    pub enum PathconfVar {
        #[cfg(any(
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "linux",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "redox"
        ))]
        /// Minimum number of bits needed to represent, as a signed integer value,
        /// the maximum size of a regular file allowed in the specified directory.
        PC_FILESIZEBITS = host_posix::_PC_FILESIZEBITS,
        /// Maximum number of links to a single file.
        PC_LINK_MAX = host_posix::_PC_LINK_MAX,
        /// Maximum number of bytes in a terminal canonical input line.
        PC_MAX_CANON = host_posix::_PC_MAX_CANON,
        /// Minimum number of bytes for which space is available in a terminal input
        /// queue; therefore, the maximum number of bytes a conforming application
        /// may require to be typed as input before reading them.
        PC_MAX_INPUT = host_posix::_PC_MAX_INPUT,
        /// Maximum number of bytes in a filename (not including the terminating
        /// null of a filename string).
        PC_NAME_MAX = host_posix::_PC_NAME_MAX,
        /// Maximum number of bytes the implementation will store as a pathname in a
        /// user-supplied buffer of unspecified size, including the terminating null
        /// character. Minimum number the implementation will accept as the maximum
        /// number of bytes in a pathname.
        PC_PATH_MAX = host_posix::_PC_PATH_MAX,
        /// Maximum number of bytes that is guaranteed to be atomic when writing to
        /// a pipe.
        PC_PIPE_BUF = host_posix::_PC_PIPE_BUF,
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
        /// Symbolic links can be created.
        PC_2_SYMLINKS = host_posix::_PC_2_SYMLINKS,
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "linux",
            target_os = "openbsd",
            target_os = "redox"
        ))]
        /// Minimum number of bytes of storage actually allocated for any portion of
        /// a file.
        PC_ALLOC_SIZE_MIN = host_posix::_PC_ALLOC_SIZE_MIN,
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "linux",
            target_os = "openbsd"
        ))]
        /// Recommended increment for file transfer sizes between the
        /// `POSIX_REC_MIN_XFER_SIZE` and `POSIX_REC_MAX_XFER_SIZE` values.
        PC_REC_INCR_XFER_SIZE = host_posix::_PC_REC_INCR_XFER_SIZE,
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "linux",
            target_os = "openbsd",
            target_os = "redox"
        ))]
        /// Maximum recommended file transfer size.
        PC_REC_MAX_XFER_SIZE = host_posix::_PC_REC_MAX_XFER_SIZE,
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "linux",
            target_os = "openbsd",
            target_os = "redox"
        ))]
        /// Minimum recommended file transfer size.
        PC_REC_MIN_XFER_SIZE = host_posix::_PC_REC_MIN_XFER_SIZE,
        #[cfg(any(
            target_os = "android",
            target_os = "dragonfly",
            target_os = "freebsd",
            target_os = "linux",
            target_os = "openbsd",
            target_os = "redox"
        ))]
        ///  Recommended file transfer buffer alignment.
        PC_REC_XFER_ALIGN = host_posix::_PC_REC_XFER_ALIGN,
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
        /// Maximum number of bytes in a symbolic link.
        PC_SYMLINK_MAX = host_posix::_PC_SYMLINK_MAX,
        /// The use of `chown` and `fchown` is restricted to a process with
        /// appropriate privileges, and to changing the group ID of a file only to
        /// the effective group ID of the process or to one of its supplementary
        /// group IDs.
        PC_CHOWN_RESTRICTED = host_posix::_PC_CHOWN_RESTRICTED,
        /// Pathname components longer than {NAME_MAX} generate an error.
        PC_NO_TRUNC = host_posix::_PC_NO_TRUNC,
        /// This symbol shall be defined to be the value of a character that shall
        /// disable terminal special character handling.
        PC_VDISABLE = host_posix::_PC_VDISABLE,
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
        /// Asynchronous input or output operations may be performed for the
        /// associated file.
        PC_ASYNC_IO = host_posix::_PC_ASYNC_IO,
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
        /// Prioritized input or output operations may be performed for the
        /// associated file.
        PC_PRIO_IO = host_posix::_PC_PRIO_IO,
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
        /// Synchronized input or output operations may be performed for the
        /// associated file.
        PC_SYNC_IO = host_posix::_PC_SYNC_IO,
        #[cfg(any(target_os = "dragonfly", target_os = "openbsd"))]
        /// The resolution in nanoseconds for all file timestamps.
        PC_TIMESTAMP_RESOLUTION = host_posix::_PC_TIMESTAMP_RESOLUTION,
    }

    #[derive(FromArgs)]
    struct PathconfArgs {
        #[pyarg(any)]
        path: PyObjectRef,
        #[pyarg(any)]
        name: PyObjectRef,
    }

    #[pyfunction]
    fn pathconf(
        module: &Py<PyModule>,
        PathconfArgs { path, name }: PathconfArgs,
        vm: &VirtualMachine,
    ) -> PyResult<libc::c_long> {
        let converter = PathConverter::new().function("pathconf");
        let target = match converter.try_match_str_bytes(path.clone(), vm)? {
            Ok(path) => Either::A(path),
            Err(obj) => match obj.try_index_opt(vm) {
                Some(index) => {
                    warn_if_bool_fd(&obj, vm)?;
                    let index = index?;
                    let fd = i32::try_from(index.as_bigint()).map_err(|_| {
                        let message = if index.as_bigint().sign() == rustpython_bigint::Sign::Minus
                        {
                            "fd is less than minimum"
                        } else {
                            "fd is greater than maximum"
                        };
                        vm.new_overflow_error(message)
                    })?;
                    // path_t accepts negative file descriptors. fpathconf(2)
                    // decides whether they are invalid for the selected name.
                    Either::B(fd)
                }
                None => Either::A(converter.try_pathlike(obj, true, vm)?),
            },
        };
        let name = confname(module, name, "pathconf_names", vm)?;
        let (result, filename) = match target {
            Either::A(path) => {
                let result = host_posix::pathconf(&path.clone().into_cstring(vm)?, name);
                (result, Either::A(path))
            }
            Either::B(fd) => (host_posix::fpathconf(fd, name), Either::B(path)),
        };
        // libc uses -1 without errno for an indeterminate limit.
        result.map(|value| value.unwrap_or(-1)).map_err(|err| {
            // EINVAL can be caused by the name, not only the path.
            if err.raw_os_error() == Some(libc::EINVAL) {
                return err.into_pyexception(vm);
            }
            match filename {
                Either::A(path) => OSErrorBuilder::with_filename(&err, path, vm),
                Either::B(path) => err
                    .to_os_error_builder(vm)
                    .filename(path)
                    .build(vm)
                    .upcast(),
            }
        })
    }

    #[pyfunction]
    fn fpathconf(
        module: &Py<PyModule>,
        Fildes(fd): Fildes,
        name: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<libc::c_long> {
        let name = confname(module, name, "pathconf_names", vm)?;
        host_posix::fpathconf(fd, name)
            .map(|value| value.unwrap_or(-1))
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyattr]
    fn pathconf_names(vm: &VirtualMachine) -> PyDictRef {
        let pathname = vm.ctx.new_dict();
        for variant in PathconfVar::iter() {
            // get the name of variant as a string to use as the dictionary key
            let key = vm.ctx.new_str(format!("{variant:?}"));
            // get the enum from the string and convert it to an integer for the dictionary value
            let value = vm.ctx.new_int(variant as i32);
            pathname
                .set_item(&*key, value.into(), vm)
                .expect("dict set_item unexpectedly failed");
        }
        pathname
    }

    #[cfg(not(target_os = "redox"))]
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, EnumIter, EnumString)]
    #[repr(i32)]
    #[allow(non_camel_case_types)]
    pub enum SysconfVar {
        SC_2_CHAR_TERM = host_posix::_SC_2_CHAR_TERM,
        SC_2_C_BIND = host_posix::_SC_2_C_BIND,
        SC_2_C_DEV = host_posix::_SC_2_C_DEV,
        SC_2_FORT_DEV = host_posix::_SC_2_FORT_DEV,
        SC_2_FORT_RUN = host_posix::_SC_2_FORT_RUN,
        SC_2_LOCALEDEF = host_posix::_SC_2_LOCALEDEF,
        SC_2_SW_DEV = host_posix::_SC_2_SW_DEV,
        SC_2_UPE = host_posix::_SC_2_UPE,
        SC_2_VERSION = host_posix::_SC_2_VERSION,
        SC_AIO_LISTIO_MAX = host_posix::_SC_AIO_LISTIO_MAX,
        SC_AIO_MAX = host_posix::_SC_AIO_MAX,
        SC_AIO_PRIO_DELTA_MAX = host_posix::_SC_AIO_PRIO_DELTA_MAX,
        SC_ARG_MAX = host_posix::_SC_ARG_MAX,
        SC_ASYNCHRONOUS_IO = host_posix::_SC_ASYNCHRONOUS_IO,
        SC_ATEXIT_MAX = host_posix::_SC_ATEXIT_MAX,
        SC_BC_BASE_MAX = host_posix::_SC_BC_BASE_MAX,
        SC_BC_DIM_MAX = host_posix::_SC_BC_DIM_MAX,
        SC_BC_SCALE_MAX = host_posix::_SC_BC_SCALE_MAX,
        SC_BC_STRING_MAX = host_posix::_SC_BC_STRING_MAX,
        SC_CHILD_MAX = host_posix::_SC_CHILD_MAX,
        SC_CLK_TCK = host_posix::_SC_CLK_TCK,
        SC_COLL_WEIGHTS_MAX = host_posix::_SC_COLL_WEIGHTS_MAX,
        SC_DELAYTIMER_MAX = host_posix::_SC_DELAYTIMER_MAX,
        SC_EXPR_NEST_MAX = host_posix::_SC_EXPR_NEST_MAX,
        SC_FSYNC = host_posix::_SC_FSYNC,
        SC_GETGR_R_SIZE_MAX = host_posix::_SC_GETGR_R_SIZE_MAX,
        SC_GETPW_R_SIZE_MAX = host_posix::_SC_GETPW_R_SIZE_MAX,
        SC_IOV_MAX = host_posix::_SC_IOV_MAX,
        SC_JOB_CONTROL = host_posix::_SC_JOB_CONTROL,
        SC_LINE_MAX = host_posix::_SC_LINE_MAX,
        SC_LOGIN_NAME_MAX = host_posix::_SC_LOGIN_NAME_MAX,
        SC_MAPPED_FILES = host_posix::_SC_MAPPED_FILES,
        SC_MEMLOCK = host_posix::_SC_MEMLOCK,
        SC_MEMLOCK_RANGE = host_posix::_SC_MEMLOCK_RANGE,
        SC_MEMORY_PROTECTION = host_posix::_SC_MEMORY_PROTECTION,
        SC_MESSAGE_PASSING = host_posix::_SC_MESSAGE_PASSING,
        SC_MQ_OPEN_MAX = host_posix::_SC_MQ_OPEN_MAX,
        SC_MQ_PRIO_MAX = host_posix::_SC_MQ_PRIO_MAX,
        SC_NGROUPS_MAX = host_posix::_SC_NGROUPS_MAX,
        SC_NPROCESSORS_CONF = host_posix::_SC_NPROCESSORS_CONF,
        SC_NPROCESSORS_ONLN = host_posix::_SC_NPROCESSORS_ONLN,
        SC_OPEN_MAX = host_posix::_SC_OPEN_MAX,
        SC_PAGE_SIZE = host_posix::_SC_PAGE_SIZE,
        #[cfg(any(
            target_os = "linux",
            target_vendor = "apple",
            target_os = "netbsd",
            target_os = "fuchsia"
        ))]
        SC_PASS_MAX = host_posix::_SC_PASS_MAX,
        SC_PHYS_PAGES = host_posix::_SC_PHYS_PAGES,
        SC_PRIORITIZED_IO = host_posix::_SC_PRIORITIZED_IO,
        SC_PRIORITY_SCHEDULING = host_posix::_SC_PRIORITY_SCHEDULING,
        SC_REALTIME_SIGNALS = host_posix::_SC_REALTIME_SIGNALS,
        SC_RE_DUP_MAX = host_posix::_SC_RE_DUP_MAX,
        SC_RTSIG_MAX = host_posix::_SC_RTSIG_MAX,
        SC_SAVED_IDS = host_posix::_SC_SAVED_IDS,
        SC_SEMAPHORES = host_posix::_SC_SEMAPHORES,
        SC_SEM_NSEMS_MAX = host_posix::_SC_SEM_NSEMS_MAX,
        SC_SEM_VALUE_MAX = host_posix::_SC_SEM_VALUE_MAX,
        SC_SHARED_MEMORY_OBJECTS = host_posix::_SC_SHARED_MEMORY_OBJECTS,
        SC_SIGQUEUE_MAX = host_posix::_SC_SIGQUEUE_MAX,
        SC_STREAM_MAX = host_posix::_SC_STREAM_MAX,
        SC_SYNCHRONIZED_IO = host_posix::_SC_SYNCHRONIZED_IO,
        SC_THREADS = host_posix::_SC_THREADS,
        SC_THREAD_ATTR_STACKADDR = host_posix::_SC_THREAD_ATTR_STACKADDR,
        SC_THREAD_ATTR_STACKSIZE = host_posix::_SC_THREAD_ATTR_STACKSIZE,
        SC_THREAD_DESTRUCTOR_ITERATIONS = host_posix::_SC_THREAD_DESTRUCTOR_ITERATIONS,
        SC_THREAD_KEYS_MAX = host_posix::_SC_THREAD_KEYS_MAX,
        SC_THREAD_PRIORITY_SCHEDULING = host_posix::_SC_THREAD_PRIORITY_SCHEDULING,
        SC_THREAD_PRIO_INHERIT = host_posix::_SC_THREAD_PRIO_INHERIT,
        SC_THREAD_PRIO_PROTECT = host_posix::_SC_THREAD_PRIO_PROTECT,
        SC_THREAD_PROCESS_SHARED = host_posix::_SC_THREAD_PROCESS_SHARED,
        SC_THREAD_SAFE_FUNCTIONS = host_posix::_SC_THREAD_SAFE_FUNCTIONS,
        SC_THREAD_STACK_MIN = host_posix::_SC_THREAD_STACK_MIN,
        SC_THREAD_THREADS_MAX = host_posix::_SC_THREAD_THREADS_MAX,
        SC_TIMERS = host_posix::_SC_TIMERS,
        SC_TIMER_MAX = host_posix::_SC_TIMER_MAX,
        SC_TTY_NAME_MAX = host_posix::_SC_TTY_NAME_MAX,
        SC_TZNAME_MAX = host_posix::_SC_TZNAME_MAX,
        SC_VERSION = host_posix::_SC_VERSION,
        SC_XOPEN_CRYPT = host_posix::_SC_XOPEN_CRYPT,
        SC_XOPEN_ENH_I18N = host_posix::_SC_XOPEN_ENH_I18N,
        SC_XOPEN_LEGACY = host_posix::_SC_XOPEN_LEGACY,
        SC_XOPEN_REALTIME = host_posix::_SC_XOPEN_REALTIME,
        SC_XOPEN_REALTIME_THREADS = host_posix::_SC_XOPEN_REALTIME_THREADS,
        SC_XOPEN_SHM = host_posix::_SC_XOPEN_SHM,
        SC_XOPEN_UNIX = host_posix::_SC_XOPEN_UNIX,
        SC_XOPEN_VERSION = host_posix::_SC_XOPEN_VERSION,
        SC_XOPEN_XCU_VERSION = host_posix::_SC_XOPEN_XCU_VERSION,
        #[cfg(any(
            target_os = "linux",
            target_vendor = "apple",
            target_os = "netbsd",
            target_os = "fuchsia"
        ))]
        SC_XBS5_ILP32_OFF32 = host_posix::_SC_XBS5_ILP32_OFF32,
        #[cfg(any(
            target_os = "linux",
            target_vendor = "apple",
            target_os = "netbsd",
            target_os = "fuchsia"
        ))]
        SC_XBS5_ILP32_OFFBIG = host_posix::_SC_XBS5_ILP32_OFFBIG,
        #[cfg(any(
            target_os = "linux",
            target_vendor = "apple",
            target_os = "netbsd",
            target_os = "fuchsia"
        ))]
        SC_XBS5_LP64_OFF64 = host_posix::_SC_XBS5_LP64_OFF64,
        #[cfg(any(
            target_os = "linux",
            target_vendor = "apple",
            target_os = "netbsd",
            target_os = "fuchsia"
        ))]
        SC_XBS5_LPBIG_OFFBIG = host_posix::_SC_XBS5_LPBIG_OFFBIG,
    }

    #[cfg(target_os = "redox")]
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, EnumIter, EnumString)]
    #[repr(i32)]
    #[allow(non_camel_case_types)]
    pub enum SysconfVar {
        SC_ARG_MAX = host_posix::_SC_ARG_MAX,
        SC_CHILD_MAX = host_posix::_SC_CHILD_MAX,
        SC_CLK_TCK = host_posix::_SC_CLK_TCK,
        SC_NGROUPS_MAX = host_posix::_SC_NGROUPS_MAX,
        SC_OPEN_MAX = host_posix::_SC_OPEN_MAX,
        SC_STREAM_MAX = host_posix::_SC_STREAM_MAX,
        SC_TZNAME_MAX = host_posix::_SC_TZNAME_MAX,
        SC_VERSION = host_posix::_SC_VERSION,
        SC_PAGE_SIZE = host_posix::_SC_PAGE_SIZE,
        SC_RE_DUP_MAX = host_posix::_SC_RE_DUP_MAX,
        SC_LOGIN_NAME_MAX = host_posix::_SC_LOGIN_NAME_MAX,
        SC_TTY_NAME_MAX = host_posix::_SC_TTY_NAME_MAX,
        SC_SYMLOOP_MAX = host_posix::_SC_SYMLOOP_MAX,
        SC_HOST_NAME_MAX = host_posix::_SC_HOST_NAME_MAX,
    }

    impl SysconfVar {
        pub const SC_PAGESIZE: Self = Self::SC_PAGE_SIZE;
    }

    #[cfg(target_os = "macos")]
    #[pyfunction]
    fn confstr(
        module: &Py<PyModule>,
        name: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<Option<crate::builtins::PyStrRef>> {
        let name = confname(module, name, "confstr_names", vm)?;
        host_posix::confstr(name)
            .map_err(|err| err.into_pyexception(vm))?
            .map(|value| vm.fsdecode(std::ffi::OsString::from_vec(value.into_bytes())))
            .transpose()
    }

    #[cfg(target_os = "macos")]
    #[pyattr]
    fn confstr_names(vm: &VirtualMachine) -> PyDictRef {
        let names = vm.ctx.new_dict();
        for &(name, value) in host_posix::CONFSTR_NAMES {
            names
                .set_item(name, vm.ctx.new_int(value).into(), vm)
                .expect("dict set_item unexpectedly failed");
        }
        names
    }

    #[pyfunction]
    fn sysconf(
        module: &Py<PyModule>,
        name: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<libc::c_long> {
        let name = confname(module, name, "sysconf_names", vm)?;
        host_posix::sysconf(name).map_err(|err| err.into_pyexception(vm))
    }

    #[pyattr]
    fn sysconf_names(vm: &VirtualMachine) -> PyDictRef {
        let names = vm.ctx.new_dict();
        for variant in SysconfVar::iter() {
            // get the name of variant as a string to use as the dictionary key
            let key = vm.ctx.new_str(format!("{variant:?}"));
            // get the enum from the string and convert it to an integer for the dictionary value
            let value = vm.ctx.new_int(variant as i32);
            names
                .set_item(&*key, value.into(), vm)
                .expect("dict set_item unexpectedly failed");
        }
        names
            .set_item(
                "SC_PAGESIZE",
                vm.ctx.new_int(SysconfVar::SC_PAGESIZE as i32).into(),
                vm,
            )
            .expect("dict set_item unexpectedly failed");
        names
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[derive(FromArgs)]
    struct SendFileArgs {
        out_fd: i32,
        in_fd: i32,
        #[cfg(target_os = "linux")]
        offset: PyObjectRef,
        #[cfg(target_os = "macos")]
        offset: rustpython_host_env::crt_fd::Offset,
        #[cfg(target_os = "linux")]
        count: isize,
        #[cfg(target_os = "macos")]
        count: i64,
        #[cfg(target_os = "macos")]
        // Missing means an empty header list.
        #[pyarg(any, optional, py_default = "()")]
        headers: OptionalArg<PyObjectRef>,
        #[cfg(target_os = "macos")]
        // Missing means an empty trailer list.
        #[pyarg(any, optional, py_default = "()")]
        trailers: OptionalArg<PyObjectRef>,
        #[cfg(target_os = "macos")]
        #[pyarg(any, default)]
        flags: i32,
    }

    #[cfg(target_os = "linux")]
    #[pyfunction]
    fn sendfile(args: SendFileArgs, vm: &VirtualMachine) -> PyResult {
        if args.count < 0 {
            return Err(vm.new_value_error("count cannot be negative"));
        }
        let mut file_offset = if vm.is_none(&args.offset) {
            None
        } else {
            Some(args.offset.try_into_value(vm)?)
        };

        loop {
            let result = vm.allow_threads(|| {
                rustpython_host_env::posix::sendfile(
                    args.out_fd,
                    args.in_fd,
                    file_offset.as_mut(),
                    args.count as usize,
                )
            });
            match result {
                Ok(written) => return Ok(vm.ctx.new_int(written).into()),
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => vm.check_signals()?,
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn _extract_vec_bytes(
        x: OptionalArg,
        kind: &str,
        vm: &VirtualMachine,
    ) -> PyResult<Option<Vec<crate::function::ArgBytesLike>>> {
        x.into_option()
            .map(|x| {
                let sequence = x.try_sequence(vm).map_err(|_| {
                    vm.new_type_error(format!("sendfile() {kind}s must be a sequence"))
                })?;
                let count = sequence.length(vm)?;
                if count > i32::MAX as usize {
                    return Err(vm.new_overflow_error(format!("sendfile() {kind} is too large")));
                }
                let mut v = Vec::with_capacity(count);
                for index in 0..count {
                    v.push(sequence.get_item(index as isize, vm)?.try_into_value(vm)?);
                }
                Ok(if v.is_empty() { None } else { Some(v) })
            })
            .transpose()
            .map(Option::flatten)
    }

    #[cfg(target_os = "macos")]
    #[pyfunction]
    fn sendfile(args: SendFileArgs, vm: &VirtualMachine) -> PyResult {
        if args.count < 0 {
            return Err(vm.new_value_error("count cannot be negative"));
        }
        let headers = _extract_vec_bytes(args.headers, "header", vm)?;
        let mut count = args.count;
        if let Some(headers) = &headers {
            for header in headers {
                let length = i64::try_from(header.len())
                    .map_err(|_| vm.new_overflow_error("sendfile() header is too large"))?;
                if count >= i64::MAX - length {
                    return Err(vm.new_overflow_error("sendfile() header is too large"));
                }
                count += length;
            }
        }

        let trailers = _extract_vec_bytes(args.trailers, "trailer", vm)?;
        // Complete all Python argument callbacks before snapshotting mutable
        // exporters. No buffer lock may survive another callback or blocking I/O.
        let headers = headers
            .as_ref()
            .map(|v| {
                v.iter()
                    .map(|b| b.borrow_buf_unlocked(vm))
                    .collect::<PyResult<Vec<_>>>()
            })
            .transpose()?;
        let headers = headers
            .as_ref()
            .map(|v| v.iter().map(|borrowed| &**borrowed).collect::<Vec<_>>());
        let headers = headers.as_deref();

        let trailers = trailers
            .as_ref()
            .map(|v| {
                v.iter()
                    .map(|b| b.borrow_buf_unlocked(vm))
                    .collect::<PyResult<Vec<_>>>()
            })
            .transpose()?;
        let trailers = trailers
            .as_ref()
            .map(|v| v.iter().map(|borrowed| &**borrowed).collect::<Vec<_>>());
        let trailers = trailers.as_deref();

        let mut written = count;
        loop {
            let result = vm.allow_threads(|| {
                rustpython_host_env::posix::sendfile(
                    args.in_fd,
                    args.out_fd,
                    args.offset,
                    &mut written,
                    headers,
                    trailers,
                    args.flags,
                )
            });
            match result {
                Ok(()) => return Ok(vm.ctx.new_int(written).into()),
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => vm.check_signals()?,
                // CPython permits partial success only for EAGAIN or EBUSY.
                Err(err)
                    if written != 0
                        && matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EBUSY)) =>
                {
                    return Ok(vm.ctx.new_int(written).into());
                }
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[derive(FromArgs)]
    struct GetRandomArgs {
        #[pyarg(any)]
        size: isize,
        #[pyarg(any, default)]
        flags: core::ffi::c_int,
    }

    #[cfg(target_os = "linux")]
    #[pyfunction]
    fn getrandom(
        GetRandomArgs { size, flags }: GetRandomArgs,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<u8>> {
        let size = usize::try_from(size)
            .map_err(|_| vm.new_os_error(format!("Invalid argument for size: {size}")))?;
        let mut buf = Vec::with_capacity(size);
        unsafe {
            let len = rustpython_host_env::posix::getrandom(
                buf.as_mut_ptr() as *mut libc::c_void,
                size,
                flags as u32,
            )
            .map_err(|_| vm.new_last_os_error())?;
            buf.set_len(len);
        }
        buf.shrink_to_fit();
        Ok(buf)
    }

    pub(crate) fn module_exec(
        vm: &VirtualMachine,
        module: &Py<crate::builtins::PyModule>,
    ) -> PyResult<()> {
        __module_exec(vm, module);
        super::super::os::module_exec(vm, module)?;
        Ok(())
    }

    #[pyfunction]
    fn _is_inputhook_installed() -> bool {
        // TODO: Implement the actual logic here
        false
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "netbsd",
    target_os = "freebsd",
    target_os = "android"
))]
#[pymodule(sub, name = "posix")]
mod posix_sched {
    use crate::{
        AsObject, PyObject, PyObjectRef, PyResult, VirtualMachine,
        builtins::PyTupleRef,
        convert::{IntoPyException, ToPyObject},
        types::{Constructor, PyStructSequence},
    };

    #[derive(FromArgs)]
    struct SchedParamArgs {
        #[pyarg(any)]
        sched_priority: PyObjectRef,
    }

    #[pystruct_sequence_data]
    struct SchedParamData {
        pub sched_priority: PyObjectRef,
    }

    #[pyattr]
    #[pystruct_sequence(name = "sched_param", module = "posix", data = "SchedParamData")]
    struct PySchedParam;

    impl Constructor for PySchedParam {
        type Args = SchedParamArgs;

        fn py_new(
            _cls: &crate::Py<crate::builtins::PyType>,
            SchedParamArgs { sched_priority }: Self::Args,
            _vm: &VirtualMachine,
        ) -> PyResult<Self> {
            Ok(Self(crate::builtins::PyTuple::new_unchecked(
                vec![sched_priority].into_boxed_slice(),
            )))
        }
    }

    #[pyclass(with(PyStructSequence, Constructor))]
    impl PySchedParam {
        #[pymethod]
        fn __reduce__(
            zelf: crate::PyRef<crate::builtins::PyTuple>,
            vm: &VirtualMachine,
        ) -> PyTupleRef {
            vm.new_tuple((zelf.class().to_owned(), (zelf.as_slice()[0].clone(),)))
        }
    }

    #[cfg(not(target_env = "musl"))]
    pub(super) fn convert_sched_param(
        obj: &PyObject,
        vm: &VirtualMachine,
    ) -> PyResult<libc::sched_param> {
        use crate::{
            builtins::{PyInt, PyTuple},
            class::StaticType,
        };
        if !obj.fast_isinstance(PySchedParam::static_type()) {
            return Err(vm.new_type_error("must have a sched_param object"));
        }
        let tuple = obj.downcast_ref::<PyTuple>().unwrap();
        let priority = tuple.as_slice()[0].clone();
        let priority_type = priority.class().name().to_string();
        let value = priority.downcast::<PyInt>().map_err(|_| {
            vm.new_type_error(format!("an integer is required (got type {priority_type})"))
        })?;
        let sched_priority = value.try_to_primitive(vm)?;
        Ok(libc::sched_param { sched_priority })
    }

    #[pyfunction]
    fn sched_getscheduler(pid: libc::pid_t, vm: &VirtualMachine) -> PyResult<i32> {
        rustpython_host_env::posix::sched_getscheduler(pid).map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(not(target_env = "musl"))]
    #[derive(FromArgs)]
    struct SchedSetschedulerArgs {
        #[pyarg(positional)]
        pid: i32,
        #[pyarg(positional)]
        policy: i32,
        #[pyarg(positional)]
        param: PyObjectRef,
    }

    #[cfg(not(target_env = "musl"))]
    #[pyfunction]
    fn sched_setscheduler(args: SchedSetschedulerArgs, vm: &VirtualMachine) -> PyResult<i32> {
        let libc_sched_param = convert_sched_param(&args.param, vm)?;
        rustpython_host_env::posix::sched_setscheduler(args.pid, args.policy, &libc_sched_param)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn sched_getparam(pid: libc::pid_t, vm: &VirtualMachine) -> PyResult<PyTupleRef> {
        let param = rustpython_host_env::posix::sched_getparam(pid)
            .map_err(|err| err.into_pyexception(vm))?;
        Ok(PySchedParam::from_data(
            SchedParamData {
                sched_priority: param.sched_priority.to_pyobject(vm),
            },
            vm,
        ))
    }

    #[cfg(not(target_env = "musl"))]
    #[derive(FromArgs)]
    struct SchedSetParamArgs {
        #[pyarg(positional)]
        pid: i32,
        #[pyarg(positional)]
        param: PyObjectRef,
    }

    #[cfg(not(target_env = "musl"))]
    #[pyfunction]
    fn sched_setparam(args: SchedSetParamArgs, vm: &VirtualMachine) -> PyResult<i32> {
        let libc_sched_param = convert_sched_param(&args.param, vm)?;
        rustpython_host_env::posix::sched_setparam(args.pid, &libc_sched_param)
            .map_err(|err| err.into_pyexception(vm))
    }
}
