#[pymodule(sub, name = "posix")]
pub(crate) mod _posix_unix_like {
    use rustpython_host_env::os::ffi::OsStringExt;

    use crate::{
        PyObjectRef, PyResult, VirtualMachine,
        builtins::PyDictRef,
        convert::IntoPyException,
        exceptions::OSErrorBuilder,
        function::{ArgCInt, ArgIntoBool},
        ospath::OsPath,
        stdlib::os::{_os, DirFd},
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
}
