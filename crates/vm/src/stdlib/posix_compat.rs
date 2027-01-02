// spell-checker:disable

//! `posix` compatible module for `not(any(unix, windows))`

pub(crate) use module::module_def;

#[pymodule(name = "posix", with(
    super::os::_os,
    #[cfg(any(unix, target_os = "wasi"))]
    super::posix_unix_like::_posix_unix_like,
))]
pub(crate) mod module {
    #[cfg(target_os = "wasi")]
    use crate::{
        AsObject, TryFromObject,
        function::{ArgCInt, ArgIntoBool, OptionalArg},
        ospath::PathConverter,
        stdlib::os::{AccessPath, warn_if_bool_fd},
    };
    use crate::{
        Py, PyObjectRef, PyResult, VirtualMachine,
        stdlib::os::{SupportFunc, SymlinkArgs},
    };
    #[cfg(not(target_os = "wasi"))]
    use crate::{builtins::PyStrRef, ospath::OsPath, stdlib::os::DirFd};

    #[cfg(target_os = "wasi")]
    #[pyfunction]
    fn uname(vm: &VirtualMachine) -> PyResult<super::super::os::_os::UnameResultData> {
        use crate::convert::IntoPyException;
        let info =
            rustpython_host_env::posix::uname_info().map_err(|err| err.into_pyexception(vm))?;
        Ok(super::super::os::_os::UnameResultData {
            sysname: info.sysname,
            nodename: info.nodename,
            release: info.release,
            version: info.version,
            machine: info.machine,
        })
    }

    #[cfg(target_os = "wasi")]
    #[derive(FromArgs)]
    struct ChmodArgs {
        #[pyarg(any)]
        path: PyObjectRef,
        #[pyarg(any)]
        mode: PyObjectRef,
        #[pyarg(named, default = None)]
        dir_fd: Option<PyObjectRef>,
        #[pyarg(named, optional, py_default = "(os.name != 'nt')")]
        follow_symlinks: OptionalArg<PyObjectRef>,
    }

    #[cfg(target_os = "wasi")]
    #[pyfunction]
    fn chmod(args: ChmodArgs, vm: &VirtualMachine) -> PyResult<()> {
        // Keep the clinic conversion order even though WASI has no chmod syscall.
        let path = PathConverter::new()
            .function("chmod")
            .argument("path")
            .try_path(args.path, vm)?;
        let mode = args.mode.try_index(vm)?;
        let mode = i32::try_from(mode.as_bigint())
            .map_err(|_| vm.new_overflow_error("Python int too large to convert to C int"))?;
        if let Some(dir_fd) = args.dir_fd {
            super::super::os::warn_if_bool_fd(&dir_fd, vm)?;
            let fd = dir_fd.try_index_opt(vm).unwrap_or_else(|| {
                Err(vm.new_type_error(format!(
                    "argument should be integer or None, not {}",
                    dir_fd.class().name()
                )))
            })?;
            let fd = i32::try_from(fd.as_bigint()).map_err(|_| {
                vm.new_overflow_error(if fd.as_bigint().sign() == rustpython_bigint::Sign::Minus {
                    "fd is less than minimum"
                } else {
                    "fd is greater than maximum"
                })
            })?;
            if fd != rustpython_host_env::os::AT_FDCWD {
                return Err(vm.new_not_implemented_error("dir_fd unavailable on this platform"));
            }
        }
        let follow_symlinks = match args.follow_symlinks {
            OptionalArg::Present(value) => value.try_to_bool(vm)?,
            OptionalArg::Missing => true,
        };
        if !follow_symlinks {
            return Err(
                vm.new_not_implemented_error("chmod: follow_symlinks unavailable on this platform")
            );
        }
        let filename = path.filename(vm)?;
        vm.audit("os.chmod", || (filename, mode, -1))?;
        // CPython 3.15 posixmodule.c explicitly ignores the absent WASI syscall
        // after argument conversion and auditing. No supports_* capability is set.
        Ok(())
    }

    #[cfg(not(target_os = "wasi"))]
    #[derive(FromArgs)]
    struct AccessArgs<'a> {
        #[pyarg(any)]
        path: PyStrRef,
        #[pyarg(any)]
        mode: u8,
        #[pyarg(flatten)]
        dir_fd: DirFd<'a, 0>,
        #[pyarg(named, default)]
        effective_ids: bool,
        #[pyarg(named, default = true)]
        follow_symlinks: bool,
    }

    #[cfg(not(target_os = "wasi"))]
    #[pyfunction]
    pub(super) fn access(args: AccessArgs<'_>, vm: &VirtualMachine) -> PyResult<bool> {
        let [] = args.dir_fd.0;
        let _ = (
            args.path,
            args.mode,
            args.effective_ids,
            args.follow_symlinks,
        );
        os_unimpl("os.access", vm)
    }

    // Pass the raw fd through: libc ignores it for an absolute path.
    #[cfg(target_os = "wasi")]
    struct AccessDirFd(i32);

    #[cfg(target_os = "wasi")]
    impl TryFromObject for AccessDirFd {
        fn try_from_object(vm: &VirtualMachine, fd: PyObjectRef) -> PyResult<Self> {
            warn_if_bool_fd(&fd, vm)?;
            fd.try_index_opt(vm)
                .unwrap_or_else(|| {
                    Err(vm.new_type_error(format!(
                        "argument should be integer or None, not {}",
                        fd.class().name()
                    )))
                })?
                .try_to_primitive::<i32>(vm)
                .map(Self)
        }
    }

    #[cfg(target_os = "wasi")]
    #[derive(FromArgs)]
    struct AccessArgs {
        #[pyarg(any)]
        path: AccessPath,
        #[pyarg(any)]
        mode: ArgCInt,
        #[pyarg(named, default = None)]
        dir_fd: Option<AccessDirFd>,
        #[pyarg(named, default = ArgIntoBool::FALSE)]
        effective_ids: ArgIntoBool,
        #[pyarg(named, default = ArgIntoBool::TRUE)]
        follow_symlinks: ArgIntoBool,
    }

    #[cfg(target_os = "wasi")]
    #[pyfunction]
    fn access(args: AccessArgs, vm: &VirtualMachine) -> PyResult<bool> {
        let path = args.path.0.into_cstring(vm)?;
        Ok(rustpython_host_env::posix::check_access_raw(
            args.dir_fd.map(|fd| fd.0),
            &path,
            args.mode.into_primitive(),
            args.effective_ids.into_bool(),
            args.follow_symlinks.into_bool(),
        ))
    }

    #[cfg(not(target_os = "wasi"))]
    #[derive(FromArgs)]
    struct RemoveArgs<'a> {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(flatten)]
        dir_fd: DirFd<'a, 0>,
    }

    #[cfg(not(target_os = "wasi"))]
    #[pyfunction]
    #[pyfunction(name = "unlink")]
    fn remove(args: RemoveArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let [] = args.dir_fd.0;
        fs::remove_file(&args.path).map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    pub(super) fn symlink(_args: SymlinkArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        os_unimpl("os.symlink", vm)
    }

    #[allow(dead_code)]
    fn os_unimpl<T>(func: &str, vm: &VirtualMachine) -> PyResult<T> {
        Err(vm.new_os_error(format!("{func} is not supported on this platform")))
    }

    #[cfg(target_os = "wasi")]
    fn conf_names(names: &[(&str, i32)], vm: &VirtualMachine) -> crate::builtins::PyDictRef {
        let result = vm.ctx.new_dict();
        for &(name, value) in names {
            result
                .set_item(name, vm.ctx.new_int(value).into(), vm)
                .expect("dict set_item unexpectedly failed");
        }
        result
    }

    #[cfg(target_os = "wasi")]
    #[pyattr]
    fn sysconf_names(vm: &VirtualMachine) -> crate::builtins::PyDictRef {
        conf_names(rustpython_host_env::posix::SYSCONF_NAMES, vm)
    }

    #[cfg(target_os = "wasi")]
    #[pyattr]
    fn pathconf_names(vm: &VirtualMachine) -> crate::builtins::PyDictRef {
        conf_names(rustpython_host_env::posix::PATHCONF_NAMES, vm)
    }

    pub(crate) fn support_funcs() -> Vec<SupportFunc> {
        vec![
            #[cfg(target_os = "wasi")]
            SupportFunc::new("pathconf", Some(true), None, None),
        ]
    }

    pub(crate) fn module_exec(
        vm: &VirtualMachine,
        module: &Py<crate::builtins::PyModule>,
    ) -> PyResult<()> {
        __module_exec(vm, module);
        super::super::os::module_exec(vm, module)?;
        Ok(())
    }
}
