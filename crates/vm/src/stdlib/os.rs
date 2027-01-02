// spell-checker:disable
#![allow(unreachable_pub)]

use crate::{
    AsObject, Py, PyObject, PyObjectRef, PyPayload, PyResult, TryFromObject, VirtualMachine,
    builtins::{PyModule, PySet},
    convert::{IntoPyException, ToPyException, ToPyObject},
    function::{ArgIntoBool, ArgumentError, FromArgs, FuncArgs, Param},
    host_env::{crt_fd, posix::RawMode},
    ospath::{OsPath, PathConverter},
};
use core::marker::PhantomData;

#[cfg(not(target_os = "wasi"))]
pub(crate) fn fs_metadata<P: AsRef<std::path::Path>>(
    path: P,
    follow_symlink: bool,
) -> std::io::Result<std::fs::Metadata> {
    if follow_symlink {
        crate::host_env::fs::metadata(path.as_ref())
    } else {
        crate::host_env::fs::symlink_metadata(path.as_ref())
    }
}

use crate::host_env::os::AT_FDCWD;

const DEFAULT_DIR_FD: crt_fd::Borrowed<'static> = unsafe { crt_fd::Borrowed::borrow_raw(AT_FDCWD) };

pub trait DirFdKeyword: Clone + Copy + Eq + PartialEq {
    const NAME: &'static str;
    const PARAMS: &'static [Param] = &[Param::keyword_only(
        Self::NAME,
        Some(crate::function::DefaultRepr::None),
    )];
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct DefaultDirFd;
impl DirFdKeyword for DefaultDirFd {
    const NAME: &'static str = "dir_fd";
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct SrcDirFd;
impl DirFdKeyword for SrcDirFd {
    const NAME: &'static str = "src_dir_fd";
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct DstDirFd;
impl DirFdKeyword for DstDirFd {
    const NAME: &'static str = "dst_dir_fd";
}

// XXX: AVAILABLE should be a bool, but we can't yet have it as a bool and just cast it to usize
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct DirFd<'fd, const AVAILABLE: usize, KW: DirFdKeyword = DefaultDirFd>(
    pub(crate) [crt_fd::Borrowed<'fd>; AVAILABLE],
    PhantomData<KW>,
);

impl<const AVAILABLE: usize, KW: DirFdKeyword> Default for DirFd<'_, AVAILABLE, KW> {
    fn default() -> Self {
        Self([DEFAULT_DIR_FD; AVAILABLE], PhantomData)
    }
}

// not used on all platforms
#[allow(unused)]
impl<'fd, KW: DirFdKeyword> DirFd<'fd, 1, KW> {
    #[inline(always)]
    pub(crate) fn get_opt(self) -> Option<crt_fd::Borrowed<'fd>> {
        let [fd] = self.0;
        (fd != DEFAULT_DIR_FD).then_some(fd)
    }

    #[inline]
    pub(crate) fn raw_opt(self) -> Option<i32> {
        self.get_opt().map(|fd| fd.as_raw())
    }

    #[inline(always)]
    pub(crate) const fn get(self) -> crt_fd::Borrowed<'fd> {
        let [fd] = self.0;
        fd
    }
}

impl<const AVAILABLE: usize, KW: DirFdKeyword> FromArgs for DirFd<'_, AVAILABLE, KW> {
    const PARAMS: Option<&'static [Param]> = Some(KW::PARAMS);

    fn arity() -> core::ops::RangeInclusive<usize> {
        0..=0
    }

    fn from_args(vm: &VirtualMachine, args: &mut FuncArgs) -> Result<Self, ArgumentError> {
        let fd = match args.take_keyword(KW::NAME) {
            Some(o) if vm.is_none(&o) => Ok(DEFAULT_DIR_FD),
            None => Ok(DEFAULT_DIR_FD),
            Some(o) => {
                warn_if_bool_fd(&o, vm).map_err(Into::<ArgumentError>::into)?;
                let fd = o.try_index_opt(vm).unwrap_or_else(|| {
                    Err(vm.new_type_error(format!(
                        "argument should be integer or None, not {}",
                        o.class().name()
                    )))
                })?;
                let fd = fd.try_to_primitive(vm)?;
                unsafe { crt_fd::Borrowed::try_borrow_raw(fd) }
            }
        };
        if AVAILABLE == 0 && fd.as_ref().is_ok_and(|&fd| fd != DEFAULT_DIR_FD) {
            return Err(vm
                .new_not_implemented_error("dir_fd unavailable on this platform")
                .into());
        }
        let fd = fd.map_err(|e| e.to_pyexception(vm))?;
        Ok(Self([fd; AVAILABLE], PhantomData))
    }
}

#[derive(FromArgs)]
pub(crate) struct SymlinkArgs<'fd> {
    #[cfg_attr(not(any(unix, windows, target_os = "wasi")), expect(unused))]
    pub src: OsPath,
    #[cfg_attr(not(any(unix, windows, target_os = "wasi")), expect(unused))]
    pub dst: OsPath,
    #[cfg_attr(not(windows), expect(unused))]
    #[pyarg(any, default = ArgIntoBool::FALSE)]
    pub target_is_directory: ArgIntoBool,
    #[cfg_attr(not(any(unix, target_os = "wasi")), expect(unused))]
    #[pyarg(flatten)]
    pub dir_fd: DirFd<'fd, { _os::SYMLINK_DIR_FD as usize }>,
}

#[derive(FromArgs)]
pub(super) struct FollowSymlinks(
    #[pyarg(named, name = "follow_symlinks", default = true)] pub bool,
);

pub(super) struct AccessPath(pub(super) OsPath);

impl TryFromObject for AccessPath {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        PathConverter::new()
            .function("access")
            .try_path_inner(obj, false, vm)
            .map(Self)
    }
}

#[cfg(any(unix, windows))]
#[derive(FromArgs)]
pub(super) struct AccessArgs<'fd> {
    #[pyarg(any)]
    pub(super) path: AccessPath,
    #[pyarg(any)]
    pub(super) mode: crate::function::ArgCInt,
    #[cfg_attr(target_os = "android", expect(unused))]
    #[pyarg(flatten)]
    pub(super) dir_fd: DirFd<'fd, { _os::ACCESS_DIR_FD as usize }>,
    #[pyarg(named, default = ArgIntoBool::FALSE)]
    pub(super) effective_ids: ArgIntoBool,
    #[pyarg(named, default = ArgIntoBool::TRUE)]
    pub(super) follow_symlinks: ArgIntoBool,
}

#[cfg(not(windows))]
fn bytes_as_os_str<'a>(b: &'a [u8], vm: &VirtualMachine) -> PyResult<&'a std::ffi::OsStr> {
    rustpython_host_env::os::bytes_as_os_str(b).map_err(|e| {
        vm.new_unicode_decode_error(
            vm.ctx.new_str("utf-8"),
            vm.ctx.new_bytes(b.to_vec()),
            e.valid_up_to(),
            e.error_len().map_or(b.len(), |n| e.valid_up_to() + n),
            vm.ctx.new_str("can't decode path for utf-8"),
        )
    })
}

pub(crate) fn warn_if_bool_fd(obj: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
    use crate::class::StaticType;
    if obj
        .class()
        .is(crate::builtins::bool_::PyBool::static_type())
    {
        crate::stdlib::_warnings::warn(
            vm.ctx.exceptions.runtime_warning,
            "bool is used as a file descriptor".to_owned(),
            1,
            vm,
        )?;
    }
    Ok(())
}

impl TryFromObject for crt_fd::Owned {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        warn_if_bool_fd(&obj, vm)?;
        let fd = crt_fd::Raw::try_from_object(vm, obj)?;
        unsafe { Self::try_from_raw(fd) }.map_err(|e| e.into_pyexception(vm))
    }
}

impl TryFromObject for crt_fd::Borrowed<'_> {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        warn_if_bool_fd(&obj, vm)?;
        let fd = crt_fd::Raw::try_from_object(vm, obj)?;
        unsafe { crt_fd::Borrowed::try_borrow_raw(fd) }.map_err(|e| e.into_pyexception(vm))
    }
}

impl ToPyObject for crt_fd::Owned {
    fn to_pyobject(self, vm: &VirtualMachine) -> PyObjectRef {
        self.into_raw().to_pyobject(vm)
    }
}

impl ToPyObject for crt_fd::Borrowed<'_> {
    fn to_pyobject(self, vm: &VirtualMachine) -> PyObjectRef {
        self.as_raw().to_pyobject(vm)
    }
}

#[pymodule(sub, name = "posix")]
pub(super) mod _os {
    use super::{
        AT_FDCWD, DefaultDirFd, DirFd, DirFdKeyword, DstDirFd, FollowSymlinks, RawMode, SrcDirFd,
        SupportFunc, warn_if_bool_fd,
    };
    #[cfg(not(windows))]
    use crate::exceptions;
    use crate::host_env::fileutils::StatStruct;
    use crate::{
        AsObject, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult,
        builtins::{
            PyBytes, PyBytesRef, PyFloat, PyGenericAlias, PyIntRef, PyStr, PyStrRef, PyTuple,
            PyTypeRef,
        },
        class::PyClassDef,
        common::lock::{OnceCell, PyRwLock},
        convert::{IntoPyException, ToPyException, ToPyObject},
        exceptions::OSErrorBuilder,
        function::{
            ArgBytesLike, ArgCInt, ArgIntoBool, ArgMemoryBuffer, ArgumentError, Either, FromArgs,
            FsPath, FuncArgs, OptionalArg, Param,
        },
        host_env::crt_fd,
        ospath::{OsPath, OsPathOrFd, OsPathOrFdIf, OutputMode, PathConverter},
        protocol::PyIterReturn,
        recursion::ReprGuard,
        stdlib::_io::Fildes,
        types::{IterNext, Iterable, PyStructSequence, PyStructSequenceData, SelfIter},
        vm::VirtualMachine,
    };
    use core::hint::cold_path;
    #[cfg(not(windows))]
    use core::marker::PhantomData;
    use crossbeam_utils::atomic::AtomicCell;
    use rustpython_common::wtf8::Wtf8Buf;
    use rustpython_host_env::os::{FileTime, FileTimeSeconds};
    #[cfg(windows)]
    use rustpython_host_env::{nt as host_nt, windows::ToWideString};

    #[cfg(all(any(unix, target_os = "wasi"), not(target_os = "redox")))]
    use rustpython_host_env::posix as host_posix;
    use std::{fs, io, path::PathBuf};

    pub(crate) const ACCESS_DIR_FD: bool = cfg!(all(
        any(unix, target_os = "wasi"),
        not(any(
            target_os = "android",
            target_os = "espidf",
            target_os = "horizon",
            target_os = "vita",
        ))
    ));
    const OPEN_DIR_FD: bool = cfg!(not(any(windows, target_os = "redox")));
    pub(crate) const MKDIR_DIR_FD: bool = cfg!(any(unix, target_os = "wasi"));
    const STAT_DIR_FD: bool = cfg!(not(any(windows, target_os = "redox")));
    const UTIME_DIR_FD: bool = cfg!(not(any(windows, target_os = "redox")));
    const READLINK_DIR_FD: bool =
        cfg!(all(any(unix, target_os = "wasi"), not(target_os = "redox")));
    pub(crate) const SYMLINK_DIR_FD: bool = cfg!(not(windows));
    pub(crate) const UNLINK_DIR_FD: bool = cfg!(not(windows));
    const LINK_DIR_FD: bool = cfg!(any(unix, target_os = "wasi"));
    const RENAME_DIR_FD: bool = cfg!(any(unix, target_os = "wasi"));
    const RMDIR_DIR_FD: bool = cfg!(not(windows));
    const SCANDIR_FD: bool = cfg!(all(unix, not(target_os = "redox")));
    const CHDIR_FD: bool = cfg!(all(unix, not(target_os = "redox")));
    const UTIME_FD: bool = cfg!(all(any(unix, target_os = "wasi"), not(target_os = "redox")));

    #[pyattr]
    use crate::host_env::os::{O_APPEND, O_CREAT, O_EXCL, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};

    #[pyattr]
    pub(crate) use crate::host_env::os::{F_OK, R_OK, W_OK, X_OK};

    // ST_RDONLY and ST_NOSUID flags for statvfs
    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyattr]
    use crate::host_env::os::{ST_NOSUID, ST_RDONLY};

    #[derive(FromArgs)]
    struct CloseArgs {
        #[pyarg(any)]
        fd: crt_fd::Owned,
    }

    #[pyfunction]
    fn close(fd: CloseArgs) -> io::Result<()> {
        crt_fd::close(fd.fd)
    }

    #[pyfunction]
    fn closerange(fd_low: ArgCInt, fd_high: ArgCInt) {
        crt_fd::closerange(fd_low.into_primitive(), fd_high.into_primitive());
    }

    // Signal callbacks can close this descriptor between open attempts.
    #[cfg(any(unix, windows, target_os = "wasi"))]
    struct OpenDirFd(crt_fd::Raw);

    #[cfg(any(unix, windows, target_os = "wasi"))]
    impl FromArgs for OpenDirFd {
        const PARAMS: Option<&'static [Param]> = Some(DefaultDirFd::PARAMS);

        fn arity() -> core::ops::RangeInclusive<usize> {
            0..=0
        }

        fn from_args(vm: &VirtualMachine, args: &mut FuncArgs) -> Result<Self, ArgumentError> {
            let fd = match args.take_keyword("dir_fd") {
                Some(o) if vm.is_none(&o) => AT_FDCWD,
                None => AT_FDCWD,
                Some(o) => {
                    warn_if_bool_fd(&o, vm).map_err(Into::<ArgumentError>::into)?;
                    let fd = o.try_index_opt(vm).unwrap_or_else(|| {
                        Err(vm.new_type_error(format!(
                            "argument should be integer or None, not {}",
                            o.class().name()
                        )))
                    })?;
                    fd.try_to_primitive(vm)?
                }
            };
            if fd == -1 {
                return Err(io::Error::from_raw_os_error(libc::EBADF)
                    .to_pyexception(vm)
                    .into());
            }
            if !OPEN_DIR_FD && fd != AT_FDCWD {
                return Err(vm
                    .new_not_implemented_error("dir_fd unavailable on this platform")
                    .into());
            }
            Ok(Self(fd))
        }
    }

    #[cfg(any(unix, windows, target_os = "wasi"))]
    #[derive(FromArgs)]
    struct OpenArgs {
        path: OsPath,
        flags: i32,
        #[pyarg(any, default = 0o777)]
        mode: i32,
        #[pyarg(flatten)]
        dir_fd: OpenDirFd,
    }

    #[pyfunction]
    fn open(args: OpenArgs, vm: &VirtualMachine) -> PyResult<crt_fd::Owned> {
        os_open(args.path, args.flags, args.mode, args.dir_fd.0, vm)
    }

    #[cfg(any(unix, windows, target_os = "wasi"))]
    pub(crate) fn os_open(
        name: OsPath,
        flags: i32,
        mode: i32,
        dir_fd: crt_fd::Raw,
        vm: &VirtualMachine,
    ) -> PyResult<crt_fd::Owned> {
        use crate::host_env::os::ErrorExt;

        #[cfg(windows)]
        let raw_name = name.to_wide_cstring(vm)?;
        #[cfg(not(windows))]
        let raw_name = name.clone().into_cstring(vm)?;
        #[cfg(windows)]
        let flags = flags | crate::host_env::os::O_NOINHERIT;
        #[cfg(all(not(windows), not(target_os = "wasi")))]
        let flags = flags | crate::host_env::os::O_CLOEXEC;

        loop {
            let fd = vm.allow_threads(|| {
                #[cfg(windows)]
                {
                    let _ = dir_fd;
                    crt_fd::wopen(&raw_name, flags, mode)
                }
                #[cfg(not(windows))]
                {
                    #[cfg(not(target_os = "redox"))]
                    if dir_fd != AT_FDCWD {
                        crt_fd::openat_raw(dir_fd, &raw_name, flags, mode)
                    } else {
                        crt_fd::open(&raw_name, flags, mode)
                    }
                    #[cfg(target_os = "redox")]
                    {
                        let _ = dir_fd;
                        crt_fd::open(&raw_name, flags, mode)
                    }
                }
            });
            match fd {
                Ok(fd) => return Ok(fd),
                Err(err) if err.posix_errno() == libc::EINTR => vm.check_signals()?,
                Err(err) => {
                    return Err(OSErrorBuilder::with_filename_from_errno(&err, name, vm));
                }
            }
        }
    }

    #[derive(FromArgs)]
    struct FsyncArgs {
        #[pyarg(any)]
        fd: PyObjectRef,
    }

    #[pyfunction]
    fn fsync(args: FsyncArgs, vm: &VirtualMachine) -> PyResult<()> {
        // `args` keeps an object that owns the descriptor open for the call.
        let Fildes(fd) = (*args.fd).to_owned().try_into_value(vm)?;
        // SAFETY: the caller of os.fsync() vouches for the descriptor.
        unsafe { crt_fd::Borrowed::try_borrow_raw(fd) }
            .and_then(crt_fd::fsync)
            .map_err(|err| err.into_pyexception(vm))
    }

    #[cfg(any(target_os = "linux", target_os = "wasi"))]
    #[pyfunction]
    fn fdatasync(args: FsyncArgs, vm: &VirtualMachine) -> PyResult<()> {
        use crate::host_env::os::ErrorExt;

        // Keep a descriptor-owning object alive for the duration of the call.
        let Fildes(fd) = (*args.fd).to_owned().try_into_value(vm)?;
        // SAFETY: the caller of os.fdatasync() vouches for the descriptor.
        let fd = unsafe { crt_fd::Borrowed::try_borrow_raw(fd) }
            .map_err(|err| err.into_pyexception(vm))?;
        loop {
            match vm.allow_threads(|| crt_fd::fdatasync(fd)) {
                Ok(()) => return Ok(()),
                Err(err) if err.posix_errno() == libc::EINTR => vm.check_signals()?,
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[pyfunction]
    fn read(fd: crt_fd::Borrowed<'_>, length: usize, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        let mut buffer = vm.new_zeroed_bytes(length)?;
        loop {
            match vm.allow_threads(|| crt_fd::read(fd, &mut buffer)) {
                Ok(n) => {
                    buffer.truncate(n);
                    buffer.shrink_to_fit();
                    return Ok(vm.ctx.new_bytes(buffer));
                }
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(e) => return Err(e.into_pyexception(vm)),
            }
        }
    }

    /// `read(2)` into `buf`, retrying on EINTR (PEP 475).
    fn read_into_slice(
        fd: crt_fd::Borrowed<'_>,
        buf: &mut [u8],
        vm: &VirtualMachine,
    ) -> PyResult<usize> {
        loop {
            match vm.allow_threads(|| crt_fd::read(fd, buf)) {
                Ok(n) => return Ok(n),
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(e) => return Err(e.into_pyexception(vm)),
            }
        }
    }

    #[pyfunction]
    fn readinto(
        fd: crt_fd::Borrowed<'_>,
        buffer: ArgMemoryBuffer,
        vm: &VirtualMachine,
    ) -> PyResult<usize> {
        if rustpython_host_env::io::reads_without_waiting(fd) {
            // The read answers from the file itself, so it returns without
            // waiting on anyone; write where the caller asked directly.
            return buffer.with_ref(|buf| read_into_slice(fd, buf, vm));
        }

        // A pipe, socket or terminal answers only when the other end writes,
        // which may be never. Holding the export for the whole call is what
        // keeps the target from being resized meanwhile; but reaching its
        // bytes takes a lock that every other thread touching the same object
        // waits on, and a thread waiting on a lock never reaches a safepoint,
        // so holding that one across the wait stops the world from being
        // stopped at all. Read aside and take the lock for the copy.
        let mut scratch = vm.new_zeroed_bytes(buffer.len())?;
        let n = read_into_slice(fd, &mut scratch, vm)?;
        buffer.borrow_buf_mut()[..n].copy_from_slice(&scratch[..n]);
        Ok(n)
    }

    #[pyfunction]
    fn write(fd: crt_fd::Borrowed<'_>, data: ArgBytesLike, vm: &VirtualMachine) -> PyResult<usize> {
        let buffer = data.borrow_buf_unlocked(vm)?;
        loop {
            match vm.allow_threads(|| crt_fd::write(fd, &buffer)) {
                Ok(n) => return Ok(n),
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => {
                    vm.check_signals()?;
                    continue;
                }
                Err(e) => return Err(e.into_pyexception(vm)),
            }
        }
    }

    #[derive(FromArgs)]
    struct MkdirArgs<'a> {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(any, default = 0o777)]
        mode: RawMode,
        #[pyarg(flatten)]
        #[cfg_attr(not(any(unix, target_os = "wasi")), expect(unused))]
        dir_fd: DirFd<'a, { MKDIR_DIR_FD as usize }>,
    }

    #[pyfunction]
    fn mkdir(args: MkdirArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        #[cfg(any(unix, target_os = "wasi"))]
        let dir_fd = args.dir_fd.get_opt();
        #[cfg(not(any(unix, target_os = "wasi")))]
        let dir_fd = None;

        crate::host_env::posix::make_dir(dir_fd, &args.path.path, args.mode)
            .map_err(|err| OSErrorBuilder::with_filename(&err, args.path, vm))
    }

    #[pyfunction]
    fn mkdirs(path: PyStrRef, vm: &VirtualMachine) -> PyResult<()> {
        let os_path = vm.fsencode(&path)?;
        crate::host_env::fs::create_dir_all(&*os_path).map_err(|err| err.into_pyexception(vm))
    }

    #[derive(FromArgs)]
    struct PathDirFd<'a, const N: usize> {
        #[pyarg(any)]
        path: OsPath,
        #[pyarg(flatten)]
        dir_fd: DirFd<'a, N>,
    }

    #[cfg(not(windows))]
    #[pyfunction]
    fn rmdir(args: PathDirFd<'_, { RMDIR_DIR_FD as usize }>, vm: &VirtualMachine) -> PyResult<()> {
        crate::host_env::posix::remove_dir_at(args.dir_fd.get_opt(), &args.path.path)
            .map_err(|err| OSErrorBuilder::with_filename(&err, args.path, vm))
    }

    #[cfg(windows)]
    #[pyfunction]
    fn rmdir(args: PathDirFd<'_, 0>, vm: &VirtualMachine) -> PyResult<()> {
        let [] = args.dir_fd.0;
        crate::host_env::fs::remove_dir(&args.path)
            .map_err(|err| OSErrorBuilder::with_filename(&err, args.path, vm))
    }

    const LISTDIR_FD: bool = cfg!(all(unix, not(target_os = "redox")));

    #[derive(FromArgs)]
    struct ListDirArgs<'a> {
        #[pyarg(any, optional)]
        path: Option<OsPathOrFd<'a>>,
    }

    #[pyfunction]
    fn listdir(args: ListDirArgs<'_>, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
        let path = args
            .path
            .unwrap_or_else(|| OsPathOrFd::Path(OsPath::new_str(".")));
        let list = match path {
            OsPathOrFd::Path(path) => {
                #[cfg(windows)]
                {
                    let wide = path
                        .path
                        .to_wide_cstring()
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?;
                    let mut dir = host_nt::scandir(&wide)
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?;
                    let mut names = Vec::new();
                    while let Some(entry) = dir
                        .next_entry()
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?
                    {
                        if !entry.is_dot_or_dotdot() {
                            names.push(path.mode().process_path(entry.name, vm)?);
                        }
                    }
                    names
                }
                #[cfg(not(windows))]
                {
                    let dir_iter = match crate::host_env::fs::read_dir(&path) {
                        Ok(iter) => iter,
                        Err(err) => {
                            return Err(OSErrorBuilder::with_filename(&err, path, vm));
                        }
                    };
                    let mode = path.mode();
                    dir_iter
                        .map(|entry| match entry {
                            Ok(entry_path) => mode.process_path(entry_path.file_name(), vm),
                            Err(err) => Err(OSErrorBuilder::with_filename(&err, path.clone(), vm)),
                        })
                        .collect::<PyResult<_>>()?
                }
            }
            OsPathOrFd::Fd(fno) => {
                #[cfg(not(all(unix, not(target_os = "redox"))))]
                {
                    let _ = fno;
                    return Err(
                        vm.new_not_implemented_error("can't pass fd to listdir on this platform")
                    );
                }
                #[cfg(all(unix, not(target_os = "redox")))]
                {
                    let mut dir = host_posix::FdDirStream::from_fd(fno.into())
                        .map_err(|e| e.into_pyexception(vm))?;
                    let mut list = Vec::new();
                    while let Some(entry) = dir.next_entry().map_err(|e| e.into_pyexception(vm))? {
                        list.push(
                            OutputMode::String.process_path(
                                rustpython_host_env::os::bytes_as_os_str(&entry.name)
                                    .expect("unix dir entry names are arbitrary bytes"),
                                vm,
                            )?,
                        );
                    }
                    list
                }
            }
        };
        Ok(list)
    }

    #[cfg(not(windows))]
    fn env_bytes_as_bytes_checked(
        obj: &crate::function::Either<PyStrRef, PyBytesRef>,
    ) -> Option<&[u8]> {
        match obj {
            crate::function::Either::A(s) if !s.contains_nuls() => Some(s.as_bytes()),
            crate::function::Either::B(b) if !b.payload.contains_nuls() => Some(b.as_bytes()),
            _ => {
                cold_path();
                None
            }
        }
    }

    /// Check if wide string length exceeds Windows environment variable limit.
    #[cfg(windows)]
    fn check_env_var_len(wide_len: usize, vm: &VirtualMachine) -> PyResult<()> {
        use crate::host_env::windows::_MAX_ENV;
        if wide_len > _MAX_ENV + 1 {
            return Err(vm.new_value_error(format!(
                "the environment variable is longer than {_MAX_ENV} characters",
            )));
        }
        Ok(())
    }

    #[cfg(windows)]
    #[pyfunction]
    fn putenv(name: PyStrRef, value: PyStrRef, vm: &VirtualMachine) -> PyResult<()> {
        let name_str = name.expect_str();
        let value_str = value.expect_str();
        // Search from index 1 because on Windows starting '=' is allowed for
        // defining hidden environment variables.
        if name_str.is_empty()
            || name_str.get(1..).is_some_and(|s| s.contains('='))
            || name.contains_nuls()
            || value.contains_nuls()
        {
            cold_path();
            return Err(vm.new_value_error("illegal environment variable name"));
        }
        let env_str = format!("{name_str}={value_str}");
        // env_str is guaranteed nul-free by the checks above.
        let wide = widestring::WideCString::from_str(&env_str)
            .expect("env_str validated to contain no NUL");
        check_env_var_len(wide.len() + 1, vm)?;

        // Use _wputenv (not SetEnvironmentVariableW) to update CRT environ.
        rustpython_host_env::nt::wputenv(&wide).map_err(|e| e.into_pyexception(vm))
    }

    #[cfg(not(windows))]
    #[pyfunction]
    fn putenv(
        name: crate::function::Either<PyStrRef, PyBytesRef>,
        value: crate::function::Either<PyStrRef, PyBytesRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let (Some(name), Some(value)) = (
            env_bytes_as_bytes_checked(&name),
            env_bytes_as_bytes_checked(&value),
        ) else {
            cold_path();
            return Err(exceptions::nul_byte_error(vm));
        };
        if name.is_empty() || name.contains(&b'=') {
            return Err(vm.new_value_error("illegal environment variable name"));
        }
        let name = super::bytes_as_os_str(name, vm)?;
        let value = super::bytes_as_os_str(value, vm)?;
        // SAFETY: requirements forwarded from the caller
        unsafe { crate::host_env::os::set_var(name, value) };
        Ok(())
    }

    #[cfg(windows)]
    #[pyfunction]
    fn unsetenv(name: PyStrRef, vm: &VirtualMachine) -> PyResult<()> {
        let name_str = name.expect_str();
        // Search from index 1 because on Windows starting '=' is allowed for
        // defining hidden environment variables.
        if name_str.is_empty()
            || name_str.get(1..).is_some_and(|s| s.contains('='))
            || name.contains_nuls()
        {
            cold_path();
            return Err(vm.new_value_error("illegal environment variable name"));
        }
        // "name=" to unset (empty value removes the variable)
        let env_str = format!("{name_str}=");
        // env_str is guaranteed nul-free by the checks above.
        let wide = widestring::WideCString::from_str(&env_str)
            .expect("env_str validated to contain no NUL");
        check_env_var_len(wide.len() + 1, vm)?;

        // Use _wputenv (not SetEnvironmentVariableW) to update CRT environ.
        rustpython_host_env::nt::wputenv(&wide).map_err(|e| e.into_pyexception(vm))
    }

    #[cfg(not(windows))]
    #[pyfunction]
    fn unsetenv(
        name: crate::function::Either<PyStrRef, PyBytesRef>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let Some(name) = env_bytes_as_bytes_checked(&name) else {
            cold_path();
            return Err(exceptions::nul_byte_error(vm));
        };
        if name.is_empty() || name.contains(&b'=') {
            let x = vm.new_errno_error(
                22,
                format!(
                    "Invalid argument: {}",
                    core::str::from_utf8(name).unwrap_or("<bytes encoding failure>")
                ),
            );

            return Err(x.upcast());
        }
        let name = super::bytes_as_os_str(name, vm)?;
        // SAFETY: requirements forwarded from the caller
        unsafe { crate::host_env::os::remove_var(name) };
        Ok(())
    }

    #[pyfunction]
    fn readlink(
        args: PathDirFd<'_, { READLINK_DIR_FD as usize }>,
        vm: &VirtualMachine,
    ) -> PyResult {
        let path = args.path;
        let mode = path.mode();
        #[cfg(all(any(unix, target_os = "wasi"), not(target_os = "redox")))]
        if let Some(dir_fd) = args.dir_fd.get_opt() {
            let target = host_posix::read_link_at(dir_fd, &path.path)
                .map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))?;
            return mode.process_path(super::bytes_as_os_str(target.as_bytes(), vm)?, vm);
        }
        let path =
            fs::read_link(&path).map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))?;
        mode.process_path(path, vm)
    }

    #[pyattr]
    #[pyclass(name)]
    #[derive(Debug, PyPayload)]
    struct DirEntry {
        file_name: std::ffi::OsString,
        pathval: PathBuf,
        file_type: io::Result<fs::FileType>,
        /// dirent d_type value, used when file_type is unavailable
        #[cfg(any(unix, target_os = "wasi"))]
        d_type: Option<u8>,
        /// Parent directory fd for fd-based scandir, used for fstatat
        #[cfg(not(any(windows, target_os = "redox")))]
        dir_fd: Option<crt_fd::Raw>,
        mode: OutputMode,
        stat: OnceCell<PyObjectRef>,
        lstat: OnceCell<PyObjectRef>,
        #[cfg(any(unix, target_os = "wasi"))]
        ino: AtomicCell<u64>,
        #[cfg(windows)]
        ino: AtomicCell<Option<u128>>,
        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        ino: AtomicCell<Option<u64>>,
        /// `WIN32_FIND_DATAW` from `rposix_scandir.nextentry`.
        #[cfg(windows)]
        find: Option<host_nt::ScandirEntry>,
    }

    #[derive(FromArgs)]
    struct DirEntryFollowSymlinks {
        #[pyarg(named, default = ArgIntoBool::TRUE)]
        follow_symlinks: ArgIntoBool,
    }

    impl DirEntry {
        /// Build the DirFd to use for stat calls.
        /// If this entry was produced by fd-based scandir, use the stored dir_fd
        /// so that fstatat(dir_fd, name, ...) is used instead of stat(full_path).
        fn stat_dir_fd(&self) -> DirFd<'_, { STAT_DIR_FD as usize }> {
            #[cfg(not(any(windows, target_os = "redox")))]
            if let Some(raw_fd) = self.dir_fd {
                // Safety: the fd came from os.open() and is borrowed for
                // the lifetime of this DirEntry reference.
                let borrowed = unsafe { crt_fd::Borrowed::borrow_raw(raw_fd) };
                return DirFd([borrowed; STAT_DIR_FD as usize], PhantomData);
            }
            DirFd::default()
        }

        /// Stat-based mode test fallback. Uses fstatat when dir_fd is available.
        #[cfg(any(unix, windows, target_os = "wasi"))]
        fn test_mode_via_stat(
            &self,
            follow_symlinks: bool,
            mode_bits: u32,
            vm: &VirtualMachine,
        ) -> PyResult<bool> {
            match self.stat(FollowSymlinks(follow_symlinks), vm) {
                Ok(stat_obj) => {
                    let st_mode: i32 = stat_obj.get_attr("st_mode", vm)?.try_into_value(vm)?;
                    #[allow(
                        clippy::unnecessary_cast,
                        reason = "'st_mode' and 'S_IFMT' are not u32 on all platforms"
                    )]
                    Ok((st_mode as u32 & libc::S_IFMT as u32) == mode_bits)
                }
                Err(e) => {
                    if e.fast_isinstance(vm.ctx.exceptions.file_not_found_error) {
                        Ok(false)
                    } else {
                        Err(e)
                    }
                }
            }
        }

        fn is_symlink(&self, vm: &VirtualMachine) -> PyResult<bool> {
            #[cfg(windows)]
            if let Some(find) = &self.find {
                return Ok(find.is_symlink());
            }
            if let Ok(file_type) = &self.file_type {
                return Ok(file_type.is_symlink());
            }
            #[cfg(any(unix, target_os = "wasi"))]
            if let Some(dt) = self.d_type
                && dt != libc::DT_UNKNOWN
            {
                return Ok(dt == libc::DT_LNK);
            }
            #[cfg(any(unix, target_os = "wasi"))]
            return self.test_mode_via_stat(false, libc::S_IFLNK as _, vm);
            #[cfg(not(any(unix, target_os = "wasi")))]
            match &self.file_type {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => {
                    use crate::convert::ToPyException;
                    Err(e.to_pyexception(vm))
                }
                Ok(_) => Ok(false),
            }
        }

        fn stat(&self, follow_symlinks: FollowSymlinks, vm: &VirtualMachine) -> PyResult {
            let effective_dir_fd = self.stat_dir_fd();
            let do_stat = |follow_symlinks| {
                stat_at(
                    OsPath {
                        path: self.pathval.as_os_str().to_owned(),
                        origin: None,
                    }
                    .into(),
                    effective_dir_fd,
                    FollowSymlinks(follow_symlinks),
                    vm,
                )
            };
            let lstat = || match self.lstat.get() {
                Some(val) => Ok(val),
                None => {
                    let val = do_stat(false)?;
                    let _ = self.lstat.set(val);
                    Ok(self.lstat.get().unwrap())
                }
            };
            let stat = if follow_symlinks.0 {
                match self.stat.get() {
                    Some(val) => val,
                    None => {
                        let val = if self.is_symlink(vm)? {
                            do_stat(true)?
                        } else {
                            lstat()?.clone()
                        };
                        let _ = self.stat.set(val);
                        self.stat.get().unwrap()
                    }
                }
            } else {
                lstat()?
            };
            Ok(stat.clone())
        }
    }

    #[pyclass(flags(DISALLOW_INSTANTIATION))]
    impl Py<DirEntry> {
        #[pymethod]
        #[inline]
        fn __repr__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            let zelf = zelf
                .downcast_ref::<DirEntry>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(DirEntry::repr_wtf8(zelf, vm)?))
        }

        #[pygetset]
        fn name(&self, vm: &VirtualMachine) -> PyResult {
            self.mode.process_path(&self.file_name, vm)
        }

        #[pygetset]
        fn path(&self, vm: &VirtualMachine) -> PyResult {
            self.mode.process_path(&self.pathval, vm)
        }

        #[pymethod]
        fn is_dir(&self, args: DirEntryFollowSymlinks, vm: &VirtualMachine) -> PyResult<bool> {
            let follow_symlinks = args.follow_symlinks.into_bool();
            #[cfg(windows)]
            if let Some(find) = &self.find {
                // Follow only real symlinks. Junctions are not symlinks, so
                // FILE_ATTRIBUTE_DIRECTORY is used as-is. A directory symlink
                // is not a directory when follow_symlinks is false.
                let is_symlink = find.is_symlink();
                return if follow_symlinks && is_symlink {
                    self.test_mode_via_stat(true, libc::S_IFDIR as _, vm)
                } else {
                    Ok(!is_symlink && find.is_directory())
                };
            }
            if let Ok(file_type) = &self.file_type
                && (!follow_symlinks || !file_type.is_symlink())
            {
                return Ok(file_type.is_dir());
            }
            #[cfg(any(unix, target_os = "wasi"))]
            if let Some(dt) = self.d_type {
                let is_symlink = dt == libc::DT_LNK;
                let need_stat = dt == libc::DT_UNKNOWN || (follow_symlinks && is_symlink);
                if !need_stat {
                    return Ok(dt == libc::DT_DIR);
                }
            }
            #[cfg(any(unix, target_os = "wasi"))]
            return self.test_mode_via_stat(follow_symlinks, libc::S_IFDIR as _, vm);
            #[cfg(not(any(unix, target_os = "wasi")))]
            match super::fs_metadata(&self.pathval, follow_symlinks) {
                Ok(meta) => Ok(meta.is_dir()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into_pyexception(vm)),
            }
        }

        #[pymethod]
        fn is_file(&self, args: DirEntryFollowSymlinks, vm: &VirtualMachine) -> PyResult<bool> {
            let follow_symlinks = args.follow_symlinks.into_bool();
            #[cfg(windows)]
            if let Some(find) = &self.find {
                return if follow_symlinks && find.is_symlink() {
                    self.test_mode_via_stat(true, libc::S_IFREG as _, vm)
                } else {
                    Ok(find.is_file())
                };
            }
            if let Ok(file_type) = &self.file_type
                && (!follow_symlinks || !file_type.is_symlink())
            {
                return Ok(file_type.is_file());
            }
            #[cfg(any(unix, target_os = "wasi"))]
            if let Some(dt) = self.d_type {
                let is_symlink = dt == libc::DT_LNK;
                let need_stat = dt == libc::DT_UNKNOWN || (follow_symlinks && is_symlink);
                if !need_stat {
                    return Ok(dt == libc::DT_REG);
                }
            }
            #[cfg(any(unix, target_os = "wasi"))]
            return self.test_mode_via_stat(follow_symlinks, libc::S_IFREG as _, vm);
            #[cfg(not(any(unix, target_os = "wasi")))]
            match super::fs_metadata(&self.pathval, follow_symlinks) {
                Ok(meta) => Ok(meta.is_file()),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into_pyexception(vm)),
            }
        }

        #[pymethod]
        fn is_symlink(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.payload.is_symlink(vm)
        }

        #[pymethod]
        fn stat(&self, args: DirEntryFollowSymlinks, vm: &VirtualMachine) -> PyResult {
            self.payload
                .stat(FollowSymlinks(args.follow_symlinks.into_bool()), vm)
        }

        #[cfg(windows)]
        #[pymethod]
        fn inode(&self, vm: &VirtualMachine) -> PyResult<u128> {
            match self.ino.load() {
                Some(ino) => Ok(ino),
                None => {
                    let stat = stat_inner(
                        OsPath::new_str(self.pathval.as_os_str()).into(),
                        DirFd::default(),
                        FollowSymlinks(false),
                    )
                    .map_err(|e| e.into_pyexception(vm))?
                    .ok_or_else(|| crate::exceptions::nul_char_error(vm))?;
                    // On Windows, combine st_ino and st_ino_high into 128-bit value
                    let ino: u128 = cfg_select! {
                        windows => stat.st_ino as u128 | ((stat.st_ino_high as u128) << 64),
                        _ => stat.st_ino as u128,
                    };
                    // Err(T) means other thread set `ino` at the mean time which is safe to ignore
                    let _ = self.ino.compare_exchange(None, Some(ino));
                    Ok(ino)
                }
            }
        }

        #[cfg(any(unix, target_os = "wasi"))]
        #[pymethod]
        fn inode(&self, _vm: &VirtualMachine) -> u64 {
            self.ino.load()
        }

        #[cfg(not(any(unix, windows, target_os = "wasi")))]
        #[pymethod]
        fn inode(&self, _vm: &VirtualMachine) -> Option<u64> {
            self.ino.load()
        }

        #[cfg(not(windows))]
        #[pymethod]
        const fn is_junction(&self, _vm: &VirtualMachine) -> bool {
            false
        }

        #[cfg(windows)]
        #[pymethod]
        fn is_junction(&self, _vm: &VirtualMachine) -> bool {
            self.find
                .as_ref()
                .is_some_and(host_nt::ScandirEntry::is_junction)
        }

        #[pymethod]
        fn __fspath__(&self, vm: &VirtualMachine) -> PyResult {
            self.path(vm)
        }

        #[pyclassmethod]
        fn __class_getitem__(
            cls: PyTypeRef,
            object: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<PyGenericAlias> {
            PyGenericAlias::from_args(cls, object, vm)
        }

        #[pymethod]
        fn __reduce__(&self, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("cannot pickle 'DirEntry' object"))
        }
    }

    impl DirEntry {
        #[inline]
        fn repr_wtf8(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            let name = match zelf.as_object().get_attr("name", vm) {
                Ok(name) => Some(name),
                Err(e)
                    if e.fast_isinstance(vm.ctx.exceptions.attribute_error)
                        || e.fast_isinstance(vm.ctx.exceptions.value_error) =>
                {
                    None
                }
                Err(e) => return Err(e),
            };
            if let Some(name) = name {
                if let Some(_guard) = ReprGuard::enter(vm, zelf.as_object()) {
                    let repr = name.repr(vm)?;
                    let mut result = Wtf8Buf::from(format!("<{} ", zelf.class()));
                    result.push_wtf8(repr.as_wtf8());
                    result.push_char('>');
                    Ok(result)
                } else {
                    Err(vm.new_runtime_error(format!(
                        "reentrant call inside {}.__repr__",
                        zelf.class()
                    )))
                }
            } else {
                Ok(Wtf8Buf::from(format!("<{}>", zelf.class())))
            }
        }
    }
    #[pyattr]
    #[pyclass(name = "ScandirIter")]
    #[derive(Debug, PyPayload)]
    struct ScandirIterator {
        #[cfg(windows)]
        entries: PyRwLock<Option<host_nt::Scandir>>,
        #[cfg(target_os = "wasi")]
        entries: PyRwLock<Option<host_posix::FdDirStream>>,
        #[cfg(target_os = "wasi")]
        path: PathBuf,
        #[cfg(not(any(windows, target_os = "wasi")))]
        entries: PyRwLock<Option<fs::ReadDir>>,
        mode: OutputMode,
    }

    #[pyclass(flags(DISALLOW_INSTANTIATION), with(IterNext, Iterable))]
    impl Py<ScandirIterator> {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &Self, vm: &VirtualMachine) -> PyResult<()> {
            // Emit ResourceWarning if the iterator is not yet exhausted/closed
            let resource = zelf.entries.write().take();
            if let Some(resource) = resource {
                // Close and release the lock before invoking the warning machinery.
                drop(resource);
                crate::warn::warn_unclosed_resource(
                    "scandir iterator",
                    zelf.as_object(),
                    zelf.as_object(),
                    vm,
                );
            }
            Ok(())
        }

        #[pymethod]
        fn close(&self) {
            let _dropped = self.entries.write().take();
        }

        #[pymethod]
        const fn __enter__(zelf: PyRef<ScandirIterator>) -> PyRef<ScandirIterator> {
            zelf
        }

        #[pymethod]
        fn __exit__(zelf: PyRef<ScandirIterator>, _args: FuncArgs) {
            zelf.close()
        }

        #[pymethod]
        fn __reduce__(&self, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("cannot pickle 'ScandirIterator' object"))
        }
    }

    impl SelfIter for ScandirIterator {}

    impl IterNext for ScandirIterator {
        fn next(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            #[cfg(windows)]
            {
                let mut entryref = zelf.entries.write();
                let inner = match entryref.as_mut() {
                    None => return Ok(PyIterReturn::StopIteration(None)),
                    Some(inner) => inner,
                };
                loop {
                    match inner.next_entry() {
                        Ok(None) => {
                            let _dropped = entryref.take();
                            return Ok(PyIterReturn::StopIteration(None));
                        }
                        Err(err) => {
                            let _dropped = entryref.take();
                            return Err(err.into_pyexception(vm));
                        }
                        Ok(Some(entry)) if entry.is_dot_or_dotdot() => continue,
                        Ok(Some(entry)) => {
                            let pathval = PathBuf::from(inner.entry_path(&entry));
                            let lstat = {
                                let cell = OnceCell::new();
                                let stat_obj =
                                    StatResultData::from_stat(&entry.to_stat_struct(), vm)
                                        .to_pyobject(vm);
                                let _ = cell.set(stat_obj);
                                cell
                            };
                            return Ok(PyIterReturn::Return(
                                DirEntry {
                                    file_name: entry.name.clone(),
                                    pathval,
                                    file_type: Err(io::Error::other(
                                        "file_type taken from find data",
                                    )),
                                    mode: zelf.mode,
                                    lstat,
                                    stat: OnceCell::new(),
                                    ino: AtomicCell::new(None),
                                    find: Some(entry),
                                }
                                .into_ref(&vm.ctx)
                                .into(),
                            ));
                        }
                    }
                }
            }
            #[cfg(target_os = "wasi")]
            {
                let mut entryref = zelf.entries.write();
                let Some(inner) = entryref.as_mut() else {
                    return Ok(PyIterReturn::StopIteration(None));
                };
                match inner.next_entry() {
                    Ok(Some(entry)) => {
                        let file_name = super::bytes_as_os_str(&entry.name, vm)?.to_owned();
                        let pathval = zelf.path.join(&file_name);
                        Ok(PyIterReturn::Return(
                            DirEntry {
                                file_name,
                                pathval,
                                file_type: Err(io::Error::other("file_type taken from dirent")),
                                d_type: entry.d_type,
                                dir_fd: None,
                                mode: zelf.mode,
                                stat: OnceCell::new(),
                                lstat: OnceCell::new(),
                                ino: AtomicCell::new(entry.ino),
                            }
                            .into_ref(&vm.ctx)
                            .into(),
                        ))
                    }
                    Ok(None) => {
                        let _dropped = entryref.take();
                        Ok(PyIterReturn::StopIteration(None))
                    }
                    Err(err) => {
                        let _dropped = entryref.take();
                        Err(err.into_pyexception(vm))
                    }
                }
            }
            #[cfg(not(any(windows, target_os = "wasi")))]
            {
                let entryref: &mut Option<fs::ReadDir> = &mut zelf.entries.write();

                match entryref {
                    None => Ok(PyIterReturn::StopIteration(None)),
                    Some(inner) => match inner.next() {
                        Some(entry) => match entry {
                            Ok(entry) => {
                                #[cfg(unix)]
                                let ino = {
                                    use std::os::unix::fs::DirEntryExt;
                                    entry.ino()
                                };
                                #[cfg(not(unix))]
                                let ino = None;

                                let pathval = entry.path();
                                let lstat = OnceCell::new();

                                Ok(PyIterReturn::Return(
                                    DirEntry {
                                        file_name: entry.file_name(),
                                        pathval,
                                        file_type: entry.file_type(),
                                        #[cfg(unix)]
                                        d_type: None,
                                        #[cfg(not(any(windows, target_os = "redox")))]
                                        dir_fd: None,
                                        mode: zelf.mode,
                                        lstat,
                                        stat: OnceCell::new(),
                                        ino: AtomicCell::new(ino),
                                    }
                                    .into_ref(&vm.ctx)
                                    .into(),
                                ))
                            }
                            Err(err) => Err(err.into_pyexception(vm)),
                        },
                        None => {
                            let _dropped = entryref.take();
                            Ok(PyIterReturn::StopIteration(None))
                        }
                    },
                }
            }
        }
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyattr]
    #[pyclass(name = "ScandirIter")]
    #[derive(Debug, PyPayload)]
    struct ScandirIteratorFd {
        dir: crate::common::lock::PyMutex<Option<host_posix::FdDirStream>>,
        /// The original fd passed to scandir(), stored in DirEntry for fstatat
        orig_fd: crt_fd::Raw,
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyclass(flags(DISALLOW_INSTANTIATION), with(IterNext, Iterable))]
    impl Py<ScandirIteratorFd> {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &Self, vm: &VirtualMachine) -> PyResult<()> {
            let resource = zelf.dir.lock().take();
            if let Some(resource) = resource {
                // Close and release the lock before invoking the warning machinery.
                drop(resource);
                crate::warn::warn_unclosed_resource(
                    "scandir iterator",
                    zelf.as_object(),
                    zelf.as_object(),
                    vm,
                );
            }
            Ok(())
        }

        #[pymethod]
        fn close(&self) {
            let _dropped = self.dir.lock().take();
        }

        #[pymethod]
        const fn __enter__(zelf: PyRef<ScandirIteratorFd>) -> PyRef<ScandirIteratorFd> {
            zelf
        }

        #[pymethod]
        fn __exit__(zelf: PyRef<ScandirIteratorFd>, _args: FuncArgs) {
            zelf.close()
        }

        #[pymethod]
        fn __reduce__(&self, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("cannot pickle 'ScandirIterator' object"))
        }
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[cfg(all(unix, not(target_os = "redox")))]
    impl SelfIter for ScandirIteratorFd {}

    #[cfg(all(unix, not(target_os = "redox")))]
    impl IterNext for ScandirIteratorFd {
        fn next(zelf: &crate::Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let mut guard = zelf.dir.lock();
            let dir = match guard.as_mut() {
                None => return Ok(PyIterReturn::StopIteration(None)),
                Some(dir) => dir,
            };
            let Some(entry) = dir.next_entry().map_err(|e| e.into_pyexception(vm))? else {
                drop(guard.take());
                return Ok(PyIterReturn::StopIteration(None));
            };
            let file_name = std::ffi::OsString::from(
                rustpython_host_env::os::bytes_as_os_str(&entry.name)
                    .expect("unix dir entry names are arbitrary bytes"),
            );
            let pathval = PathBuf::from(&file_name);
            Ok(PyIterReturn::Return(
                DirEntry {
                    file_name,
                    pathval,
                    file_type: Err(io::Error::other(
                        "file_type unavailable for fd-based scandir",
                    )),
                    d_type: entry.d_type,
                    dir_fd: Some(zelf.orig_fd),
                    mode: OutputMode::String,
                    lstat: OnceCell::new(),
                    stat: OnceCell::new(),
                    ino: AtomicCell::new(entry.ino as _),
                }
                .into_ref(&vm.ctx)
                .into(),
            ))
        }
    }

    #[derive(FromArgs)]
    struct ScandirArgs<'a> {
        #[pyarg(any, optional)]
        path: Option<OsPathOrFd<'a>>,
    }

    #[pyfunction]
    fn scandir(args: ScandirArgs<'_>, vm: &VirtualMachine) -> PyResult {
        let path = args
            .path
            .unwrap_or_else(|| OsPathOrFd::Path(OsPath::new_str(".")));
        match path {
            OsPathOrFd::Path(path) => {
                #[cfg(windows)]
                {
                    let wide = path
                        .path
                        .to_wide_cstring()
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?;
                    let entries = host_nt::scandir(&wide)
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?;
                    Ok(ScandirIterator {
                        entries: PyRwLock::new(Some(entries)),
                        mode: path.mode(),
                    }
                    .into_ref(&vm.ctx)
                    .into())
                }
                #[cfg(target_os = "wasi")]
                {
                    let cpath = path.clone().into_cstring(vm)?;
                    let entries = host_posix::FdDirStream::from_path(&cpath)
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?;
                    let mode = path.mode();
                    Ok(ScandirIterator {
                        entries: PyRwLock::new(Some(entries)),
                        path: PathBuf::from(path.path),
                        mode,
                    }
                    .into_ref(&vm.ctx)
                    .into())
                }
                #[cfg(not(any(windows, target_os = "wasi")))]
                {
                    let entries = crate::host_env::fs::read_dir(&path.path)
                        .map_err(|err| OSErrorBuilder::with_filename(&err, path.clone(), vm))?;
                    Ok(ScandirIterator {
                        entries: PyRwLock::new(Some(entries)),
                        mode: path.mode(),
                    }
                    .into_ref(&vm.ctx)
                    .into())
                }
            }
            OsPathOrFd::Fd(fno) => {
                #[cfg(not(all(unix, not(target_os = "redox"))))]
                {
                    let _ = fno;
                    Err(vm.new_not_implemented_error("can't pass fd to scandir on this platform"))
                }
                #[cfg(all(unix, not(target_os = "redox")))]
                {
                    let dir = host_posix::FdDirStream::from_fd(fno.into())
                        .map_err(|e| e.into_pyexception(vm))?;
                    Ok(ScandirIteratorFd {
                        dir: crate::common::lock::PyMutex::new(Some(dir)),
                        orig_fd: fno.as_raw(),
                    }
                    .into_ref(&vm.ctx)
                    .into())
                }
            }
        }
    }

    #[derive(Debug, FromArgs)]
    #[pystruct_sequence_data]
    struct StatResultData {
        pub st_mode: PyIntRef,
        pub st_ino: PyIntRef,
        pub st_dev: PyIntRef,
        pub st_nlink: PyIntRef,
        pub st_uid: PyIntRef,
        pub st_gid: PyIntRef,
        pub st_size: PyIntRef,
        // Indices 7-9: integer seconds
        #[pyarg(positional, default)]
        #[pystruct_sequence(unnamed)]
        pub st_atime_int: i64,
        #[pyarg(positional, default)]
        #[pystruct_sequence(unnamed)]
        pub st_mtime_int: i64,
        #[pyarg(positional, default)]
        #[pystruct_sequence(unnamed)]
        pub st_ctime_int: i64,
        // Float time attributes
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_atime: f64,
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_mtime: f64,
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_ctime: f64,
        // Nanosecond attributes
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_atime_ns: i128,
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_mtime_ns: i128,
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_ctime_ns: i128,
        // Unix-specific attributes
        #[cfg(not(windows))]
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_blksize: u64,
        #[cfg(not(windows))]
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_blocks: u64,
        #[cfg(windows)]
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_reparse_tag: u32,
        #[cfg(windows)]
        #[pyarg(any, default)]
        #[pystruct_sequence(skip)]
        pub st_file_attributes: u32,
    }

    impl StatResultData {
        fn from_stat(stat: &StatStruct, vm: &VirtualMachine) -> Self {
            let (atime, mtime, ctime);
            #[cfg(all(any(unix, windows), not(target_os = "wasi")))]
            {
                atime = (stat.st_atime, stat.st_atime_nsec);
                mtime = (stat.st_mtime, stat.st_mtime_nsec);
                ctime = (stat.st_ctime, stat.st_ctime_nsec);
            }
            #[cfg(target_os = "wasi")]
            {
                atime = (stat.st_atim.tv_sec, stat.st_atim.tv_nsec);
                mtime = (stat.st_mtim.tv_sec, stat.st_mtim.tv_nsec);
                ctime = (stat.st_ctim.tv_sec, stat.st_ctim.tv_nsec);
            }

            const NANOS_PER_SEC: u32 = 1_000_000_000;
            let to_f64 = |(s, ns)| (s as f64) + (ns as f64) / (NANOS_PER_SEC as f64);
            let to_ns = |(s, ns)| s as i128 * NANOS_PER_SEC as i128 + ns as i128;

            #[cfg(windows)]
            let st_reparse_tag = stat.st_reparse_tag;
            #[cfg(windows)]
            let st_file_attributes = stat.st_file_attributes;

            // On Windows, combine st_ino and st_ino_high into a 128-bit value
            // like _pystat_l128_from_l64_l64
            #[cfg(windows)]
            let st_ino: u128 = stat.st_ino as u128 | ((stat.st_ino_high as u128) << 64);
            #[cfg(not(windows))]
            let st_ino = stat.st_ino;

            #[cfg(not(windows))]
            #[allow(
                clippy::useless_conversion,
                reason = "signedness differs between platforms"
            )]
            let st_blksize = stat.st_blksize.try_into().unwrap_or(4096);

            #[cfg(not(windows))]
            #[allow(
                clippy::useless_conversion,
                reason = "signedness differs between platforms"
            )]
            let st_blocks = stat.st_blocks.try_into().unwrap_or_default();

            Self {
                st_mode: vm.ctx.new_pyref(stat.st_mode),
                st_ino: vm.ctx.new_pyref(st_ino),
                st_dev: vm.ctx.new_pyref(stat.st_dev),
                st_nlink: vm.ctx.new_pyref(stat.st_nlink),
                st_uid: vm.ctx.new_pyref(stat.st_uid),
                st_gid: vm.ctx.new_pyref(stat.st_gid),
                st_size: vm.ctx.new_pyref(stat.st_size),
                st_atime_int: atime.0,
                st_mtime_int: mtime.0,
                st_ctime_int: ctime.0,
                st_atime: to_f64(atime),
                st_mtime: to_f64(mtime),
                st_ctime: to_f64(ctime),
                st_atime_ns: to_ns(atime),
                st_mtime_ns: to_ns(mtime),
                st_ctime_ns: to_ns(ctime),
                #[cfg(not(windows))]
                st_blksize,
                #[cfg(not(windows))]
                st_blocks,
                #[cfg(windows)]
                st_reparse_tag,
                #[cfg(windows)]
                st_file_attributes,
            }
        }
    }

    #[pyattr]
    #[pystruct_sequence(name = "stat_result", module = "os", data = "StatResultData")]
    struct PyStatResult;

    #[pyclass(with(PyStructSequence))]
    impl PyStatResult {
        #[pyslot]
        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            let result = crate::types::struct_sequence_new(
                cls.clone(),
                args.bind_for(vm, Self::NAME)?,
                StatResultData::OPTIONAL_FIELD_NAMES,
                vm,
            )?;
            let tuple = result.downcast_ref::<PyTuple>().unwrap();
            let mut items: Vec<PyObjectRef> = tuple.as_slice().to_vec();

            // Copy integer time fields to hidden float timestamp slots when not provided.
            // indices 7-9: st_atime_int, st_mtime_int, st_ctime_int
            // i+3: st_atime/st_mtime/st_ctime (float timestamps, copied from int if missing)
            // i+6: st_atime_ns/st_mtime_ns/st_ctime_ns (left as None if not provided)
            for i in 7..=9 {
                if vm.is_none(&items[i + 3]) {
                    items[i + 3] = items[i].clone();
                }
            }

            PyTuple::new_unchecked(items.into_boxed_slice())
                .into_ref_with_type(vm, cls)
                .map(Into::into)
        }
    }

    #[cfg(windows)]
    fn stat_inner(
        file: OsPathOrFd<'_>,
        dir_fd: DirFd<'_, { STAT_DIR_FD as usize }>,
        follow_symlinks: FollowSymlinks,
    ) -> io::Result<Option<StatStruct>> {
        let [] = dir_fd.0;
        match file {
            OsPathOrFd::Path(path) => {
                let path = path.path.to_wide_cstring()?;
                host_nt::win32_xstat(&path, follow_symlinks.0)
            }
            OsPathOrFd::Fd(fd) => crate::host_env::fileutils::fstat(fd),
        }
        .map(Some)
    }

    #[cfg(not(windows))]
    fn stat_inner(
        file: OsPathOrFd<'_>,
        dir_fd: DirFd<'_, { STAT_DIR_FD as usize }>,
        follow_symlinks: FollowSymlinks,
    ) -> io::Result<Option<StatStruct>> {
        match file {
            OsPathOrFd::Path(path) => {
                host_posix::stat_path(path, dir_fd.get_opt(), follow_symlinks.0)
            }
            OsPathOrFd::Fd(fd) => host_posix::stat_fd(fd).map(Some),
        }
    }

    #[derive(FromArgs)]
    struct TruthFollowSymlinks {
        #[pyarg(named, default = ArgIntoBool::TRUE)]
        follow_symlinks: ArgIntoBool,
    }

    #[derive(FromArgs)]
    struct StatArgs<'a> {
        #[pyarg(any)]
        path: OsPathOrFd<'a>,
        #[pyarg(flatten)]
        dir_fd: DirFd<'a, { STAT_DIR_FD as usize }>,
        #[pyarg(flatten)]
        follow_symlinks: TruthFollowSymlinks,
    }

    fn stat_at(
        path: OsPathOrFd<'_>,
        dir_fd: DirFd<'_, { STAT_DIR_FD as usize }>,
        follow_symlinks: FollowSymlinks,
        vm: &VirtualMachine,
    ) -> PyResult {
        if matches!(path, OsPathOrFd::Fd(_)) {
            #[cfg(not(any(windows, target_os = "redox")))]
            if dir_fd.get_opt().is_some() {
                return Err(vm.new_value_error("stat: can't specify dir_fd without matching path"));
            }
            if !follow_symlinks.0 {
                return Err(vm.new_value_error("stat: cannot use fd and follow_symlinks together"));
            }
        }
        let stat = stat_inner(path.clone(), dir_fd, follow_symlinks)
            .map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))?
            .ok_or_else(|| crate::exceptions::nul_char_error(vm))?;
        Ok(StatResultData::from_stat(&stat, vm).to_pyobject(vm))
    }

    #[pyfunction]
    fn stat(args: StatArgs<'_>, vm: &VirtualMachine) -> PyResult {
        let StatArgs {
            path,
            dir_fd,
            follow_symlinks,
        } = args;
        stat_at(
            path,
            dir_fd,
            FollowSymlinks(follow_symlinks.follow_symlinks.into_bool()),
            vm,
        )
    }

    #[derive(FromArgs)]
    struct FstatArgs<'a> {
        #[pyarg(any)]
        fd: crt_fd::Borrowed<'a>,
    }

    #[pyfunction]
    fn fstat(args: FstatArgs<'_>, vm: &VirtualMachine) -> PyResult {
        stat_at(
            OsPathOrFd::Fd(args.fd),
            DirFd::default(),
            FollowSymlinks(true),
            vm,
        )
    }

    #[pyfunction]
    fn lstat(args: PathDirFd<'_, { STAT_DIR_FD as usize }>, vm: &VirtualMachine) -> PyResult {
        stat_at(args.path.into(), args.dir_fd, FollowSymlinks(false), vm)
    }

    fn curdir_inner(vm: &VirtualMachine) -> PyResult<PathBuf> {
        crate::host_env::os::current_dir().map_err(|err| err.into_pyexception(vm))
    }

    #[pyfunction]
    fn getcwd(vm: &VirtualMachine) -> PyResult {
        OutputMode::String.process_path(curdir_inner(vm)?, vm)
    }

    #[pyfunction]
    fn getcwdb(vm: &VirtualMachine) -> PyResult {
        OutputMode::Bytes.process_path(curdir_inner(vm)?, vm)
    }

    #[derive(FromArgs)]
    struct ChdirArgs<'fd> {
        #[pyarg(any)]
        path: OsPathOrFdIf<'fd, CHDIR_FD>,
    }

    #[pyfunction]
    fn chdir(args: ChdirArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let path = args.path.path;
        let result = match &path {
            OsPathOrFd::Path(path) => crate::host_env::os::set_current_dir(&path.path),
            #[cfg(all(unix, not(target_os = "redox")))]
            OsPathOrFd::Fd(fd) => crate::host_env::posix::fchdir(fd.as_raw()),
            #[cfg(not(all(unix, not(target_os = "redox"))))]
            OsPathOrFd::Fd(_) => unreachable!("descriptors are not converted here"),
        };
        result.map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))
    }

    #[derive(FromArgs)]
    struct FspathArgs {
        #[pyarg(any)]
        path: PyObjectRef,
    }

    #[pyfunction]
    fn fspath(path: FspathArgs, vm: &VirtualMachine) -> PyResult<FsPath> {
        FsPath::try_from_path_like(path.path, false, vm)
    }

    #[derive(FromArgs)]
    struct RenameArgs<'fd> {
        #[pyarg(any)]
        src: PyObjectRef,
        #[pyarg(any)]
        dst: PyObjectRef,
        #[pyarg(flatten)]
        #[cfg_attr(not(any(unix, target_os = "wasi")), expect(dead_code))]
        src_dir_fd: DirFd<'fd, { RENAME_DIR_FD as usize }, SrcDirFd>,
        #[pyarg(flatten)]
        #[cfg_attr(not(any(unix, target_os = "wasi")), expect(dead_code))]
        dst_dir_fd: DirFd<'fd, { RENAME_DIR_FD as usize }, DstDirFd>,
    }

    #[pyfunction]
    fn rename(args: RenameArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let src = PathConverter::new()
            .function("rename")
            .argument("src")
            .try_path(args.src, vm)?;
        let dst = PathConverter::new()
            .function("rename")
            .argument("dst")
            .try_path(args.dst, vm)?;

        #[cfg(any(unix, target_os = "wasi"))]
        let src_dir_fd = args.src_dir_fd.get_opt();
        #[cfg(not(any(unix, target_os = "wasi")))]
        let src_dir_fd = None;

        #[cfg(any(unix, target_os = "wasi"))]
        let dst_dir_fd = args.dst_dir_fd.get_opt();
        #[cfg(not(any(unix, target_os = "wasi")))]
        let dst_dir_fd = None;

        crate::host_env::posix::rename(&src, src_dir_fd, &dst, dst_dir_fd)
            .map_err(|err| OSErrorBuilder::with_filenames(&err, &src, &dst, vm))
    }

    #[pyfunction]
    fn replace(args: RenameArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let src = PathConverter::new()
            .function("replace")
            .argument("src")
            .try_path(args.src, vm)?;
        let dst = PathConverter::new()
            .function("replace")
            .argument("dst")
            .try_path(args.dst, vm)?;

        #[cfg(any(unix, target_os = "wasi"))]
        let src_dir_fd = args.src_dir_fd.get_opt();
        #[cfg(not(any(unix, target_os = "wasi")))]
        let src_dir_fd = None;

        #[cfg(any(unix, target_os = "wasi"))]
        let dst_dir_fd = args.dst_dir_fd.get_opt();
        #[cfg(not(any(unix, target_os = "wasi")))]
        let dst_dir_fd = None;

        crate::host_env::posix::replace(&src, src_dir_fd, &dst, dst_dir_fd)
            .map_err(|err| OSErrorBuilder::with_filenames(&err, &src, &dst, vm))
    }

    #[pyfunction]
    fn getpid(vm: &VirtualMachine) -> PyObjectRef {
        let pid = if cfg!(target_arch = "wasm32") {
            // Return an arbitrary value, greater than 1 which is special.
            // The value 42 is picked from wasi-libc
            // https://github.com/WebAssembly/wasi-libc/blob/wasi-sdk-21/libc-bottom-half/getpid/getpid.c
            42
        } else {
            crate::host_env::os::process_id()
        };
        vm.ctx.new_int(pid).into()
    }

    #[pyfunction]
    fn cpu_count(vm: &VirtualMachine) -> PyObjectRef {
        // A count the configuration names is answered with, over the one the
        // host reports. = os_cpu_count_impl
        if let Some(configured) = vm.state.config.settings.cpu_count {
            return vm.ctx.new_int(configured.get()).into();
        }
        let cpu_count = crate::host_env::os::cpu_count();
        vm.ctx.new_int(cpu_count).into()
    }

    #[derive(FromArgs)]
    struct ExitStatus {
        #[pyarg(any)]
        status: i32,
    }

    #[pyfunction]
    fn _exit(status: ExitStatus) {
        crate::host_env::os::exit_immediately(status.status)
    }

    #[pyfunction]
    fn abort() {
        crate::host_env::os::abort()
    }

    #[pyfunction]
    fn urandom(size: isize, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
        if size < 0 {
            return Err(vm.new_value_error("negative argument not allowed"));
        }
        let mut buf = vm.new_zeroed_bytes(size as usize)?;
        crate::host_env::os::urandom(&mut buf).map_err(|e| e.into_pyexception(vm))?;
        Ok(buf)
    }

    #[pyfunction]
    pub fn isatty(fd: ArgCInt) -> bool {
        crate::host_env::os::isatty(fd.into_primitive())
    }

    #[pyfunction]
    pub(crate) fn lseek(
        fd: crt_fd::Borrowed<'_>,
        position: crt_fd::Offset,
        whence: i32,
        vm: &VirtualMachine,
    ) -> PyResult<crt_fd::Offset> {
        crate::host_env::os::seek_fd(fd, position, whence).map_err(|e| e.into_pyexception(vm))
    }

    #[derive(FromArgs)]
    struct LinkArgs<'fd> {
        #[pyarg(any)]
        src: OsPath,
        #[pyarg(any)]
        dst: OsPath,
        #[pyarg(flatten)]
        src_dir_fd: DirFd<'fd, { LINK_DIR_FD as usize }, SrcDirFd>,
        #[pyarg(flatten)]
        dst_dir_fd: DirFd<'fd, { LINK_DIR_FD as usize }, DstDirFd>,
        #[pyarg(
            named,
            default = if cfg!(windows) { ArgIntoBool::FALSE } else { ArgIntoBool::TRUE },
            py_default = "(os.name != 'nt')"
        )]
        follow_symlinks: ArgIntoBool,
    }

    #[pyfunction]
    fn link(args: LinkArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let LinkArgs {
            src,
            dst,
            src_dir_fd,
            dst_dir_fd,
            follow_symlinks,
        } = args;
        let follow_symlinks = follow_symlinks.into_bool();

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            use crate::convert::ToPyException;
            let src_cstr = alloc::ffi::CString::new(src.path.as_os_str().as_bytes())
                .map_err(|e| e.to_pyexception(vm))?;
            let dst_cstr = alloc::ffi::CString::new(dst.path.as_os_str().as_bytes())
                .map_err(|e| e.to_pyexception(vm))?;

            let src_fd = src_dir_fd.get().as_raw();
            let dst_fd = dst_dir_fd.get().as_raw();
            if let Err(err) = crate::host_env::posix::link_paths(
                src_fd,
                src_cstr.as_c_str(),
                dst_fd,
                dst_cstr.as_c_str(),
                follow_symlinks,
            ) {
                return Err(OSErrorBuilder::with_filenames(&err, &src, &dst, vm));
            }

            Ok(())
        }

        #[cfg(windows)]
        {
            let _ = (src_dir_fd, dst_dir_fd);
            if follow_symlinks {
                return Err(vm.new_not_implemented_error(
                    "link: follow_symlinks=True unavailable on this platform",
                ));
            }
            // CreateHardLinkW(new, existing)
            let src_wide = src.to_wide_cstring(vm)?;
            let dst_wide = dst.to_wide_cstring(vm)?;
            rustpython_host_env::winapi::create_hard_link(&dst_wide, &src_wide)
                .map_err(|err| OSErrorBuilder::with_filenames(&err, &src, &dst, vm))
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (src_dir_fd, dst_dir_fd);
            let src_path = if follow_symlinks {
                crate::host_env::fs::canonicalize(&src.path)
                    .unwrap_or_else(|_| PathBuf::from(src.path.clone()))
            } else {
                PathBuf::from(src.path.clone())
            };

            fs::hard_link(&src_path, &dst.path)
                .map_err(|err| OSErrorBuilder::with_filenames(&err, &src, &dst, vm))
        }
    }

    #[cfg(any(unix, windows))]
    #[cfg(not(any(
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    )))]
    #[derive(FromArgs)]
    struct SystemArgs {
        #[pyarg(any)]
        command: PyStrRef,
    }

    #[cfg(any(unix, windows))]
    #[cfg(not(any(
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos"
    )))]
    #[pyfunction]
    fn system(command: SystemArgs, vm: &VirtualMachine) -> PyResult<i32> {
        use crate::utils::ToCString;

        let command = command.command;
        let cstr = command.to_cstring(vm)?;
        Ok(vm.allow_threads(|| crate::host_env::os::system(cstr.as_c_str())))
    }

    #[derive(FromArgs)]
    struct UtimeArgs<'fd> {
        path: OsPathOrFdIf<'fd, UTIME_FD>,
        #[pyarg(any, default = None)]
        times: Option<PyObjectRef>,
        #[pyarg(named, optional)]
        ns: OptionalArg<PyObjectRef>,
        #[pyarg(flatten)]
        dir_fd: DirFd<'fd, { UTIME_DIR_FD as usize }>,
        #[pyarg(flatten)]
        follow_symlinks: TruthFollowSymlinks,
    }

    fn file_time_seconds(obj: &PyObject, vm: &VirtualMachine) -> PyResult<FileTimeSeconds> {
        obj.try_index(vm)
            .and_then(|value| value.try_to_primitive(vm))
            .map_err(|err| {
                if err.fast_isinstance(vm.ctx.exceptions.overflow_error) {
                    vm.new_overflow_error("timestamp out of range for platform time_t")
                } else {
                    err
                }
            })
    }

    fn file_time(obj: &PyObject, vm: &VirtualMachine) -> PyResult<FileTime> {
        if obj.number().is_index() {
            return Ok(FileTime {
                seconds: file_time_seconds(obj, vm)?,
                nanoseconds: 0,
            });
        }
        let value = if let Some(float) = obj.downcast_ref::<PyFloat>() {
            float.to_f64()
        } else {
            obj.try_float(vm)?.to_f64()
        };
        if value.is_nan() {
            return Err(vm.new_value_error("Invalid value NaN (not a number)"));
        }
        let mut seconds = value.trunc();
        let mut nanoseconds = (value.fract() * 1_000_000_000.0).floor();
        if nanoseconds < 0.0 {
            nanoseconds += 1_000_000_000.0;
            seconds -= 1.0;
        }
        let minimum = FileTimeSeconds::MIN as f64;
        // The signed maximum rounds up when represented by f64.
        if !(minimum..-minimum).contains(&seconds) {
            return Err(vm.new_overflow_error("timestamp out of range for platform time_t"));
        }
        Ok(FileTime {
            seconds: seconds as FileTimeSeconds,
            nanoseconds: nanoseconds as libc::c_long,
        })
    }

    #[pyfunction]
    fn utime(args: UtimeArgs<'_>, vm: &VirtualMachine) -> PyResult<()> {
        let parse_tup = |tup: &Py<PyTuple>| -> Option<(PyObjectRef, PyObjectRef)> {
            if tup.as_slice().len() != 2 {
                None
            } else {
                Some((tup.as_slice()[0].clone(), tup.as_slice()[1].clone()))
            }
        };
        let exact_pair = |arg: &PyObject| {
            arg.class()
                .is(vm.ctx.types.tuple_type)
                .then(|| arg.downcast_ref::<PyTuple>().and_then(parse_tup))
                .flatten()
        };
        let (acc, modif) = match (args.times, args.ns) {
            (Some(t), OptionalArg::Missing) => {
                let (a, m) = exact_pair(&t).ok_or_else(|| {
                    vm.new_type_error(
                        "utime: 'times' must be either a tuple of two numbers or None",
                    )
                })?;
                (file_time(&a, vm)?, file_time(&m, vm)?)
            }
            (None, OptionalArg::Present(ns)) => {
                let (a, m) = exact_pair(&ns)
                    .ok_or_else(|| vm.new_type_error("utime: 'ns' must be a tuple of two ints"))?;
                let ns_in_sec: PyObjectRef = vm.ctx.new_int(1_000_000_000).into();
                let ns_to_time = |obj: PyObjectRef| {
                    let divmod = vm._divmod(&obj, &ns_in_sec)?;
                    let (div, rem) = divmod
                        .downcast_ref::<PyTuple>()
                        .and_then(parse_tup)
                        .ok_or_else(|| {
                            vm.new_type_error(format!(
                                "{}.__divmod__() must return a 2-tuple, not {}",
                                obj.class().name(),
                                divmod.class().name()
                            ))
                        })?;
                    let seconds = file_time_seconds(&div, vm)?;
                    let rem = rem.try_index(vm)?;
                    let nanoseconds = rem.try_to_primitive::<libc::c_long>(vm).map_err(|err| {
                        if err.fast_isinstance(vm.ctx.exceptions.overflow_error) {
                            vm.new_overflow_error("Python int too large to convert to C long")
                        } else {
                            err
                        }
                    })?;
                    Ok(FileTime {
                        seconds,
                        nanoseconds,
                    })
                };
                (ns_to_time(a)?, ns_to_time(m)?)
            }
            // Unlike explicit times, this needs only write access to the file.
            #[cfg(all(unix, not(target_os = "redox")))]
            (None, OptionalArg::Missing) => {
                let now = FileTime {
                    seconds: 0,
                    nanoseconds: libc::UTIME_NOW,
                };
                (now, now)
            }
            #[cfg(not(all(unix, not(target_os = "redox"))))]
            (None, OptionalArg::Missing) => {
                use std::time::SystemTime;
                let now = SystemTime::now();
                let now = now.duration_since(SystemTime::UNIX_EPOCH).unwrap();
                let now = FileTime {
                    seconds: now.as_secs().try_into().map_err(|_| {
                        vm.new_overflow_error("timestamp out of range for platform time_t")
                    })?,
                    nanoseconds: now.subsec_nanos() as libc::c_long,
                };
                (now, now)
            }
            (Some(_), OptionalArg::Present(_)) => {
                return Err(vm.new_value_error(
                    "utime: you may specify either 'times' or 'ns' but not both",
                ));
            }
        };
        utime_impl(
            args.path.path,
            acc,
            modif,
            args.dir_fd,
            FollowSymlinks(args.follow_symlinks.follow_symlinks.into_bool()),
            vm,
        )
    }

    fn utime_impl(
        path: OsPathOrFd<'_>,
        acc: FileTime,
        modif: FileTime,
        dir_fd: DirFd<'_, { UTIME_DIR_FD as usize }>,
        _follow_symlinks: FollowSymlinks,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let path = match path {
            OsPathOrFd::Path(path) => path,
            #[cfg(not(all(any(unix, target_os = "wasi"), not(target_os = "redox"))))]
            OsPathOrFd::Fd(_) => unreachable!("descriptors are not converted here"),
            #[cfg(all(any(unix, target_os = "wasi"), not(target_os = "redox")))]
            OsPathOrFd::Fd(fd) => {
                if dir_fd.get_opt().is_some() {
                    return Err(
                        vm.new_value_error("utime: can't specify dir_fd without matching path")
                    );
                }
                if !_follow_symlinks.0 {
                    return Err(
                        vm.new_value_error("utime: cannot use fd and follow_symlinks together")
                    );
                }
                return crate::host_env::posix::set_file_times(fd.as_raw(), acc, modif)
                    .map_err(|err| OSErrorBuilder::with_filename(&err, OsPathOrFd::Fd(fd), vm));
            }
        };
        #[cfg(any(target_os = "wasi", unix))]
        {
            #[cfg(not(target_os = "redox"))]
            {
                let path_for_err = path.clone();
                let path = path.into_cstring(vm)?;
                if let Err(err) = crate::host_env::posix::set_file_times_at(
                    dir_fd.get().as_raw(),
                    path.as_c_str(),
                    acc,
                    modif,
                    _follow_symlinks.0,
                ) {
                    Err(OSErrorBuilder::with_filename(&err, path_for_err, vm))
                } else {
                    Ok(())
                }
            }
            #[cfg(target_os = "redox")]
            {
                let [] = dir_fd.0;
                rustpython_host_env::posix::utimes(path.as_ref(), acc, modif)
                    .map_err(|err| err.into_pyexception(vm))
            }
        }
        #[cfg(windows)]
        {
            let [] = dir_fd.0;

            if !_follow_symlinks.0 {
                return Err(vm.new_not_implemented_error(
                    "utime: follow_symlinks unavailable on this platform",
                ));
            }

            let wide_path = path.to_wide_cstring(vm)?;
            host_nt::set_file_times(
                &wide_path,
                acc.seconds,
                acc.nanoseconds.into(),
                modif.seconds,
                modif.nanoseconds.into(),
            )
            .map_err(|err| OSErrorBuilder::with_filename(&err, path, vm))
        }
    }

    #[cfg(all(any(unix, windows, target_os = "wasi"), not(target_os = "redox")))]
    #[derive(Debug)]
    #[pystruct_sequence_data]
    struct TimesResultData {
        pub user: f64,
        pub system: f64,
        pub children_user: f64,
        pub children_system: f64,
        pub elapsed: f64,
    }

    #[cfg(all(windows, not(target_os = "redox")))]
    #[pyattr]
    #[pystruct_sequence(name = "times_result", module = "nt", data = "TimesResultData")]
    struct PyTimesResult;

    #[cfg(all(any(unix, target_os = "wasi"), not(target_os = "redox")))]
    #[pyattr]
    #[pystruct_sequence(name = "times_result", module = "posix", data = "TimesResultData")]
    struct PyTimesResult;

    #[cfg(all(any(unix, windows, target_os = "wasi"), not(target_os = "redox")))]
    #[pyclass(with(PyStructSequence))]
    impl PyTimesResult {}

    #[allow(
        clippy::unnecessary_wraps,
        reason = "Can return an error on some platforms"
    )]
    #[cfg(all(any(unix, windows, target_os = "wasi"), not(target_os = "redox")))]
    #[pyfunction]
    fn times(vm: &VirtualMachine) -> PyResult {
        #[cfg(windows)]
        {
            let times = crate::host_env::time::get_process_times_100ns()
                .ok_or_else(|| vm.new_last_os_error())?;

            let times_result = TimesResultData {
                user: times.user as f64 * 1e-7,
                system: times.system as f64 * 1e-7,
                children_user: 0.0,
                children_system: 0.0,
                elapsed: 0.0,
            };

            Ok(times_result.to_pyobject(vm))
        }
        #[cfg(any(unix, target_os = "wasi"))]
        {
            let times =
                crate::host_env::time::process_times().map_err(|err| err.into_pyexception(vm))?;

            let times_result = TimesResultData {
                user: times.user,
                system: times.system,
                children_user: times.children_user,
                children_system: times.children_system,
                elapsed: times.elapsed,
            };

            Ok(times_result.to_pyobject(vm))
        }
    }

    #[cfg(target_os = "linux")]
    #[derive(FromArgs)]
    struct CopyFileRangeArgs<'fd> {
        #[pyarg(any)]
        src: crt_fd::Borrowed<'fd>,
        #[pyarg(any)]
        dst: crt_fd::Borrowed<'fd>,
        #[pyarg(any)]
        count: i64,
        #[pyarg(any, default = None)]
        offset_src: Option<crt_fd::Offset>,
        #[pyarg(any, default = None)]
        offset_dst: Option<crt_fd::Offset>,
    }

    #[cfg(target_os = "linux")]
    #[pyfunction]
    fn copy_file_range(args: CopyFileRangeArgs<'_>, vm: &VirtualMachine) -> PyResult<usize> {
        let count: usize = args
            .count
            .try_into()
            .map_err(|_| vm.new_value_error("count should >= 0"))?;
        let mut offset_src = args
            .offset_src
            .map(TryInto::try_into)
            .transpose()
            .map_err(|_| vm.new_value_error("offset_src should be >= 0"))?;
        let mut offset_dst = args
            .offset_dst
            .map(TryInto::try_into)
            .transpose()
            .map_err(|_| vm.new_value_error("offset_dst should be >= 0"))?;

        crate::host_env::os::copy_file_range(
            args.src,
            offset_src.as_mut(),
            args.dst,
            offset_dst.as_mut(),
            count,
        )
        .map_err(|e| vm.new_errno_error(e.raw_os_error(), e.to_string()).upcast())
    }

    #[pyfunction]
    fn strerror(code: ArgCInt, vm: &VirtualMachine) -> PyResult<crate::builtins::PyStrRef> {
        let code = code.into_primitive();
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        let message = crate::host_env::errno::strerror_locale(code);
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        let message = crate::host_env::errno::strerror_string(code);
        message
            .map(|message| vm.ctx.new_str(message))
            .ok_or_else(|| vm.new_value_error("strerror() argument out of range"))
    }

    #[pyfunction]
    fn ftruncate(fd: ArgCInt, length: crt_fd::Offset, vm: &VirtualMachine) -> PyResult<()> {
        ftruncate_impl(fd.into_primitive(), length, vm)
    }

    fn ftruncate_impl(
        fd: crt_fd::Raw,
        length: crt_fd::Offset,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        use crate::host_env::os::ErrorExt;

        vm.audit("os.truncate", || (fd, length))?;
        loop {
            match vm.allow_threads(|| crt_fd::ftruncate_raw(fd, length)) {
                Ok(()) => return Ok(()),
                Err(err) if err.posix_errno() == libc::EINTR => vm.check_signals()?,
                Err(err) => return Err(err.into_pyexception(vm)),
            }
        }
    }

    #[derive(FromArgs)]
    struct TruncateArgs {
        #[pyarg(any)]
        path: PyObjectRef,
        #[pyarg(any)]
        length: PyObjectRef,
    }

    #[pyfunction]
    fn truncate(args: TruncateArgs, vm: &VirtualMachine) -> PyResult<()> {
        let TruncateArgs { path, length } = args;
        let index =
            if path.downcast_ref::<PyStr>().is_some() || path.downcast_ref::<PyBytes>().is_some() {
                None
            } else {
                path.try_index_opt(vm)
            };
        let path = if let Some(index) = index {
            super::warn_if_bool_fd(&path, vm)?;
            Either::A(index?.try_to_primitive::<crt_fd::Raw>(vm)?)
        } else {
            Either::B(
                PathConverter::new()
                    .function("truncate")
                    .try_path_inner(path, true, vm)?,
            )
        };
        let length = length.try_into_value::<crt_fd::Offset>(vm)?;
        let path = match path {
            Either::A(fd) => {
                return ftruncate_impl(fd, length, vm);
            }
            Either::B(path) => path,
        };

        #[cold]
        fn error(
            vm: &VirtualMachine,
            error: std::io::Error,
            path: OsPath,
        ) -> crate::builtins::PyBaseExceptionRef {
            OSErrorBuilder::with_filename(&error, path, vm)
        }

        let filename = path.filename(vm)?;
        vm.audit("os.truncate", || (filename, length))?;

        // TODO: just call libc::truncate() on POSIX
        let f = match crate::host_env::fs::open_write(&path) {
            Ok(f) => f,
            Err(e) => return Err(error(vm, e, path)),
        };
        f.set_len(length as u64).map_err(|e| error(vm, e, path))?;
        Ok(())
    }

    #[cfg(all(unix, not(any(target_os = "redox", target_os = "android"))))]
    #[pyfunction]
    fn getloadavg(vm: &VirtualMachine) -> PyResult<(f64, f64, f64)> {
        crate::host_env::time::getloadavg()
            .map(Into::into)
            .map_err(|_| vm.new_os_error("Load averages are unobtainable"))
    }

    #[cfg(unix)]
    #[derive(FromArgs)]
    struct WaitStatusArgs {
        #[pyarg(any)]
        status: ArgCInt,
    }

    #[cfg(unix)]
    #[pyfunction]
    fn waitstatus_to_exitcode(status: WaitStatusArgs, vm: &VirtualMachine) -> PyResult<i32> {
        use crate::host_env::time::{WaitStatusError, waitstatus_to_exitcode};
        waitstatus_to_exitcode(status.status.into_primitive()).map_err(|err| {
            let message = match err {
                WaitStatusError::InvalidExitStatus(code) => format!("invalid WEXITSTATUS: {code}"),
                WaitStatusError::InvalidTermSignal(signal) => format!("invalid WTERMSIG: {signal}"),
                WaitStatusError::Stopped(signal) => {
                    format!("process stopped by delivery of signal {signal}")
                }
                WaitStatusError::InvalidStatus(status) => format!("invalid wait status: {status}"),
            };
            vm.new_value_error(message)
        })
    }

    #[cfg(windows)]
    #[derive(FromArgs)]
    struct WaitStatusArgs {
        #[pyarg(any)]
        status: PyObjectRef,
    }

    #[cfg(windows)]
    #[pyfunction]
    fn waitstatus_to_exitcode(status: WaitStatusArgs, vm: &VirtualMachine) -> PyResult<u32> {
        let status = status.status;
        let status = status.try_index(vm)?.try_to_primitive_in_range::<u64>(vm)?;
        let exitcode = status >> 8;
        // ExitProcess() accepts an UINT type:
        // reject exit code which doesn't fit in an UINT
        u32::try_from(exitcode)
            .map_err(|_| vm.new_value_error(format!("Invalid exit code: {exitcode}")))
    }

    #[derive(FromArgs)]
    struct DeviceEncodingArgs {
        #[pyarg(any)]
        fd: i32,
    }

    #[pyfunction]
    fn device_encoding(fd: DeviceEncodingArgs, vm: &VirtualMachine) -> Option<String> {
        let fd = fd.fd;
        if cfg!(not(windows)) && !crate::host_env::os::isatty(fd) {
            return None;
        }

        if cfg!(not(windows)) && vm.state.config.settings.utf8_mode > 0 {
            return Some("utf-8".to_owned());
        }
        rustpython_host_env::os::device_encoding(fd)
    }

    #[pystruct_sequence_data]
    #[allow(dead_code)]
    pub(crate) struct TerminalSizeData {
        pub columns: usize,
        pub lines: usize,
    }

    #[pyattr]
    #[pystruct_sequence(name = "terminal_size", module = "os", data = "TerminalSizeData")]
    pub(crate) struct PyTerminalSize;

    #[pyclass(with(PyStructSequence))]
    impl PyTerminalSize {}

    #[derive(Debug)]
    #[pystruct_sequence_data]
    pub(crate) struct UnameResultData {
        pub sysname: String,
        pub nodename: String,
        pub release: String,
        pub version: String,
        pub machine: String,
    }

    #[cfg(windows)]
    #[pyattr]
    #[pystruct_sequence(name = "uname_result", module = "nt", data = "UnameResultData")]
    pub(crate) struct PyUnameResult;

    #[cfg(not(windows))]
    #[pyattr]
    #[pystruct_sequence(name = "uname_result", module = "posix", data = "UnameResultData")]
    pub(crate) struct PyUnameResult;

    #[pyclass(with(PyStructSequence))]
    impl PyUnameResult {}

    // statvfs_result: Result from statvfs or fstatvfs.
    // = statvfs_result_fields
    #[cfg(all(unix, not(target_os = "redox")))]
    #[derive(Debug)]
    #[pystruct_sequence_data]
    pub(crate) struct StatvfsResultData {
        pub f_bsize: libc::c_ulong,     // filesystem block size
        pub f_frsize: libc::c_ulong,    // fragment size
        pub f_blocks: libc::fsblkcnt_t, // size of fs in f_frsize units
        pub f_bfree: libc::fsblkcnt_t,  // free blocks
        pub f_bavail: libc::fsblkcnt_t, // free blocks for unprivileged users
        pub f_files: libc::fsfilcnt_t,  // inodes
        pub f_ffree: libc::fsfilcnt_t,  // free inodes
        pub f_favail: libc::fsfilcnt_t, // free inodes for unprivileged users
        pub f_flag: libc::c_ulong,      // mount flags
        pub f_namemax: libc::c_ulong,   // maximum filename length
        #[pystruct_sequence(skip)]
        pub f_fsid: libc::c_ulong, // filesystem ID (not in tuple but accessible as attribute)
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyattr]
    #[pystruct_sequence(name = "statvfs_result", module = "os", data = "StatvfsResultData")]
    pub(crate) struct PyStatvfsResult;

    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyclass(with(PyStructSequence))]
    impl PyStatvfsResult {
        #[pyslot]
        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            crate::types::struct_sequence_new(
                cls,
                args.bind_for(vm, Self::NAME)?,
                StatvfsResultData::OPTIONAL_FIELD_NAMES,
                vm,
            )
        }
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    impl StatvfsResultData {
        fn from_statvfs(st: crate::host_env::posix::StatVfsInfo) -> Self {
            Self {
                f_bsize: st.f_bsize,
                f_frsize: st.f_frsize,
                f_blocks: st.f_blocks,
                f_bfree: st.f_bfree,
                f_bavail: st.f_bavail,
                f_files: st.f_files,
                f_ffree: st.f_ffree,
                f_favail: st.f_favail,
                f_flag: st.f_flag,
                f_namemax: st.f_namemax,
                f_fsid: st.f_fsid,
            }
        }
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[derive(FromArgs)]
    struct StatvfsArgs<'a> {
        #[pyarg(any)]
        path: OsPathOrFd<'a>,
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    fn statvfs_inner(path: OsPathOrFd<'_>, vm: &VirtualMachine) -> PyResult {
        let st = match &path {
            OsPathOrFd::Path(p) => {
                let cpath = p.clone().into_cstring(vm)?;
                crate::host_env::posix::statvfs_path(cpath.as_c_str())
            }
            OsPathOrFd::Fd(fd) => crate::host_env::posix::statvfs_fd(fd.as_raw()),
        };
        if let Err(err) = st {
            return Err(OSErrorBuilder::with_filename(&err, path, vm));
        }
        Ok(StatvfsResultData::from_statvfs(st.unwrap()).to_pyobject(vm))
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyfunction]
    fn statvfs(args: StatvfsArgs<'_>, vm: &VirtualMachine) -> PyResult {
        statvfs_inner(args.path, vm)
    }

    #[cfg(all(unix, not(target_os = "redox")))]
    #[pyfunction]
    fn fstatvfs(fd: crt_fd::Borrowed<'_>, vm: &VirtualMachine) -> PyResult {
        statvfs_inner(OsPathOrFd::Fd(fd), vm)
    }

    pub(super) fn support_funcs() -> Vec<SupportFunc> {
        let mut supports = super::platform::module::support_funcs();
        supports.extend(vec![
            SupportFunc::new("open", Some(false), Some(OPEN_DIR_FD), Some(false)),
            SupportFunc::new(
                "access",
                Some(false),
                Some(ACCESS_DIR_FD),
                Some(cfg!(all(
                    any(unix, target_os = "wasi"),
                    not(any(
                        target_os = "espidf",
                        target_os = "horizon",
                        target_os = "vita",
                    )),
                ))),
            )
            .with_effective_ids(Some(cfg!(all(
                any(unix, target_os = "wasi"),
                not(any(
                    target_os = "android",
                    target_os = "espidf",
                    target_os = "horizon",
                    target_os = "vita",
                )),
            )))),
            SupportFunc::new("chdir", Some(CHDIR_FD), Some(false), Some(false)),
            // chflags Some, None Some
            SupportFunc::new("link", Some(false), Some(cfg!(unix)), Some(cfg!(unix))),
            SupportFunc::new("listdir", Some(LISTDIR_FD), Some(false), Some(false)),
            SupportFunc::new("mkdir", Some(false), Some(MKDIR_DIR_FD), Some(false)),
            // mkfifo Some Some None
            // mknod Some Some None
            SupportFunc::new("readlink", Some(false), Some(READLINK_DIR_FD), Some(false)),
            SupportFunc::new("remove", Some(false), Some(UNLINK_DIR_FD), Some(false)),
            SupportFunc::new("unlink", Some(false), Some(UNLINK_DIR_FD), Some(false)),
            SupportFunc::new("rename", Some(false), Some(RENAME_DIR_FD), Some(false)),
            SupportFunc::new("replace", Some(false), Some(RENAME_DIR_FD), Some(false)), // TODO: Fix replace
            SupportFunc::new("rmdir", Some(false), Some(RMDIR_DIR_FD), Some(false)),
            SupportFunc::new("scandir", Some(SCANDIR_FD), Some(false), Some(false)),
            SupportFunc::new("stat", Some(true), Some(STAT_DIR_FD), Some(true)),
            SupportFunc::new("lstat", Some(false), Some(STAT_DIR_FD), Some(false)),
            SupportFunc::new("fstat", Some(false), Some(false), Some(false)),
            SupportFunc::new("symlink", Some(false), Some(SYMLINK_DIR_FD), Some(false)),
            SupportFunc::new("truncate", Some(true), Some(false), Some(false)),
            SupportFunc::new("ftruncate", Some(true), Some(false), Some(false)),
            SupportFunc::new("fsync", Some(true), Some(false), Some(false)),
            SupportFunc::new("utime", Some(UTIME_FD), Some(UTIME_DIR_FD), Some(UTIME_FD)),
        ]);
        supports
    }
}

pub(crate) struct SupportFunc {
    name: &'static str,
    // realistically, each of these is just a bool of "is this function in the supports_* set".
    // However, None marks that the function maybe _should_ support fd/dir_fd/follow_symlinks, but
    // we haven't implemented it yet.
    fd: Option<bool>,
    dir_fd: Option<bool>,
    follow_symlinks: Option<bool>,
    effective_ids: Option<bool>,
}

impl SupportFunc {
    pub(crate) const fn new(
        name: &'static str,
        fd: Option<bool>,
        dir_fd: Option<bool>,
        follow_symlinks: Option<bool>,
    ) -> Self {
        Self {
            name,
            fd,
            dir_fd,
            follow_symlinks,
            effective_ids: None,
        }
    }

    pub(crate) const fn with_effective_ids(mut self, effective_ids: Option<bool>) -> Self {
        self.effective_ids = effective_ids;
        self
    }
}

pub fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
    let support_funcs = _os::support_funcs();
    let supports_fd = PySet::default().into_ref(&vm.ctx);
    let supports_dir_fd = PySet::default().into_ref(&vm.ctx);
    let supports_follow_symlinks = PySet::default().into_ref(&vm.ctx);
    let supports_effective_ids = PySet::default().into_ref(&vm.ctx);
    for support in support_funcs {
        let func_obj = module.get_attr(support.name, vm)?;
        if support.fd.unwrap_or(false) {
            supports_fd.clone().add(func_obj.clone(), vm)?;
        }
        if support.dir_fd.unwrap_or(false) {
            supports_dir_fd.clone().add(func_obj.clone(), vm)?;
        }
        if support.follow_symlinks.unwrap_or(false) {
            supports_follow_symlinks.clone().add(func_obj.clone(), vm)?;
        }
        if support.effective_ids.unwrap_or(false) {
            supports_effective_ids.clone().add(func_obj, vm)?;
        }
    }

    extend_module!(vm, module, {
        "supports_fd" => supports_fd,
        "supports_dir_fd" => supports_dir_fd,
        "supports_follow_symlinks" => supports_follow_symlinks,
        "supports_effective_ids" => supports_effective_ids,
        "error" => vm.ctx.exceptions.os_error.to_owned(),
    });

    Ok(())
}

/// The existing direct-dict path also avoids Python callbacks for os._Environ
/// after fork, when locks inherited from vanished threads may still be held.
#[cfg(any(unix, target_env = "msvc"))]
pub(crate) fn envobj_fast_dict(
    env: &crate::function::ArgMapping,
    vm: &VirtualMachine,
) -> Option<crate::builtins::PyDictRef> {
    let obj = env.obj();
    if let Some(dict) = obj.downcast_ref_if_exact::<crate::builtins::PyDict>(vm) {
        return Some(dict.to_owned());
    }
    if let Some(inst_dict) = obj.dict()
        && let Ok(Some(data)) = inst_dict.get_item_opt("_data", vm)
        && let Some(dict) = data.downcast_ref_if_exact::<crate::builtins::PyDict>(vm)
    {
        return Some(dict.to_owned());
    }
    None
}

/// Convert a mapping to a plain dict for Windows execve.
#[cfg(target_env = "msvc")]
pub(crate) fn envobj_to_dict(
    env: crate::function::ArgMapping,
    vm: &VirtualMachine,
) -> PyResult<crate::builtins::PyDictRef> {
    if let Some(dict) = envobj_fast_dict(&env, vm) {
        return Ok(dict);
    }
    let obj = env.obj();
    let keys = vm.call_method(obj, "keys", ())?;
    let dict = vm.ctx.new_dict();
    for key in keys.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
        let key = key?;
        let val = obj.get_item(&*key, vm)?;
        dict.set_item(&*key, val, vm)?;
    }
    Ok(dict)
}

#[cfg(not(windows))]
use super::posix as platform;

#[cfg(windows)]
use super::nt as platform;

pub(crate) use platform::module::MODULE_NAME;
