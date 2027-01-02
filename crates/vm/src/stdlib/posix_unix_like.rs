#[pymodule(sub, name = "posix")]
pub(crate) mod _posix_unix_like {
    use rustpython_host_env::os::ffi::OsStringExt;
    use std::io;

    use crate::{
        builtins::PyBytesRef,
        function::{ArgBytesLike, PySsize},
    };

    use crate::{
        PyObjectRef, PyResult, VirtualMachine,
        builtins::PyDictRef,
        convert::IntoPyException,
        exceptions::OSErrorBuilder,
        function::{ArgCInt, ArgIntoBool},
        ospath::OsPath,
        stdlib::os::{_os, DirFd, SymlinkArgs},
    };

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
    fn get_inheritable(fd: ArgCInt, vm: &VirtualMachine) -> PyResult<bool> {
        rustpython_host_env::fcntl::get_inheritable_raw(fd.into_primitive())
            .map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn set_inheritable(fd: ArgCInt, inheritable: ArgCInt, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::fcntl::set_inheritable_raw(
            fd.into_primitive(),
            inheritable.into_primitive() != 0,
        )
        .map_err(|err| err.into_pyexception(vm))
    }

    #[pyattr]
    fn environ(vm: &VirtualMachine) -> PyDictRef {
        _create_environ(vm)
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
    fn symlink(args: SymlinkArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let src = args.src.clone().into_cstring(vm)?;
        let dst = args.dst.clone().into_cstring(vm)?;
        let src_obj = args.src.filename(vm)?;
        let dst_obj = args.dst.filename(vm)?;
        let audit_fd = args.dir_fd.get_opt().map_or(-1, |fd| fd.as_raw());
        vm.audit("os.symlink", || (src_obj, dst_obj, audit_fd))?;
        rustpython_host_env::posix::symlinkat(&src, args.dir_fd.get().into(), &dst)
            .map_err(|err| OSErrorBuilder::with_filenames(&err, &args.src, &args.dst, vm))
    }

    #[derive(FromArgs)]
    struct RemoveArgs<'a> {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(flatten)]
        dir_fd: DirFd<'a, { _os::UNLINK_DIR_FD as usize }>,
    }

    #[pyfunction]
    #[pyfunction(name = "unlink")]
    fn remove(args: RemoveArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::unlinkat(args.dir_fd.get_opt(), &args.path)
            .map_err(|err| OSErrorBuilder::with_filename(&err, args.path, vm))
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

    #[cfg(target_os = "wasi")]
    #[pyattr]
    use rustpython_host_env::posix::{
        POSIX_FADV_DONTNEED, POSIX_FADV_NOREUSE, POSIX_FADV_NORMAL, POSIX_FADV_RANDOM,
        POSIX_FADV_SEQUENTIAL, POSIX_FADV_WILLNEED,
    };

    // Clinic's Py_off_t_converter uses PyLong_AsLong or PyLong_AsLongLong.
    #[cfg(any(target_os = "linux", target_os = "wasi"))]
    struct ArgFileOffset(libc::off_t);

    #[cfg(any(target_os = "linux", target_os = "wasi"))]
    impl crate::convert::TryFromObject for ArgFileOffset {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            let index = obj.try_index(vm)?;
            let value = libc::off_t::try_from(index.as_bigint()).map_err(|_| {
                let message = if size_of::<core::ffi::c_long>() < size_of::<libc::off_t>() {
                    "int too big to convert"
                } else {
                    "Python int too large to convert to C long"
                };
                vm.new_overflow_error(message)
            })?;
            Ok(Self(value))
        }
    }

    #[cfg(any(target_os = "linux", target_os = "wasi"))]
    fn retry_posix_file_operation(
        vm: &VirtualMachine,
        mut operation: impl FnMut() -> io::Result<()>,
    ) -> PyResult<()> {
        loop {
            match vm.allow_threads(&mut operation) {
                Ok(()) => return Ok(()),
                Err(err) if err.raw_os_error() == Some(libc::EINTR) => vm.check_signals()?,
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "wasi"))]
    #[pyfunction]
    fn posix_fadvise(
        fd: ArgCInt,
        offset: ArgFileOffset,
        length: ArgFileOffset,
        advice: ArgCInt,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        retry_posix_file_operation(vm, || {
            rustpython_host_env::posix::posix_fadvise(
                fd.into_primitive(),
                offset.0,
                length.0,
                advice.into_primitive(),
            )
        })
    }

    #[cfg(target_os = "linux")]
    #[pyfunction]
    fn posix_fallocate(
        fd: ArgCInt,
        offset: ArgFileOffset,
        length: ArgFileOffset,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        retry_posix_file_operation(vm, || {
            rustpython_host_env::posix::posix_fallocate(fd.into_primitive(), offset.0, length.0)
        })
    }
}
