#[pymodule(sub, name = "posix")]
pub(crate) mod _posix_unix_like {
    use rustpython_host_env::os::ffi::OsStringExt;
    use rustpython_host_env::posix as host_posix;
    use std::io;

    use crate::{
        builtins::PyBytesRef,
        function::{ArgBytesLike, PySsize},
    };

    use crate::{
        AsObject, Py, PyObjectRef, PyResult, VirtualMachine,
        builtins::{PyDictRef, PyModule, PyStr},
        convert::{IntoPyException, TryFromObject},
        exceptions::{OSErrorBuilder, ToOSErrorBuilder},
        function::{ArgCInt, ArgIntoBool, Either},
        ospath::{OsPath, PathConverter},
        stdlib::{
            _io::Fildes,
            os::{_os, DirFd, warn_if_bool_fd},
        },
    };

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

    #[cfg(any(
        target_os = "macos",
        target_os = "wasi",
        all(target_os = "linux", target_env = "gnu")
    ))]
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

    #[cfg(any(
        target_os = "macos",
        target_os = "wasi",
        all(target_os = "linux", target_env = "gnu")
    ))]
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

    #[pyfunction]
    fn sched_yield(vm: &VirtualMachine) -> PyResult<()> {
        rustpython_host_env::posix::sched_yield().map_err(|e| e.into_pyexception(vm))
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
