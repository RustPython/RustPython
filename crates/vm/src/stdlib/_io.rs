/*
 * I/O core tools.
 */
#[cfg(all(not(feature = "host_env"), feature = "stdio", not(native_host_io)))]
pub(crate) use _io::new_sandbox_stdin_raw;
pub(crate) use _io::{bytesio_buffer_owner, module_def};

#[cfg(all(unix, feature = "threading", feature = "host_env", feature = "fork"))]
pub(crate) use _io::reinit_std_streams_after_fork;

cfg_select! {
    any(not(target_arch = "wasm32"), target_os = "wasi") => {
        use rustpython_host_env::crt_fd::Offset;
    }
    _ => {
        type Offset = i64;
    }
}

use crate::{
    AsObject, PyObject, PyObjectRef, PyResult, TryFromObject, VirtualMachine,
    builtins::{PyModule, PyOSError},
};
#[cfg(all(feature = "host_env", feature = "stdio"))]
pub(crate) use _io::default_text_encoding;
pub use _io::{OpenArgs, io_open as open};
use rustpython_host_env::io as host_io;

/// Mirror the file descriptor conversion used by FileIO and WindowsConsoleIO.
#[cfg(feature = "host_io")]
fn open_file_descriptor(name: &PyObject, vm: &VirtualMachine) -> PyResult<Option<i32>> {
    if name.class().is(vm.ctx.types.bool_type) {
        crate::stdlib::_warnings::warn(
            vm.ctx.exceptions.runtime_warning,
            "bool is used as a file descriptor".to_owned(),
            1,
            vm,
        )?;
    }
    // CPython clears failed integer conversions and then tries a path. Do not
    // turn a failed conversion into a negative descriptor error.
    let fd = if let Some(i) = name.downcast_ref::<crate::builtins::PyInt>() {
        i.try_to_primitive::<i32>(vm).ok()
    } else {
        name.try_index_opt(vm)
            .and_then(Result::ok)
            .and_then(|i| i.try_to_primitive::<i32>(vm).ok())
    };
    if fd.is_some_and(|fd| fd < 0) {
        return Err(vm.new_value_error("negative file descriptor"));
    }
    Ok(fd)
}

/// Return a non-owning descriptor snapshot of a native Windows console stream.
#[doc(hidden)]
#[cfg(all(feature = "host_env", windows))]
pub fn raw_windows_console_fd(obj: &PyObject) -> Option<i32> {
    winconsoleio::raw_console_fd(obj)
}

fn file_closed(file: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
    if let Some(closed) = _io::native_file_closed(file, vm) {
        return Ok(closed);
    }
    file.get_attr("closed", vm)?.try_to_bool(vm)
}

const DEFAULT_BUFFER_SIZE: usize = 128 * 1024;

/// iobase_finalize in Modules/_io/iobase.c
fn iobase_finalize(zelf: &PyObject, vm: &VirtualMachine) {
    // If `closed` doesn't exist or can't be evaluated as bool, then the
    // object is probably in an unusable state, so ignore.
    let closed = match vm.get_attribute_opt(zelf, "closed") {
        Ok(Some(val)) => match val.try_to_bool(vm) {
            Ok(b) => b,
            Err(_) => return,
        },
        _ => return,
    };
    if !closed {
        // Signal close() that it was called as part of the object
        // finalization process.
        let _ = zelf.set_attr("_finalizing", vm.ctx.true_value.clone(), vm);
        if let Err(e) = vm.call_method(zelf, "close", ()) {
            // BrokenPipeError during GC finalization is expected when pipe
            // buffer objects are collected after the subprocess dies. The
            // underlying fd is still properly closed by raw.close().
            // Popen.__del__ catches BrokenPipeError, but our tracing GC may
            // finalize pipe buffers before Popen.__del__ runs.
            if !e.fast_isinstance(vm.ctx.exceptions.broken_pipe_error) {
                vm.run_unraisable(e, None, zelf.to_owned());
            }
        }
    }
}

// not used on all platforms
#[derive(Copy, Clone)]
#[repr(transparent)]
pub struct Fildes(pub i32);

impl TryFromObject for Fildes {
    fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
        use crate::builtins::int;
        if obj.class().is(vm.ctx.types.bool_type) {
            crate::stdlib::_warnings::warn(
                vm.ctx.exceptions.runtime_warning,
                "bool is used as a file descriptor".to_owned(),
                1,
                vm,
            )?;
        }
        let int = match obj.downcast::<int::PyInt>() {
            Ok(i) => i,
            Err(obj) => {
                let fileno_meth = vm.get_attribute_opt(&obj, "fileno")?.ok_or_else(|| {
                    vm.new_type_error("argument must be an int, or have a fileno() method.")
                })?;
                fileno_meth
                    .call((), vm)?
                    .downcast()
                    .map_err(|_| vm.new_type_error("fileno() returned a non-integer"))?
            }
        };
        let fd = int.try_to_primitive(vm)?;
        if fd < 0 {
            return Err(vm.new_value_error(format!(
                "file descriptor cannot be a negative integer ({fd})"
            )));
        }
        Ok(Self(fd))
    }
}

impl From<Fildes> for i32 {
    fn from(fildes: Fildes) -> Self {
        fildes.0
    }
}

#[cfg(unix)]
impl std::os::fd::AsFd for Fildes {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        // SAFETY: none, really. but, python's os api of passing around file descriptors
        //         everywhere isn't really io-safe anyway, so, this is passed to the user.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(self.0) }
    }
}

#[cfg(unix)]
impl std::os::fd::AsRawFd for Fildes {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0
    }
}

#[pymodule]
mod _io {
    use super::*;
    use crate::vm::InterpreterCell;
    use crate::{
        AsObject, Context, Py, PyAtomicRef, PyObject, PyObjectRef, PyPayload, PyRef, PyResult,
        TryFromBorrowedObject, TryFromObject,
        builtins::{
            PyBaseExceptionRef, PyByteArray, PyBytes, PyBytesRef, PyDict, PyInt, PyListRef,
            PyMemoryView, PyStr, PyStrRef, PyTuple, PyTupleRef, PyType, PyTypeRef, PyUtf8Str,
            PyUtf8StrRef,
        },
        bytes_inner::BytesJoin,
        class::StaticType,
        codecs::PyCodec,
        common::lock::{
            PyMappedThreadMutexGuard, PyRwLock, PyRwLockReadGuard, PyRwLockWriteGuard,
            PyThreadMutex, PyThreadMutexGuard,
        },
        common::wtf8::{Wtf8, Wtf8Buf},
        convert::ToPyObject,
        exceptions::nul_char_error,
        function::{
            ArgBytesLike, ArgCInt, ArgContiguousBytesLike, ArgIndex, ArgIntoBool, ArgMemoryBuffer,
            ArgNulFreeStr, ArgumentError, Either, FromArgs, FsPath, FuncArgs, IntoFuncArgs,
            OptionalArg, OptionalOption, Param, PosArgs, PyMethodFlags, PySetterValue, PySsize,
            UnpackKeywords,
        },
        object::{Traverse, TraverseFn},
        protocol::{
            BufferDescriptor, BufferMethods, BufferResizeGuard, PyBuffer, PyIterReturn, VecBuffer,
        },
        recursion::ReprGuard,
        types::{AsBuffer, Callable, Constructor, IterNext, Iterable, SelfIter},
        vm::VirtualMachine,
    };
    use alloc::{borrow::Cow, collections::TryReserveError};
    use bstr::ByteSlice;
    use core::{
        hint::cold_path,
        ops::Range,
        sync::atomic::{AtomicBool, Ordering},
    };
    use crossbeam_utils::atomic::AtomicCell;
    use num_traits::ToPrimitive;
    use rustpython_bigint::BigInt;
    use std::io::{self, Cursor, SeekFrom, prelude::*};

    fn validate_whence(whence: i32) -> bool {
        host_io::validate_whence(whence)
    }

    fn read_result_as_bytes(data: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        data.downcast::<PyBytes>()
            .map_err(|_| vm.new_type_error("read() should return bytes"))
    }

    fn ensure_unclosed(file: &PyObject, msg: &str, vm: &VirtualMachine) -> PyResult<()> {
        if file_closed(file, vm)? {
            Err(vm.new_value_error(msg))
        } else {
            Ok(())
        }
    }

    /// The `closed` of an exact FileIO, or of an exact buffered object over
    /// one, read without an attribute lookup. CPython's IS_CLOSED() takes the
    /// same shortcut. `None` leaves the answer to the attribute.
    pub(super) fn native_file_closed(file: &PyObject, vm: &VirtualMachine) -> Option<bool> {
        cfg_select! {
            feature = "host_io" => {
                use super::fileio::FileIO;

                if let Some(file) = file.downcast_ref_if_exact::<FileIO>(vm) {
                    return Some(file.closed());
                }
                let raw = if let Some(reader) = file.downcast_ref_if_exact::<BufferedReader>(vm) {
                    &reader.raw
                } else if let Some(writer) = file.downcast_ref_if_exact::<BufferedWriter>(vm) {
                    &writer.raw
                } else {
                    &file.downcast_ref_if_exact::<BufferedRandom>(vm)?.raw
                };
                let raw = raw.load_owned()?;
                Some(raw.downcast_ref_if_exact::<FileIO>(vm)?.closed())
            }
            _ => {
                let _ = (file, vm);
                None
            }
        }
    }

    /// Lock `mutex`, detaching from the interpreter only if that has to wait.
    /// Returns `None` when this thread already holds it.
    fn lock_detached<'a, T>(
        mutex: &'a PyThreadMutex<T>,
        vm: &VirtualMachine,
    ) -> Option<PyThreadMutexGuard<'a, T>> {
        use crate::common::lock::TryLockThreadError;

        match mutex.try_lock() {
            Ok(guard) => Some(guard),
            Err(TryLockThreadError::Current) => None,
            Err(TryLockThreadError::Other) => {
                mutex.lock_wrapped(|do_lock| vm.allow_threads(do_lock))
            }
        }
    }

    fn readline_bytes(obj: PyObjectRef, method: &str, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        obj.downcast().map_err(|obj| {
            vm.new_os_error(format!(
                "{method}() should have returned a bytes object, not '{:.200}'",
                obj.class().name(),
            ))
        })
    }

    /// Check if an error is an OSError with errno == EINTR.
    /// If so, call check_signals() and return Ok(None) to indicate retry.
    /// Otherwise, return Ok(Some(val)) for success or Err for other errors.
    /// This mirrors CPythons _PyIO_trap_eintr() pattern.
    fn trap_eintr<T>(result: PyResult<T>, vm: &VirtualMachine) -> PyResult<Option<T>> {
        match result {
            Ok(val) => Ok(Some(val)),
            Err(exc) => {
                // Check if its an OSError with errno == EINTR
                if exc.fast_isinstance(vm.ctx.exceptions.os_error)
                    && let Ok(errno_attr) = exc.as_object().get_attr("errno", vm)
                    && let Ok(errno_val) = i32::try_from_object(vm, errno_attr)
                    && host_io::is_interrupted_errno(errno_val)
                {
                    vm.check_signals()?;
                    return Ok(None);
                }
                Err(exc)
            }
        }
    }

    pub(super) fn new_unsupported_operation<T: Into<String>>(
        msg: T,
        vm: &VirtualMachine,
    ) -> PyBaseExceptionRef {
        vm.new_os_subtype_error(unsupported_operation(vm), None, msg.into())
            .upcast()
    }

    fn _unsupported<T>(vm: &VirtualMachine, operation: &str) -> PyResult<T> {
        Err(new_unsupported_operation(operation.to_owned(), vm))
    }

    #[derive(Clone, Copy, FromArgs)]
    pub(super) struct OptionalSize {
        // Missing reads the rest of the stream. None stays None so -1 and omission match.
        #[pyarg(positional, default, py_default = "-1")]
        size: Option<PySsize>,
    }

    // truncate reports None. Missing still means the current position.
    #[derive(FromArgs)]
    struct OptionalPos {
        #[pyarg(positional, optional)]
        size: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct StringIOPos {
        #[pyarg(positional, optional)]
        pos: Option<PyObjectRef>,
    }

    // Memory streams check closed/exported state before invoking __index__.
    // Keep that conversion outside their storage locks, then recheck the state.
    fn memory_truncate_pos(
        pos: Option<PyObjectRef>,
        name: &str,
        vm: &VirtualMachine,
    ) -> PyResult<Option<usize>> {
        pos.map(|pos| {
            let pos = core::ffi::c_long::try_from_object(vm, pos)?;
            usize::try_from(pos)
                .map_err(|_| vm.new_value_error(format!("negative {name} value {pos}")))
        })
        .transpose()
    }

    #[derive(Clone, Copy)]
    struct BufferedSize(PySsize);

    impl TryFromObject for BufferedSize {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            obj.try_index(vm)?.as_ssize_t(vm).map(Self)
        }
    }

    // peek ignores the value and returns the buffer.
    #[derive(FromArgs)]
    #[allow(dead_code)]
    struct PeekSize {
        #[pyarg(positional, default = BufferedSize(0), py_default = "0")]
        size: BufferedSize,
    }

    #[derive(FromArgs)]
    struct Read1Size {
        #[pyarg(positional, default = BufferedSize(-1), py_default = "-1")]
        size: BufferedSize,
    }

    #[derive(FromArgs)]
    struct WhenceArg {
        #[pyarg(positional, default)]
        whence: i32,
    }

    #[derive(FromArgs)]
    pub(super) struct HowArg {
        #[pyarg(positional, default = ArgCInt::from(0), py_default = "0")]
        pub whence: ArgCInt,
    }

    // IOBase and TextIOWrapper spell the same zero default symbolically.
    #[derive(FromArgs)]
    struct SeekWhenceArg {
        #[pyarg(positional, default = ArgCInt::from(0), py_default = "os.SEEK_SET")]
        whence: ArgCInt,
    }

    #[derive(FromArgs)]
    #[allow(dead_code)]
    struct AbstractSeekArgs {
        #[pyarg(positional)]
        offset: ArgCInt,
        #[pyarg(flatten)]
        whence: SeekWhenceArg,
    }

    #[derive(FromArgs)]
    #[allow(dead_code)]
    struct IgnoredSize {
        #[pyarg(positional, default = ArgCInt::from(-1), py_default = "-1")]
        size: ArgCInt,
    }

    #[derive(FromArgs)]
    #[allow(dead_code)]
    struct IgnoredPos {
        #[pyarg(positional, optional)]
        size: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct ReadlinesHint {
        // Explicit None is unlimited, same as omission.
        #[pyarg(positional, optional, py_default = "-1")]
        hint: Option<isize>,
    }

    #[derive(FromArgs)]
    struct ObjPos {
        #[pyarg(positional, optional)]
        pos: Option<PyObjectRef>,
    }

    #[derive(FromArgs)]
    pub(super) struct ObjLen {
        #[pyarg(positional, optional)]
        pub size: Option<PyObjectRef>,
    }

    // An explicit None object is preserved; only omission becomes None.
    #[derive(FromArgs)]
    struct KeepNonePos {
        #[pyarg(positional, optional, py_default = "None")]
        pos: OptionalArg<PyObjectRef>,
    }

    #[derive(FromArgs)]
    struct StackLevelArg {
        #[pyarg(positional, default = 2)]
        stacklevel: i32,
    }

    #[cfg(all(feature = "host_env", windows))]
    #[derive(FromArgs)]
    pub(super) struct SignedSize {
        #[pyarg(positional, default = -1)]
        pub size: isize,
    }

    impl OptionalSize {
        pub(super) fn to_usize(self) -> Option<usize> {
            self.size?.to_usize()
        }
    }

    fn os_err(vm: &VirtualMachine, err: io::Error) -> PyBaseExceptionRef {
        use crate::convert::ToPyException;
        err.to_pyexception(vm)
    }

    pub(super) fn io_closed_error(vm: &VirtualMachine) -> PyBaseExceptionRef {
        vm.new_value_error("I/O operation on closed file")
    }

    #[pyattr]
    const DEFAULT_BUFFER_SIZE: usize = super::DEFAULT_BUFFER_SIZE;

    #[derive(Debug)]
    struct BufferedIO<T = Vec<u8>> {
        cursor: Cursor<T>,
    }

    fn try_copy_memory_bytes(bytes: &[u8]) -> Result<Vec<u8>, TryReserveError> {
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())?;
        copy.extend_from_slice(bytes);
        Ok(copy)
    }

    // Keep allocation-error construction out of the hot buffered-copy path.
    #[cold]
    #[inline(never)]
    fn buffered_no_memory_error(vm: &VirtualMachine) -> PyBaseExceptionRef {
        vm.no_memory_error()
    }

    impl BufferedIO {
        fn getvalue(&self) -> Result<Vec<u8>, TryReserveError> {
            try_copy_memory_bytes(self.cursor.get_ref())
        }

        fn truncate(&mut self, pos: Option<usize>) -> usize {
            let pos = pos.unwrap_or_else(|| self.tell() as usize);
            self.cursor.get_mut().truncate(pos);
            pos
        }
    }

    impl<T: AsRef<[u8]>> BufferedIO<T> {
        const fn new(cursor: Cursor<T>) -> Self {
            Self { cursor }
        }

        fn seek(&mut self, seek: SeekFrom) -> io::Result<u64> {
            self.cursor.seek(seek)
        }

        fn available(&self, size: Option<usize>) -> &[u8] {
            let Some(available) = self
                .cursor
                .position()
                .to_usize()
                .and_then(|pos| self.cursor.get_ref().as_ref().get(pos..))
            else {
                return &[];
            };
            &available[..size.map_or(available.len(), |n| n.min(available.len()))]
        }

        // CPython's memory streams advance the position before allocating the
        // result. Never index beyond the buffer when the stream is overseeked.
        fn read_slice(&mut self, size: Option<usize>) -> &[u8] {
            let n = self.available(size).len();
            if n == 0 {
                return &[];
            }
            let pos = self.cursor.position() as usize;
            self.cursor.set_position((pos + n) as u64);
            &self.cursor.get_ref().as_ref()[pos..pos + n]
        }

        fn read(&mut self, size: Option<usize>) -> Result<Vec<u8>, TryReserveError> {
            try_copy_memory_bytes(self.read_slice(size))
        }

        const fn tell(&self) -> u64 {
            self.cursor.position()
        }

        fn readline(&mut self, size: Option<usize>, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            self.read_until(size, b'\n', vm)
        }

        fn read_until(
            &mut self,
            size: Option<usize>,
            byte: u8,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let available = self.available(size);
            let len = available.find_byte(byte).map_or(available.len(), |i| i + 1);
            self.read(Some(len)).map_err(|_| vm.no_memory_error())
        }
    }

    fn check_closed(file: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
        // IOBase consults an optional derived closed attribute. Unlike the
        // native buffered/raw checks, an absent attribute is not an error.
        let closed = if let Some(closed) = native_file_closed(file, vm) {
            closed
        } else {
            vm.get_attribute_opt(file, "closed")?
                .map(|closed| closed.try_to_bool(vm))
                .transpose()?
                .unwrap_or(false)
        };
        if closed {
            Err(vm.new_value_error("I/O operation on closed file."))
        } else {
            Ok(())
        }
    }

    fn check_stream_capability(
        file: &PyObject,
        capability: &str,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        if vm.call_method(file, capability, ())?.is(&vm.ctx.true_value) {
            Ok(())
        } else {
            Err(new_unsupported_operation(
                format!("File or stream is not {capability}."),
                vm,
            ))
        }
    }

    fn check_decoded(decoded: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyStrRef> {
        decoded.downcast().map_err(|obj| {
            vm.new_type_error(format!(
                "decoder should return a string result, not '{}'",
                obj.class().name()
            ))
        })
    }

    #[pyattr]
    #[pyclass(name = "_IOBase")]
    #[derive(Debug, Default, PyPayload)]
    // Buffered and text subclasses contain eight-byte-aligned fields on 32-bit targets.
    #[repr(align(8))]
    pub(super) struct _IOBase;

    #[pyclass(
        with(IterNext, Iterable),
        flags(BASETYPE, HAS_DICT, HAS_WEAKREF, HEAPTYPE)
    )]
    impl _IOBase {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pymethod]
        fn seek(
            _zelf: PyObjectRef,
            _args: UnpackKeywords<AbstractSeekArgs>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "seek")
        }

        #[pymethod]
        fn tell(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            vm.call_method(&zelf, "seek", (0, 1))
        }

        #[pymethod]
        fn truncate(
            _zelf: PyObjectRef,
            _pos: UnpackKeywords<IgnoredPos>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "truncate")
        }

        #[pymethod]
        fn fileno(_zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            _unsupported(vm, "fileno")
        }

        #[pymethod]
        fn __enter__(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            check_closed(&zelf, vm)?;
            Ok(zelf)
        }

        #[pymethod]
        fn __exit__(zelf: PyObjectRef, _args: PosArgs, vm: &VirtualMachine) -> PyResult {
            vm.call_method(&zelf, "close", ())
        }

        #[pymethod]
        fn flush(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            if iobase_is_closed(&zelf, vm)? {
                return Err(vm.new_value_error("I/O operation on closed file."));
            }
            Ok(())
        }

        #[pymethod]
        fn seekable(_zelf: PyObjectRef) -> bool {
            false
        }

        #[pymethod]
        fn readable(_zelf: PyObjectRef) -> bool {
            false
        }

        #[pymethod]
        fn writable(_zelf: PyObjectRef) -> bool {
            false
        }

        #[pymethod]
        fn isatty(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
            check_closed(&zelf, vm)?;
            Ok(false)
        }

        #[pygetset]
        fn closed(instance: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
            iobase_is_closed(&instance, vm)
        }

        #[pymethod]
        fn close(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            iobase_close(&zelf, vm)
        }

        #[pymethod]
        fn readline(
            instance: PyObjectRef,
            size: OptionalSize,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let size = size.to_usize();
            let peek = vm.get_attribute_opt(&instance, "peek")?;
            let mut res = Vec::new();
            while size.is_none_or(|s| res.len() < s) {
                let mut nread = 1;
                if let Some(peek) = &peek {
                    let Some(ahead) = trap_eintr(peek.call((1,), vm), vm)? else {
                        continue;
                    };
                    let ahead = readline_bytes(ahead, "peek", vm)?;
                    let bytes = ahead.as_bytes();
                    if !bytes.is_empty() {
                        let count = size.map_or(bytes.len(), |s| bytes.len().min(s - res.len()));
                        nread = memchr::memchr(b'\n', &bytes[..count]).map_or(count, |idx| idx + 1);
                    }
                }
                let read = vm.call_method(&instance, "read", (nread,));
                let Some(read) = trap_eintr(read, vm)? else {
                    continue;
                };
                let read = readline_bytes(read, "read", vm)?;
                let bytes = read.as_bytes();
                if bytes.is_empty() {
                    break;
                }
                res.try_reserve(bytes.len())
                    .map_err(|_| vm.no_memory_error())?;
                res.extend_from_slice(bytes);
                if bytes.ends_with(b"\n") {
                    break;
                }
            }
            Ok(res)
        }

        #[pymethod]
        fn readlines(
            instance: PyObjectRef,
            hint: ReadlinesHint,
            vm: &VirtualMachine,
        ) -> PyResult<PyListRef> {
            let hint = hint.hint.unwrap_or(-1);
            let lines = vm.ctx.new_list(Vec::new());
            if hint <= 0 {
                // Like CPython, extend a list from the stream itself so
                // that its length hint is consulted after obtaining the iterator.
                lines.extend(instance, vm)?;
                return Ok(lines);
            }
            let mut remaining = hint as usize;
            for line in instance.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
                let line = line?;
                // Exact immutable line types need no Python length callback.
                // Move their owned reference into the list without cloning it
                // solely for the native length operation.
                let native_len = if let Some(bytes) = line.downcast_ref_if_exact::<PyBytes>(vm) {
                    Some(bytes.as_bytes().len())
                } else {
                    line.downcast_ref_if_exact::<PyStr>(vm)
                        .map(|text| text.char_len())
                };
                let line_len = if let Some(len) = native_len {
                    lines.append(line, vm)?;
                    len
                } else {
                    // CPython appends before invoking an arbitrary __len__.
                    // A Python callback must observe the real result list.
                    lines.append(line.clone(), vm)?;
                    line.length(vm)?
                };
                if line_len > remaining {
                    break;
                }
                remaining -= line_len;
            }
            Ok(lines)
        }

        #[pymethod]
        fn writelines(
            instance: PyObjectRef,
            lines: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            if let Some(closed) = vm.get_attribute_opt(&instance, "closed")?
                && closed.try_to_bool(vm)?
            {
                return Err(vm.new_value_error("I/O operation on closed file."));
            }
            for line in lines.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
                // CPython releases the input line before the write result.
                let _result = {
                    let line = line?;
                    loop {
                        let result = vm.call_method(&instance, "write", (line.as_object(),));
                        if let Some(result) = trap_eintr(result, vm)? {
                            break result;
                        }
                    }
                };
            }
            Ok(())
        }

        #[pymethod(name = "_checkClosed")]
        fn check_closed(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            check_closed(&zelf, vm)
        }

        #[pymethod(name = "_checkReadable")]
        fn check_readable(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
            check_stream_capability(&zelf, "readable", vm)?;
            Ok(true)
        }

        #[pymethod(name = "_checkWritable")]
        fn check_writable(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
            check_stream_capability(&zelf, "writable", vm)?;
            Ok(true)
        }

        #[pymethod(name = "_checkSeekable")]
        fn check_seekable(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<bool> {
            check_stream_capability(&zelf, "seekable", vm)?;
            Ok(true)
        }
    }

    impl Iterable for _IOBase {
        fn slot_iter(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            check_closed(&zelf, vm)?;
            Ok(zelf)
        }

        fn iter(_zelf: PyRef<Self>, _vm: &VirtualMachine) -> PyResult {
            unreachable!("slot_iter is implemented")
        }
    }

    impl IterNext for _IOBase {
        fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let line = vm.call_method(zelf, "readline", ())?;
            Ok(if line.length(vm)? == 0 {
                PyIterReturn::StopIteration(None)
            } else {
                PyIterReturn::Return(line)
            })
        }

        fn next(_zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            unreachable!("slot_iternext is implemented")
        }
    }

    /// The flag set by the base close, not the virtual `closed` property
    /// that a subclass can override.
    fn iobase_is_closed(file: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
        Ok(vm.get_attribute_opt(file, "__IOBase_closed")?.is_some())
    }

    pub(super) fn iobase_close(file: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
        if !iobase_is_closed(file, vm)? {
            let flushed = vm.call_method(file, "flush", ()).map(drop);
            let marked_closed = file.set_attr("__IOBase_closed", vm.ctx.true_value.clone(), vm);
            exception_chain(flushed, marked_closed)?;
        }
        Ok(())
    }

    /// I/O count callbacks use PyNumber_AsSsize_t with ValueError on range overflow.
    fn io_count(value: PyObjectRef, vm: &VirtualMachine) -> PyResult<isize> {
        let index = value.try_index(vm)?;
        index.as_bigint().to_isize().ok_or_else(|| {
            let name = value.class().slot_name();
            vm.new_value_error(format!(
                "cannot fit '{}' into an index-sized integer",
                &name[..name.floor_char_boundary(200.min(name.len()))]
            ))
        })
    }

    #[pyattr]
    #[pyclass(name = "_RawIOBase", base = _IOBase)]
    #[derive(Debug, Default)]
    #[repr(transparent)]
    pub(super) struct _RawIOBase(_IOBase);

    #[pyclass(flags(BASETYPE, HAS_DICT, HAS_WEAKREF))]
    impl _RawIOBase {
        #[pymethod]
        fn read(zelf: PyObjectRef, size: OptionalSize, vm: &VirtualMachine) -> PyResult {
            if let Some(size) = size.to_usize() {
                let b = PyByteArray::from(vm.new_zeroed_bytes(size)?).into_ref(&vm.ctx);
                let res = vm.call_method(&zelf, "readinto", (b.clone(),))?;
                let n = if vm.is_none(&res) {
                    None
                } else {
                    Some(io_count(res, vm)?)
                };
                Ok(match n {
                    None => vm.ctx.none(),
                    Some(n) => {
                        // Validate the return value is within bounds
                        if n < 0 || (n as usize) > size {
                            return Err(vm.new_value_error(format!(
                                "readinto returned {n} outside buffer size {size}"
                            )));
                        }
                        let n = n as usize;
                        let mut inner = b.try_resizable(vm)?;
                        let bytes = &mut inner.elements;
                        bytes
                            .try_reserve_exact(n.saturating_sub(bytes.len()))
                            .map_err(|_| vm.no_memory_error())?;
                        bytes.resize(n, 0);
                        core::mem::take(bytes).to_pyobject(vm)
                    }
                })
            } else {
                vm.call_method(&zelf, "readall", ())
            }
        }

        #[pymethod]
        fn readall(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<Option<Vec<u8>>> {
            let mut result = Vec::new();
            loop {
                // Loop with EINTR handling (PEP 475)
                let data = loop {
                    let res = vm.call_method(&zelf, "read", (DEFAULT_BUFFER_SIZE,));
                    match trap_eintr(res, vm)? {
                        Some(val) => break val,
                        None => continue,
                    }
                };
                if vm.is_none(&data) {
                    if result.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
                let data = read_result_as_bytes(data, vm)?;
                let chunk = data.as_bytes();
                if chunk.is_empty() {
                    break;
                }
                result
                    .try_reserve(chunk.len())
                    .map_err(|_| vm.no_memory_error())?;
                result.extend_from_slice(chunk);
                // Release the returned bytes before calling read() again, as
                // the chunk may be a subclass with a Python finalizer.
            }
            Ok(Some(result))
        }

        #[pymethod]
        fn readinto(_zelf: PyObjectRef, _args: PosArgs, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_not_implemented_error(String::new()))
        }

        #[pymethod]
        fn write(_zelf: PyObjectRef, _args: PosArgs, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_not_implemented_error(String::new()))
        }
    }

    // Restricted stdio inherits only the existing standard-input stream,
    // without constructing FileIO or taking ownership of the host descriptor.
    #[cfg(all(not(feature = "host_env"), feature = "stdio", not(native_host_io)))]
    #[pyclass(no_attr, name = "_SandboxStdinRaw", base = _RawIOBase)]
    #[derive(Debug, Default)]
    struct SandboxStdinRaw {
        _base: _RawIOBase,
    }

    #[cfg(all(not(feature = "host_env"), feature = "stdio", not(native_host_io)))]
    pub(crate) fn new_sandbox_stdin_raw(vm: &VirtualMachine) -> PyObjectRef {
        SandboxStdinRaw::default().into_ref(&vm.ctx).into()
    }

    #[cfg(all(not(feature = "host_env"), feature = "stdio", not(native_host_io)))]
    #[pyclass(with(Py), flags(HAS_DICT))]
    impl SandboxStdinRaw {}

    #[cfg(all(not(feature = "host_env"), feature = "stdio", not(native_host_io)))]
    #[pyclass]
    impl Py<SandboxStdinRaw> {
        #[pymethod]
        fn readinto(&self, buffer: ArgMemoryBuffer, vm: &VirtualMachine) -> PyResult<usize> {
            use crate::convert::IntoPyException;
            check_closed(self.as_object(), vm)?;
            if buffer.is_empty() {
                return Ok(0);
            }
            io::stdin()
                .lock()
                .read(&mut buffer.borrow_buf_mut())
                .map_err(|err| err.into_pyexception(vm))
        }

        #[pymethod]
        fn readable(&self) -> bool {
            true
        }

        #[pymethod]
        fn fileno(&self, vm: &VirtualMachine) -> PyResult<i32> {
            check_closed(self.as_object(), vm)?;
            Ok(0)
        }

        #[pymethod]
        fn isatty(&self, vm: &VirtualMachine) -> PyResult<bool> {
            check_closed(self.as_object(), vm)?;
            Ok(io::IsTerminal::is_terminal(&io::stdin()))
        }

        #[pygetset]
        fn name(&self) -> &'static str {
            "<stdin>"
        }

        #[pygetset]
        fn mode(&self) -> &'static str {
            "rb"
        }
    }

    #[pyattr]
    #[pyclass(name = "_BufferedIOBase", base = _IOBase)]
    #[derive(Debug, Default)]
    #[repr(transparent)]
    struct _BufferedIOBase(_IOBase);

    #[pyclass(flags(BASETYPE, HAS_WEAKREF, HEAPTYPE))]
    impl _BufferedIOBase {
        #[pymethod]
        fn read(
            _zelf: PyObjectRef,
            _size: UnpackKeywords<IgnoredSize>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "read")
        }

        #[pymethod]
        fn read1(
            _zelf: PyObjectRef,
            _size: UnpackKeywords<IgnoredSize>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "read1")
        }

        fn _readinto(
            zelf: &PyObject,
            b: ArgMemoryBuffer,
            method: &str,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            let requested = b.len();
            let data = read_result_as_bytes(vm.call_method(zelf, method, (requested,))?, vm)?;
            let data = data.as_bytes();
            if data.len() > requested {
                return Err(vm.new_value_error(format!(
                    "read() returned too much data: {requested} bytes requested, {} returned",
                    data.len()
                )));
            }
            b.borrow_buf_mut()[..data.len()].copy_from_slice(data);
            Ok(data.len())
        }
        #[pymethod]
        fn readinto(
            zelf: PyObjectRef,
            buffer: ArgMemoryBuffer,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            Self::_readinto(&zelf, buffer, "read", vm)
        }

        #[pymethod]
        fn readinto1(
            zelf: PyObjectRef,
            buffer: ArgMemoryBuffer,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            Self::_readinto(&zelf, buffer, "read1", vm)
        }

        #[pymethod]
        fn write(
            _zelf: PyObjectRef,
            _b: UnpackKeywords<PyObjectRef>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "write")
        }

        #[pymethod]
        fn detach(_zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            _unsupported(vm, "detach")
        }
    }

    // TextIO Base has no public constructor
    #[pyattr]
    #[pyclass(name = "_TextIOBase", base = _IOBase)]
    #[derive(Debug, Default)]
    #[repr(transparent)]
    struct _TextIOBase(_IOBase);

    #[pyclass(flags(BASETYPE, HAS_WEAKREF, HEAPTYPE))]
    impl _TextIOBase {
        #[pymethod]
        fn read(
            _zelf: PyObjectRef,
            _size: UnpackKeywords<IgnoredSize>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "read")
        }

        #[pymethod]
        fn write(
            _zelf: PyObjectRef,
            _s: UnpackKeywords<ArgNulFreeStr>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "write")
        }

        #[pymethod]
        fn truncate(
            _zelf: PyObjectRef,
            _pos: UnpackKeywords<IgnoredPos>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "truncate")
        }

        #[pymethod]
        fn readline(
            _zelf: PyObjectRef,
            _size: UnpackKeywords<IgnoredSize>,
            vm: &VirtualMachine,
        ) -> PyResult {
            _unsupported(vm, "readline")
        }

        #[pymethod]
        fn detach(_zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            _unsupported(vm, "detach")
        }

        #[pygetset]
        fn encoding(_zelf: PyObjectRef, vm: &VirtualMachine) -> PyObjectRef {
            vm.ctx.none()
        }

        #[pygetset]
        fn newlines(_zelf: PyObjectRef, vm: &VirtualMachine) -> PyObjectRef {
            vm.ctx.none()
        }

        #[pygetset]
        fn errors(_zelf: PyObjectRef, vm: &VirtualMachine) -> PyObjectRef {
            vm.ctx.none()
        }
    }

    #[derive(FromArgs, Clone)]
    struct BufferSize {
        // 128 * 1024, the module buffer size.
        #[pyarg(any, default = DEFAULT_BUFFER_SIZE as isize, py_default = "DEFAULT_BUFFER_SIZE")]
        buffer_size: isize,
    }

    #[derive(FromArgs)]
    struct BufferedInitArgs {
        #[pyarg(any)]
        raw: PyObjectRef,
        #[pyarg(any, default = DEFAULT_BUFFER_SIZE as isize, py_default = "DEFAULT_BUFFER_SIZE")]
        buffer_size: isize,
    }

    #[derive(FromArgs)]
    struct BufferedRWPairArgs {
        #[pyarg(positional)]
        reader: PyObjectRef,
        #[pyarg(positional)]
        writer: PyObjectRef,
        #[pyarg(positional, default = DEFAULT_BUFFER_SIZE as isize, py_default = "DEFAULT_BUFFER_SIZE")]
        buffer_size: isize,
    }

    bitflags::bitflags! {
        #[derive(Copy, Clone, Debug, PartialEq, Default)]
        struct BufferedFlags: u8 {
            const DETACHED = 1 << 0;
            const WRITABLE = 1 << 1;
            const READABLE = 1 << 2;
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BufferedState {
        Uninitialized,
        Ready,
        Detached,
    }

    impl BufferedState {
        fn check_ready(self, vm: &VirtualMachine) -> PyResult<()> {
            match self {
                Self::Ready => Ok(()),
                Self::Uninitialized => {
                    Err(vm.new_value_error("I/O operation on uninitialized object"))
                }
                Self::Detached => Err(vm.new_value_error("raw stream has been detached")),
            }
        }
    }

    type RawCell = crate::object::PyAtomicRef<Option<PyObject>>;

    enum RawWrite {
        Written(usize),
        WouldBlock(i32),
    }

    fn write_errno() -> i32 {
        cfg_select! {
            any(unix, windows, target_os = "wasi") => {
                rustpython_host_env::os::get_errno()
            }
            _ => { 0 }
        }
    }

    fn buffered_write_blocking_error(
        errno: i32,
        written: usize,
        vm: &VirtualMachine,
    ) -> PyResult<PyBaseExceptionRef> {
        let result = vm
            .new_payload_exception::<PyOSError>(
                vm.ctx.exceptions.blocking_io_error.to_owned(),
                vec![
                    vm.new_pyobj(errno),
                    vm.new_pyobj("write could not complete without blocking"),
                    vm.new_pyobj(written),
                ]
                .into(),
            )
            .map(|e| e.upcast());
        rustpython_host_env::os::set_errno(errno);
        result
    }

    #[derive(Debug, Default)]
    struct BufferedData {
        flags: BufferedFlags,
        init_epoch: u64,
        abs_pos: Offset,
        buffer: Vec<u8>,
        pos: Offset,
        raw_pos: Offset,
        read_end: Offset,
        write_pos: Offset,
        write_end: Offset,
    }

    impl BufferedData {
        fn missing_raw_msg(&self) -> &'static str {
            if self.flags.contains(BufferedFlags::DETACHED) {
                "raw stream has been detached"
            } else {
                "I/O operation on uninitialized object"
            }
        }

        fn check_init<'a>(&self, raw: &'a RawCell, vm: &VirtualMachine) -> PyResult<&'a PyObject> {
            raw.deref()
                .ok_or_else(|| vm.new_value_error(self.missing_raw_msg()))
        }

        fn raw_owned(&self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            raw.load_owned()
                .ok_or_else(|| vm.new_value_error(self.missing_raw_msg()))
        }

        #[inline]
        const fn writable(&self) -> bool {
            self.flags.contains(BufferedFlags::WRITABLE)
        }

        #[inline]
        const fn readable(&self) -> bool {
            self.flags.contains(BufferedFlags::READABLE)
        }

        #[inline]
        const fn valid_read(&self) -> bool {
            self.readable() && self.read_end != -1
        }

        #[inline]
        const fn valid_write(&self) -> bool {
            self.writable() && self.write_end != -1
        }

        #[inline]
        const fn raw_offset(&self) -> Offset {
            if (self.valid_read() || self.valid_write()) && self.raw_pos >= 0 {
                self.raw_pos - self.pos
            } else {
                0
            }
        }

        #[inline]
        const fn readahead(&self) -> Offset {
            if self.valid_read() {
                self.read_end - self.pos
            } else {
                0
            }
        }

        const fn reset_read(&mut self) {
            self.read_end = -1;
        }

        const fn reset_write(&mut self) {
            self.write_pos = 0;
            self.write_end = -1;
        }

        fn flush(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<()> {
            if !self.valid_write() || self.write_pos == self.write_end {
                self.reset_write();
                return Ok(());
            }

            let rewind = self.raw_offset() + (self.pos - self.write_pos);
            if rewind != 0 {
                self.raw_seek(raw, -rewind, 1, vm)?;
                self.raw_pos -= rewind;
            }

            while self.write_pos < self.write_end {
                let n = self.raw_write(
                    raw,
                    None,
                    self.write_pos as usize..self.write_end as usize,
                    vm,
                )?;
                let n = match n {
                    RawWrite::Written(n) => n,
                    RawWrite::WouldBlock(errno) => {
                        return Err(buffered_write_blocking_error(errno, 0, vm)?);
                    }
                };
                self.write_pos += n as Offset;
                self.raw_pos = self.write_pos;
                vm.check_signals()?;
            }

            self.reset_write();

            Ok(())
        }

        fn flush_rewind(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<()> {
            self.flush(raw, vm)?;
            if self.readable() {
                let res = self.raw_seek(raw, -self.raw_offset(), 1, vm);
                self.reset_read();
                res?;
            }
            Ok(())
        }

        fn raw_seek(
            &mut self,
            raw: &RawCell,
            pos: Offset,
            whence: i32,
            vm: &VirtualMachine,
        ) -> PyResult<Offset> {
            let ret = vm.call_method(self.check_init(raw, vm)?, "seek", (pos, whence))?;
            let offset = get_offset(&ret, vm)?;
            if offset < 0 {
                return Err(
                    vm.new_os_error(format!("Raw stream returned invalid position {offset}"))
                );
            }
            self.abs_pos = offset;
            Ok(offset)
        }

        fn seek(
            &mut self,
            raw: &RawCell,
            target: Offset,
            whence: i32,
            vm: &VirtualMachine,
        ) -> PyResult<Offset> {
            if matches!(whence, 0 | 1) && self.readable() {
                let current = self.raw_tell_cache(raw, vm)?;
                let available = self.readahead();
                if available > 0 {
                    let offset = if whence == 0 {
                        target - (current - self.raw_offset())
                    } else {
                        target
                    };
                    if offset >= -self.pos && offset <= available {
                        self.pos += offset;
                        // GH-95782: character devices may report raw position 0
                        // even after reading, which would make this negative
                        let result = current - available + offset;
                        return Ok(if result < 0 { 0 } else { result });
                    }
                }
            }
            // raw.get_attr("seek", vm)?.call(args, vm)
            if self.writable() {
                self.flush(raw, vm)?;
            }
            let target = if whence == 1 {
                target - self.raw_offset()
            } else {
                target
            };
            // A failed seek leaves the raw position and the read buffer as they are.
            let offset = self.raw_seek(raw, target, whence, vm)?;
            self.raw_pos = -1;
            if self.readable() {
                self.reset_read();
            }
            Ok(offset)
        }

        fn raw_tell(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<Offset> {
            self.cache_raw_position(self.check_init(raw, vm)?, vm)
        }

        fn cache_raw_position(&mut self, raw: &PyObject, vm: &VirtualMachine) -> PyResult<Offset> {
            let offset = Self::raw_position(raw, vm)?;
            self.abs_pos = offset;
            Ok(offset)
        }

        fn raw_position(raw: &PyObject, vm: &VirtualMachine) -> PyResult<Offset> {
            let ret = vm.call_method(raw, "tell", ())?;
            let offset = get_offset(&ret, vm)?;
            if offset < 0 {
                return Err(
                    vm.new_os_error(format!("Raw stream returned invalid position {offset}"))
                );
            }
            Ok(offset)
        }

        fn raw_tell_cache(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<Offset> {
            if self.abs_pos == -1 {
                self.raw_tell(raw, vm)
            } else {
                Ok(self.abs_pos)
            }
        }

        fn raw_write(
            &mut self,
            raw: &RawCell,
            buf: Option<PyBuffer>,
            buf_range: Range<usize>,
            vm: &VirtualMachine,
        ) -> PyResult<RawWrite> {
            let len = buf_range.len();

            // Prepare the memoryview; if using the internal buffer, stash it
            // in write_buf so we can restore it after the write.
            let (mem_obj, write_buf) = if let Some(buf) = buf {
                let mem_obj =
                    PyMemoryView::from_buffer_range(buf, buf_range, vm)?.into_ref(&vm.ctx);
                (mem_obj, None)
            } else {
                let v = core::mem::take(&mut self.buffer);
                let wb = VecBuffer::from(v).into_ref(&vm.ctx);
                let mem_obj =
                    PyMemoryView::from_buffer_range(wb.clone().into_pybuffer(true), buf_range, vm)?
                        .into_ref(&vm.ctx);
                (mem_obj, Some(wb))
            };

            // Loop if write() raises EINTR (PEP 475)
            let raw = self.check_init(raw, vm)?;
            let (res, errno) = loop {
                rustpython_host_env::os::clear_errno();
                let res = vm.call_method(raw, "write", (mem_obj.clone(),));
                // Capture before releasing the view or restoring the buffer.
                let errno = write_errno();
                match trap_eintr(res, vm) {
                    Ok(Some(val)) => break (Ok(val), errno),
                    Ok(None) => continue,
                    Err(e) => break (Err(e), errno),
                }
            };

            // Restore internal buffer if we borrowed it
            if let Some(wb) = write_buf {
                mem_obj.release_buffer();
                self.buffer = wb.take();
            }

            let res = res?;

            if vm.is_none(&res) {
                return Ok(RawWrite::WouldBlock(errno));
            }
            // Like bufferedio's writer, a conversion failure is reported as
            // an invalid length (-1), without preserving the conversion error.
            let n = io_count(res, vm).unwrap_or(-1);
            if n < 0 || n as usize > len {
                return Err(vm.new_os_error(format!(
                    "raw write() returned invalid length {n} (should have been between 0 and {len})"
                )));
            }
            if self.abs_pos != -1 {
                self.abs_pos += n as Offset
            }
            Ok(RawWrite::Written(n as usize))
        }

        fn write(
            &mut self,
            raw: &RawCell,
            obj: ArgBytesLike,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            if !self.valid_read() && !self.valid_write() {
                self.pos = 0;
                self.raw_pos = 0;
            }
            let avail = self.buffer.len() - self.pos as usize;
            let buf_len;
            {
                let buf = obj.borrow_buf();
                buf_len = buf.len();
                if buf.len() <= avail && buf.len() < self.buffer.len() {
                    self.buffer[self.pos as usize..][..buf.len()].copy_from_slice(&buf);
                    if !self.valid_write() || self.write_pos > self.pos {
                        self.write_pos = self.pos
                    }
                    self.adjust_position(self.pos + buf.len() as Offset);
                    if self.pos > self.write_end {
                        self.write_end = self.pos
                    }
                    return Ok(buf.len());
                }
            }

            // if BlockingIOError, shift buffer
            // and try to buffer the new data; otherwise propagate the error
            match self.flush(raw, vm) {
                Ok(()) => {}
                Err(e) if e.fast_isinstance(vm.ctx.exceptions.blocking_io_error) => {
                    let errno = write_errno();
                    if self.readable() {
                        self.reset_read();
                    }
                    // Shift buffer and adjust positions
                    let shift = self.write_pos;
                    if shift > 0 {
                        self.buffer
                            .copy_within(shift as usize..self.write_end as usize, 0);
                        self.write_end -= shift;
                        self.raw_pos -= shift;
                        self.pos -= shift;
                        self.write_pos = 0;
                    }
                    let avail = self.buffer.len() - self.write_end as usize;
                    if buf_len <= avail {
                        // Everything can be buffered
                        let buf = obj.borrow_buf();
                        self.buffer[self.write_end as usize..][..buf_len].copy_from_slice(&buf);
                        self.write_end += buf_len as Offset;
                        self.pos += buf_len as Offset;
                        return Ok(buf_len);
                    }
                    // Buffer as much as possible and return BlockingIOError
                    let buf = obj.borrow_buf();
                    self.buffer[self.write_end as usize..][..avail].copy_from_slice(&buf[..avail]);
                    self.write_end += avail as Offset;
                    self.pos += avail as Offset;
                    return Err(buffered_write_blocking_error(errno, avail, vm)?);
                }
                Err(e) => return Err(e),
            }

            // Only reach here if flush succeeded
            let offset = self.raw_offset();
            if offset != 0 {
                self.raw_seek(raw, -offset, 1, vm)?;
                self.raw_pos -= offset;
            }

            let mut remaining = buf_len;
            let mut written = 0;
            let buffer: PyBuffer = obj.into();
            while remaining >= self.buffer.len() {
                let res = self.raw_write(raw, Some(buffer.clone()), written..buf_len, vm)?;
                match res {
                    RawWrite::Written(n) => {
                        written += n;
                        if let Some(r) = remaining.checked_sub(n) {
                            remaining = r
                        } else {
                            break;
                        }
                        vm.check_signals()?;
                    }
                    RawWrite::WouldBlock(errno) if remaining > self.buffer.len() => {
                        // raw file is non-blocking
                        // can't buffer everything, buffer what we can and error
                        let buf = buffer.as_contiguous().unwrap();
                        let buffer_len = self.buffer.len();
                        self.buffer.copy_from_slice(&buf[written..][..buffer_len]);
                        self.raw_pos = 0;
                        let buffer_size = self.buffer.len() as _;
                        self.adjust_position(buffer_size);
                        self.write_end = buffer_size;
                        // BlockingIOError(errno, msg, characters_written)
                        let chars_written = written + buffer_len;
                        return Err(buffered_write_blocking_error(errno, chars_written, vm)?);
                    }
                    RawWrite::WouldBlock(_) => break,
                }
            }

            if self.readable() {
                self.reset_read();
            }

            if remaining > 0 {
                let buf = buffer.as_contiguous().unwrap();
                self.buffer[..remaining].copy_from_slice(&buf[written..][..remaining]);
                written += remaining;
            }

            self.write_pos = 0;
            self.write_end = remaining as _;
            self.adjust_position(remaining as _);
            self.raw_pos = 0;

            Ok(written)
        }

        fn active_read_slice(&self) -> &[u8] {
            &self.buffer[self.pos as usize..][..self.readahead() as usize]
        }

        fn read_fast(&mut self, n: usize) -> Result<Option<Vec<u8>>, TryReserveError> {
            let Some(bytes) = self.active_read_slice().get(..n) else {
                return Ok(None);
            };
            let ret = try_copy_memory_bytes(bytes)?;
            self.pos += n as Offset;
            Ok(Some(ret))
        }

        fn read_generic(
            &mut self,
            raw: &RawCell,
            n: usize,
            vm: &VirtualMachine,
        ) -> PyResult<Option<Vec<u8>>> {
            if let Some(fast) = self
                .read_fast(n)
                .map_err(|_| buffered_no_memory_error(vm))?
            {
                return Ok(Some(fast));
            }

            let current_size = self.readahead() as usize;

            let mut out = vm.new_zeroed_bytes(n)?;
            let mut remaining = n;
            let mut written = 0;
            if current_size > 0 {
                let slice = self.active_read_slice();
                out[..slice.len()].copy_from_slice(slice);
                remaining -= current_size;
                written += current_size;
                self.pos += current_size as Offset;
            }
            if self.writable() {
                self.flush_rewind(raw, vm)?;
            }
            self.reset_read();
            macro_rules! handle_opt_read {
                ($x:expr) => {
                    match ($x, written > 0) {
                        (Some(0), _) | (None, true) => {
                            out.truncate(written);
                            out.shrink_to_fit();
                            return Ok(Some(out));
                        }
                        (Some(r), _) => r,
                        (None, _) => return Ok(None),
                    }
                };
            }
            while remaining > 0 && !self.buffer.is_empty() {
                // MINUS_LAST_BLOCK() in CPython
                let r = self.buffer.len() * (remaining / self.buffer.len());
                if r == 0 {
                    break;
                }
                let r = self.raw_read(raw, Either::A(Some(&mut out)), written..written + r, vm)?;
                let r = handle_opt_read!(r);
                remaining -= r;
                written += r;
            }
            self.pos = 0;
            self.raw_pos = 0;
            self.read_end = 0;

            while remaining > 0 && (self.read_end as usize) < self.buffer.len() {
                let r = handle_opt_read!(self.fill_buffer(raw, vm)?);
                if remaining > r {
                    out[written..][..r].copy_from_slice(&self.buffer[self.pos as usize..][..r]);
                    written += r;
                    self.pos += r as Offset;
                    remaining -= r;
                } else if remaining > 0 {
                    out[written..][..remaining]
                        .copy_from_slice(&self.buffer[self.pos as usize..][..remaining]);
                    written += remaining;
                    self.pos += remaining as Offset;
                    remaining = 0;
                }
                if remaining == 0 {
                    break;
                }
            }

            Ok(Some(out))
        }

        fn fill_buffer(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<Option<usize>> {
            let start = if self.valid_read() {
                self.read_end as usize
            } else {
                0
            };
            let buf_end = self.buffer.len();
            let res = self.raw_read(raw, Either::A(None), start..buf_end, vm)?;
            if let Some(n) = res.filter(|n| *n > 0) {
                let new_start = (start + n) as Offset;
                self.read_end = new_start;
                self.raw_pos = new_start;
            }
            Ok(res)
        }

        fn raw_read(
            &mut self,
            raw: &RawCell,
            v: Either<Option<&mut Vec<u8>>, PyBuffer>,
            buf_range: Range<usize>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let len = buf_range.len();
            let raw_obj = self.check_init(raw, vm)?;
            let res = match v {
                Either::A(v) => {
                    let v = v.unwrap_or(&mut self.buffer);
                    let read_buf = VecBuffer::from(core::mem::take(v)).into_ref(&vm.ctx);
                    let mem_obj = PyMemoryView::from_buffer_range(
                        read_buf.clone().into_pybuffer(false),
                        buf_range,
                        vm,
                    )?
                    .into_ref(&vm.ctx);

                    // Loop if readinto() raises EINTR (PEP 475)
                    let res = loop {
                        let res = vm.call_method(raw_obj, "readinto", (mem_obj.clone(),));
                        match trap_eintr(res, vm) {
                            Ok(Some(val)) => break Ok(val),
                            Ok(None) => continue, // EINTR, retry
                            Err(e) => break Err(e),
                        }
                    };

                    mem_obj.release_buffer();
                    // Always restore the buffer, even if an error occurred
                    *v = read_buf.take();

                    res?
                }
                Either::B(buf) => {
                    let mem_obj =
                        PyMemoryView::from_buffer_range(buf, buf_range, vm)?.into_ref(&vm.ctx);
                    // Loop if readinto() raises EINTR (PEP 475)
                    loop {
                        let res = vm.call_method(raw_obj, "readinto", (mem_obj.clone(),));
                        match trap_eintr(res, vm)? {
                            Some(val) => break val,
                            None => continue,
                        }
                    }
                }
            };

            if vm.is_none(&res) {
                return Ok(None);
            }
            let n = io_count(res, vm).map_err(|cause| {
                let err = vm.new_os_error("raw readinto() failed");
                err.set_cause(Some(cause.clone()));
                err.set_context(Some(cause));
                err
            })?;
            if n < 0 || n as usize > len {
                return Err(vm.new_os_error(format!(
                    "raw readinto() returned invalid length {n} (should have been between 0 and {len})"
                )));
            }
            if n > 0 && self.abs_pos != -1 {
                self.abs_pos += n as Offset
            }
            Ok(Some(n as usize))
        }

        fn read_all(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<Option<PyBytesRef>> {
            let buf = self.active_read_slice();
            let data = if buf.is_empty() {
                None
            } else {
                let b = try_copy_memory_bytes(buf).map_err(|_| buffered_no_memory_error(vm))?;
                self.pos += buf.len() as Offset;
                Some(b)
            };

            if self.writable() {
                self.flush_rewind(raw, vm)?;
            }

            self.reset_read();

            // _bufferedreader_read_all uses PyObject_GetOptionalAttr, not
            // special-method lookup: honor instance attributes and __getattribute__.
            let readall = vm.get_attribute_opt(&*self.raw_owned(raw, vm)?, "readall")?;
            if let Some(readall) = readall {
                let result = readall.call((), vm);
                // CPython releases the bound callable before checking its result.
                drop(readall);
                let res = result?;
                let res = if vm.is_none(&res) {
                    None
                } else {
                    Some(
                        res.downcast::<PyBytes>()
                            .map_err(|_| vm.new_type_error("readall() should return bytes"))?,
                    )
                };
                let ret = if let Some(mut data) = data {
                    if let Some(bytes) = res {
                        // PyBytes_Concat obtains a simple buffer even from a
                        // bytes subclass. Exact bytes need no Python callback.
                        if bytes.class().is(vm.ctx.types.bytes_type) {
                            data.try_reserve_exact(bytes.as_bytes().len())
                                .map_err(|_| vm.no_memory_error())?;
                            data.extend_from_slice(bytes.as_bytes());
                        } else {
                            let buf = ArgBytesLike::try_from_borrowed_object(vm, bytes.as_object())
                                .map_err(|_| {
                                    vm.new_type_error(format!(
                                        "can't concat {} to bytes",
                                        bytes.class().slot_name()
                                    ))
                                })?;
                            let buf = buf.borrow_buf();
                            data.try_reserve_exact(buf.len())
                                .map_err(|_| vm.no_memory_error())?;
                            data.extend_from_slice(&buf);
                        }
                    }
                    Some(PyBytes::from(data).into_ref(&vm.ctx))
                } else {
                    res
                };
                return Ok(ret);
            }

            // CPython retains each chunk until PyBytes_Join, which may call
            // a bytes subclass's buffer protocol and return a single exact
            // bytes object unchanged.
            let mut chunks: Vec<PyObjectRef> = Vec::new();
            if let Some(data) = data {
                chunks.try_reserve(1).map_err(|_| vm.no_memory_error())?;
                chunks.push(vm.ctx.new_bytes(data).into());
            }
            loop {
                // Unlike raw readinto(), the read-all fallback calls the
                // Python read() method directly and propagates its exceptions.
                let read_data = vm.call_method(self.check_init(raw, vm)?, "read", ())?;
                let read_data = if vm.is_none(&read_data) {
                    None
                } else {
                    Some(read_result_as_bytes(read_data, vm)?)
                };

                match read_data {
                    Some(b) if !b.as_bytes().is_empty() => {
                        let l = b.as_bytes().len();
                        if self.abs_pos != -1 {
                            self.abs_pos += l as Offset;
                        }
                        chunks.try_reserve(1).map_err(|_| vm.no_memory_error())?;
                        chunks.push(b.into());
                    }
                    read_data => {
                        let ret = if chunks.is_empty() {
                            read_data
                        } else {
                            let items = BytesJoin::new(vm.ctx.new_tuple(chunks).into(), vm)?;
                            let joined = if let Some(only) = items.single_bytes(vm) {
                                only
                            } else {
                                vm.ctx.new_bytes(items.join(0, || (&[][..]).into(), vm)?)
                            };
                            Some(joined)
                        };
                        break Ok(ret);
                    }
                }
            }
        }

        const fn adjust_position(&mut self, new_pos: Offset) {
            self.pos = new_pos;
            if self.valid_read() && self.read_end < self.pos {
                self.read_end = self.pos
            }
        }

        fn peek(&mut self, raw: &RawCell, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            let have = self.readahead();
            let slice = if have > 0 {
                &self.buffer[self.pos as usize..][..have as usize]
            } else {
                self.reset_read();
                let r = self.fill_buffer(raw, vm)?.unwrap_or(0);
                self.pos = 0;
                &self.buffer[..r]
            };
            try_copy_memory_bytes(slice).map_err(|_| buffered_no_memory_error(vm))
        }

        /// Read up to and including the next newline, at most `limit` bytes.
        fn read_line(
            &mut self,
            raw: &RawCell,
            limit: Option<usize>,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let mut line = Vec::new();
            let start = self.pos;
            if self
                .take_line(&mut line, limit)
                .map_err(|_| buffered_no_memory_error(vm))?
            {
                return Ok(line);
            }
            if self.writable() {
                // Give the bytes back first: if the flush fails, the caller can
                // retry without losing them.
                self.pos = start;
                line.clear();
                self.flush_rewind(raw, vm)?;
            }
            loop {
                self.reset_read();
                self.pos = 0;
                if self.fill_buffer(raw, vm)?.unwrap_or(0) == 0
                    || self
                        .take_line(&mut line, limit)
                        .map_err(|_| buffered_no_memory_error(vm))?
                {
                    return Ok(line);
                }
            }
        }

        /// Move buffered bytes to `line`, stopping after a newline or once
        /// `line` holds `limit` bytes. Returns whether either was reached.
        fn take_line(
            &mut self,
            line: &mut Vec<u8>,
            limit: Option<usize>,
        ) -> Result<bool, TryReserveError> {
            let ahead = self.readahead() as usize;
            let wanted = limit.map_or(ahead, |limit| ahead.min(limit - line.len()));
            // Without readahead `pos` may lie past the end of the buffer.
            let bytes = if wanted == 0 {
                &[][..]
            } else {
                &self.buffer[self.pos as usize..][..wanted]
            };
            let newline = memchr::memchr(b'\n', bytes);
            let count = newline.map_or(wanted, |index| index + 1);
            line.try_reserve(count)?;
            line.extend_from_slice(&bytes[..count]);
            self.pos += count as Offset;
            Ok(newline.is_some() || limit == Some(line.len()))
        }

        fn readinto_generic(
            &mut self,
            raw: &RawCell,
            buf: PyBuffer,
            readinto1: bool,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let mut written = 0;
            let n = self.readahead();
            let buf_len;
            {
                let mut b = buf.as_contiguous_mut().unwrap();
                buf_len = b.len();
                if n > 0 {
                    if n as usize >= b.len() {
                        b.copy_from_slice(&self.buffer[self.pos as usize..][..buf_len]);
                        self.pos += buf_len as Offset;
                        return Ok(Some(buf_len));
                    }
                    b[..n as usize]
                        .copy_from_slice(&self.buffer[self.pos as usize..][..n as usize]);
                    self.pos += n;
                    written = n as usize;
                }
            }
            if self.writable() {
                self.flush_rewind(raw, vm)?;
            }
            self.reset_read();
            self.pos = 0;

            let mut remaining = buf_len - written;
            while remaining > 0 {
                let n = if remaining > self.buffer.len() {
                    self.raw_read(
                        raw,
                        Either::B(buf.clone()),
                        written..written + remaining,
                        vm,
                    )?
                } else if !(readinto1 && written != 0) {
                    let n = self.fill_buffer(raw, vm)?;
                    if let Some(n) = n.filter(|&n| n > 0) {
                        let n = core::cmp::min(n, remaining);
                        buf.as_contiguous_mut().unwrap()[written..][..n]
                            .copy_from_slice(&self.buffer[self.pos as usize..][..n]);
                        self.pos += n as Offset;
                        written += n;
                        remaining -= n;
                        continue;
                    }
                    n
                } else {
                    break;
                };
                let n = match n {
                    Some(0) => break,
                    None if written > 0 => break,
                    None => return Ok(None),
                    Some(n) => n,
                };

                if readinto1 {
                    written += n;
                    break;
                }
                written += n;
                remaining -= n;
            }

            Ok(Some(written))
        }
    }

    pub(super) fn get_offset(obj: &PyObject, vm: &VirtualMachine) -> PyResult<Offset> {
        let int = obj.try_index(vm)?;
        int.as_bigint().try_into().map_err(|_| {
            vm.new_value_error(format!(
                "cannot fit '{}' into an offset-sized integer",
                obj.class().name()
            ))
        })
    }

    pub(super) fn repr_file_obj_name(
        obj: &PyObject,
        name: &PyObject,
        type_name: &str,
        vm: &VirtualMachine,
    ) -> PyResult<PyStrRef> {
        let Some(_guard) = ReprGuard::enter(vm, obj) else {
            return Err(vm.new_runtime_error(format!("reentrant call inside {type_name}.__repr__")));
        };
        name.repr(vm)
    }

    #[cfg(feature = "threading")]
    fn shutdown_buffer_description(
        class_name: &str,
        raw: Option<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> String {
        // Fatal diagnostics must not acquire an I/O lock or invoke user code.
        // Inspect dictionary entries directly, avoiding custom attribute,
        // equality, and repr implementations even on unusual raw streams.
        // Limit diagnostic metadata; standard stream names are short and are
        // among the first attributes installed on their FileIO objects.
        let name = raw.and_then(|raw| raw.dict()).and_then(|dict| {
            dict.into_iter().take(16).find_map(|(key, value)| {
                let key = key.downcast_ref::<PyStr>()?;
                if key.as_wtf8() != "name" || !value.class().is(vm.ctx.types.str_type) {
                    return None;
                }
                let name = value.downcast_ref::<PyStr>()?;
                if name.byte_len() > 1024 {
                    return None;
                }
                PyStr::repr(name, vm).ok()
            })
        });
        match name {
            Some(name) => format!("<_io.{class_name} name={name}>"),
            None => format!("<_io.{class_name}>"),
        }
    }

    #[cfg(feature = "threading")]
    fn shutdown_io_lock<'a, T>(
        mutex: &'a PyThreadMutex<T>,
        vm: &VirtualMachine,
        reentrant_error: &'static str,
        describe: impl FnOnce() -> String,
    ) -> PyResult<PyThreadMutexGuard<'a, T>> {
        use crate::common::lock::TryLockThreadError;
        // Daemon threads may have parked permanently while owning this lock.
        // Match _enter_buffered_busy's one-second grace period, including for
        // RustPython's additional TextIOWrapper lock.
        match mutex.try_lock_for_wrapped(core::time::Duration::from_secs(1), |wait| {
            vm.allow_threads(wait)
        }) {
            Ok(guard) => Ok(guard),
            Err(TryLockThreadError::Current) => Err(vm.new_runtime_error(reentrant_error)),
            Err(TryLockThreadError::Other) => {
                let message = format!(
                    "Fatal Python error: _enter_buffered_busy: could not acquire lock for {} at interpreter shutdown, possibly due to daemon threads\n",
                    describe()
                );
                #[cfg(native_host_io)]
                vm.write_stderr_fmt(format_args!("{message}"));
                #[cfg(not(native_host_io))]
                let _ = crate::host_env::crt_fd::write_noraise(2, message.as_bytes());
                crate::host_env::os::abort()
            }
        }
    }

    #[pyclass]
    trait BufferedMixin: PyPayload + StaticType {
        #[cfg(feature = "threading")]
        const CLASS_NAME: &'static str;
        const READABLE: bool;
        const WRITABLE: bool;
        const SEEKABLE: bool = false;

        fn data(&self) -> &PyThreadMutex<BufferedData>;
        fn raw_cell(&self) -> &RawCell;
        fn init_state(&self) -> &AtomicCell<BufferedState>;
        fn buffer_released(&self) -> &AtomicBool;
        fn finalizing(&self) -> &AtomicBool;

        fn lock(&self, vm: &VirtualMachine) -> PyResult<PyThreadMutexGuard<'_, BufferedData>> {
            let data = self.lock_unchecked(vm)?;
            self.init_state().load().check_ready(vm)?;
            Ok(data)
        }

        fn lock_unchecked(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<PyThreadMutexGuard<'_, BufferedData>> {
            #[cfg(feature = "threading")]
            if vm.state.finalizing.load(Ordering::Acquire) {
                return shutdown_io_lock(
                    self.data(),
                    vm,
                    "reentrant call inside buffered io",
                    || {
                        shutdown_buffer_description(
                            Self::CLASS_NAME,
                            self.raw_cell().load_owned(),
                            vm,
                        )
                    },
                );
            }
            lock_detached(self.data(), vm)
                .ok_or_else(|| vm.new_runtime_error("reentrant call inside buffered io"))
        }

        fn init(
            &self,
            raw: PyObjectRef,
            BufferSize { buffer_size }: BufferSize,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // CHECK_INITIALIZED is independent of the raw member: failed
            // capability checks retain the old raw stream, and failures after
            // publishing the new one retain that new stream.
            {
                let mut data = self.lock_unchecked(vm)?;
                self.init_state().store(BufferedState::Uninitialized);
                data.init_epoch = data.init_epoch.wrapping_add(1);
                data.flags.remove(BufferedFlags::DETACHED);
            }

            // Capability checks can call back into the object or even
            // initialize it recursively. Do not hold the data lock across them.
            if Self::SEEKABLE {
                check_stream_capability(&raw, "seekable", vm)?;
            }
            if Self::READABLE {
                check_stream_capability(&raw, "readable", vm)?;
            }
            if Self::WRITABLE {
                check_stream_capability(&raw, "writable", vm)?;
            }

            let (previous, state, epoch) = {
                let mut data = self.lock_unchecked(vm)?;
                let state = self.init_state().swap(BufferedState::Uninitialized);
                data.flags.remove(BufferedFlags::DETACHED);
                data.init_epoch = data.init_epoch.wrapping_add(1);
                (self.raw_cell().store(Some(raw)), state, data.init_epoch)
            };
            // Release the previous raw stream outside the data lock.
            drop(previous);

            let raw = {
                let mut data = self.lock_unchecked(vm)?;
                // Releasing the previous owner can run Python. A more recent
                // initialization must not have its state replaced here.
                if data.init_epoch != epoch {
                    return self.init_state().load().check_ready(vm);
                }
                let current_state = self.init_state().swap(BufferedState::Uninitialized);
                if buffer_size <= 0 {
                    return Err(vm.new_value_error("buffer size must be strictly positive"));
                }
                data.buffer = vm.new_zeroed_bytes(buffer_size as usize)?;
                self.buffer_released().store(false, Ordering::Release);
                data.flags.set(BufferedFlags::READABLE, Self::READABLE);
                data.flags.set(BufferedFlags::WRITABLE, Self::WRITABLE);
                data.reset_read();
                data.reset_write();
                data.pos = 0;
                // A nested initialization may have completed in a capability
                // callback. Its ready state remains visible to tell().
                if state == BufferedState::Ready || current_state == BufferedState::Ready {
                    self.init_state().store(BufferedState::Ready);
                }
                data.raw_owned(self.raw_cell(), vm)?
            };

            // _buffered_init probes tell() after publishing raw, still before
            // the first successful initialization becomes ready.
            let position = BufferedData::raw_position(&raw, vm);

            let mut data = self.lock_unchecked(vm)?;
            // tell() may have initialized this stream again, on this or
            // another thread. Do not commit a stale position or mark a newer
            // failed initialization as ready.
            if data.init_epoch != epoch {
                return self.init_state().load().check_ready(vm);
            }
            if let Ok(position) = position {
                data.abs_pos = position;
            }
            data.reset_read();
            data.reset_write();
            data.pos = 0;
            // A tell callback can have reinitialized or detached the stream.
            // Never publish a ready buffer without a raw owner.
            data.check_init(self.raw_cell(), vm)?;
            self.init_state().store(BufferedState::Ready);

            Ok(())
        }

        #[pymethod]
        fn seek(
            zelf: &Py<Self>,
            target: PyObjectRef,
            whence: WhenceArg,
            vm: &VirtualMachine,
        ) -> PyResult<Offset> {
            // Like CPython, call the raw capability hooks and convert the
            // target before entering the buffered I/O lock.
            let raw = zelf.get_raw_unlocked(vm)?;
            let whence = whence.whence;
            if !validate_whence(whence) {
                return Err(vm.new_value_error(format!("whence value {whence} unsupported")));
            }
            if zelf.buffer_released().load(Ordering::Acquire) {
                return Err(vm.new_value_error("seek of closed file"));
            }
            ensure_unclosed(&raw, "seek of closed file", vm)?;
            check_stream_capability(&raw, "seekable", vm)?;
            let target = get_offset(&target, vm)?;

            let mut data = zelf.lock(vm)?;
            // Callbacks can detach or reinitialize the buffer. Do not apply
            // a seek checked against one raw stream to a replacement stream.
            if !raw.is(data.check_init(zelf.raw_cell(), vm)?) {
                return Err(vm.new_runtime_error("raw stream changed while preparing seek"));
            }
            if data.buffer.is_empty() {
                return Err(vm.new_value_error("seek of closed file"));
            }
            data.seek(zelf.raw_cell(), target, whence, vm)
        }

        #[pymethod]
        fn tell(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Offset> {
            let mut data = zelf.lock(vm)?;
            let raw_tell = data.raw_tell(zelf.raw_cell(), vm)?;
            let raw_offset = data.raw_offset();
            let mut pos = raw_tell - raw_offset;
            // GH-95782
            if pos < 0 {
                pos = 0;
            }
            Ok(pos)
        }

        #[pymethod]
        fn truncate(
            zelf: PyRef<Self>,
            UnpackKeywords(pos): UnpackKeywords<ObjPos>,
            vm: &VirtualMachine,
        ) -> PyResult {
            let pos = pos.pos.unwrap_or_else(|| vm.ctx.none());
            // Like seek, check closed before locking: raw.closed may query
            // this buffer while it is preparing the operation.
            let raw = zelf.get_raw_unlocked(vm)?;
            if zelf.buffer_released().load(Ordering::Acquire) {
                return Err(vm.new_value_error("truncate of closed file"));
            }
            ensure_unclosed(&raw, "truncate of closed file", vm)?;
            let mut data = zelf.lock(vm)?;
            let raw_obj = data.check_init(zelf.raw_cell(), vm)?;
            if !raw.is(raw_obj) {
                return Err(vm.new_runtime_error("raw stream changed while preparing truncate"));
            }
            if data.buffer.is_empty() {
                return Err(vm.new_value_error("truncate of closed file"));
            }
            if !data.writable() {
                return Err(new_unsupported_operation("truncate", vm));
            }
            data.flush_rewind(zelf.raw_cell(), vm)?;
            let res = vm.call_method(raw_obj, "truncate", (pos,))?;
            let _ = data.raw_tell(zelf.raw_cell(), vm);
            Ok(res)
        }
        #[pymethod]
        fn detach(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult {
            // Check initialization before invoking an overridable flush, as
            // in CPython's _Buffered.detach. Don't hold the lock across it.
            zelf.get_raw_unlocked(vm)?;
            vm.call_method(zelf.as_object(), "flush", ())?;
            let mut data = zelf.lock(vm)?;
            data.flags.insert(BufferedFlags::DETACHED);
            data.init_epoch = data.init_epoch.wrapping_add(1);
            zelf.init_state().store(BufferedState::Detached);
            zelf.raw_cell()
                .store(None)
                .ok_or_else(|| vm.new_value_error("raw stream has been detached"))
        }

        #[pymethod]
        fn seekable(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            zelf.call_raw_noargs("seekable", vm)
        }

        /// These forwarding operations do not enter CPython's buffered I/O
        /// lock. A raw callback may query closed or flush a read-only buffer
        /// while readinto holds that lock. RawCell supplies an owned reference
        /// without borrowing the mutable BufferedData used by the active read.
        fn get_raw_unlocked(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            self.init_state().load().check_ready(vm)?;
            if let Some(raw) = self.raw_cell().load_owned() {
                self.init_state().load().check_ready(vm)?;
                return Ok(raw);
            }
            // Keep the distinct detached/uninitialized diagnostics. Retry the
            // raw lookup under the lock in case initialization raced us.
            let data = self.lock(vm)?;
            data.raw_owned(self.raw_cell(), vm)
        }

        // A raw stream's closed property can call back into this buffer.
        // Check it before taking the buffered I/O lock, but keep buffered
        // data readable after the raw stream closes, as in CHECK_CLOSED.
        fn lock_after_closed_check(
            &self,
            raw: &PyObject,
            msg: &str,
            vm: &VirtualMachine,
        ) -> PyResult<PyThreadMutexGuard<'_, BufferedData>> {
            let closed = self.buffer_released().load(Ordering::Acquire) || file_closed(raw, vm)?;
            let data = self.lock(vm)?;
            if !raw.is(data.check_init(self.raw_cell(), vm)?) {
                return Err(vm.new_runtime_error("raw stream changed while checking closed"));
            }
            if data.buffer.is_empty() || (closed && data.readahead() == 0) {
                return Err(vm.new_value_error(msg));
            }
            Ok(data)
        }

        fn lock_check_closed(
            &self,
            msg: &str,
            vm: &VirtualMachine,
        ) -> PyResult<PyThreadMutexGuard<'_, BufferedData>> {
            self.lock_check_closed_for_read(msg, false, vm)
        }

        fn lock_check_closed_for_read(
            &self,
            msg: &str,
            invalid_size: bool,
            vm: &VirtualMachine,
        ) -> PyResult<PyThreadMutexGuard<'_, BufferedData>> {
            let invalid_size_error =
                || vm.new_value_error("read length must be non-negative or -1");

            // On exact native streams, closed cannot call into Python. Avoid
            // owning a raw reference or locking twice in this common case.
            #[cfg(feature = "threading")]
            let finalizing = vm.state.finalizing.load(Ordering::Acquire);
            #[cfg(not(feature = "threading"))]
            let finalizing = false;
            if !finalizing && let Ok(data) = self.data().try_lock() {
                self.init_state().load().check_ready(vm)?;
                let raw = data.check_init(self.raw_cell(), vm)?;
                if invalid_size {
                    return Err(invalid_size_error());
                }
                if data.buffer.is_empty() {
                    return Err(vm.new_value_error(msg));
                }
                #[cfg(feature = "host_io")]
                let native_closed = raw
                    .downcast_ref_if_exact::<super::fileio::FileIO>(vm)
                    .map(|file| file.closed());
                #[cfg(not(feature = "host_io"))]
                let native_closed: Option<bool> = None;
                if let Some(closed) = native_closed.or_else(|| {
                    raw.downcast_ref_if_exact::<BytesIO>(vm)
                        .map(|file| file.closed())
                }) {
                    if closed && data.readahead() == 0 {
                        return Err(vm.new_value_error(msg));
                    }
                    return Ok(data);
                }
                let raw = raw.to_owned();
                drop(data);
                return self.lock_after_closed_check(&raw, msg, vm);
            }

            let raw = self.get_raw_unlocked(vm)?;
            if invalid_size {
                return Err(invalid_size_error());
            }
            self.lock_after_closed_check(&raw, msg, vm)
        }

        // Also used by BufferedRWPair when forwarding to its writer.
        fn closed_impl(&self, vm: &VirtualMachine) -> PyResult {
            self.get_raw_unlocked(vm)?.get_attr("closed", vm)
        }

        #[pygetset]
        fn closed(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            zelf.closed_impl(vm)
        }

        #[pygetset]
        fn name(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            zelf.get_raw_unlocked(vm)?.get_attr("name", vm)
        }

        #[pygetset]
        fn mode(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            zelf.get_raw_unlocked(vm)?.get_attr("mode", vm)
        }

        #[pymethod]
        fn fileno(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            zelf.call_raw_noargs("fileno", vm)
        }

        // Hold an owned snapshot of the raw stream, not the BufferedData lock,
        // across these calls to Python.
        fn call_raw_noargs(&self, name: &'static str, vm: &VirtualMachine) -> PyResult {
            let raw = self.get_raw_unlocked(vm)?;
            vm.call_method(&raw, name, ())
        }

        #[pymethod]
        fn isatty(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            zelf.call_raw_noargs("isatty", vm)
        }

        #[pyslot]
        fn slot_repr(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
            let name = match vm.get_attribute_opt(zelf, "name") {
                Ok(name) => name,
                // CPython ignores ValueError from a detached raw stream.
                Err(err) if err.fast_isinstance(vm.ctx.exceptions.value_error) => None,
                Err(err) => return Err(err),
            };
            let slot_name = zelf.class().slot_name().to_owned();
            let mut repr = Wtf8Buf::from(format!("<{slot_name}"));
            if let Some(name) = name {
                let name_repr = repr_file_obj_name(zelf, &name, &slot_name, vm)?;
                repr.push_wtf8(" name=".as_ref());
                repr.push_wtf8(name_repr.as_wtf8());
            }
            repr.push_wtf8(">".as_ref());
            Ok(vm.ctx.new_str(repr))
        }

        #[pymethod]
        fn __repr__(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
            Self::slot_repr(&zelf, vm)
        }

        fn release_buffer(&self, data: &mut BufferedData) {
            data.buffer = Vec::new();
            data.reset_read();
            data.reset_write();
            data.pos = 0;
            self.buffer_released().store(true, Ordering::Release);
        }

        #[pymethod]
        fn close(zelf: PyRef<Self>, vm: &VirtualMachine) -> PyResult {
            {
                let data = zelf.lock(vm)?;
                let raw = data.check_init(zelf.raw_cell(), vm)?;
                if data.buffer.is_empty() || file_closed(raw, vm)? {
                    return Ok(vm.ctx.none());
                }
                if zelf.finalizing().load(Ordering::Relaxed) {
                    let _ = vm.call_method(raw, "_dealloc_warn", (zelf.as_object().to_owned(),));
                }
            }
            // The overridable flush may acquire the lock. Re-enter before
            // closing the current raw stream and disposing of the buffer.
            let flush_res = vm.call_method(zelf.as_object(), "flush", ()).map(drop);
            let mut data = zelf.lock(vm)?;
            let close_res = data
                .check_init(zelf.raw_cell(), vm)
                .and_then(|raw| vm.call_method(raw, "close", ()));
            zelf.release_buffer(&mut data);
            exception_chain(flush_res, close_res)
        }

        #[pymethod]
        fn readable(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            if Self::READABLE {
                zelf.call_raw_noargs("readable", vm)
            } else {
                Ok(vm.ctx.false_value.clone().into())
            }
        }

        #[pymethod]
        fn writable(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            if Self::WRITABLE {
                zelf.call_raw_noargs("writable", vm)
            } else {
                Ok(vm.ctx.false_value.clone().into())
            }
        }

        #[pymethod]
        fn __getstate__(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error(format!("cannot pickle '{}' instances", zelf.class().name())))
        }

        #[pymethod]
        fn _dealloc_warn(
            zelf: PyRef<Self>,
            source: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // Get raw reference and release lock before calling downstream
            let raw = {
                let _data = zelf.lock(vm)?;
                zelf.raw_cell().load_owned()
            };
            if let Some(raw) = raw {
                let _ = vm.call_method(&raw, "_dealloc_warn", (source,));
            }
            Ok(())
        }
    }

    #[pyclass]
    trait BufferedReadable: PyPayload {
        type Reader: BufferedMixin;

        fn reader(&self) -> &Self::Reader;

        #[pymethod]
        fn read(
            zelf: &Py<Self>,
            size: OptionalSize,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyBytesRef>> {
            let reader = zelf.reader();
            let n = size.size.unwrap_or(-1);
            let mut data = reader.lock_check_closed_for_read("read of closed file", n < -1, vm)?;
            let raw_cell = reader.raw_cell();
            match n.to_usize() {
                Some(n) => data
                    .read_generic(raw_cell, n, vm)
                    .map(|x| x.map(|b| PyBytes::from(b).into_ref(&vm.ctx))),
                None => data.read_all(raw_cell, vm),
            }
        }

        #[pymethod]
        fn peek(zelf: &Py<Self>, _size: PeekSize, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            let reader = zelf.reader();
            let mut data = reader.lock_check_closed("peek of closed file", vm)?;
            let raw_cell = reader.raw_cell();

            if data.writable() {
                data.flush_rewind(raw_cell, vm)?;
            }
            data.peek(raw_cell, vm)
        }

        #[pymethod]
        fn read1(zelf: &Py<Self>, size: Read1Size, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            let reader = zelf.reader();
            let mut data = reader.lock_check_closed("read of closed file", vm)?;
            let raw_cell = reader.raw_cell();
            let n = size.size.0.to_usize().unwrap_or(data.buffer.len());
            if n == 0 {
                return Ok(Vec::new());
            }
            let have = data.readahead();
            if have > 0 {
                let n = core::cmp::min(have as usize, n);
                return Ok(data
                    .read_fast(n)
                    .map_err(|_| buffered_no_memory_error(vm))?
                    .unwrap());
            }
            // Flush write buffer before reading
            if data.writable() {
                data.flush_rewind(raw_cell, vm)?;
            }
            let mut v = vm.new_zeroed_bytes(n)?;
            data.reset_read();
            let r = data
                .raw_read(raw_cell, Either::A(Some(&mut v)), 0..n, vm)?
                .unwrap_or(0);
            v.truncate(r);
            v.shrink_to_fit();
            Ok(v)
        }

        #[pymethod]
        fn readinto(
            zelf: &Py<Self>,
            buffer: ArgMemoryBuffer,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let reader = zelf.reader();
            let mut data = reader.lock_check_closed("readinto of closed file", vm)?;
            let raw_cell = reader.raw_cell();
            data.readinto_generic(raw_cell, buffer.into(), false, vm)
        }

        #[pymethod]
        fn readinto1(
            zelf: &Py<Self>,
            buffer: ArgMemoryBuffer,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let reader = zelf.reader();
            let mut data = reader.lock_check_closed("readinto of closed file", vm)?;
            let raw_cell = reader.raw_cell();
            data.readinto_generic(raw_cell, buffer.into(), true, vm)
        }

        #[pymethod]
        fn flush(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult {
            // BufferedReader uses _Buffered_simple_flush, not the writer's
            // flush-and-rewind operation. The raw stream handles closed errors.
            let raw = zelf.reader().get_raw_unlocked(vm)?;
            vm.call_method(&raw, "flush", ())
        }
    }

    // Not a `BufferedReadable` method: BufferedRWPair inherits the one from
    // _IOBase, which goes through its own peek() and read().
    fn buffered_readline<T: BufferedReadable>(
        zelf: &Py<T>,
        size: OptionalSize,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<u8>> {
        let reader = zelf.reader();
        let mut data = reader.lock_check_closed("readline of closed file", vm)?;
        let raw_cell = reader.raw_cell();
        data.read_line(raw_cell, size.to_usize(), vm)
    }

    fn buffered_iternext<T: BufferedReadable>(
        zelf: &PyObject,
        vm: &VirtualMachine,
    ) -> PyResult<PyIterReturn> {
        let buffered = zelf.downcast_ref::<T>().unwrap();
        if zelf.class().is(T::class(&vm.ctx)) {
            let line = buffered_readline(buffered, OptionalSize { size: None }, vm)?;
            return Ok(if line.is_empty() {
                PyIterReturn::StopIteration(None)
            } else {
                PyIterReturn::Return(line.to_pyobject(vm))
            });
        }

        // Check initialization without keeping the buffer locked across an
        // overridden readline() call.
        let reader = buffered.reader();
        reader.init_state().load().check_ready(vm)?;
        let line = vm.call_method(zelf, "readline", ())?;
        let bytes = line.downcast::<PyBytes>().map_err(|object| {
            let class = object.class();
            let name = class.slot_name();
            let end = name.floor_char_boundary(200.min(name.len()));
            vm.new_os_error(format!(
                "readline() should have returned a bytes object, not '{}'",
                &name[..end],
            ))
        })?;

        Ok(if bytes.as_bytes().is_empty() {
            PyIterReturn::StopIteration(None)
        } else {
            PyIterReturn::Return(bytes.into())
        })
    }

    fn exception_chain<T>(e1: PyResult<()>, e2: PyResult<T>) -> PyResult<T> {
        match (e1, e2) {
            (Err(e1), Err(e)) => {
                e.set_context(Some(e1));
                Err(e)
            }
            (Err(e), Ok(_)) | (Ok(()), Err(e)) => Err(e),
            (Ok(()), Ok(close_res)) => Ok(close_res),
        }
    }

    // buffered_traverse / buffered_clear: each buffered stream owns exactly
    // one raw reference. The byte buffer and cursor state contain no objects.
    macro_rules! buffered_traverse {
        ($($ty:ty),+ $(,)?) => {$(
            // SAFETY: Visit only this payload's owned raw reference. The
            // collector handles the instance dictionary and type separately.
            unsafe impl Traverse for $ty {
                fn traverse(&self, tracer: &mut TraverseFn<'_>) {
                    self.raw.traverse(tracer);
                }

                fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
                    out.extend(self.raw.store(None));
                }
            }
        )+};
    }

    buffered_traverse!(BufferedReader, BufferedWriter, BufferedRandom);

    #[pyattr]
    #[pyclass(name = "BufferedReader", base = _BufferedIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct BufferedReader {
        _base: _BufferedIOBase,
        #[pymember]
        raw: RawCell,
        init_state: AtomicCell<BufferedState>,
        data: PyThreadMutex<BufferedData>,
        buffer_released: AtomicBool,
        finalizing: AtomicBool,
    }

    impl Default for BufferedReader {
        fn default() -> Self {
            Self {
                _base: _BufferedIOBase::default(),
                raw: RawCell::new_empty(),
                init_state: AtomicCell::new(BufferedState::Uninitialized),
                data: PyThreadMutex::default(),
                buffer_released: AtomicBool::new(false),
                finalizing: AtomicBool::new(false),
            }
        }
    }

    impl BufferedMixin for BufferedReader {
        #[cfg(feature = "threading")]
        const CLASS_NAME: &'static str = "BufferedReader";
        const READABLE: bool = true;
        const WRITABLE: bool = false;

        fn data(&self) -> &PyThreadMutex<BufferedData> {
            &self.data
        }

        fn raw_cell(&self) -> &RawCell {
            &self.raw
        }

        fn init_state(&self) -> &AtomicCell<BufferedState> {
            &self.init_state
        }

        fn buffer_released(&self) -> &AtomicBool {
            &self.buffer_released
        }

        fn finalizing(&self) -> &AtomicBool {
            &self.finalizing
        }
    }

    impl BufferedReadable for BufferedReader {
        type Reader = Self;

        fn reader(&self) -> &Self::Reader {
            self
        }
    }

    #[pyclass(
        with(BufferedMixin, BufferedReadable),
        flags(BASETYPE, HAS_DICT, HAS_WEAKREF, HEAPTYPE)
    )]
    impl BufferedReader {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if let Some(buf) = zelf.downcast_ref::<Self>() {
                buf.finalizing.store(true, Ordering::Relaxed);
            }
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pyslot]
        fn slot_alloc(cls: PyTypeRef, _nitems: usize, vm: &VirtualMachine) -> PyResult {
            Self::default().into_ref_with_type(vm, cls).map(Into::into)
        }

        #[pyslot]
        fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            buffered_iternext::<Self>(zelf, vm)
        }

        #[pymethod]
        fn readline(zelf: &Py<Self>, size: OptionalSize, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            buffered_readline(zelf, size, vm)
        }

        #[pymethod]
        fn __init__(zelf: &Py<Self>, args: BufferedInitArgs, vm: &VirtualMachine) -> PyResult<()> {
            zelf.init(
                args.raw,
                BufferSize {
                    buffer_size: args.buffer_size,
                },
                vm,
            )
        }
    }

    #[pyclass]
    trait BufferedWritable: PyPayload {
        type Writer: BufferedMixin;

        fn writer(&self) -> &Self::Writer;

        #[pymethod]
        fn write(zelf: &Py<Self>, buffer: ArgBytesLike, vm: &VirtualMachine) -> PyResult<usize> {
            let mut data = zelf.writer().lock(vm)?;
            let raw_cell = zelf.writer().raw_cell();
            let raw = data.check_init(raw_cell, vm)?;
            if data.buffer.is_empty() {
                return Err(vm.new_value_error("write to closed file"));
            }
            ensure_unclosed(raw, "write to closed file", vm)?;

            data.write(raw_cell, buffer, vm)
        }

        // Also used by BufferedRWPair when forwarding to its writer.
        fn flush_impl(&self, vm: &VirtualMachine) -> PyResult<()> {
            let writer = self.writer();
            let mut data = writer.lock_check_closed("flush of closed file", vm)?;
            let raw_cell = writer.raw_cell();
            data.flush_rewind(raw_cell, vm)
        }

        #[pymethod]
        fn flush(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<()> {
            zelf.flush_impl(vm)
        }
    }

    #[pyattr]
    #[pyclass(name = "BufferedWriter", base = _BufferedIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct BufferedWriter {
        _base: _BufferedIOBase,
        #[pymember]
        raw: RawCell,
        init_state: AtomicCell<BufferedState>,
        data: PyThreadMutex<BufferedData>,
        buffer_released: AtomicBool,
        finalizing: AtomicBool,
    }

    impl Default for BufferedWriter {
        fn default() -> Self {
            Self {
                _base: _BufferedIOBase::default(),
                raw: RawCell::new_empty(),
                init_state: AtomicCell::new(BufferedState::Uninitialized),
                data: PyThreadMutex::default(),
                buffer_released: AtomicBool::new(false),
                finalizing: AtomicBool::new(false),
            }
        }
    }

    impl BufferedMixin for BufferedWriter {
        #[cfg(feature = "threading")]
        const CLASS_NAME: &'static str = "BufferedWriter";
        const READABLE: bool = false;
        const WRITABLE: bool = true;

        fn data(&self) -> &PyThreadMutex<BufferedData> {
            &self.data
        }

        fn raw_cell(&self) -> &RawCell {
            &self.raw
        }

        fn init_state(&self) -> &AtomicCell<BufferedState> {
            &self.init_state
        }

        fn buffer_released(&self) -> &AtomicBool {
            &self.buffer_released
        }

        fn finalizing(&self) -> &AtomicBool {
            &self.finalizing
        }
    }

    impl BufferedWritable for BufferedWriter {
        type Writer = Self;

        fn writer(&self) -> &Self::Writer {
            self
        }
    }

    #[pyclass(
        with(BufferedMixin, BufferedWritable),
        flags(BASETYPE, HAS_DICT, HAS_WEAKREF, HEAPTYPE)
    )]
    impl BufferedWriter {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if let Some(buf) = zelf.downcast_ref::<Self>() {
                buf.finalizing.store(true, Ordering::Relaxed);
            }
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pyslot]
        fn slot_alloc(cls: PyTypeRef, _nitems: usize, vm: &VirtualMachine) -> PyResult {
            Self::default().into_ref_with_type(vm, cls).map(Into::into)
        }

        #[pymethod]
        fn __init__(zelf: &Py<Self>, args: BufferedInitArgs, vm: &VirtualMachine) -> PyResult<()> {
            zelf.init(
                args.raw,
                BufferSize {
                    buffer_size: args.buffer_size,
                },
                vm,
            )
        }
    }

    #[pyattr]
    #[pyclass(name = "BufferedRandom", base = _BufferedIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct BufferedRandom {
        _base: _BufferedIOBase,
        #[pymember]
        raw: RawCell,
        init_state: AtomicCell<BufferedState>,
        data: PyThreadMutex<BufferedData>,
        buffer_released: AtomicBool,
        finalizing: AtomicBool,
    }

    impl Default for BufferedRandom {
        fn default() -> Self {
            Self {
                _base: _BufferedIOBase::default(),
                raw: RawCell::new_empty(),
                init_state: AtomicCell::new(BufferedState::Uninitialized),
                data: PyThreadMutex::default(),
                buffer_released: AtomicBool::new(false),
                finalizing: AtomicBool::new(false),
            }
        }
    }

    impl BufferedMixin for BufferedRandom {
        #[cfg(feature = "threading")]
        const CLASS_NAME: &'static str = "BufferedRandom";
        const READABLE: bool = true;
        const WRITABLE: bool = true;
        const SEEKABLE: bool = true;

        fn data(&self) -> &PyThreadMutex<BufferedData> {
            &self.data
        }

        fn raw_cell(&self) -> &RawCell {
            &self.raw
        }

        fn init_state(&self) -> &AtomicCell<BufferedState> {
            &self.init_state
        }

        fn buffer_released(&self) -> &AtomicBool {
            &self.buffer_released
        }

        fn finalizing(&self) -> &AtomicBool {
            &self.finalizing
        }
    }

    impl BufferedReadable for BufferedRandom {
        type Reader = Self;

        fn reader(&self) -> &Self::Reader {
            self
        }
    }

    impl BufferedWritable for BufferedRandom {
        type Writer = Self;

        fn writer(&self) -> &Self::Writer {
            self
        }
    }

    #[pyclass(
        with(BufferedMixin, BufferedReadable, BufferedWritable),
        flags(BASETYPE, HAS_DICT, HAS_WEAKREF, HEAPTYPE)
    )]
    impl BufferedRandom {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if let Some(buf) = zelf.downcast_ref::<Self>() {
                buf.finalizing.store(true, Ordering::Relaxed);
            }
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pyslot]
        fn slot_alloc(cls: PyTypeRef, _nitems: usize, vm: &VirtualMachine) -> PyResult {
            Self::default().into_ref_with_type(vm, cls).map(Into::into)
        }

        #[pyslot]
        fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            buffered_iternext::<Self>(zelf, vm)
        }

        #[pymethod]
        fn readline(zelf: &Py<Self>, size: OptionalSize, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            buffered_readline(zelf, size, vm)
        }

        #[pymethod]
        fn __init__(zelf: &Py<Self>, args: BufferedInitArgs, vm: &VirtualMachine) -> PyResult<()> {
            zelf.init(
                args.raw,
                BufferSize {
                    buffer_size: args.buffer_size,
                },
                vm,
            )
        }
    }

    // BufferedRWPair exposes positional METH_VARARGS forwarders. The child
    // must be held before binding arguments: conversions can reinitialize
    // the pair via __index__ or __buffer__.
    struct PairForwardArgs<T>(FuncArgs, core::marker::PhantomData<T>);

    impl<T: FromArgs> FromArgs for PairForwardArgs<T> {
        const PARAMS: Option<&'static [Param]> = T::PARAMS;
        const BINDING_PARAMS: Option<&'static [Param]> = None;
        const TAKES_NO_KEYWORDS: bool = true;

        fn from_args(_vm: &VirtualMachine, args: &mut FuncArgs) -> Result<Self, ArgumentError> {
            Ok(Self(core::mem::take(args), core::marker::PhantomData))
        }
    }

    impl<T: FromArgs> PairForwardArgs<T> {
        fn bind(self, method: &'static str, vm: &VirtualMachine) -> PyResult<T> {
            self.0.bind_for(vm, method)
        }

        // These forwarders call an inner METH_O method in CPython. The
        // initialized child must be retained before checking its arguments.
        fn bind_one(
            self,
            child: &PyObject,
            method: &'static str,
            vm: &VirtualMachine,
        ) -> PyResult<T> {
            let nargs = self.0.args.len();
            if let Some(expected) = PyMethodFlags::O.fixed_arity_mismatch(nargs) {
                return Err(vm.new_type_error(format!(
                    "{}.{method}() takes {expected} ({nargs} given)",
                    child.class().name()
                )));
            }
            self.bind(method, vm)
        }
    }

    #[pyattr]
    #[pyclass(name = "BufferedRWPair", base = _BufferedIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct BufferedRWPair {
        _base: _BufferedIOBase,
        read: PyAtomicRef<Option<BufferedReader>>,
        write: PyAtomicRef<Option<BufferedWriter>>,
    }

    // SAFETY: The pair owns a separate reference to each buffered child.
    // Their own traversal accounts for the raw streams.
    unsafe impl Traverse for BufferedRWPair {
        fn traverse(&self, tracer: &mut TraverseFn<'_>) {
            self.read.traverse(tracer);
            self.write.traverse(tracer);
        }

        fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
            out.extend(self.read.store(None).map(PyRef::into_object));
            out.extend(self.write.store(None).map(PyRef::into_object));
        }
    }

    impl Default for BufferedRWPair {
        fn default() -> Self {
            Self {
                _base: _BufferedIOBase::default(),
                read: None.into(),
                write: None.into(),
            }
        }
    }

    impl BufferedRWPair {
        fn reader(&self, vm: &VirtualMachine) -> PyResult<PyRef<BufferedReader>> {
            self.read
                .load_owned()
                .ok_or_else(|| vm.new_value_error("I/O operation on uninitialized object"))
        }

        fn writer(&self, vm: &VirtualMachine) -> PyResult<PyRef<BufferedWriter>> {
            self.write
                .load_owned()
                .ok_or_else(|| vm.new_value_error("I/O operation on uninitialized object"))
        }
    }

    #[pyclass(flags(BASETYPE, HAS_DICT, HAS_WEAKREF, HEAPTYPE))]
    impl Py<BufferedRWPair> {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pyslot]
        fn slot_alloc(cls: PyTypeRef, _nitems: usize, vm: &VirtualMachine) -> PyResult {
            BufferedRWPair::default()
                .into_ref_with_type(vm, cls)
                .map(Into::into)
        }

        #[pymethod(drop_kwargs_when_new_overridden)]
        fn __init__(
            &self,
            BufferedRWPairArgs {
                reader,
                writer,
                buffer_size,
            }: BufferedRWPairArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            check_stream_capability(&reader, "readable", vm)?;
            check_stream_capability(&writer, "writable", vm)?;
            let size = BufferSize { buffer_size };

            let read = BufferedReader::default();
            if let Err(error) = read.init(reader, size.clone(), vm) {
                let _ = self.read.store(None);
                return Err(error);
            }
            let _ = self.read.store(Some(read.into_ref(&vm.ctx)));

            let write = BufferedWriter::default();
            if let Err(error) = write.init(writer, size, vm) {
                let _ = self.write.store(None);
                // Match CPython: a failed writer does not leave a readable half-pair.
                let _ = self.read.store(None);
                return Err(error);
            }
            let _ = self.write.store(Some(write.into_ref(&vm.ctx)));
            Ok(())
        }

        #[pymethod]
        fn read(
            &self,
            size: PairForwardArgs<OptionalSize>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyBytesRef>> {
            let reader = self.reader(vm)?;
            BufferedReadable::read(&*reader, size.bind("read", vm)?, vm)
        }

        #[pymethod]
        fn peek(&self, size: PairForwardArgs<PeekSize>, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            let reader = self.reader(vm)?;
            BufferedReadable::peek(&*reader, size.bind("peek", vm)?, vm)
        }

        #[pymethod]
        fn read1(
            &self,
            size: PairForwardArgs<Read1Size>,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            let reader = self.reader(vm)?;
            BufferedReadable::read1(&*reader, size.bind("read1", vm)?, vm)
        }

        #[pymethod]
        fn readinto(
            &self,
            buffer: PairForwardArgs<ArgMemoryBuffer>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let reader = self.reader(vm)?;
            BufferedReadable::readinto(
                &*reader,
                buffer.bind_one(reader.as_object(), "readinto", vm)?,
                vm,
            )
        }

        #[pymethod]
        fn readinto1(
            &self,
            buffer: PairForwardArgs<ArgMemoryBuffer>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let reader = self.reader(vm)?;
            BufferedReadable::readinto1(
                &*reader,
                buffer.bind_one(reader.as_object(), "readinto1", vm)?,
                vm,
            )
        }

        #[pymethod]
        fn write(
            &self,
            buffer: PairForwardArgs<ArgBytesLike>,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            let writer = self.writer(vm)?;
            BufferedWritable::write(
                &*writer,
                buffer.bind_one(writer.as_object(), "write", vm)?,
                vm,
            )
        }

        #[pymethod]
        fn flush(&self, vm: &VirtualMachine) -> PyResult<()> {
            self.writer(vm)?.flush_impl(vm)
        }

        #[pymethod]
        fn readable(&self, vm: &VirtualMachine) -> PyResult {
            self.reader(vm)?.call_raw_noargs("readable", vm)
        }

        #[pymethod]
        fn writable(&self, vm: &VirtualMachine) -> PyResult {
            self.writer(vm)?.call_raw_noargs("writable", vm)
        }

        #[pygetset]
        fn closed(&self, vm: &VirtualMachine) -> PyResult {
            self.write
                .load_owned()
                .ok_or_else(|| {
                    vm.new_runtime_error("the BufferedRWPair object is being garbage-collected")
                })?
                .closed_impl(vm)
        }

        #[pymethod]
        fn isatty(&self, vm: &VirtualMachine) -> PyResult {
            let res = self.writer(vm)?.call_raw_noargs("isatty", vm)?;
            if res.is(&vm.ctx.false_value) {
                self.reader(vm)?.call_raw_noargs("isatty", vm)
            } else {
                Ok(res)
            }
        }

        #[pymethod]
        fn close(&self, vm: &VirtualMachine) -> PyResult {
            let write_res = self
                .writer(vm)
                .and_then(|writer| vm.call_method(writer.as_object(), "close", ()))
                .map(drop);
            let read_res = self
                .reader(vm)
                .and_then(|reader| vm.call_method(reader.as_object(), "close", ()));
            exception_chain(write_res, read_res)
        }
    }

    #[derive(FromArgs)]
    struct TextIOWrapperArgs {
        #[pyarg(any, optional)]
        encoding: Option<ArgNulFreeStr>,
        // Clinic passes errors through as an object for the implementation to validate.
        #[pyarg(any, optional)]
        errors: Option<PyObjectRef>,
        // Decode and reject NULs in the binder, but validate the value after binding.
        #[pyarg(any, optional)]
        newline: Option<ArgNulFreeStr>,
        #[pyarg(any, default = ArgIntoBool::FALSE, py_default = "False")]
        line_buffering: ArgIntoBool,
        #[pyarg(any, default = ArgIntoBool::FALSE, py_default = "False")]
        write_through: ArgIntoBool,
    }

    #[derive(FromArgs)]
    struct TextIOWrapperReconfigureArgs {
        #[pyarg(named, optional)]
        encoding: Option<PyStrRef>,
        #[pyarg(named, optional)]
        errors: Option<PyStrRef>,
        // Omitted leaves newline unchanged. None selects universal newlines.
        #[pyarg(named, optional, py_default = "None")]
        newline: OptionalOption<PyStrRef>,
        #[pyarg(named, optional)]
        line_buffering: Option<PyObjectRef>,
        #[pyarg(named, optional)]
        write_through: Option<PyObjectRef>,
    }

    #[derive(Debug, Copy, Clone, Default, PartialEq)]
    enum Newlines {
        #[default]
        Universal,
        Passthrough,
        Lf,
        Cr,
        Crlf,
    }

    impl Newlines {
        /// returns position where the new line starts if found, otherwise position at which to
        /// continue the search after more is read into the buffer
        fn find_newline(self, s: &Wtf8) -> Result<usize, usize> {
            let len = s.len();
            match self {
                Self::Universal | Self::Lf => s.find("\n".as_ref()).map(|p| p + 1).ok_or(len),
                Self::Passthrough => {
                    let bytes = s.as_bytes();
                    memchr::memchr2(b'\n', b'\r', bytes)
                        .map(|p| {
                            let nl_len =
                                if bytes[p] == b'\r' && bytes.get(p + 1).copied() == Some(b'\n') {
                                    2
                                } else {
                                    1
                                };
                            p + nl_len
                        })
                        .ok_or(len)
                }
                Self::Cr => s.find("\r".as_ref()).map(|p| p + 1).ok_or(len),
                Self::Crlf => {
                    // s[searched..] == remaining
                    let mut searched = 0;
                    let mut remaining = s.as_bytes();
                    loop {
                        match memchr::memchr(b'\r', remaining) {
                            Some(p) => match remaining.get(p + 1) {
                                Some(&ch_after_cr) => {
                                    if ch_after_cr == b'\n' {
                                        break Ok(searched + p + 2);
                                    }
                                    let pos_after = p + 1;
                                    searched += pos_after;
                                    remaining = &remaining[pos_after..];
                                    continue;
                                }
                                None => break Err(searched + p),
                            },
                            None => break Err(len),
                        }
                    }
                }
            }
        }
    }

    impl TryFromObject for Newlines {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            let nl = if vm.is_none(&obj) {
                Self::Universal
            } else {
                let s = obj.downcast::<PyStr>().map_err(|obj| {
                    vm.new_type_error(format!(
                        "newline argument must be str or None, not {}",
                        obj.class().name()
                    ))
                })?;
                let wtf8 = s.as_wtf8();
                if !wtf8.is_utf8() {
                    let repr = s.repr(vm)?.as_str().to_owned();
                    return Err(vm.new_value_error(format!("illegal newline value: {repr}")));
                }
                let s_str = wtf8.as_str().expect("checked utf8");
                Self::from_utf8(s_str, vm)?
            };
            Ok(nl)
        }
    }

    impl Newlines {
        fn from_utf8(s: &str, vm: &VirtualMachine) -> PyResult<Self> {
            match s {
                "" => Ok(Self::Passthrough),
                "\n" => Ok(Self::Lf),
                "\r" => Ok(Self::Cr),
                "\r\n" => Ok(Self::Crlf),
                _ => Err(vm.new_value_error(format!("illegal newline value: {s}"))),
            }
        }
    }

    /// A length of or index into a UTF-8 string, measured in both chars and bytes
    #[derive(Debug, Default, Copy, Clone)]
    struct Utf8size {
        bytes: usize,
        chars: usize,
    }

    impl Utf8size {
        fn len_pystr(s: &Py<PyStr>) -> Self {
            Self {
                bytes: s.byte_len(),
                chars: s.char_len(),
            }
        }

        fn len_str(s: &Wtf8) -> Self {
            Self {
                bytes: s.len(),
                chars: s.code_points().count(),
            }
        }
    }

    impl core::ops::Add for Utf8size {
        type Output = Self;

        #[inline]
        fn add(mut self, rhs: Self) -> Self {
            self += rhs;
            self
        }
    }

    impl core::ops::AddAssign for Utf8size {
        #[inline]
        fn add_assign(&mut self, rhs: Self) {
            self.bytes += rhs.bytes;
            self.chars += rhs.chars;
        }
    }

    impl core::ops::Sub for Utf8size {
        type Output = Self;

        #[inline]
        fn sub(mut self, rhs: Self) -> Self {
            self -= rhs;
            self
        }
    }

    impl core::ops::SubAssign for Utf8size {
        #[inline]
        fn sub_assign(&mut self, rhs: Self) {
            self.bytes -= rhs.bytes;
            self.chars -= rhs.chars;
        }
    }

    mod text_encoders {
        use super::{PendingWrite, Py, PyResult, PyStr, PyUtf8Str, VirtualMachine};
        use crate::codecs::{ErrorsHandler, PyEncodeContext};
        use crate::common::encodings::{ascii, latin_1, utf8, utf16, utf32};

        type EncodeFn = fn(&EncodeInput<'_>) -> PyResult<Vec<u8>>;

        #[derive(Debug)]
        pub(super) struct NativeTextEncoder {
            encode: EncodeFn,
            pub(super) ascii_compatible: bool,
            accepts_all_scalars: bool,
        }

        struct EncodeInput<'a> {
            text: &'a Py<PyStr>,
            errors: ErrorsHandler<'a>,
            start_of_stream: bool,
            vm: &'a VirtualMachine,
        }

        impl EncodeInput<'_> {
            fn context(&self, name: &'static str) -> PyEncodeContext<'_> {
                PyEncodeContext::new(name, self.text, self.vm)
            }
        }

        impl NativeTextEncoder {
            const fn new(
                encode: EncodeFn,
                ascii_compatible: bool,
                accepts_all_scalars: bool,
            ) -> Self {
                Self {
                    encode,
                    ascii_compatible,
                    accepts_all_scalars,
                }
            }

            pub(super) fn from_name(name: &str) -> Option<&'static Self> {
                // Like CPython's encodefuncs, use the codec's canonical name.
                const ENCODERS: [(&str, NativeTextEncoder); 9] = [
                    ("ascii", NativeTextEncoder::new(ascii_encode, true, false)),
                    (
                        "iso8859-1",
                        NativeTextEncoder::new(latin1_encode, true, false),
                    ),
                    ("utf-8", NativeTextEncoder::new(utf8_encode, true, true)),
                    (
                        "utf-16-be",
                        NativeTextEncoder::new(utf16be_encode, false, true),
                    ),
                    (
                        "utf-16-le",
                        NativeTextEncoder::new(utf16le_encode, false, true),
                    ),
                    ("utf-16", NativeTextEncoder::new(utf16_encode, false, true)),
                    (
                        "utf-32-be",
                        NativeTextEncoder::new(utf32be_encode, false, true),
                    ),
                    (
                        "utf-32-le",
                        NativeTextEncoder::new(utf32le_encode, false, true),
                    ),
                    ("utf-32", NativeTextEncoder::new(utf32_encode, false, true)),
                ];
                ENCODERS
                    .iter()
                    .find_map(|(encoding, entry)| (*encoding == name).then_some(entry))
            }

            // Valid inputs cannot invoke a registered Python error handler.
            pub(super) fn can_encode_without_callback(&self, text: &Py<PyStr>) -> bool {
                text.kind().is_ascii() || (self.accepts_all_scalars && text.is_utf8())
            }

            pub(super) fn encode(
                &self,
                text: &Py<PyStr>,
                errors: &Py<PyUtf8Str>,
                start_of_stream: bool,
                vm: &VirtualMachine,
            ) -> PyResult<PendingWrite> {
                // CPython passes the error name to native encoders as a C string.
                let prefix = errors
                    .as_str()
                    .split_once('\0')
                    .map(|(name, _)| vm.ctx.new_utf8_str(name));
                let bytes = (self.encode)(&EncodeInput {
                    text,
                    errors: ErrorsHandler::new(Some(prefix.as_deref().unwrap_or(errors)), vm),
                    start_of_stream,
                    vm,
                })?;
                Ok(PendingWrite::Bytes(vm.ctx.new_bytes(bytes)))
            }
        }

        fn ascii_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            ascii::encode(input.context(ascii::ENCODING_NAME), &input.errors)
        }

        fn latin1_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            latin_1::encode(input.context(latin_1::ENCODING_NAME), &input.errors)
        }

        fn utf8_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            utf8::encode(input.context(utf8::ENCODING_NAME), &input.errors)
        }

        fn utf16be_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            utf16::encode(
                input.context(utf16::ENCODING_NAME_BE),
                &input.errors,
                utf16::ByteOrder::Big,
                false,
            )
        }

        fn utf16le_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            utf16::encode(
                input.context(utf16::ENCODING_NAME_LE),
                &input.errors,
                utf16::ByteOrder::Little,
                false,
            )
        }

        fn utf16_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            if input.start_of_stream {
                utf16::encode(
                    input.context(utf16::ENCODING_NAME),
                    &input.errors,
                    utf16::ByteOrder::Native,
                    true,
                )
            } else if cfg!(target_endian = "little") {
                utf16le_encode(input)
            } else {
                utf16be_encode(input)
            }
        }

        fn utf32be_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            utf32::encode(
                input.context(utf32::ENCODING_NAME_BE),
                &input.errors,
                utf32::ByteOrder::Big,
                false,
            )
        }

        fn utf32le_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            utf32::encode(
                input.context(utf32::ENCODING_NAME_LE),
                &input.errors,
                utf32::ByteOrder::Little,
                false,
            )
        }

        fn utf32_encode(input: &EncodeInput<'_>) -> PyResult<Vec<u8>> {
            if input.start_of_stream {
                utf32::encode(
                    input.context(utf32::ENCODING_NAME),
                    &input.errors,
                    utf32::ByteOrder::Native,
                    true,
                )
            } else if cfg!(target_endian = "little") {
                utf32le_encode(input)
            } else {
                utf32be_encode(input)
            }
        }
    }

    use text_encoders::NativeTextEncoder;

    type TextEncoder = (PyObjectRef, Option<&'static NativeTextEncoder>);

    #[derive(Debug)]
    struct TextIOData {
        encoder: Option<TextEncoder>,
        encoding_start_of_stream: bool,
        decoder: Option<PyObjectRef>,
        errors: PyUtf8StrRef,
        newline: Newlines,
        chunk_size: usize,
        seekable: bool,
        has_read1: bool,
        // these are more state than configuration
        pending: PendingWrites,
        telling: bool,
        snapshot: Option<(PyObjectRef, PyBytesRef)>,
        decoded_chars: Option<PyStrRef>,
        // number of characters we've consumed from decoded_chars
        decoded_chars_used: Utf8size,
        b2cratio: f64,
    }

    #[derive(Debug, Default)]
    struct PendingWrites {
        num_bytes: usize,
        data: PendingWritesData,
    }

    #[derive(Debug, Default)]
    enum PendingWritesData {
        #[default]
        None,
        One(PendingWrite),
        Many(Vec<PendingWrite>),
    }

    #[derive(Debug)]
    enum PendingWrite {
        Utf8(PyStrRef),
        Bytes(PyBytesRef),
    }

    impl PendingWrite {
        fn into_object(self) -> PyObjectRef {
            match self {
                Self::Utf8(s) => s.into_object(),
                Self::Bytes(b) => b.into_object(),
            }
        }

        fn as_bytes(&self) -> &[u8] {
            match self {
                Self::Utf8(s) => s.as_bytes(),
                Self::Bytes(b) => b.as_bytes(),
            }
        }
    }

    impl PendingWrites {
        fn entries(&self) -> &[PendingWrite] {
            match &self.data {
                PendingWritesData::None => &[],
                PendingWritesData::One(write) => core::slice::from_ref(write),
                PendingWritesData::Many(writes) => writes,
            }
        }

        fn trace_entries(&self, tracer: &mut TraverseFn<'_>) {
            for write in self.entries() {
                match write {
                    PendingWrite::Utf8(s) => s.traverse(tracer),
                    PendingWrite::Bytes(b) => b.traverse(tracer),
                }
            }
        }

        fn into_gc_objects(self, out: &mut Vec<PyObjectRef>) {
            match self.data {
                PendingWritesData::None => {}
                PendingWritesData::One(write) => out.push(write.into_object()),
                PendingWritesData::Many(writes) => {
                    out.extend(writes.into_iter().map(PendingWrite::into_object));
                }
            }
        }

        fn push(&mut self, write: PendingWrite) {
            self.num_bytes += write.as_bytes().len();
            self.data = match core::mem::take(&mut self.data) {
                PendingWritesData::None => PendingWritesData::One(write),
                PendingWritesData::One(write1) => PendingWritesData::Many(vec![write1, write]),
                PendingWritesData::Many(mut v) => {
                    v.push(write);
                    PendingWritesData::Many(v)
                }
            }
        }
        fn into_bytes(self, vm: &VirtualMachine) -> PyBytesRef {
            let Self { num_bytes, data } = self;
            let buf = match data {
                PendingWritesData::None => Vec::new(),
                PendingWritesData::One(PendingWrite::Bytes(b)) => return b,
                PendingWritesData::One(write) => write.as_bytes().to_vec(),
                PendingWritesData::Many(writes) => {
                    let mut buf = Vec::with_capacity(num_bytes);
                    for chunk in writes {
                        buf.extend_from_slice(chunk.as_bytes());
                    }
                    buf
                }
            };
            PyBytes::from(buf).into_ref(&vm.ctx)
        }
    }

    #[derive(Default, Debug)]
    struct TextIOCookie {
        start_pos: Offset,
        dec_flags: i32,
        bytes_to_feed: i32,
        chars_to_skip: i32,
        need_eof: bool,
        // chars_to_skip but utf8 bytes
        bytes_to_skip: i32,
    }

    impl TextIOCookie {
        const START_POS_OFF: usize = 0;
        const DEC_FLAGS_OFF: usize = Self::START_POS_OFF + core::mem::size_of::<Offset>();
        const BYTES_TO_FEED_OFF: usize = Self::DEC_FLAGS_OFF + 4;
        const CHARS_TO_SKIP_OFF: usize = Self::BYTES_TO_FEED_OFF + 4;
        const NEED_EOF_OFF: usize = Self::CHARS_TO_SKIP_OFF + 4;
        const BYTES_TO_SKIP_OFF: usize = Self::NEED_EOF_OFF + 1;
        const BYTE_LEN: usize = Self::BYTES_TO_SKIP_OFF + 4;

        fn parse(cookie: &BigInt) -> Option<Self> {
            let (_, mut buf) = cookie.to_bytes_le();
            if buf.len() > Self::BYTE_LEN {
                return None;
            }
            buf.resize(Self::BYTE_LEN, 0);
            let buf: &[u8; Self::BYTE_LEN] = buf.as_array()?;
            macro_rules! get_field {
                ($t:ty, $off:ident) => {
                    <$t>::from_ne_bytes(*buf[Self::$off..].first_chunk().unwrap())
                };
            }
            Some(Self {
                start_pos: get_field!(Offset, START_POS_OFF),
                dec_flags: get_field!(i32, DEC_FLAGS_OFF),
                bytes_to_feed: get_field!(i32, BYTES_TO_FEED_OFF),
                chars_to_skip: get_field!(i32, CHARS_TO_SKIP_OFF),
                need_eof: get_field!(u8, NEED_EOF_OFF) != 0,
                bytes_to_skip: get_field!(i32, BYTES_TO_SKIP_OFF),
            })
        }

        fn build(&self) -> BigInt {
            let mut buf = [0; Self::BYTE_LEN];
            macro_rules! set_field {
                ($field:expr, $off:ident) => {{
                    let field = $field;
                    buf[Self::$off..][..core::mem::size_of_val(&field)]
                        .copy_from_slice(&field.to_ne_bytes())
                }};
            }
            set_field!(self.start_pos, START_POS_OFF);
            set_field!(self.dec_flags, DEC_FLAGS_OFF);
            set_field!(self.bytes_to_feed, BYTES_TO_FEED_OFF);
            set_field!(self.chars_to_skip, CHARS_TO_SKIP_OFF);
            set_field!(self.need_eof as u8, NEED_EOF_OFF);
            set_field!(self.bytes_to_skip, BYTES_TO_SKIP_OFF);
            BigInt::from_signed_bytes_le(&buf)
        }

        fn set_decoder_state(&self, decoder: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if self.start_pos == 0 && self.dec_flags == 0 {
                vm.call_method(decoder, "reset", ())?;
            } else {
                vm.call_method(
                    decoder,
                    "setstate",
                    ((vm.ctx.new_bytes(vec![]), self.dec_flags),),
                )?;
            }
            Ok(())
        }

        const fn num_to_skip(&self) -> Utf8size {
            Utf8size {
                bytes: self.bytes_to_skip as usize,
                chars: self.chars_to_skip as usize,
            }
        }

        const fn set_num_to_skip(&mut self, num: Utf8size) {
            self.bytes_to_skip = num.bytes as i32;
            self.chars_to_skip = num.chars as i32;
        }
    }

    // Only Ready publishes a buffer into the lock-free RawCell.  During
    // construction the same references are owned by Partial instead, so
    // buffer inquiries can observe them without enabling normal I/O.
    #[derive(Debug)]
    enum TextIOState {
        Partial {
            buffer: Option<PyObjectRef>,
            data: TextIOData,
        },
        // Initialization has cleared the old Python references, but the
        // chunk size and newly queued output still exist independently.
        Cleared {
            pending: PendingWrites,
            chunk_size: usize,
        },
        Ready(TextIOData),
    }

    impl Default for TextIOState {
        fn default() -> Self {
            Self::Cleared {
                pending: PendingWrites::default(),
                chunk_size: 0,
            }
        }
    }

    impl TextIOState {
        fn data(&self) -> Option<&TextIOData> {
            match self {
                Self::Partial { data, .. } => Some(data),
                Self::Cleared { .. } => None,
                Self::Ready(data) => Some(data),
            }
        }

        fn data_mut(&mut self) -> Option<&mut TextIOData> {
            match self {
                Self::Partial { data, .. } => Some(data),
                Self::Cleared { .. } => None,
                Self::Ready(data) => Some(data),
            }
        }
    }

    #[pyattr]
    #[pyclass(name = "TextIOWrapper", base = _TextIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct TextIOWrapper {
        _base: _TextIOBase,
        buffer: RawCell,
        #[pymember]
        encoding: RawCell,
        #[pymember]
        line_buffering: AtomicBool,
        #[pymember]
        write_through: AtomicBool,
        data: PyThreadMutex<TextIOState>,
        #[pymember(writable)]
        _finalizing: AtomicBool,
    }

    // SAFETY: Each visited field owns a separate Python reference. The data
    // guard prevents mutation during traversal; no Python callbacks run here.
    unsafe impl Traverse for TextIOWrapper {
        fn traverse(&self, tracer: &mut TraverseFn<'_>) {
            self.buffer.traverse(tracer);
            self.encoding.traverse(tracer);
            if let Ok(state) = self.data.try_lock() {
                if let TextIOState::Partial { buffer, .. } = &*state {
                    buffer.traverse(tracer);
                }
                if let TextIOState::Cleared { pending, .. } = &*state {
                    pending.trace_entries(tracer);
                }
                if let Some(data) = state.data() {
                    if let Some((encoder, _)) = &data.encoder {
                        encoder.traverse(tracer);
                    }
                    data.decoder.traverse(tracer);
                    data.errors.traverse(tracer);
                    data.decoded_chars.traverse(tracer);
                    if let Some((flags, input)) = &data.snapshot {
                        flags.traverse(tracer);
                        input.traverse(tracer);
                    }
                    data.pending.trace_entries(tracer);
                }
            }
        }

        fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
            out.extend(self.buffer.store(None));
            let data = match core::mem::take(&mut self.data).into_inner() {
                TextIOState::Partial { buffer, data } => {
                    out.extend(buffer);
                    Some(data)
                }
                TextIOState::Cleared { pending, .. } => {
                    pending.into_gc_objects(out);
                    None
                }
                TextIOState::Ready(data) => Some(data),
            };
            out.extend(self.encoding.store(None));
            if let Some(data) = data {
                out.extend(data.encoder.map(|(encoder, _)| encoder));
                out.extend(data.decoder);
                out.extend(data.decoded_chars.map(PyRef::into_object));
                data.pending.into_gc_objects(out);
                if let Some((flags, input)) = data.snapshot {
                    out.push(flags);
                    out.push(input.into_object());
                }
                out.push(data.errors.into_object());
            }
        }
    }

    impl Default for TextIOWrapper {
        fn default() -> Self {
            Self {
                _base: _TextIOBase::default(),
                buffer: RawCell::new_empty(),
                encoding: RawCell::new_empty(),
                line_buffering: AtomicBool::new(false),
                write_through: AtomicBool::new(false),
                data: PyThreadMutex::default(),
                _finalizing: AtomicBool::new(false),
            }
        }
    }

    #[derive(FromArgs)]
    struct TextIOWrapperInitArgs {
        #[pyarg(any)]
        buffer: PyObjectRef,
        #[pyarg(flatten)]
        args: TextIOWrapperArgs,
    }

    impl TextIOWrapper {
        fn init(
            zelf: &Py<Self>,
            TextIOWrapperInitArgs { buffer, args }: TextIOWrapperInitArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // Clinic argument binding, including both truth conversions, has
            // completed. Mark the receiver uninitialized before validation,
            // but retain the previous fields until validation is successful.
            zelf.begin_init(vm)?;

            if args.encoding.is_none() && vm.state.config.settings.warn_default_encoding {
                warn_missing_encoding(1, vm)?;
            }

            let errors = match args.errors {
                Some(errors) => {
                    let errors = errors.downcast::<PyStr>().map_err(|errors| {
                        vm.new_type_error(format!(
                            "TextIOWrapper() argument 'errors' must be str or None, not {}",
                            errors.class().slot_name()
                        ))
                    })?;
                    let errors = errors.into_object().try_into_value::<PyUtf8StrRef>(vm)?;
                    Self::check_error_name(&errors, vm)?;
                    // CPython's io_check_errors validates registered handlers
                    // at construction only in development mode.
                    if vm.state.config.settings.dev_mode
                        && vm.state.filesystem_codec_ready.load(Ordering::Acquire)
                        && !vm.state.finalizing.load(Ordering::Acquire)
                    {
                        vm.state.codec_registry.lookup_error(errors.as_str(), vm)?;
                    }
                    errors
                }
                None => identifier_utf8!(vm, strict).to_owned(),
            };
            let newline = match args.newline {
                Some(newline) => Newlines::from_utf8(newline.as_str(), vm)?,
                None => Newlines::default(),
            };
            zelf.clear_for_init(vm)?;
            let encoding =
                Self::resolve_encoding(args.encoding.map(ArgNulFreeStr::into_utf8_ref), vm)?;
            zelf.encoding.store(Some(encoding.clone().into()));
            let codec = match Self::lookup_text_codec(encoding.as_str(), vm) {
                Ok(codec) => codec,
                Err(err) => {
                    zelf.encoding.store(None);
                    return Err(err);
                }
            };

            zelf.line_buffering
                .store(args.line_buffering.into_bool(), Ordering::Relaxed);
            zelf.write_through
                .store(args.write_through.into_bool(), Ordering::Relaxed);
            let new_data = TextIOData {
                encoder: None,
                encoding_start_of_stream: false,
                decoder: None,
                errors: errors.clone(),
                newline,
                chunk_size: 8192,
                seekable: false,
                has_read1: false,
                pending: PendingWrites::default(),
                telling: false,
                snapshot: None,
                decoded_chars: None,
                decoded_chars_used: Utf8size::default(),
                b2cratio: 0.0,
            };
            let previous = {
                let mut state = zelf.lock_opt(vm)?;
                let previous = core::mem::replace(
                    &mut *state,
                    TextIOState::Partial {
                        buffer: Some(buffer.clone()),
                        data: new_data,
                    },
                );
                let old_buffer = zelf.buffer.store(None);
                (previous, old_buffer)
            };
            drop(previous);
            zelf.set_coders(&codec, &errors, vm)?;
            drop(codec);
            // CPython probes the original argument for seekable/read1, but
            // the codec and BOM callbacks use the current receiver buffer.
            let seekable = vm.call_method(&buffer, "seekable", ())?.try_to_bool(vm)?;
            {
                let mut data = zelf.lock_data(vm)?;
                data.seekable = seekable;
                data.telling = seekable;
            }
            let has_read1 = vm.get_attribute_opt(&buffer, "read1")?.is_some();
            {
                let mut data = zelf.lock_data(vm)?;
                data.has_read1 = has_read1;
                data.encoding_start_of_stream = false;
            }
            zelf.fix_encoder_state(vm)?;
            zelf.finish_init(vm)
        }
    }

    impl TextIOWrapper {
        fn begin_init(&self, vm: &VirtualMachine) -> PyResult<()> {
            let mut state = self.lock_opt(vm)?;
            if matches!(&*state, TextIOState::Ready(_))
                && let TextIOState::Ready(data) = core::mem::take(&mut *state)
            {
                *state = TextIOState::Partial {
                    buffer: self.buffer.store(None),
                    data,
                };
            }
            Ok(())
        }

        fn clear_for_init(&self, vm: &VirtualMachine) -> PyResult<()> {
            let (buffer, data, pending) = {
                let mut state = self.lock_opt(vm)?;
                let chunk_size = match &*state {
                    TextIOState::Cleared { chunk_size, .. } => *chunk_size,
                    _ => state.data().map_or(0, |data| data.chunk_size),
                };
                match core::mem::replace(
                    &mut *state,
                    TextIOState::Cleared {
                        pending: PendingWrites::default(),
                        chunk_size,
                    },
                ) {
                    TextIOState::Partial { buffer, data } => (buffer, Some(data), None),
                    TextIOState::Cleared { pending, .. } => (None, None, Some(pending)),
                    TextIOState::Ready(data) => (self.buffer.store(None), Some(data), None),
                }
            };
            drop(buffer);
            self.encoding.store(None);
            if let Some(data) = data {
                data.clear();
            }
            drop(pending);
            Ok(())
        }

        fn finish_init(&self, vm: &VirtualMachine) -> PyResult<()> {
            let mut state = self.lock_opt(vm)?;
            if matches!(&*state, TextIOState::Partial { .. })
                && let TextIOState::Partial { buffer, data } = core::mem::take(&mut *state)
            {
                *state = TextIOState::Ready(data);
                // The buffer is published last, under the same data guard.
                self.buffer.store(buffer);
            } else if matches!(&*state, TextIOState::Cleared { .. }) {
                return Err(vm.new_value_error("I/O operation on uninitialized object"));
            }
            Ok(())
        }

        fn buffer_access_safe(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            if let Some(buffer) = self.buffer.load_owned() {
                return Ok(buffer);
            }
            let state = self.lock_opt(vm)?;
            match &*state {
                TextIOState::Partial { buffer, .. } => buffer
                    .clone()
                    .ok_or_else(|| vm.new_value_error("I/O operation on uninitialized object")),
                TextIOState::Cleared { .. } => {
                    Err(vm.new_value_error("I/O operation on uninitialized object"))
                }
                TextIOState::Ready(_) => text_buffer(&self.buffer, vm),
            }
        }

        fn initialized_buffer(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            if let Some(buffer) = self.buffer.load_owned() {
                return Ok(buffer);
            }
            // None may mean initialization, detachment, or a racing init.
            // Checking data first preserves uninitialized-before-detached.
            let _data = self.lock(vm)?;
            text_buffer(&self.buffer, vm)
        }

        fn lock_opt(&self, vm: &VirtualMachine) -> PyResult<PyThreadMutexGuard<'_, TextIOState>> {
            #[cfg(feature = "threading")]
            if vm.state.finalizing.load(Ordering::Acquire) {
                return shutdown_io_lock(&self.data, vm, "reentrant call inside textio", || {
                    let Some(buffer) = self.buffer.load_owned() else {
                        return "<_io.TextIOWrapper>".to_owned();
                    };
                    let (class_name, raw) =
                        if let Some(buffer) = buffer.downcast_ref::<BufferedWriter>() {
                            (BufferedWriter::CLASS_NAME, buffer.raw.load_owned())
                        } else if let Some(buffer) = buffer.downcast_ref::<BufferedReader>() {
                            (BufferedReader::CLASS_NAME, buffer.raw.load_owned())
                        } else if let Some(buffer) = buffer.downcast_ref::<BufferedRandom>() {
                            (BufferedRandom::CLASS_NAME, buffer.raw.load_owned())
                        } else {
                            return format!("<{}>", buffer.class().slot_name());
                        };
                    shutdown_buffer_description(class_name, raw, vm)
                });
            }
            lock_detached(&self.data, vm)
                .ok_or_else(|| vm.new_runtime_error("reentrant call inside textio"))
        }

        fn lock(&self, vm: &VirtualMachine) -> PyResult<PyMappedThreadMutexGuard<'_, TextIOData>> {
            let lock = self.lock_opt(vm)?;
            PyThreadMutexGuard::try_map(lock, |state| match state {
                TextIOState::Ready(data) => Some(data),
                TextIOState::Partial { .. } | TextIOState::Cleared { .. } => None,
            })
            .map_err(|_| vm.new_value_error("I/O operation on uninitialized object"))
        }

        fn lock_existing_data(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyMappedThreadMutexGuard<'_, TextIOData>>> {
            let lock = self.lock_opt(vm)?;
            Ok(PyThreadMutexGuard::try_map(lock, TextIOState::data_mut).ok())
        }

        fn lock_data(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<PyMappedThreadMutexGuard<'_, TextIOData>> {
            self.lock_existing_data(vm)?
                .ok_or_else(|| vm.new_value_error("I/O operation on uninitialized object"))
        }

        fn lock_attached(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<PyMappedThreadMutexGuard<'_, TextIOData>> {
            let data = self.lock(vm)?;
            if self.buffer.deref().is_none() {
                return Err(vm.new_value_error("underlying buffer has been detached"));
            }
            Ok(data)
        }

        // Python subclasses can finalize on their last reference. Return the
        // replaced value out of the guard's scope before releasing it, in the
        // same order as CPython's Py_XSETREF / Py_CLEAR operations.
        // These are internal state updates for operations which already
        // checked initialization: a callback may have left retained data
        // in Partial by catching an early initialization failure.
        fn set_decoded_chars(&self, chars: Option<PyStrRef>, vm: &VirtualMachine) -> PyResult<()> {
            let _ = {
                let mut data = self.lock_data(vm)?;
                core::mem::replace(&mut data.decoded_chars, chars)
            };
            self.lock_data(vm)?.decoded_chars_used = Utf8size::default();
            Ok(())
        }

        fn set_snapshot(
            &self,
            snapshot: Option<(PyObjectRef, PyBytesRef)>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let _ = {
                let mut data = self.lock_data(vm)?;
                core::mem::replace(&mut data.snapshot, snapshot)
            };
            Ok(())
        }

        fn append_decoded_chars(
            prefix: PyStrRef,
            decoded: PyStrRef,
            vm: &VirtualMachine,
        ) -> PyResult<PyStrRef> {
            // PyUnicode_AppendAndDel uses exact empty string shortcuts,
            // not arbitrary empty str subclasses.
            if prefix.is_empty() && prefix.class().is(vm.ctx.types.str_type) {
                return Ok(decoded);
            }
            if decoded.is_empty() && decoded.class().is(vm.ctx.types.str_type) {
                return Ok(prefix);
            }
            let len = prefix
                .byte_len()
                .checked_add(decoded.byte_len())
                .ok_or_else(|| vm.new_overflow_error("strings are too large to concat"))?;
            let mut joined = Wtf8Buf::new();
            joined
                .try_reserve_exact(len)
                .map_err(|_| vm.no_memory_error())?;
            joined.push_wtf8(prefix.as_wtf8());
            joined.push_wtf8(decoded.as_wtf8());
            // Release the inputs before processing the snapshot: either may
            // be a str subclass carrying a finalizer.
            drop(prefix);
            drop(decoded);
            Ok(vm.ctx.new_str(joined))
        }

        fn write_pending(&self, vm: &VirtualMachine) -> PyResult<()> {
            let pending = {
                let mut data = self.lock(vm)?;
                if data.pending.num_bytes == 0 {
                    return Ok(());
                }
                core::mem::take(&mut data.pending)
            };
            self.write_pending_bytes(pending, vm)
        }

        fn write_pending_bytes(&self, pending: PendingWrites, vm: &VirtualMachine) -> PyResult<()> {
            let bytes: PyObjectRef = pending.into_bytes(vm).into();
            // Retain only the in-flight bytes across retries: buffer.write()
            // can reenter the wrapper and queue separate pending writes.
            loop {
                let result = {
                    let buffer = self.buffer_access_safe(vm)?;
                    vm.call_method(&buffer, "write", (bytes.clone(),))
                };
                if trap_eintr(result, vm)?.is_some() {
                    return Ok(());
                }
            }
        }

        // A callback can catch an initialization failure after the old state
        // has been cleared. CPython still returns the character count for a
        // small buffered write, but an actual flush must report buffer errors.
        #[cold]
        fn finish_write_without_data(
            &self,
            chunk: Option<PendingWrite>,
            flush: bool,
            write_through: bool,
            char_len: usize,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            let bytes_len = chunk.as_ref().map_or(0, |chunk| chunk.as_bytes().len());
            let mut state = self.lock_opt(vm)?;
            // If a write callback leaves a cleared wrapper, CPython retains
            // newly queued bytes until another initialization or finalization.
            // Consult the current state again after every lock-free flush.
            fn pending_and_size(state: &mut TextIOState) -> (&mut PendingWrites, usize) {
                match state {
                    TextIOState::Cleared {
                        pending,
                        chunk_size,
                    } => (pending, *chunk_size),
                    TextIOState::Ready(data) | TextIOState::Partial { data, .. } => {
                        (&mut data.pending, data.chunk_size)
                    }
                }
            }
            while {
                let (pending, chunk_size) = pending_and_size(&mut state);
                bytes_len >= chunk_size && pending.num_bytes > 0
            } {
                let pending = core::mem::take(pending_and_size(&mut state).0);
                drop(state);
                self.write_pending_bytes(pending, vm)?;
                state = self.lock_opt(vm)?;
            }
            if bytes_len != 0 {
                pending_and_size(&mut state).0.push(chunk.unwrap());
            } else {
                drop(state);
                drop(chunk);
                state = self.lock_opt(vm)?;
            }
            let (pending, chunk_size) = pending_and_size(&mut state);
            let pending = if pending.num_bytes != 0
                && (pending.num_bytes >= chunk_size || flush || write_through)
            {
                Some(core::mem::take(pending))
            } else {
                None
            };
            drop(state);
            if let Some(pending) = pending {
                self.write_pending_bytes(pending, vm)?;
            }
            if flush {
                let buffer = self.buffer_access_safe(vm)?;
                vm.call_method(&buffer, "flush", ())?;
            }
            if let Some(data) = self.lock_existing_data(vm)? {
                self.reset_after_write(data, vm)?;
            }
            Ok(char_len)
        }

        #[inline(always)]
        fn reset_after_write<'a>(
            &'a self,
            mut textio: PyMappedThreadMutexGuard<'a, TextIOData>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            // Only a seekable/telling read creates a snapshot. A write
            // invalidates that logical position and, independently, resets
            // the decoder even when no snapshot was present. Preserve the
            // release order because decoded chars may have a finalizer.
            if textio.snapshot.is_some() {
                let chars = textio.decoded_chars.take();
                drop(textio);
                drop(chars);
                let Some(mut data) = self.lock_existing_data(vm)? else {
                    return Ok(());
                };
                data.decoded_chars_used = Utf8size::default();
                let snapshot = data.snapshot.take();
                drop(data);
                drop(snapshot);
                let Some(data) = self.lock_existing_data(vm)? else {
                    return Ok(());
                };
                textio = data;
            }
            let decoder = textio.decoder.clone();
            drop(textio);
            if let Some(decoder) = decoder {
                vm.call_method(&decoder, "reset", ())?;
            }
            Ok(())
        }

        fn read_chunk_retry(&self, size_hint: usize, vm: &VirtualMachine) -> PyResult<bool> {
            loop {
                if let Some(eof) = trap_eintr(self.read_chunk(size_hint, vm), vm)? {
                    return Ok(eof);
                }
            }
        }

        // No TextIOData borrow may cross a Python callback. In particular, a
        // raw read can detach this wrapper and a decoder can seek it again.
        // Keep the callback's receiver alive, then update the current state.
        fn read_chunk(&self, size_hint: usize, vm: &VirtualMachine) -> PyResult<bool> {
            let (decoder, telling) = {
                let data = self.lock_data(vm)?;
                let decoder = data
                    .decoder
                    .clone()
                    .ok_or_else(|| new_unsupported_operation("not readable", vm))?;
                (decoder, data.telling)
            };
            let dec_state = if telling {
                let state = vm.call_method(&decoder, "getstate", ())?;
                let (buffer, flags) = unpack_decoder_state(&state, vm)?;
                Some((decoder_state_buffer(buffer, vm)?, flags.clone()))
            } else {
                None
            };
            let (method, chunk_size) = {
                let data = self.lock_data(vm)?;
                let size_hint = if size_hint > 0 {
                    (data.b2cratio.max(1.0) * size_hint as f64) as usize
                } else {
                    size_hint
                };
                (
                    if data.has_read1 { "read1" } else { "read" },
                    core::cmp::max(data.chunk_size, size_hint),
                )
            };
            let buffer = self.buffer_access_safe(vm)?;
            let input_chunk = vm.call_method(&buffer, method, (chunk_size,))?;
            let buf = ArgBytesLike::try_from_borrowed_object(vm, &input_chunk).map_err(|_| {
                vm.new_type_error(format!(
                    "underlying {}() should have returned a bytes-like object, not '{}'",
                    method,
                    input_chunk.class().name()
                ))
            })?;
            let nbytes = buf.len();
            let decoder = self
                .lock_data(vm)?
                .decoder
                .clone()
                .ok_or_else(|| new_unsupported_operation("not readable", vm))?;
            let decoded = vm
                .call_method(&decoder, "decode", (input_chunk.clone(), nbytes == 0))
                .and_then(|decoded| check_decoded(decoded, vm));
            // textiowrapper_read_chunk releases the decode export before
            // replacing decoded_chars and acquiring the snapshot's input.
            drop(buf);
            let decoded = decoded?;
            let char_len = decoded.char_len();
            self.set_decoded_chars(Some(decoded), vm)?;
            let telling = {
                let mut data = self.lock_data(vm)?;
                data.b2cratio = if char_len > 0 {
                    nbytes as f64 / char_len as f64
                } else {
                    0.0
                };
                data.telling
            };
            if telling && let Some((dec_buffer, dec_flags)) = dec_state {
                // PyBytes_Concat uses exact empty operand shortcuts. For
                // normal reads the decoder buffer is empty and the raw input
                // is exact bytes; retain it instead of copying the chunk.
                let next_input = match input_chunk.downcast_ref::<PyBytes>() {
                    Some(input)
                        if input.class().is(vm.ctx.types.bytes_type)
                            && dec_buffer.as_bytes().is_empty() =>
                    {
                        input.to_owned()
                    }
                    Some(input)
                        if input.class().is(vm.ctx.types.bytes_type)
                            && input.as_bytes().is_empty()
                            && dec_buffer.class().is(vm.ctx.types.bytes_type) =>
                    {
                        dec_buffer
                    }
                    _ => {
                        let bytes = crate::bytes_inner::concat_buffers(
                            dec_buffer.as_object(),
                            &input_chunk,
                            vm,
                        )?;
                        vm.ctx.new_bytes(bytes)
                    }
                };
                self.set_snapshot(Some((dec_flags, next_input)), vm)?;
            }
            Ok(nbytes == 0 && char_len == 0)
        }

        fn check_error_name(errors: &Py<PyUtf8Str>, vm: &VirtualMachine) -> PyResult<()> {
            if errors.as_pystr().contains_nuls() {
                cold_path();
                return Err(nul_char_error(vm));
            }
            Ok(())
        }

        fn bool_from_index(value: &PyObject, vm: &VirtualMachine) -> PyResult<bool> {
            let int = value.try_index(vm)?;
            let value: core::ffi::c_long = int
                .try_to_primitive(vm)
                .map_err(|_| vm.new_overflow_error("Python int too large to convert to C long"))?;
            Ok(value != 0)
        }

        fn resolve_encoding(
            encoding: Option<PyUtf8StrRef>,
            vm: &VirtualMachine,
        ) -> PyResult<PyUtf8StrRef> {
            // Callers decide whether to warn; stdio initialization does not.
            // CPython obtains the locale encoding in native code, without
            // importing or calling the mutable Python locale module.
            let locale_encoding = || {
                #[cfg(all(feature = "host_env", any(unix, windows, target_os = "wasi")))]
                let name = rustpython_host_env::locale::encoding_name();
                #[cfg(not(all(feature = "host_env", any(unix, windows, target_os = "wasi"))))]
                let name = "utf-8";
                vm.ctx.new_utf8_str(name)
            };
            let encoding = match encoding {
                None if vm.state.config.settings.utf8_mode > 0 => {
                    identifier_utf8!(vm, utf_8).to_owned()
                }
                Some(enc) if enc.as_str() == "locale" => locale_encoding(),
                Some(enc) => enc,
                None => locale_encoding(),
            };
            if encoding.as_pystr().contains_nuls() {
                cold_path();
                return Err(nul_char_error(vm));
            }
            Ok(encoding)
        }

        fn lookup_text_codec(encoding: &str, vm: &VirtualMachine) -> PyResult<PyCodec> {
            let codec = vm.state.codec_registry.lookup(encoding, vm)?;
            if !codec.is_text_codec(vm)? {
                return Err(vm.new_lookup_error(format!(
                    "'{encoding}' is not a text encoding; use codecs.open() to handle arbitrary codecs"
                )));
            }
            Ok(codec)
        }

        fn wrap_newline_decoder(
            decoder: PyObjectRef,
            newline: Newlines,
            vm: &VirtualMachine,
        ) -> PyResult<PyObjectRef> {
            if let Newlines::Universal | Newlines::Passthrough = newline {
                let args = IncrementalNewlineDecoderArgs {
                    decoder,
                    translate: if matches!(newline, Newlines::Universal) {
                        ArgIntoBool::TRUE
                    } else {
                        ArgIntoBool::FALSE
                    },
                    errors: OptionalArg::Missing,
                };
                let decoder = IncrementalNewlineDecoder::default().into_ref(&vm.ctx);
                Py::<IncrementalNewlineDecoder>::__init__(&decoder, args, vm)?;
                Ok(decoder.into())
            } else {
                Ok(decoder)
            }
        }

        fn codec_encode_func(
            codec: &PyCodec,
            vm: &VirtualMachine,
        ) -> PyResult<Option<&'static NativeTextEncoder>> {
            let encoding_name = vm.get_attribute_opt(codec.as_tuple().as_object(), "name")?;
            Ok(encoding_name.and_then(|name| {
                let name = name.downcast_ref::<PyStr>()?;
                NativeTextEncoder::from_name(name.to_str()?)
            }))
        }

        fn reconfigure_coders(
            &self,
            encoding: &str,
            errors: &Py<PyUtf8Str>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let codec = Self::lookup_text_codec(encoding, vm)?;
            self.set_coders(&codec, errors, vm)
        }

        // Both construction and reconfiguration publish each codec before
        // further callbacks, just like _textiowrapper_set_{decoder,encoder}.
        fn set_coders(
            &self,
            codec: &PyCodec,
            errors: &Py<PyUtf8Str>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let errors = errors.to_owned().into_wtf8();
            // Codec lookup and every callback may detach or replace the
            // buffer. Own only the receiver of the current call.
            let readable = self.call_buffer_noargs("readable", vm)?.try_to_bool(vm)?;
            if readable {
                let _ = {
                    let mut data = self.lock_data(vm)?;
                    data.decoder.take()
                };
                let decoder = codec.get_incremental_decoder(Some(errors.clone()), vm)?;
                let (previous, newline) = {
                    let mut data = self.lock_data(vm)?;
                    (data.decoder.replace(decoder.clone()), data.newline)
                };
                drop(previous);
                let decoder = Self::wrap_newline_decoder(decoder, newline, vm)?;
                let _ = {
                    let mut data = self.lock_data(vm)?;
                    data.decoder.replace(decoder)
                };
            }

            let writable = self.call_buffer_noargs("writable", vm)?.try_to_bool(vm)?;
            if writable {
                let _ = {
                    let mut data = self.lock_data(vm)?;
                    data.encoder.take()
                };
                let encoder = codec.get_incremental_encoder(Some(errors), vm)?;
                let _ = {
                    let mut data = self.lock_data(vm)?;
                    data.encoder.replace((encoder, None))
                };
                let encode_func = Self::codec_encode_func(codec, vm)?;
                if let Some((_, func)) = self.lock_data(vm)?.encoder.as_mut() {
                    *func = encode_func;
                }
            }
            Ok(())
        }

        fn call_buffer_noargs(&self, method: &str, vm: &VirtualMachine) -> PyResult {
            let buffer = self.buffer_access_safe(vm)?;
            vm.call_method(&buffer, method, ())
        }

        fn fix_encoder_state(&self, vm: &VirtualMachine) -> PyResult<()> {
            {
                let mut data = self.lock_data(vm)?;
                if !data.seekable || data.encoder.is_none() {
                    return Ok(());
                }
                // CPython sets the flag before tell(); a failing tell leaves
                // the new encoder at the start of the stream.
                data.encoding_start_of_stream = true;
            }
            let at_start = {
                let pos = self.call_buffer_noargs("tell", vm)?;
                vm.bool_eq(&pos, vm.ctx.new_int(0).as_ref())?
            };
            if at_start {
                return Ok(());
            }
            // tell() and the comparison can call Python. Use the current
            // encoder, not a reference captured before these callbacks.
            let encoder = {
                let mut data = self.lock_data(vm)?;
                data.encoding_start_of_stream = false;
                data.encoder
                    .as_ref()
                    .map(|(encoder, _)| encoder.clone())
                    .ok_or_else(|| new_unsupported_operation("not writable", vm))?
            };
            vm.call_method(&encoder, "setstate", (0,))?;
            Ok(())
        }
    }

    fn text_buffer(cell: &RawCell, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        cell.load_owned()
            .ok_or_else(|| vm.new_value_error("underlying buffer has been detached"))
    }

    fn textio_encoding(cell: &RawCell, vm: &VirtualMachine) -> PyResult<PyUtf8StrRef> {
        let obj = cell
            .load_owned()
            .ok_or_else(|| vm.new_value_error("I/O operation on uninitialized object"))?;
        obj.downcast::<PyUtf8Str>().map_err(|obj| {
            vm.new_type_error(format!(
                "encoding must be a str, not '{}'",
                obj.class().name()
            ))
        })
    }

    #[pyclass(with(Iterable, IterNext), flags(BASETYPE, HAS_WEAKREF, HEAPTYPE))]
    impl Py<TextIOWrapper> {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if let Some(wrapper) = zelf.downcast_ref::<TextIOWrapper>() {
                wrapper._finalizing.store(true, Ordering::Relaxed);
            }
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pyslot]
        fn slot_alloc(cls: PyTypeRef, _nitems: usize, vm: &VirtualMachine) -> PyResult {
            TextIOWrapper::default()
                .into_ref_with_type(vm, cls)
                .map(Into::into)
        }

        #[pymethod]
        fn __init__(zelf: &Self, args: TextIOWrapperInitArgs, vm: &VirtualMachine) -> PyResult<()> {
            TextIOWrapper::init(zelf, args, vm)
        }

        #[pymethod]
        #[inline]
        fn __repr__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            let zelf = zelf
                .downcast_ref::<TextIOWrapper>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            TextIOWrapper::repr(zelf, vm)
        }

        fn check_attached_open(&self, vm: &VirtualMachine) -> PyResult<()> {
            let buffer = self.initialized_buffer(vm)?;
            let closed = if self.class().is(TextIOWrapper::class(&vm.ctx)) {
                file_closed(&buffer, vm)?
            } else {
                vm.get_attribute_opt(self.as_object(), "closed")?
                    .map(|value| value.try_to_bool(vm))
                    .transpose()?
                    .unwrap_or(false)
            };
            if closed {
                return Err(vm.new_value_error("I/O operation on closed file."));
            }
            Ok(())
        }

        #[pymethod]
        fn reconfigure(
            &self,
            args: TextIOWrapperReconfigureArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            self.check_attached_open(vm)?;
            let change_codec = args.encoding.is_some()
                || args.errors.is_some()
                || matches!(args.newline, OptionalArg::Present(_));
            if change_codec && self.lock(vm)?.decoded_chars.is_some() {
                return Err(new_unsupported_operation(
                    "It is not possible to set the encoding or newline of stream after the first read",
                    vm,
                ));
            }
            let newline = match args.newline {
                OptionalArg::Present(Some(nl)) => Some(Newlines::try_from_object(vm, nl.into())?),
                OptionalArg::Present(None) => Some(Newlines::default()),
                OptionalArg::Missing => None,
            };
            let line_buffering = args
                .line_buffering
                .as_deref()
                .map(|value| TextIOWrapper::bool_from_index(value, vm))
                .transpose()?
                .unwrap_or_else(|| self.line_buffering.load(Ordering::Relaxed));
            let write_through = args
                .write_through
                .as_deref()
                .map(|value| TextIOWrapper::bool_from_index(value, vm))
                .transpose()?
                .unwrap_or_else(|| self.write_through.load(Ordering::Relaxed));

            vm.call_method(self.as_object(), "flush", ())?;
            {
                let mut data = self.lock_data(vm)?;
                data.b2cratio = 0.0;
                if let Some(newline) = newline {
                    data.newline = newline;
                }
            }

            if change_codec {
                let current_errors = self.lock_data(vm)?.errors.clone();
                // CPython validates Unicode types before checking the read buffer, but
                // does not convert either name to UTF-8 until after flushing.
                let encoding: Option<PyUtf8StrRef> = args
                    .encoding
                    .map(|enc| enc.into_object().try_into_value(vm))
                    .transpose()?;
                let errors: Option<PyUtf8StrRef> = args
                    .errors
                    .map(|errs| errs.into_object().try_into_value(vm))
                    .transpose()?;
                let has_encoding = encoding.is_some();
                let encoding = match encoding {
                    Some(enc) if enc.as_str() == "locale" => {
                        TextIOWrapper::resolve_encoding(Some(enc), vm)?
                    }
                    Some(enc) => enc,
                    None => textio_encoding(&self.encoding, vm)?,
                };
                let errors = errors.unwrap_or_else(|| {
                    if has_encoding {
                        identifier_utf8!(vm, strict).to_owned()
                    } else {
                        current_errors
                    }
                });
                // CPython retains the full Python strings for the public
                // properties, but passes their UTF-8 C strings to codecs.
                // The codec, not reconfigure(), resolves the error handler.
                let encoding_name = encoding
                    .as_str()
                    .split_once('\0')
                    .map_or(encoding.as_str(), |(name, _)| name);
                let codec_errors = errors
                    .as_str()
                    .split_once('\0')
                    .map(|(name, _)| vm.ctx.new_utf8_str(name));
                self.reconfigure_coders(
                    encoding_name,
                    codec_errors.as_deref().unwrap_or(&errors),
                    vm,
                )?;
                self.encoding.store(Some(encoding.clone().into()));
                let _ = {
                    let mut data = self.lock_data(vm)?;
                    core::mem::replace(&mut data.errors, errors)
                };
                self.set_decoded_chars(None, vm)?;
                self.set_snapshot(None, vm)?;
                self.fix_encoder_state(vm)?;
            }

            self.line_buffering.store(line_buffering, Ordering::Relaxed);
            self.write_through.store(write_through, Ordering::Relaxed);
            Ok(())
        }

        #[pymethod]
        fn detach(zelf: PyRef<TextIOWrapper>, vm: &VirtualMachine) -> PyResult {
            vm.call_method(zelf.as_object(), "flush", ())?;
            // Transfer the current buffer, including one retained after a
            // failed initialization during the flush. Do not publish Partial.
            let mut state = zelf.lock_opt(vm)?;
            match &mut *state {
                TextIOState::Ready(_) => zelf
                    .buffer
                    .store(None)
                    .ok_or_else(|| vm.new_value_error("underlying buffer has been detached")),
                TextIOState::Partial { buffer, .. } => buffer
                    .take()
                    .ok_or_else(|| vm.new_value_error("I/O operation on uninitialized object")),
                TextIOState::Cleared { .. } => {
                    Err(vm.new_value_error("I/O operation on uninitialized object"))
                }
            }
        }

        #[pymethod]
        fn seekable(&self, vm: &VirtualMachine) -> PyResult {
            self.call_buffer_noargs("seekable", vm)
        }

        #[pymethod]
        fn readable(&self, vm: &VirtualMachine) -> PyResult {
            self.call_buffer_noargs("readable", vm)
        }

        #[pymethod]
        fn writable(&self, vm: &VirtualMachine) -> PyResult {
            self.call_buffer_noargs("writable", vm)
        }

        #[pygetset]
        fn buffer(&self, vm: &VirtualMachine) -> PyResult {
            self.buffer_access_safe(vm)
        }

        #[pygetset]
        fn newlines(&self, vm: &VirtualMachine) -> PyResult<Option<PyObjectRef>> {
            let decoder = self.lock_attached(vm)?.decoder.clone();
            let Some(decoder) = decoder else {
                return Ok(None);
            };
            vm.get_attribute_opt(&decoder, "newlines")
        }

        #[pygetset(name = "_CHUNK_SIZE")]
        fn chunksize(&self, vm: &VirtualMachine) -> PyResult<usize> {
            Ok(self.lock_attached(vm)?.chunk_size)
        }

        #[pygetset(setter, name = "_CHUNK_SIZE")]
        fn set_chunksize(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
            let PySetterValue::Assign(object_value) = value else {
                let class = self.class();
                let type_name = class.slot_name();
                let end = type_name.floor_char_boundary(type_name.len().min(100));
                return Err(vm.new_attribute_error(format!(
                    "attribute '_CHUNK_SIZE' of '{}' objects cannot be deleted",
                    &type_name[..end]
                )));
            };
            drop(self.lock_attached(vm)?);

            let integer = object_value.try_index(vm)?;

            let chunk_size = integer.try_to_primitive::<isize>(vm).map_err(|_| {
                let class = object_value.class();
                let type_name = class.name();
                let mut end = type_name.len().min(200);
                while !type_name.is_char_boundary(end) {
                    end -= 1;
                }
                vm.new_value_error(format!(
                    "cannot fit '{}' into an index-sized integer",
                    &type_name[..end]
                ))
            })?;

            if chunk_size <= 0 {
                return Err(vm.new_value_error("a strictly positive integer is required"));
            }

            let chunk_size = usize::try_from(chunk_size)
                .map_err(|_| vm.new_value_error("a strictly positive integer is required"))?;

            let mut textio = self.lock(vm)?;
            textio.chunk_size = chunk_size;
            Ok(())
        }

        #[pymethod]
        fn seek(
            zelf: PyRef<TextIOWrapper>,
            cookie: PyObjectRef,
            whence: SeekWhenceArg,
            vm: &VirtualMachine,
        ) -> PyResult {
            let how = whence.whence.into_primitive();

            let reset_encoder = |encoder, start_of_stream| {
                let result = if start_of_stream {
                    vm.call_method(encoder, "reset", ())
                } else {
                    vm.call_method(encoder, "setstate", (0,))
                };
                if let Ok(mut data) = zelf.lock_data(vm) {
                    data.encoding_start_of_stream = start_of_stream;
                }
                result
            };

            zelf.check_attached_open(vm)?;
            if !zelf.lock(vm)?.seekable {
                return Err(new_unsupported_operation(
                    "underlying stream is not seekable",
                    vm,
                ));
            }

            let cookie = match how {
                // SEEK_SET
                0 => cookie,
                // SEEK_CUR
                1 => {
                    if vm.bool_eq(&cookie, vm.ctx.new_int(0).as_ref())? {
                        vm.call_method(zelf.as_object(), "tell", ())?
                    } else {
                        return Err(new_unsupported_operation(
                            "can't do nonzero cur-relative seeks",
                            vm,
                        ));
                    }
                }
                // SEEK_END
                2 => {
                    if vm.bool_eq(&cookie, vm.ctx.new_int(0).as_ref())? {
                        vm.call_method(zelf.as_object(), "flush", ())?;
                        let decoder = {
                            zelf.set_decoded_chars(None, vm)?;
                            zelf.set_snapshot(None, vm)?;
                            zelf.lock_data(vm)?.decoder.clone()
                        };
                        if let Some(decoder) = decoder {
                            vm.call_method(&decoder, "reset", ())?;
                        }
                        let res = {
                            let buffer = zelf.buffer_access_safe(vm)?;
                            vm.call_method(&buffer, "seek", (0, 2))?
                        };
                        if zelf.lock_data(vm)?.encoder.is_some() {
                            let start_of_stream = vm.bool_eq(&res, vm.ctx.new_int(0).as_ref())?;
                            // The comparison can replace the encoder. As in CPython,
                            // resolve it after the comparison, not before it.
                            let encoder = zelf
                                .lock_data(vm)?
                                .encoder
                                .as_ref()
                                .map(|(encoder, _)| encoder.clone())
                                .ok_or_else(|| new_unsupported_operation("not writable", vm))?;
                            reset_encoder(&encoder, start_of_stream)?;
                        }
                        return Ok(res);
                    }
                    return Err(new_unsupported_operation(
                        "can't do nonzero end-relative seeks",
                        vm,
                    ));
                }
                _ => {
                    return Err(
                        vm.new_value_error(format!("invalid whence ({how}, should be 0, 1 or 2)"))
                    );
                }
            };
            use crate::types::PyComparisonOp;
            if cookie.rich_compare_bool(vm.ctx.new_int(0).as_ref(), PyComparisonOp::Lt, vm)? {
                return Err(
                    vm.new_value_error(format!("negative seek position {}", cookie.repr(vm)?))
                );
            }
            vm.call_method(zelf.as_object(), "flush", ())?;
            let cookie_obj = cookie;
            let cookie = {
                let value = cookie_obj.try_int(vm)?;
                if value.as_bigint().sign() == rustpython_bigint::Sign::Minus {
                    return Err(vm.new_overflow_error("can't convert negative int to unsigned"));
                }
                TextIOCookie::parse(value.as_bigint())
                    .ok_or_else(|| vm.new_overflow_error("int too big to convert"))?
            };
            {
                let buffer = zelf.buffer_access_safe(vm)?;
                vm.call_method(&buffer, "seek", (cookie.start_pos,))?;
            }
            let decoder = {
                zelf.set_decoded_chars(None, vm)?;
                zelf.set_snapshot(None, vm)?;
                zelf.lock_data(vm)?.decoder.clone()
            };
            if let Some(decoder) = decoder {
                cookie.set_decoder_state(&decoder, vm)?;
            }
            if cookie.chars_to_skip != 0 {
                let input_chunk = {
                    let buffer = zelf.buffer_access_safe(vm)?;
                    vm.call_method(&buffer, "read", (cookie.bytes_to_feed,))?
                };
                let input_chunk: PyBytesRef = input_chunk.downcast().map_err(|obj| {
                    vm.new_type_error(format!(
                        "underlying read() should have returned a bytes object, not '{}'",
                        obj.class().name()
                    ))
                })?;
                let decoder = {
                    zelf.set_snapshot(
                        Some((cookie.dec_flags.to_pyobject(vm), input_chunk.clone())),
                        vm,
                    )?;
                    zelf.lock_data(vm)?
                        .decoder
                        .clone()
                        .ok_or_else(|| vm.new_value_error("invalid cookie"))?
                };
                let decoded = vm.call_method(&decoder, "decode", (input_chunk, cookie.need_eof))?;
                let decoded = check_decoded(decoded, vm)?;
                // The position is stored both as a count of characters and as
                // an offset in bytes, so both have to land inside what was
                // just decoded: everything read back from here indexes it.
                let num_to_skip = cookie.num_to_skip();
                let pos_is_valid = num_to_skip.chars <= decoded.char_len()
                    && decoded.as_wtf8().is_code_point_boundary(num_to_skip.bytes);
                zelf.set_decoded_chars(Some(decoded), vm)?;
                if !pos_is_valid {
                    return Err(vm.new_os_error("can't restore logical file position"));
                }
                zelf.lock_data(vm)?.decoded_chars_used = num_to_skip;
            } else {
                zelf.set_snapshot(
                    Some((cookie.dec_flags.to_pyobject(vm), vm.ctx.new_bytes(vec![]))),
                    vm,
                )?;
            }
            let encoder = zelf.lock_data(vm)?.encoder.clone();
            if let Some((encoder, _)) = encoder {
                let start_of_stream = cookie.start_pos == 0 && cookie.dec_flags == 0;
                reset_encoder(&encoder, start_of_stream)?;
            }
            Ok(cookie_obj)
        }

        #[pymethod]
        fn tell(zelf: PyRef<TextIOWrapper>, vm: &VirtualMachine) -> PyResult {
            zelf.check_attached_open(vm)?;
            {
                let data = zelf.lock(vm)?;
                if !data.seekable {
                    return Err(new_unsupported_operation(
                        "underlying stream is not seekable",
                        vm,
                    ));
                }
                if !data.telling {
                    return Err(vm.new_os_error("telling position disabled by next() call"));
                }
            }
            zelf.write_pending(vm)?;
            vm.call_method(zelf.as_object(), "flush", ())?;
            let buffer = zelf.buffer_access_safe(vm)?;
            let pos = vm.call_method(&buffer, "tell", ())?;
            let snapshot = {
                let state = zelf.lock_opt(vm)?;
                let Some(data) = state.data() else {
                    return Ok(pos);
                };
                match (&data.decoder, &data.snapshot) {
                    (Some(_), Some(snapshot)) => pos
                        .class()
                        .is(vm.ctx.types.int_type)
                        .then(|| (snapshot.clone(), data.decoded_chars_used)),
                    _ => return Ok(pos),
                }
            };
            // Converting or releasing a non-exact int can run Python. Only
            // an exact int lets us reuse the snapshot without locking again.
            let pos = Offset::try_from_object(vm, pos)?;
            let ((dec_flags, next_input), decoded_chars_used) = match snapshot {
                Some(snapshot) => snapshot,
                None => {
                    let state = zelf.lock_opt(vm)?;
                    let Some(data) = state.data() else {
                        return Ok(pos.to_pyobject(vm));
                    };
                    match (&data.decoder, &data.snapshot) {
                        (Some(_), Some(snapshot)) => (snapshot.clone(), data.decoded_chars_used),
                        _ => return Ok(pos.to_pyobject(vm)),
                    }
                }
            };
            // Read-side snapshots own the opaque flag. Like the C "i"
            // conversion, interpret it only when constructing a cookie.
            let flags_are_int = dec_flags.downcast_ref::<PyInt>().is_some();
            let flags = decoder_state_flags(&dec_flags, vm)?;
            drop(dec_flags);
            let decoded_chars_used = if flags_are_int {
                decoded_chars_used
            } else {
                zelf.lock_data(vm)?.decoded_chars_used
            };
            let mut cookie = TextIOCookie {
                start_pos: pos - next_input.as_bytes().len() as Offset,
                dec_flags: flags,
                ..Default::default()
            };
            if decoded_chars_used.bytes == 0 {
                return Ok(cookie.build().to_pyobject(vm));
            }
            // A callback may replace the decoder. Like CPython, resolve the
            // current decoder for each call, owning only that call's receiver.
            let current_decoder = || {
                zelf.lock_data(vm)?
                    .decoder
                    .clone()
                    .ok_or_else(|| new_unsupported_operation("not readable", vm))
            };
            let decoder_getstate = || {
                let decoder = current_decoder()?;
                let state = vm.call_method(&decoder, "getstate", ())?;
                let (buffer, flags) = unpack_decoder_state(&state, vm)?;
                // DECODER_GETSTATE parses "Oi" before checking the buffer type.
                let flags = decoder_state_flags(flags, vm)?;
                Ok((decoder_state_buffer(buffer, vm)?, flags))
            };
            let decoder_decode = |b: &[u8]| {
                let decoder = current_decoder()?;
                let decoded =
                    vm.call_method(&decoder, "decode", (vm.ctx.new_bytes(b.to_vec()),))?;
                let decoded = check_decoded(decoded, vm)?;
                Ok(Utf8size::len_pystr(&decoded))
            };
            let saved_state = vm.call_method(current_decoder()?.as_object(), "getstate", ())?;
            let replay = {
                let next_input = next_input;
                (|| -> PyResult<()> {
                    let b2cratio = zelf.lock_data(vm)?.b2cratio;
                    let mut num_to_skip = decoded_chars_used;
                    // The ratio can come from a longer chunk than the current input.
                    let mut skip_bytes = ((b2cratio * num_to_skip.chars as f64) as isize)
                        .min(next_input.as_bytes().len() as isize);
                    let mut skip_back = 1;
                    while skip_bytes > 0 {
                        cookie.set_decoder_state(current_decoder()?.as_object(), vm)?;
                        let input = &next_input.as_bytes()[..skip_bytes as usize];
                        let n_decoded = decoder_decode(input)?;
                        if n_decoded.chars <= num_to_skip.chars {
                            let (dec_buffer, dec_flags) = decoder_getstate()?;
                            if dec_buffer.as_bytes().is_empty() {
                                cookie.dec_flags = dec_flags;
                                num_to_skip -= n_decoded;
                                break;
                            }
                            skip_bytes -= dec_buffer.as_bytes().len() as isize;
                            skip_back = 1;
                        } else {
                            skip_bytes -= skip_back;
                            skip_back *= 2;
                        }
                    }
                    if skip_bytes <= 0 {
                        skip_bytes = 0;
                        cookie.set_decoder_state(current_decoder()?.as_object(), vm)?;
                    }
                    let skip_bytes = skip_bytes as usize;

                    cookie.start_pos += skip_bytes as Offset;
                    cookie.set_num_to_skip(num_to_skip);

                    if num_to_skip.chars != 0 {
                        let mut n_decoded = Utf8size::default();
                        let mut input = next_input.as_bytes();
                        input = &input[skip_bytes..];
                        while !input.is_empty() {
                            let (byte1, rest) = input.split_at(1);
                            let n = decoder_decode(byte1)?;
                            n_decoded += n;
                            cookie.bytes_to_feed += 1;
                            let (dec_buffer, dec_flags) = decoder_getstate()?;
                            if dec_buffer.as_bytes().is_empty()
                                && n_decoded.chars <= num_to_skip.chars
                            {
                                cookie.start_pos += cookie.bytes_to_feed as Offset;
                                num_to_skip -= n_decoded;
                                cookie.dec_flags = dec_flags;
                                cookie.bytes_to_feed = 0;
                                n_decoded = Utf8size::default();
                            }
                            if n_decoded.chars >= num_to_skip.chars {
                                break;
                            }
                            input = rest;
                        }
                        if input.is_empty() {
                            let decoded = vm.call_method(
                                current_decoder()?.as_object(),
                                "decode",
                                (vm.ctx.new_bytes(vec![]), true),
                            )?;
                            let decoded = check_decoded(decoded, vm)?;
                            let final_decoded_chars = n_decoded.chars + decoded.char_len();
                            cookie.need_eof = true;
                            if final_decoded_chars < num_to_skip.chars {
                                return Err(
                                    vm.new_os_error("can't reconstruct logical file position")
                                );
                            }
                        }
                    }
                    cookie.set_num_to_skip(num_to_skip);
                    Ok(())
                })()
            };
            // Restore the live decoder even if replay failed. A failed
            // restoration takes precedence, with the replay error as context.
            let restore = current_decoder()
                .and_then(|decoder| vm.call_method(&decoder, "setstate", (saved_state,)));
            exception_chain(replay, restore)?;
            Ok(cookie.build().to_pyobject(vm))
        }

        #[pygetset]
        fn name(&self, vm: &VirtualMachine) -> PyResult {
            self.buffer_access_safe(vm)?.get_attr("name", vm)
        }

        #[pygetset]
        fn errors(&self, vm: &VirtualMachine) -> PyResult<PyUtf8StrRef> {
            Ok(self.lock(vm)?.errors.clone())
        }

        #[pymethod]
        fn fileno(&self, vm: &VirtualMachine) -> PyResult {
            self.call_buffer_noargs("fileno", vm)
        }

        #[pymethod]
        fn read(&self, size: OptionalSize, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            self.check_attached_open(vm)?;
            let mut textio = self.lock(vm)?;
            if textio.decoder.is_none() {
                return Err(new_unsupported_operation("not readable", vm));
            }
            if textio.pending.num_bytes > 0 {
                let pending = core::mem::take(&mut textio.pending);
                drop(textio);
                self.write_pending_bytes(pending, vm)?;
                textio = self.lock_data(vm)?;
            }

            let s = if let Some(mut remaining) = size.to_usize() {
                let mut result = textio.get_decoded_chars(remaining, vm);
                remaining -= result.char_len();
                drop(textio);
                let mut chunks: Option<Vec<PyObjectRef>> = None;
                while remaining > 0 {
                    if self.read_chunk_retry(remaining, vm)? {
                        break;
                    }
                    // CPython switches to Unicode_Join after a successful
                    // chunk read, even if only one nonempty chunk is returned.
                    let chunks = chunks.get_or_insert_with(Vec::new);
                    if !result.is_empty() {
                        chunks.try_reserve(1).map_err(|_| vm.no_memory_error())?;
                        chunks.push(result.into_object());
                    } else {
                        drop(result);
                    }
                    result = self.lock_data(vm)?.get_decoded_chars(remaining, vm);
                    remaining -= result.char_len();
                }
                if let Some(mut chunks) = chunks {
                    chunks.try_reserve(1).map_err(|_| vm.no_memory_error())?;
                    chunks.push(result.into_object());
                    PyStr::join_items(vm.ctx.empty_str, &chunks, vm)?
                } else {
                    result
                }
            } else {
                drop(textio);
                let buffer = self.buffer_access_safe(vm)?;
                let bytes = vm.call_method(&buffer, "read", ())?;
                if vm.is_none(&bytes) {
                    return Err(vm
                        .new_os_subtype_error(
                            vm.ctx.exceptions.blocking_io_error.to_owned(),
                            None,
                            "Read returned None.",
                        )
                        .upcast());
                }
                let decoder = self
                    .lock_data(vm)?
                    .decoder
                    .clone()
                    .ok_or_else(|| new_unsupported_operation("not readable", vm))?;
                let decoded = vm.call_method(&decoder, "decode", (bytes, true))?;
                let decoded = check_decoded(decoded, vm)?;
                let prefix = self.lock_data(vm)?.get_decoded_chars(usize::MAX, vm);
                let ret = TextIOWrapper::append_decoded_chars(prefix, decoded, vm)?;
                let has_snapshot = self.lock_data(vm)?.snapshot.is_some();
                if has_snapshot {
                    self.set_decoded_chars(None, vm)?;
                    self.set_snapshot(None, vm)?;
                }
                ret
            };
            Ok(s)
        }

        #[pymethod]
        fn write(&self, text: PyStrRef, vm: &VirtualMachine) -> PyResult<usize> {
            self.check_attached_open(vm)?;
            // Keep the native encoder's argument alive until its bytes are
            // queued and the stream lock has been released, including on error.
            let native_input;
            let _original_arg;
            let mut release_replacement = false;
            let mut textio = self.lock(vm)?;

            if textio.encoder.is_none() {
                return Err(new_unsupported_operation("not writable", vm));
            }
            let char_len = text.char_len();
            let replace_nl = match textio.newline {
                Newlines::Cr => Some("\r"),
                Newlines::Crlf => Some("\r\n"),
                Newlines::Universal if cfg!(windows) => Some("\r\n"),
                _ => None,
            };
            let has_lf = (replace_nl.is_some() || self.line_buffering.load(Ordering::Relaxed))
                && text.as_wtf8().contains_code_point('\n'.into());
            let chunk = if let Some(replace_nl) = replace_nl.filter(|_| has_lf) {
                if text.class().is(vm.ctx.types.str_type) {
                    PyStr::from(text.as_wtf8().replace("\n".as_ref(), replace_nl.as_ref()))
                        .into_ref(&vm.ctx)
                } else {
                    // CPython invokes replace on a str subclass when newline
                    // translation is required. Let it run without the state lock.
                    drop(textio);
                    let translated =
                        vm.call_method(text.as_object(), "replace", ("\n", replace_nl))?;
                    let translated = translated.downcast::<PyStr>().map_err(|obj| {
                        vm.new_type_error(format!(
                            "replace() should return a str object, not '{}'",
                            obj.class().name()
                        ))
                    })?;
                    // The call owns the original argument through write. A
                    // distinct replacement belongs only to this encoding
                    // operation, and may have a finalizer of its own.
                    release_replacement =
                        !translated.is(&text) && !translated.class().is(vm.ctx.types.str_type);
                    textio = self.lock_data(vm)?;
                    translated
                }
            } else {
                // Keep a subclass argument alive without changing the owner
                // transferred to the common encoder path.
                if !text.class().is(vm.ctx.types.str_type) {
                    _original_arg = text.clone();
                }
                text
            };
            let write_through = self.write_through.load(Ordering::Relaxed);
            let flush = self.line_buffering.load(Ordering::Relaxed)
                && (has_lf || chunk.as_wtf8().contains_code_point('\r'.into()));
            let Some((encoder, encode_func)) = textio.encoder.as_ref() else {
                // A translated str subclass may finalize when this call fails.
                drop(textio);
                return Err(new_unsupported_operation("not writable", vm));
            };
            let chunk = if let Some(encode_func) = *encode_func {
                // ASCII-compatible encodings can retain short ASCII text directly.
                if encode_func.ascii_compatible
                    && chunk.kind().is_ascii()
                    && chunk.char_len() <= textio.chunk_size
                {
                    textio.encoding_start_of_stream = false;
                    PendingWrite::Utf8(chunk)
                } else if encode_func.can_encode_without_callback(&chunk) {
                    // Keep encoding and the BOM transition in the same critical
                    // section as queuing, so concurrent valid writes cannot
                    // observe the same initial encoder state.
                    native_input = chunk;
                    let encoded = encode_func.encode(
                        &native_input,
                        &textio.errors,
                        textio.encoding_start_of_stream,
                        vm,
                    );
                    textio.encoding_start_of_stream = false;
                    if release_replacement {
                        // CPython releases a distinct text temporary after
                        // encoding, before queuing the encoded bytes.
                        drop(textio);
                        drop(native_input);
                        let encoded = encoded?;
                        let Some(data) = self.lock_existing_data(vm)? else {
                            return self.finish_write_without_data(
                                Some(encoded),
                                flush,
                                write_through,
                                char_len,
                                vm,
                            );
                        };
                        textio = data;
                        encoded
                    } else {
                        encoded?
                    }
                } else {
                    let encoded = {
                        let errors = textio.errors.clone();
                        native_input = chunk;
                        let start = textio.encoding_start_of_stream;
                        // Registered error handlers and the saved error name's
                        // finalizer may reenter or reinitialize the stream.
                        drop(textio);
                        encode_func.encode(&native_input, &errors, start, vm)
                    };
                    let mut current = self.lock_existing_data(vm);
                    // CPython consumes the native BOM state even when encode fails.
                    if let Ok(Some(data)) = &mut current {
                        data.encoding_start_of_stream = false;
                    }
                    if release_replacement {
                        drop(current);
                        drop(native_input);
                        let encoded = encoded?;
                        current = self.lock_existing_data(vm);
                        let Some(data) = current? else {
                            return self.finish_write_without_data(
                                Some(encoded),
                                flush,
                                write_through,
                                char_len,
                                vm,
                            );
                        };
                        textio = data;
                        encoded
                    } else {
                        let encoded = encoded?;
                        let Some(data) = current? else {
                            return self.finish_write_without_data(
                                Some(encoded),
                                flush,
                                write_through,
                                char_len,
                                vm,
                            );
                        };
                        textio = data;
                        encoded
                    }
                }
            } else {
                let encoded = {
                    let encoder = encoder.clone();
                    drop(textio);
                    let b = vm.call_method(&encoder, "encode", (chunk.clone(),))?;
                    b.downcast::<PyBytes>()
                        .map(PendingWrite::Bytes)
                        .or_else(|obj| {
                            // TODO: not sure if encode() returning the str it was passed is officially
                            // supported or just a quirk of how the CPython code is written
                            if obj.is(&chunk) {
                                Ok(PendingWrite::Utf8(chunk))
                            } else {
                                Err(vm.new_type_error(format!(
                                    "encoder should return a bytes object, not '{}'",
                                    obj.class().name()
                                )))
                            }
                        })?
                };
                let Some(data) = self.lock_existing_data(vm)? else {
                    return self.finish_write_without_data(
                        Some(encoded),
                        flush,
                        write_through,
                        char_len,
                        vm,
                    );
                };
                textio = data;
                encoded
            };
            let bytes_len = chunk.as_bytes().len();
            // Flush existing data before a large individual write, not
            // before two small chunks cross the threshold. As in CPython,
            // callbacks can enqueue more data while flushing.
            if bytes_len >= textio.chunk_size {
                while textio.pending.num_bytes > 0 {
                    let pending = core::mem::take(&mut textio.pending);
                    drop(textio);
                    self.write_pending_bytes(pending, vm)?;
                    textio = self.lock_data(vm)?;
                }
            }
            if bytes_len > 0 {
                textio.pending.push(chunk);
            } else {
                // In particular, a zero-length encoded bytes subclass may
                // carry a finalizer and must not be retained by pending data.
                drop(textio);
                drop(chunk);
                // The encoded output's finalizer may have caught an init
                // failure and cleared the data. No pending bytes or decoder
                // remain in that case, but line buffering still flushes the
                // underlying buffer (and reports its error when unavailable).
                let Some(data) = self.lock_existing_data(vm)? else {
                    return self.finish_write_without_data(
                        None,
                        flush,
                        write_through,
                        char_len,
                        vm,
                    );
                };
                textio = data;
            }
            let pending = if textio.pending.num_bytes > 0
                && (flush || write_through || textio.pending.num_bytes >= textio.chunk_size)
            {
                Some(core::mem::take(&mut textio.pending))
            } else {
                None
            };
            // Avoid dropping and re-acquiring the state lock for a buffered
            // write with no Python calls pending. A raw write or flush may
            // re-enter the wrapper: reload its state after those callbacks.
            if pending.is_some() || flush {
                drop(textio);
                if let Some(pending) = pending {
                    self.write_pending_bytes(pending, vm)?;
                }
                if flush {
                    let buffer = self.buffer_access_safe(vm)?;
                    vm.call_method(&buffer, "flush", ())?;
                }
                // Like CPython, do not check initialization again after the
                // bytes have been delivered. A callback can catch a failure
                // during reinitialization, leaving retained data or none.
                let Some(data) = self.lock_existing_data(vm)? else {
                    return Ok(char_len);
                };
                textio = data;
            }

            self.reset_after_write(textio, vm)?;
            Ok(char_len)
        }

        #[pymethod]
        fn flush(&self, vm: &VirtualMachine) -> PyResult {
            self.check_attached_open(vm)?;
            {
                let mut data = self.lock(vm)?;
                data.telling = data.seekable;
            }
            self.write_pending(vm)?;
            let buffer = self.buffer_access_safe(vm)?;
            vm.call_method(&buffer, "flush", ())
        }

        #[pymethod]
        fn truncate(zelf: PyRef<TextIOWrapper>, pos: KeepNonePos, vm: &VirtualMachine) -> PyResult {
            {
                let _data = zelf.lock(vm)?;
                text_buffer(&zelf.buffer, vm)?;
            }
            vm.call_method(zelf.as_object(), "flush", ())?;
            let buffer = zelf.buffer_access_safe(vm)?;
            let pos = pos.pos.into_option().unwrap_or_else(|| vm.ctx.none());
            vm.call_method(&buffer, "truncate", (pos,))
        }

        #[pymethod]
        fn isatty(&self, vm: &VirtualMachine) -> PyResult {
            self.call_buffer_noargs("isatty", vm)
        }

        #[pymethod]
        fn readline(&self, size: OptionalSize, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            let limit = size.to_usize();
            self.check_attached_open(vm)?;
            let mut textio = self.lock(vm)?;
            if textio.pending.num_bytes > 0 {
                let pending = core::mem::take(&mut textio.pending);
                drop(textio);
                self.write_pending_bytes(pending, vm)?;
                textio = self.lock_data(vm)?;
            }

            #[derive(Clone)]
            struct SlicedStr(PyStrRef, Range<usize>);

            impl SlicedStr {
                fn substring(line: &PyStrRef, range: Range<usize>, vm: &VirtualMachine) -> Self {
                    if line.class().is(vm.ctx.types.str_type) {
                        Self(line.clone(), range)
                    } else {
                        // CPython's PyUnicode_Substring returns an exact str,
                        // not a view retaining the original subclass. Retaining
                        // it would delay its finalizer until after the next read.
                        let string = PyStr::from(&line.as_wtf8()[range]).into_ref(&vm.ctx);
                        let length = string.byte_len();
                        Self(string, 0..length)
                    }
                }

                #[inline]
                fn byte_len(&self) -> usize {
                    self.1.len()
                }

                #[inline]
                fn char_len(&self) -> usize {
                    if self.is_full_slice() {
                        self.0.char_len()
                    } else {
                        self.slice().code_points().count()
                    }
                }

                #[inline]
                fn is_full_slice(&self) -> bool {
                    self.1.len() >= self.0.byte_len()
                }

                #[inline]
                fn slice(&self) -> &Wtf8 {
                    &self.0.as_wtf8()[self.1.clone()]
                }

                #[inline]
                fn slice_pystr(self, vm: &VirtualMachine) -> PyStrRef {
                    if self.is_full_slice() {
                        self.0
                    } else {
                        // TODO: try to use Arc::get_mut() on the str?
                        PyStr::from(self.slice()).into_ref(&vm.ctx)
                    }
                }

                fn join(self, decoded: PyStrRef, vm: &VirtualMachine) -> PyStrRef {
                    if self.is_full_slice() {
                        let mut line = self.0;
                        line.concat_in_place(decoded.as_wtf8(), vm);
                        line
                    } else {
                        let remaining = self.slice();
                        let mut joined =
                            Wtf8Buf::with_capacity(remaining.len() + decoded.byte_len());
                        joined.push_wtf8(remaining);
                        joined.push_wtf8(decoded.as_wtf8());
                        PyStr::from(joined).into_ref(&vm.ctx)
                    }
                }

                fn utf8_len(&self) -> Utf8size {
                    Utf8size {
                        bytes: self.byte_len(),
                        chars: self.char_len(),
                    }
                }
            }

            let mut start;
            let mut end_pos;
            let mut offset_to_buffer;
            let mut chunked = Utf8size::default();
            let mut remaining: Option<SlicedStr> = None;
            let mut chunks = Vec::new();

            let cur_line = 'outer: loop {
                let decoded_chars = loop {
                    match textio.decoded_chars.as_ref() {
                        Some(s) if !s.is_empty() => break s,
                        _ => {}
                    }
                    drop(textio);
                    let eof = self.read_chunk_retry(0, vm)?;
                    textio = self.lock_data(vm)?;
                    if eof {
                        drop(textio);
                        self.set_decoded_chars(None, vm)?;
                        self.set_snapshot(None, vm)?;
                        textio = self.lock_data(vm)?;
                        start = Utf8size::default();
                        end_pos = Utf8size::default();
                        offset_to_buffer = Utf8size::default();
                        break 'outer None;
                    }
                };
                let line = match remaining.take() {
                    None => {
                        start = textio.decoded_chars_used;
                        offset_to_buffer = Utf8size::default();
                        decoded_chars.clone()
                    }
                    Some(remaining) => {
                        assert_eq!(textio.decoded_chars_used.bytes, 0);
                        offset_to_buffer = remaining.utf8_len();
                        let decoded_chars = decoded_chars.clone();
                        drop(textio);
                        let line = remaining.join(decoded_chars, vm);
                        textio = self.lock_data(vm)?;
                        start = Utf8size::default();
                        line
                    }
                };
                let line_from_start = &line.as_wtf8()[start.bytes..];
                let nl_res = textio.newline.find_newline(line_from_start);
                match nl_res {
                    Ok(p) | Err(p) => {
                        end_pos = start + Utf8size::len_str(&line_from_start[..p]);
                        if let Some(limit) = limit {
                            // original CPython logic: end_pos = start + limit - chunked
                            if chunked.chars + (end_pos - start).chars >= limit {
                                end_pos = start
                                    + Utf8size {
                                        chars: limit - chunked.chars,
                                        bytes: crate::common::str::codepoint_range_end(
                                            line_from_start,
                                            limit - chunked.chars,
                                        )
                                        .unwrap(),
                                    };
                                break Some(line);
                            }
                        }
                    }
                }
                if nl_res.is_ok() {
                    break Some(line);
                }
                if end_pos.bytes > start.bytes {
                    let chunk = SlicedStr::substring(&line, start.bytes..end_pos.bytes, vm);
                    chunked += chunk.utf8_len();
                    chunks.push(chunk);
                }
                let line_len = line.byte_len();
                drop(textio);
                if end_pos.bytes < line_len {
                    remaining = Some(SlicedStr::substring(&line, end_pos.bytes..line_len, vm));
                }
                // Match Py_CLEAR(line) before clearing decoded_chars. A
                // subclass must not be kept alive by a deferred slice.
                drop(line);
                self.set_decoded_chars(None, vm)?;
                textio = self.lock_data(vm)?;
            };

            let cur_line = cur_line.map(|line| {
                textio.decoded_chars_used = end_pos - offset_to_buffer;
                SlicedStr(line, start.bytes..end_pos.bytes)
            });
            drop(textio);
            // don't need to care about chunked.chars anymore
            let mut chunked = chunked.bytes;
            if let Some(remaining) = remaining {
                chunked += remaining.byte_len();
                chunks.push(remaining);
            }
            let line = if !chunks.is_empty() {
                if let Some(cur_line) = cur_line {
                    chunked += cur_line.byte_len();
                    chunks.push(cur_line);
                }
                let mut s = Wtf8Buf::with_capacity(chunked);
                for chunk in chunks {
                    s.push_wtf8(chunk.slice())
                }
                PyStr::from(s).into_ref(&vm.ctx)
            } else if let Some(cur_line) = cur_line {
                cur_line.slice_pystr(vm)
            } else {
                vm.ctx.empty_str.to_owned()
            };
            Ok(line)
        }

        #[pymethod]
        fn close(zelf: PyRef<TextIOWrapper>, vm: &VirtualMachine) -> PyResult {
            let _textio = zelf.lock(vm)?;
            let Some(buffer) = zelf.buffer.load_owned() else {
                return Err(vm.new_value_error("underlying buffer has been detached"));
            };
            drop(_textio);
            let closed = file_closed(&buffer, vm)?;
            drop(buffer);
            if closed {
                return Ok(vm.ctx.none());
            }
            // https://github.com/python/cpython/issues/142594
            // The file_closed() check above may have triggered a reentrant
            // call to detach() via a custom `closed` property.
            // If so, the buffer is now detached and we should return early.
            let detached = {
                let state = zelf.lock_opt(vm)?;
                matches!(&*state, TextIOState::Ready(_)) && zelf.buffer.deref().is_none()
            };
            if detached {
                return Ok(vm.ctx.none());
            }
            if zelf._finalizing.load(Ordering::Relaxed) {
                // _dealloc_warn: delegate to buffer._dealloc_warn(source)
                let _ = zelf.buffer_access_safe(vm).and_then(|buffer| {
                    vm.call_method(&buffer, "_dealloc_warn", (zelf.as_object().to_owned(),))
                });
            }
            let flush_res = vm.call_method(zelf.as_object(), "flush", ()).map(drop);
            let close_res = zelf
                .buffer_access_safe(vm)
                .and_then(|buffer| vm.call_method(&buffer, "close", ()));
            exception_chain(flush_res, close_res)
        }

        #[pygetset]
        fn closed(&self, vm: &VirtualMachine) -> PyResult {
            let buffer = {
                let data = self.lock_opt(vm)?;
                if !matches!(&*data, TextIOState::Ready(_)) {
                    // A partially initialized or cleared wrapper is closed.
                    return Ok(vm.ctx.new_bool(true).into());
                }
                text_buffer(&self.buffer, vm)?
            };
            buffer.get_attr("closed", vm)
        }

        #[pymethod]
        fn __getstate__(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error(format!("cannot pickle '{}' instances", zelf.class().name())))
        }
    }

    fn unpack_decoder_state<'a>(
        state: &'a PyObject,
        vm: &VirtualMachine,
    ) -> PyResult<(&'a PyObjectRef, &'a PyObjectRef)> {
        let state_err = || vm.new_type_error("illegal decoder state");
        let state = state
            .downcast_ref::<crate::builtins::PyTuple>()
            .ok_or_else(state_err)?;
        match state.as_slice() {
            [buffer, flags] => Ok((buffer, flags)),
            _ => Err(state_err()),
        }
    }

    fn decoder_state_buffer(buffer: &PyObjectRef, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
        buffer.clone().downcast::<PyBytes>().map_err(|obj| {
            vm.new_type_error(format!(
                "illegal decoder state: the first item should be a bytes object, not '{}'",
                obj.class().name()
            ))
        })
    }

    fn decoder_state_flags(flags: &PyObject, vm: &VirtualMachine) -> PyResult<i32> {
        let indexed;
        let flags = if let Some(flags) = flags.downcast_ref::<PyInt>() {
            flags
        } else {
            indexed = flags.try_index(vm)?;
            &indexed
        };
        let flags = flags.as_bigint();
        i32::try_from(flags).map_err(|_| {
            let message = if core::ffi::c_long::try_from(flags).is_err() {
                "Python int too large to convert to C long"
            } else if flags.sign() == rustpython_bigint::Sign::Minus {
                "signed integer is less than minimum"
            } else {
                "signed integer is greater than maximum"
            };
            vm.new_overflow_error(message)
        })
    }

    impl TextIOData {
        // Initialization has already marked the wrapper uninitialized. Release
        // its old owned fields without the data lock, in textio.c clear order.
        fn clear(mut self) {
            self.encoder = None;
            self.decoder = None;
            self.decoded_chars = None;
            self.pending = PendingWrites::default();
            self.snapshot = None;
            // errors is the only Python reference left and drops on return.
        }

        fn get_decoded_chars(&mut self, n: usize, vm: &VirtualMachine) -> PyStrRef {
            let Some(decoded_chars) = self.decoded_chars.as_ref() else {
                return vm.ctx.empty_str.to_owned();
            };
            let avail = &decoded_chars.as_wtf8()[self.decoded_chars_used.bytes..];
            let avail_chars = decoded_chars.char_len() - self.decoded_chars_used.chars;
            let n = n.min(avail_chars);
            let chars = if self.decoded_chars_used.bytes == 0 && n == avail_chars {
                decoded_chars.clone()
            } else {
                vm.ctx
                    .new_str(PyStr::from(crate::common::str::get_codepoints(avail, 0..n)))
            };
            self.decoded_chars_used += Utf8size {
                bytes: chars.byte_len(),
                chars: n,
            };
            chars
        }
    }

    impl TextIOWrapper {
        #[inline]
        fn repr(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyRef<PyStr>> {
            let type_name = {
                // Heap type names are read-locked. Own the prefix before any
                // Python attribute or repr callback can change the class.
                let name = zelf.class().slot_name();
                name[..name.floor_char_boundary(name.len().min(100))].to_owned()
            };
            let Some(_guard) = ReprGuard::enter(vm, zelf.as_object()) else {
                return Err(
                    vm.new_runtime_error(format!("reentrant call inside {type_name}.__repr__"))
                );
            };
            {
                // Only the initialized check needs the data lock. Attribute
                // lookup and repr can run Python and reenter the wrapper.
                // Detach while blocked, as in lock_opt, so a stop-the-world
                // operation can finish even if it stopped the lock holder.
                let Some(data) = zelf.data.lock_wrapped(|do_lock| vm.allow_threads(do_lock)) else {
                    return Ok(vm.ctx.new_str(Wtf8Buf::from(format!("<{type_name}>"))));
                };
                if !matches!(&*data, TextIOState::Ready(_)) {
                    return Err(vm.new_value_error("I/O operation on uninitialized object"));
                }
            }

            let mut result = Wtf8Buf::from(format!("<{type_name}"));
            match vm.get_attribute_opt(zelf.as_object(), "name") {
                Ok(Some(name)) => {
                    let name_repr = name.repr(vm)?;
                    result.push_wtf8(" name=".as_ref());
                    result.push_wtf8(name_repr.as_wtf8());
                }
                Ok(None) => {}
                // A detached stream raises ValueError from the name getter.
                Err(err) if err.fast_isinstance(vm.ctx.exceptions.value_error) => {}
                Err(err) => return Err(err),
            }

            if let Some(mode) = vm.get_attribute_opt(zelf.as_object(), "mode")? {
                let mode_repr = mode.repr(vm)?;
                result.push_wtf8(" mode=".as_ref());
                result.push_wtf8(mode_repr.as_wtf8());
            }

            let encoding = textio_encoding(&zelf.encoding, vm)?.as_object().repr(vm)?;
            result.push_wtf8(" encoding=".as_ref());
            result.push_wtf8(encoding.as_wtf8());
            result.push_wtf8(">".as_ref());

            Ok(vm.ctx.new_str(result))
        }
    }

    impl Iterable for TextIOWrapper {
        fn slot_iter(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            check_closed(&zelf, vm)?;
            Ok(zelf)
        }

        fn iter(_zelf: PyRef<Self>, _vm: &VirtualMachine) -> PyResult {
            unreachable!("slot_iter is implemented")
        }
    }

    impl IterNext for TextIOWrapper {
        fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let textio_ref = zelf.downcast_ref::<Self>().unwrap();
            textio_ref.lock_attached(vm)?.telling = false;

            let line = if zelf.class().is(Self::class(&vm.ctx)) {
                textio_ref.readline(OptionalSize { size: None }, vm)?
            } else {
                vm.call_method(zelf, "readline", ())?
                    .downcast::<PyStr>()
                    .map_err(|object| {
                        let class = object.class();
                        let name = class.slot_name();
                        let end = name.floor_char_boundary(200.min(name.len()));
                        vm.new_os_error(format!(
                            "readline() should have returned a str object, not '{}'",
                            &name[..end],
                        ))
                    })?
            };

            if line.is_empty() {
                // Restore telling on StopIteration
                textio_ref.set_snapshot(None, vm)?;
                let mut textio = textio_ref.lock_data(vm)?;
                textio.telling = textio.seekable;
                Ok(PyIterReturn::StopIteration(None))
            } else {
                Ok(PyIterReturn::Return(line.into()))
            }
        }

        fn next(_zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            unreachable!("slot_iternext is implemented")
        }
    }

    #[pyattr]
    #[pyclass(name, traverse = "manual")]
    #[derive(Debug, PyPayload, Default)]
    struct IncrementalNewlineDecoder {
        data: PyThreadMutex<Option<IncrementalNewlineDecoderData>>,
    }

    // SAFETY: Both fields own Python references. The guard prevents mutation
    // during traversal; clearing moves them to the GC's deferred release list.
    unsafe impl Traverse for IncrementalNewlineDecoder {
        fn traverse(&self, tracer: &mut TraverseFn<'_>) {
            if let Ok(data) = self.data.try_lock()
                && let Some(data) = &*data
            {
                data.decoder.traverse(tracer);
                data.errors.traverse(tracer);
            }
        }

        fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
            if let Some(data) = core::mem::take(&mut self.data).into_inner() {
                out.push(data.decoder);
                out.push(data.errors);
            }
        }
    }

    #[derive(Debug)]
    struct IncrementalNewlineDecoderData {
        decoder: PyObjectRef,
        errors: PyObjectRef,
        pendingcr: bool,
        translate: bool,
        seennl: SeenNewline,
    }

    bitflags! {
        #[derive(Debug, PartialEq, Eq, Copy, Clone)]
        struct SeenNewline: u8 {
            const LF = 1;
            const CR = 2;
            const CRLF = 4;
        }
    }

    impl SeenNewline {
        fn observe(&mut self, text: &Wtf8) {
            let bytes = text.as_bytes();
            let mut matches = memchr::memchr2_iter(b'\r', b'\n', bytes);
            while !self.is_all() {
                let Some(i) = matches.next() else { break };
                match bytes[i] {
                    b'\n' => self.insert(Self::LF),
                    _ if bytes.get(i + 1) == Some(&b'\n') => {
                        matches.next();
                        self.insert(Self::CRLF);
                    }
                    _ => self.insert(Self::CR),
                }
            }
        }

        fn to_pyobject(self, vm: &VirtualMachine) -> PyObjectRef {
            match self.bits() {
                1 => "\n".to_pyobject(vm),
                2 => "\r".to_pyobject(vm),
                3 => ("\r", "\n").to_pyobject(vm),
                4 => "\r\n".to_pyobject(vm),
                5 => ("\n", "\r\n").to_pyobject(vm),
                6 => ("\r", "\r\n").to_pyobject(vm),
                7 => ("\r", "\n", "\r\n").to_pyobject(vm),
                _ => vm.ctx.none(),
            }
        }
    }

    #[derive(FromArgs)]
    struct IncrementalNewlineDecoderArgs {
        #[pyarg(any)]
        decoder: PyObjectRef,
        #[pyarg(any)]
        translate: ArgIntoBool,
        #[pyarg(any, default, py_default = "'strict'")]
        errors: OptionalArg<PyObjectRef>,
    }

    impl IncrementalNewlineDecoder {
        fn lock_opt(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<PyThreadMutexGuard<'_, Option<IncrementalNewlineDecoderData>>> {
            self.data
                .lock_wrapped(|do_lock| vm.allow_threads(do_lock))
                .ok_or_else(|| vm.new_runtime_error("reentrant call inside nldecoder"))
        }

        fn lock(
            &self,
            vm: &VirtualMachine,
        ) -> PyResult<PyMappedThreadMutexGuard<'_, IncrementalNewlineDecoderData>> {
            let lock = self.lock_opt(vm)?;
            PyThreadMutexGuard::try_map(lock, |x| x.as_mut())
                .map_err(|_| vm.new_value_error("IncrementalNewlineDecoder.__init__() not called"))
        }
    }

    #[pyclass(flags(BASETYPE, HEAPTYPE))]
    impl Py<IncrementalNewlineDecoder> {
        #[pyslot]
        fn slot_alloc(cls: PyTypeRef, _nitems: usize, vm: &VirtualMachine) -> PyResult {
            IncrementalNewlineDecoder::default()
                .into_ref_with_type(vm, cls)
                .map(Into::into)
        }

        #[pymethod]
        fn __init__(
            zelf: &Self,
            args: IncrementalNewlineDecoderArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let errors = args
                .errors
                .unwrap_or_else(|| identifier!(vm, strict).to_owned().into());
            let translate = args.translate.into_bool();
            // First initialization has no previous references to release.
            // On reinitialization CPython replaces errors, then decoder, then
            // resets newline state. Release each old object outside the guard
            // so its finalizer can observe and reenter the same stages.
            let old_errors = {
                let mut data = zelf.lock_opt(vm)?;
                let Some(data) = data.as_mut() else {
                    *data = Some(IncrementalNewlineDecoderData {
                        decoder: args.decoder,
                        errors,
                        translate,
                        pendingcr: false,
                        seennl: SeenNewline::empty(),
                    });
                    return Ok(());
                };
                core::mem::replace(&mut data.errors, errors)
            };
            drop(old_errors);
            let old_decoder = {
                let mut data = zelf.lock(vm)?;
                core::mem::replace(&mut data.decoder, args.decoder)
            };
            drop(old_decoder);
            let mut data = zelf.lock(vm)?;
            data.translate = translate;
            data.seennl = SeenNewline::empty();
            data.pendingcr = false;
            Ok(())
        }

        #[pymethod]
        fn decode(&self, args: NewlineDecodeArgs, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            let r#final = args.r#final.into_bool();
            let decoder = self.lock(vm)?.decoder.clone();
            let output = if vm.is_none(&decoder) {
                args.input
            } else {
                vm.call_method(&decoder, "decode", (args.input, r#final))?
            };
            let output = check_decoded(output, vm)?;
            // The input subclass remains owned by this scope until after the
            // newline-state guard has been released.
            let result = self.lock(vm)?.decode(&output, r#final, vm);
            Ok(result.unwrap_or(output))
        }

        #[pymethod]
        fn getstate(&self, vm: &VirtualMachine) -> PyResult<(PyObjectRef, u64)> {
            let decoder = self.lock(vm)?.decoder.clone();
            let (buffer, flag) = if vm.is_none(&decoder) {
                (vm.ctx.new_bytes(vec![]).into(), 0)
            } else {
                let state = vm.call_method(&decoder, "getstate", ())?;
                parse_newline_decoder_state(
                    &state,
                    "illegal decoder state",
                    "illegal decoder state",
                    vm,
                )?
            };
            let flag = (flag << 1) | (self.lock(vm)?.pendingcr as u64);
            Ok((buffer, flag))
        }

        #[pymethod]
        fn setstate(&self, state: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            {
                let _data = self.lock(vm)?;
            }
            let (buffer, flag) = parse_newline_decoder_state(
                &state,
                "state argument must be a tuple",
                "setstate(): illegal state argument",
                vm,
            )?;
            let decoder = {
                let mut data = self.lock(vm)?;
                data.pendingcr = flag & 1 != 0;
                data.decoder.clone()
            };
            if vm.is_none(&decoder) {
                Ok(vm.ctx.none())
            } else {
                vm.call_method(&decoder, "setstate", ((buffer, flag >> 1),))
            }
        }

        #[pymethod]
        fn reset(&self, vm: &VirtualMachine) -> PyResult {
            let decoder = {
                let mut data = self.lock(vm)?;
                data.seennl = SeenNewline::empty();
                data.pendingcr = false;
                data.decoder.clone()
            };
            if vm.is_none(&decoder) {
                Ok(vm.ctx.none())
            } else {
                vm.call_method(&decoder, "reset", ())
            }
        }

        #[pygetset]
        fn newlines(&self, vm: &VirtualMachine) -> PyResult {
            let data = self.lock(vm)?;
            Ok(data.seennl.to_pyobject(vm))
        }
    }

    fn parse_newline_decoder_state(
        state: &PyObject,
        not_tuple: &'static str,
        illegal_state: &'static str,
        vm: &VirtualMachine,
    ) -> PyResult<(PyObjectRef, u64)> {
        let state = state
            .downcast_ref::<PyTuple>()
            .ok_or_else(|| vm.new_type_error(not_tuple))?;
        let [buffer, flag] = state.as_slice() else {
            return Err(vm.new_type_error(illegal_state));
        };
        // Both state methods use CPython's K converter. Keep errors from
        // __index__, but use the tuple converter's message if it is missing.
        let flag = flag
            .try_index_opt(vm)
            .ok_or_else(|| vm.new_type_error(illegal_state))??;
        let flag = ArgIndex::from(flag).as_unsigned_bitfield::<64>(vm)?;
        Ok((buffer.clone(), flag))
    }

    #[derive(FromArgs)]
    struct NewlineDecodeArgs {
        #[pyarg(any)]
        input: PyObjectRef,
        #[pyarg(any, default = ArgIntoBool::FALSE)]
        r#final: ArgIntoBool,
    }

    impl IncrementalNewlineDecoderData {
        fn decode(
            &mut self,
            orig_output: &PyStr,
            final_: bool,
            vm: &VirtualMachine,
        ) -> Option<PyStrRef> {
            // this being Cow::Owned means we need to allocate a new string
            let mut output = Cow::Borrowed(orig_output.as_wtf8());
            if self.pendingcr && (final_ || !output.is_empty()) {
                output.to_mut().insert(0, '\r'.into());
                self.pendingcr = false;
            }
            if !final_ && let Some(s) = output.strip_suffix("\r") {
                output = Cow::Owned(s.to_owned());
                self.pendingcr = true;
            }

            if output.is_empty() {
                // Return the decoded object unchanged unless CR handling
                // actually replaced it (including an empty str subclass).
                return match output {
                    Cow::Borrowed(_) => None,
                    Cow::Owned(_) => Some(vm.ctx.empty_str.to_owned()),
                };
            }

            if (self.seennl == SeenNewline::LF || self.seennl.is_empty())
                && !output.contains_code_point('\r'.into())
            {
                if self.seennl.is_empty() && output.contains_code_point('\n'.into()) {
                    self.seennl.insert(SeenNewline::LF);
                }
            } else if !self.translate {
                self.seennl.observe(&output);
            } else {
                let bytes = output.as_bytes();
                let mut matches = memchr::memchr2_iter(b'\r', b'\n', bytes);
                let mut new_string = Wtf8Buf::with_capacity(output.len());
                let mut last_modification_index = 0;
                while let Some(cr_index) = matches.next() {
                    if bytes[cr_index] == b'\r' {
                        // skip copying the CR
                        let mut next_chunk_index = cr_index + 1;
                        if bytes.get(cr_index + 1) == Some(&b'\n') {
                            matches.next();
                            self.seennl.insert(SeenNewline::CRLF);
                            // skip the LF too
                            next_chunk_index += 1;
                        } else {
                            self.seennl.insert(SeenNewline::CR);
                        }
                        new_string.push_wtf8(&output[last_modification_index..cr_index]);
                        new_string.push_char('\n');
                        last_modification_index = next_chunk_index;
                    } else {
                        self.seennl.insert(SeenNewline::LF);
                    }
                }
                new_string.push_wtf8(&output[last_modification_index..]);
                output = Cow::Owned(new_string);
            }

            match output {
                Cow::Borrowed(_) => None,
                Cow::Owned(s) => Some(vm.ctx.new_str(s)),
            }
        }
    }

    #[pyattr]
    #[pyclass(name = "StringIO", base = _TextIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct StringIO {
        _base: _TextIOBase,
        buffer: PyRwLock<StringIOBuffer>,
        newline: AtomicCell<Newlines>,
        seennl: AtomicCell<SeenNewline>,
        state: AtomicCell<StringIOState>,
    }

    // SAFETY: The payload stores only native data. Tracking lets the GC
    // traverse and clear the instance dictionary, which may contain cycles.
    unsafe impl Traverse for StringIO {
        fn traverse(&self, _tracer: &mut TraverseFn<'_>) {}
    }

    #[derive(Clone, Copy, Debug)]
    enum StringIOState {
        Uninitialized,
        UninitializedClosed,
        Open,
        Closed,
    }

    impl StringIOState {
        fn check_initialized(self, vm: &VirtualMachine) -> PyResult<()> {
            match self {
                Self::Uninitialized | Self::UninitializedClosed => {
                    Err(vm.new_value_error("I/O operation on uninitialized object"))
                }
                _ => Ok(()),
            }
        }

        fn is_closed(self) -> bool {
            matches!(self, Self::UninitializedClosed | Self::Closed)
        }

        fn check_open(self, vm: &VirtualMachine) -> PyResult<()> {
            self.check_initialized(vm)?;
            if self.is_closed() {
                Err(io_closed_error(vm))
            } else {
                Ok(())
            }
        }
    }

    #[derive(Debug)]
    struct StringIOBuffer {
        bytes: BufferedIO,
        position: usize,
        length: usize,
    }

    impl StringIOBuffer {
        fn new(bytes: Vec<u8>) -> Self {
            let length = StringIO::text(&bytes).code_points().count();
            Self {
                bytes: BufferedIO::new(Cursor::new(bytes)),
                position: 0,
                length,
            }
        }

        fn byte_offset(&self, position: usize) -> usize {
            let bytes = self.bytes.cursor.get_ref();
            if position >= self.length {
                bytes.len() + (position - self.length)
            } else {
                crate::common::str::codepoint_range_end(StringIO::text(bytes), position).unwrap()
            }
        }

        fn seek(&mut self, position: usize) {
            let byte_position = self.byte_offset(position);
            self.bytes.cursor.set_position(byte_position as u64);
            self.position = position;
        }

        fn read(&mut self, size: usize) -> Result<Vec<u8>, TryReserveError> {
            let data = self.bytes.read_slice(Some(size));
            // Match the realized StringIO path: even a failed allocation
            // has consumed the selected characters.
            self.position += StringIO::text(data).code_points().count();
            try_copy_memory_bytes(data)
        }

        fn write(&mut self, data: &Wtf8, count: usize, vm: &VirtualMachine) -> PyResult<()> {
            if data.is_empty() {
                return Ok(());
            }
            let position = self
                .position
                .checked_add(count)
                .filter(|&position| isize::try_from(position).is_ok())
                .ok_or_else(|| vm.new_overflow_error("new position too large"))?;
            // CPython's realized buffer has one code point per u32, plus
            // space for line-ending detection and one extra allocation slot.
            // Retain its logical overflow limit even though we store WTF-8.
            let buffer_size_error = || vm.new_overflow_error("new buffer size too large");
            if position > self.length && position > usize::MAX / size_of::<u32>() - 2 {
                return Err(buffer_size_error());
            }

            let byte_position = self.bytes.tell() as usize;
            let bytes = self.bytes.cursor.get_mut();
            let tail = StringIO::text(bytes.get(byte_position..).unwrap_or_default());
            let replaced = if count >= self.length.saturating_sub(self.position) {
                tail.len()
            } else if tail.as_bytes()[..count].is_ascii() {
                count
            } else {
                crate::common::str::codepoint_range_end(tail, count).unwrap()
            };
            let required = bytes
                .len()
                .max(byte_position)
                .checked_sub(replaced)
                .and_then(|size| size.checked_add(data.len()))
                .filter(|&size| isize::try_from(size).is_ok())
                .ok_or_else(buffer_size_error)?;
            // Reserve before changing the buffer so allocation failure does
            // not pad the stream or partially overwrite its contents.
            if required > bytes.len() {
                bytes
                    .try_reserve(required - bytes.len())
                    .map_err(|_| vm.no_memory_error())?;
            }
            if byte_position > bytes.len() {
                bytes.resize(byte_position, 0);
            }
            bytes.splice(
                byte_position..byte_position + replaced,
                data.as_bytes().iter().copied(),
            );
            self.bytes
                .cursor
                .set_position((byte_position + data.len()) as u64);
            self.position = position;
            self.length = self.length.max(position);
            Ok(())
        }
    }

    fn memory_state_dict(stream: &PyObject, vm: &VirtualMachine) -> PyObjectRef {
        match stream.dict() {
            Some(dict) => dict.copy().into_ref(&vm.ctx).into(),
            None => vm.ctx.none(),
        }
    }

    fn memory_state_type_name(ty: &Py<PyType>) -> String {
        let name = ty.slot_name();
        name[..name.floor_char_boundary(200.min(name.len()))].to_owned()
    }

    fn restore_memory_state_dict(
        stream: &PyObject,
        dict: &PyObject,
        field: &str,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        if vm.is_none(dict) {
            return Ok(());
        }
        let dict = dict.downcast_ref::<PyDict>().ok_or_else(|| {
            let name = memory_state_type_name(dict.class());
            vm.new_type_error(format!(
                "{field} item of state should be a dict, got a {name}"
            ))
        })?;
        if let Some(obj_dict) = stream.dict() {
            obj_dict.merge_object(dict.to_owned().into(), vm)
        } else {
            stream
                .set_dict(Some(dict.to_owned()))
                .map_err(|_| vm.new_attribute_error("This object has no __dict__"))
        }
    }

    struct StringIONewline(Newlines);

    impl TryFromObject for StringIONewline {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            if vm.is_none(&obj) {
                return Ok(Self(Newlines::Universal));
            }
            let text = obj.downcast_ref::<PyStr>().ok_or_else(|| {
                let name = memory_state_type_name(obj.class());
                vm.new_type_error(format!("newline must be str or None, not {name}"))
            })?;
            let utf8 = text.try_as_utf8(vm)?;
            // StringIO passes the NUL-terminated UTF-8 representation to its
            // native newline validator.
            let newline = utf8.as_str().split('\0').next().unwrap();
            match newline {
                "" => Ok(Self(Newlines::Passthrough)),
                "\n" => Ok(Self(Newlines::Lf)),
                "\r" => Ok(Self(Newlines::Cr)),
                "\r\n" => Ok(Self(Newlines::Crlf)),
                _ => {
                    let repr = text.as_object().repr(vm)?;
                    let mut message = Wtf8Buf::from("illegal newline value: ");
                    message.push_wtf8(repr.as_wtf8());
                    Err(vm.new_value_error(message))
                }
            }
        }
    }

    #[derive(FromArgs)]
    struct StringIONewArgs {
        // None means an empty buffer.
        #[pyarg(any, optional, py_default = "''")]
        initial_value: Option<PyObjectRef>,

        // Omitted newline is \n. None selects universal newlines.
        #[pyarg(any, default, py_default = "'\\n'")]
        newline: OptionalArg<StringIONewline>,
    }

    impl Constructor for StringIO {
        type Args = FuncArgs;

        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            Self::py_new(&cls, args, vm)?
                .into_ref_with_type_lazy_dict(vm, cls)
                .map(Into::into)
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            Ok(Self {
                _base: Default::default(),
                buffer: PyRwLock::new(StringIOBuffer::new(Vec::new())),
                newline: AtomicCell::new(Newlines::Lf),
                seennl: AtomicCell::new(SeenNewline::empty()),
                state: AtomicCell::new(StringIOState::Uninitialized),
            })
        }
    }

    impl StringIO {
        fn initial_text<'a>(
            value: Option<&'a PyObject>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<&'a Py<PyStr>>> {
            value
                .filter(|value| !vm.is_none(value))
                .map(|value| {
                    value.downcast_ref::<PyStr>().ok_or_else(|| {
                        let name = memory_state_type_name(value.class());
                        vm.new_type_error(format!("initial_value must be str or None, not {name}"))
                    })
                })
                .transpose()
        }

        fn buffer(&self, vm: &VirtualMachine) -> PyResult<PyRwLockWriteGuard<'_, StringIOBuffer>> {
            let buffer = self.buffer.write();
            let state = self.state.load();
            match state {
                StringIOState::Open => Ok(buffer),
                StringIOState::Closed => {
                    drop(buffer);
                    Err(io_closed_error(vm))
                }
                StringIOState::Uninitialized | StringIOState::UninitializedClosed => {
                    drop(buffer);
                    Err(vm.new_value_error("I/O operation on uninitialized object"))
                }
            }
        }

        // Like CPython's write_str, the unchanged input is borrowed. Only
        // newline translation requires an additional string allocation.
        fn translate_newlines<'a>(
            data: &'a Wtf8,
            newline: Newlines,
            vm: &VirtualMachine,
        ) -> PyResult<Cow<'a, Wtf8>> {
            let (needle, replacement) = match newline {
                Newlines::Universal => (b'\r', "\n"),
                Newlines::Cr => (b'\n', "\r"),
                Newlines::Crlf => (b'\n', "\r\n"),
                Newlines::Passthrough | Newlines::Lf => return Ok(Cow::Borrowed(data)),
            };
            let bytes = data.as_bytes();
            let mut matches = memchr::memchr_iter(needle, bytes);
            let Some(first) = matches.next() else {
                return Ok(Cow::Borrowed(data));
            };
            let capacity = if matches!(newline, Newlines::Crlf) {
                bytes
                    .len()
                    .checked_add(memchr::memchr_iter(needle, &bytes[first..]).count())
                    .ok_or_else(|| vm.new_overflow_error("new buffer size too large"))?
            } else {
                bytes.len()
            };
            let mut output = Wtf8Buf::new();
            output
                .try_reserve_exact(capacity)
                .map_err(|_| vm.no_memory_error())?;
            let mut start = 0;
            for end in core::iter::once(first).chain(matches) {
                // An ASCII newline cannot occur inside a WTF-8 code point.
                output.push_wtf8(Self::text(&bytes[start..end]));
                output.push_str(replacement);
                start = end + 1;
                if matches!(newline, Newlines::Universal) && bytes.get(start) == Some(&b'\n') {
                    start += 1;
                }
            }
            output.push_wtf8(Self::text(&bytes[start..]));
            Ok(Cow::Owned(output))
        }

        fn observe_newlines(&self, data: &Wtf8, newline: Newlines) {
            if matches!(newline, Newlines::Universal | Newlines::Passthrough) {
                let mut seennl = self.seennl.load();
                seennl.observe(data);
                self.seennl.store(seennl);
            }
        }

        fn text(bytes: &[u8]) -> &Wtf8 {
            // SAFETY: StringIO is populated only from PyStr values, which are valid WTF-8.
            unsafe { Wtf8::from_bytes_unchecked(bytes) }
        }

        fn read_size(buffer: &BufferedIO, size: Option<usize>, newline: Option<Newlines>) -> usize {
            let position = buffer.tell() as usize;
            let bytes = buffer.cursor.get_ref().get(position..).unwrap_or_default();
            let size_end = size
                .and_then(|size| crate::common::str::codepoint_range_end(Self::text(bytes), size))
                .unwrap_or(bytes.len());
            newline
                .and_then(|newline| newline.find_newline(Self::text(&bytes[..size_end])).ok())
                .unwrap_or(size_end)
        }
    }

    #[pyclass(flags(BASETYPE, HAS_DICT, HAS_WEAKREF), with(Constructor))]
    impl Py<StringIO> {
        #[pyslot]
        fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let stream = zelf.downcast_ref::<StringIO>().unwrap();
            let line = if zelf.class().is(StringIO::class(&vm.ctx)) {
                let line = stream.readline(OptionalSize { size: None }, vm)?;
                return Ok(if line.is_empty() {
                    PyIterReturn::StopIteration(None)
                } else {
                    PyIterReturn::Return(vm.ctx.new_str(line).into())
                });
            } else {
                stream.state.load().check_open(vm)?;
                vm.call_method(zelf, "readline", ())?
                    .downcast::<PyStr>()
                    .map_err(|obj| {
                        let class = obj.class();
                        let name = class.slot_name();
                        let end = name.floor_char_boundary(200.min(name.len()));
                        vm.new_os_error(format!(
                            "readline() should have returned a str object, not '{}'",
                            &name[..end],
                        ))
                    })?
            };
            Ok(if line.is_empty() {
                PyIterReturn::StopIteration(None)
            } else {
                PyIterReturn::Return(line.into())
            })
        }

        #[pymethod]
        fn __init__(
            zelf: &Self,
            StringIONewArgs {
                initial_value,
                newline,
            }: StringIONewArgs,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let newline = match newline {
                OptionalArg::Missing => Newlines::Lf,
                OptionalArg::Present(StringIONewline(newline)) => newline,
            };
            let initial_value = StringIO::initial_text(initial_value.as_deref(), vm)?;
            let raw_bytes = match initial_value {
                None => Vec::new(),
                Some(value) => match StringIO::translate_newlines(value.as_wtf8(), newline, vm)? {
                    Cow::Borrowed(text) => {
                        try_copy_memory_bytes(text.as_bytes()).map_err(|_| vm.no_memory_error())?
                    }
                    Cow::Owned(text) => text.into_bytes(),
                },
            };
            let mut buffer = zelf.buffer.write();
            *buffer = StringIOBuffer::new(raw_bytes);
            zelf.newline.store(newline);
            zelf.seennl.store(SeenNewline::empty());
            if let Some(initial_value) = initial_value {
                zelf.observe_newlines(initial_value.as_wtf8(), newline);
            }
            zelf.state.store(StringIOState::Open);
            Ok(())
        }

        #[pymethod]
        fn readable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.state.load().check_open(vm)?;
            Ok(true)
        }

        #[pymethod]
        fn writable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.readable(vm)
        }

        #[pymethod]
        fn seekable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.readable(vm)
        }

        #[pygetset]
        fn closed(&self, vm: &VirtualMachine) -> PyResult<bool> {
            let state = self.state.load();
            state.check_initialized(vm)?;
            Ok(state.is_closed())
        }

        #[pygetset]
        fn newlines(&self, vm: &VirtualMachine) -> PyResult {
            self.state.load().check_open(vm)?;
            Ok(self.seennl.load().to_pyobject(vm))
        }

        #[pymethod]
        fn close(&self) {
            let mut buffer = self.buffer.write();
            let closed = match self.state.load() {
                StringIOState::Uninitialized | StringIOState::UninitializedClosed => {
                    StringIOState::UninitializedClosed
                }
                _ => StringIOState::Closed,
            };
            self.state.store(closed);
            *buffer = StringIOBuffer::new(Vec::new());
        }

        // Replace characters in the underlying vector, regardless of their byte widths.
        #[pymethod]
        fn write(&self, s: PyObjectRef, vm: &VirtualMachine) -> PyResult<u64> {
            let mut buffer = self.buffer.write();
            let state = self.state.load();
            if matches!(
                state,
                StringIOState::Uninitialized | StringIOState::UninitializedClosed
            ) {
                drop(buffer);
                return Err(vm.new_value_error("I/O operation on uninitialized object"));
            }
            let Some(text) = s.downcast_ref::<PyStr>() else {
                drop(buffer);
                return Err(vm.new_type_error(format!(
                    "string argument expected, got '{}'",
                    s.class().slot_name(),
                )));
            };
            if state.is_closed() {
                drop(buffer);
                return Err(io_closed_error(vm));
            }
            let size = text.char_len();
            if size == 0 {
                return Ok(0);
            }
            let newline = self.newline.load();
            let output = StringIO::translate_newlines(text.as_wtf8(), newline, vm)?;
            let count = if matches!(output, Cow::Owned(_))
                && matches!(newline, Newlines::Universal | Newlines::Crlf)
            {
                output.code_points().count()
            } else {
                size
            };
            self.observe_newlines(text.as_wtf8(), newline);
            buffer.write(&output, count, vm)?;
            Ok(size as u64)
        }

        // return the entire contents of the underlying
        #[pymethod]
        fn getvalue(&self, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            let bytes = self
                .buffer(vm)?
                .bytes
                .getvalue()
                .map_err(|_| vm.no_memory_error())?;
            Wtf8Buf::from_bytes(bytes).map_err(|_| vm.new_value_error("Error Retrieving Value"))
        }

        // skip to the jth position
        #[pymethod]
        fn seek(&self, pos: PySsize, whence: HowArg, vm: &VirtualMachine) -> PyResult<u64> {
            let how = whence.whence.into_primitive();
            let mut buffer = self.buffer(vm)?;
            let char_offset = match how {
                0 if pos >= 0 => pos as usize,
                0 => return Err(vm.new_value_error(format!("Negative seek position {pos}"))),
                1 | 2 if pos != 0 => {
                    return Err(vm.new_os_error("Can't do nonzero cur-relative seeks"));
                }
                1 => return Ok(buffer.position as u64),
                2 => buffer.length,
                _ => {
                    return Err(
                        vm.new_value_error(format!("Invalid whence ({how}, should be 0, 1 or 2)"))
                    );
                }
            };

            buffer.seek(char_offset);
            Ok(char_offset as u64)
        }

        // Read k bytes from the object and return.
        // If k is undefined || k == -1, then we read all bytes until the end of the file.
        // This also increments the stream position by the value of k
        #[pymethod]
        fn read(&self, size: OptionalSize, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            let mut buffer = self.buffer(vm)?;
            let size = StringIO::read_size(&buffer.bytes, size.to_usize(), None);
            let data = buffer.read(size).map_err(|_| vm.no_memory_error())?;

            let value = Wtf8Buf::from_bytes(data)
                .map_err(|_| vm.new_value_error("Error Retrieving Value"))?;
            Ok(value)
        }

        #[pymethod]
        fn tell(&self, vm: &VirtualMachine) -> PyResult<u64> {
            Ok(self.buffer(vm)?.position as u64)
        }

        #[pymethod]
        fn readline(&self, size: OptionalSize, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            let mut buffer = self.buffer(vm)?;
            let size =
                StringIO::read_size(&buffer.bytes, size.to_usize(), Some(self.newline.load()));
            let input = buffer.read(size).map_err(|_| vm.no_memory_error())?;
            Wtf8Buf::from_bytes(input).map_err(|_| vm.new_value_error("Error Retrieving Value"))
        }

        #[pymethod]
        fn truncate(&self, pos: StringIOPos, vm: &VirtualMachine) -> PyResult<usize> {
            drop(self.buffer(vm)?);
            let pos = memory_truncate_pos(pos.pos, "pos", vm)?;
            let mut buffer = self.buffer(vm)?;
            let pos = pos.unwrap_or(buffer.position);
            let byte_pos = buffer.byte_offset(pos);
            buffer.bytes.truncate(Some(byte_pos));
            buffer.length = buffer.length.min(pos);
            // Truncation keeps the character position, including positions beyond EOF.
            if buffer.bytes.tell() as usize > buffer.bytes.cursor.get_ref().len() {
                let position = buffer.position;
                buffer.seek(position);
            }
            Ok(pos)
        }

        #[pygetset]
        fn line_buffering(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.state.load().check_open(vm)?;
            Ok(false)
        }

        #[pymethod]
        fn __getstate__(zelf: PyRef<StringIO>, vm: &VirtualMachine) -> PyResult<PyTupleRef> {
            let buffer = zelf.buffer(vm)?;
            let content =
                Wtf8Buf::from_bytes(buffer.bytes.getvalue().map_err(|_| vm.no_memory_error())?)
                    .map_err(|_| vm.new_value_error("Error Retrieving Value"))?;
            let pos = buffer.position;
            let newline = zelf.newline.load();
            drop(buffer);

            let dict_obj = memory_state_dict(zelf.as_object(), vm);

            let newline = match newline {
                Newlines::Universal => vm.ctx.none(),
                Newlines::Passthrough => vm.ctx.new_str("").into(),
                Newlines::Lf => vm.ctx.new_str("\n").into(),
                Newlines::Cr => vm.ctx.new_str("\r").into(),
                Newlines::Crlf => vm.ctx.new_str("\r\n").into(),
            };

            // Return (content, newline, position, dict)
            Ok(vm.ctx.new_tuple(vec![
                vm.ctx.new_str(content).into(),
                newline,
                vm.ctx.new_int(pos).into(),
                dict_obj,
            ]))
        }

        #[pymethod]
        fn __setstate__(
            zelf: PyRef<StringIO>,
            state: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            if zelf.state.load().is_closed() {
                return Err(io_closed_error(vm));
            }
            let state = state
                .downcast_ref::<PyTuple>()
                .filter(|state| state.len() >= 4)
                .ok_or_else(|| {
                    let stream_type = memory_state_type_name(zelf.class());
                    let state_type = memory_state_type_name(state.class());
                    vm.new_type_error(format!(
                        "{stream_type}.__setstate__ argument should be 4-tuple, got {state_type}"
                    ))
                })?;
            let [text, newline, position, dict, ..] = state.as_slice() else {
                unreachable!("state length was checked");
            };

            let StringIONewline(newline) = StringIONewline::try_from_object(vm, newline.clone())?;
            let text = StringIO::initial_text(Some(text), vm)?;
            let mut buffer = zelf.buffer.write();
            if zelf.state.load().is_closed() {
                drop(buffer);
                return Err(io_closed_error(vm));
            }
            // The saved text is already translated. Initialize newline
            // observation from it without translating the restored buffer.
            *buffer = StringIOBuffer::new(text.map_or_else(Vec::new, |s| s.as_bytes().to_vec()));
            zelf.newline.store(newline);
            zelf.seennl.store(SeenNewline::empty());
            if let Some(text) = text {
                zelf.observe_newlines(text.as_wtf8(), newline);
            }
            // CPython __setstate__ initializes even a raw __new__ object
            // before validating the position and instance dictionary.
            zelf.state.store(StringIOState::Open);

            let position = position
                .downcast_ref::<crate::builtins::PyInt>()
                .ok_or_else(|| {
                    let name = memory_state_type_name(position.class());
                    vm.new_type_error(format!(
                        "third item of state must be an integer, got {name}"
                    ))
                })?;
            let position = position.as_ssize_t(vm)?;
            if position < 0 {
                return Err(vm.new_value_error("position value cannot be negative"));
            }
            buffer.seek(position as usize);
            drop(buffer);

            restore_memory_state_dict(zelf.as_object(), dict, "fourth", vm)
        }
    }

    #[derive(FromArgs)]
    struct BytesIOArgs {
        #[pyarg(any, optional, py_default = "b''")]
        initial_bytes: Option<PyObjectRef>,
    }

    #[derive(Debug)]
    enum BytesIOStorage {
        // Only exact bytes, so this leaf reference cannot own the stream or
        // invoke user code when released. The logical length may be smaller
        // than the retained allocation after truncate or repeated init.
        Shared { bytes: PyBytesRef, len: usize },
        Owned { data: Vec<u8>, allocated: usize },
    }

    impl Default for BytesIOStorage {
        fn default() -> Self {
            Self::Owned {
                data: Vec::new(),
                allocated: 0,
            }
        }
    }

    impl AsRef<[u8]> for BytesIOStorage {
        fn as_ref(&self) -> &[u8] {
            match self {
                Self::Shared { bytes, len } => &bytes.as_bytes()[..*len],
                Self::Owned { data, .. } => data,
            }
        }
    }

    impl BytesIOStorage {
        fn from_bytes(bytes: PyBytesRef) -> Self {
            let len = bytes.as_bytes().len();
            Self::Shared { bytes, len }
        }

        // A reset changes the string size, not the underlying allocation.
        fn clear(&mut self) {
            match self {
                Self::Shared { len, .. } => *len = 0,
                Self::Owned { data, .. } => data.clear(),
            }
        }

        fn allocated(&self) -> usize {
            match self {
                Self::Shared { bytes, .. } => bytes.as_bytes().len(),
                Self::Owned { allocated, .. } => *allocated,
            }
        }

        // Match bytesio.c resize_buffer_lock_held: distinguish the logical
        // string size from the allocation (and from the allocator's capacity).
        fn resized_allocation(allocated: usize, size: usize) -> usize {
            if size < allocated / 2 {
                size + 1
            } else if size < allocated {
                allocated
            } else if size <= allocated.saturating_add(allocated / 8) {
                size.saturating_add(size / 8)
                    .saturating_add(if size < 9 { 3 } else { 6 })
            } else {
                size + 1
            }
        }

        fn copy_data(data: &[u8], capacity: usize, vm: &VirtualMachine) -> PyResult<Vec<u8>> {
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(capacity)
                .map_err(|_| vm.no_memory_error())?;
            owned.extend_from_slice(data);
            Ok(owned)
        }

        fn detach(&mut self, allocated: usize, vm: &VirtualMachine) -> PyResult<()> {
            if matches!(self, Self::Shared { .. }) {
                let data = Self::copy_data(self.as_ref(), allocated, vm)?;
                *self = Self::Owned { data, allocated };
            }
            Ok(())
        }

        // CPython detaches a shared buffer to the exact needed length when a
        // write fits; only a write beyond the allocation uses growth policy.
        fn prepare_write(&mut self, end: usize, vm: &VirtualMachine) -> PyResult<&mut Vec<u8>> {
            if let Self::Shared { bytes, len } = self {
                let old_alloc = bytes.as_bytes().len();
                let allocated = if end > old_alloc {
                    Self::resized_allocation(old_alloc, end)
                } else {
                    end.max(*len)
                };
                let data = Self::copy_data(&bytes.as_bytes()[..*len], allocated, vm)?;
                *self = Self::Owned { data, allocated };
            }
            let Self::Owned { data, allocated } = self else {
                unreachable!()
            };
            if end > *allocated {
                let new_alloc = Self::resized_allocation(*allocated, end);
                // CPython's logical allocation controls sharing, but the
                // Rust Vec is free to grow geometrically underneath it.
                data.try_reserve(new_alloc - data.len())
                    .map_err(|_| vm.no_memory_error())?;
                *allocated = new_alloc;
            }
            Ok(data)
        }

        fn truncate(&mut self, size: usize, vm: &VirtualMachine) -> PyResult<()> {
            if size >= self.as_ref().len() {
                return Ok(());
            }
            let old_alloc = self.allocated();
            let allocated = Self::resized_allocation(old_alloc, size);
            match self {
                Self::Shared { len, .. } if allocated == old_alloc => {
                    *len = size;
                }
                Self::Shared { .. } => {
                    let data = Self::copy_data(&self.as_ref()[..size], allocated, vm)?;
                    *self = Self::Owned { data, allocated };
                }
                Self::Owned {
                    data,
                    allocated: current,
                } => {
                    data.truncate(size);
                    if allocated < *current {
                        data.shrink_to(allocated);
                    }
                    *current = allocated;
                }
            }
            Ok(())
        }

        fn prepare_export(&mut self, vm: &VirtualMachine) -> PyResult<usize> {
            let len = self.as_ref().len();
            self.detach(len, vm)?;
            Ok(len)
        }

        fn snapshot(&mut self, exports: usize, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
            let len = self.as_ref().len();
            if exports != 0 || len <= 1 {
                return Ok(vm.ctx.new_bytes(Self::copy_data(self.as_ref(), len, vm)?));
            }
            let bytes = match self {
                Self::Shared { bytes, len } => {
                    if *len == bytes.as_bytes().len() {
                        return Ok(bytes.clone());
                    }
                    vm.ctx
                        .new_bytes(Self::copy_data(&bytes.as_bytes()[..*len], *len, vm)?)
                }
                Self::Owned { data, .. } => vm.ctx.new_bytes(core::mem::take(data)),
            };
            *self = Self::from_bytes(bytes.clone());
            Ok(bytes)
        }

        fn exported_bytes_mut(&mut self) -> &mut [u8] {
            match self {
                Self::Owned { data, .. } => data,
                Self::Shared { .. } => unreachable!("exported BytesIO must own its storage"),
            }
        }
    }

    type BytesIOBuffer = BufferedIO<BytesIOStorage>;

    impl BytesIOBuffer {
        fn consume_shared(
            &mut self,
            size: Option<usize>,
            line: bool,
            exports: usize,
            vm: &VirtualMachine,
        ) -> PyResult<Option<PyBytesRef>> {
            if self.tell() != 0 || exports != 0 {
                return Ok(None);
            }
            // A first writable export of shared bytes detaches into an
            // exact-length allocation. Once the last view is released,
            // a full read may publish that allocation again.
            let storage = self.cursor.get_ref();
            let data = storage.as_ref();
            let len = data.len();
            if storage.allocated() != len {
                return Ok(None);
            }
            if len <= 1 || size.is_some_and(|size| size < len) {
                return Ok(None);
            }
            if line && data.find_byte(b'\n').is_some_and(|end| end + 1 != len) {
                return Ok(None);
            }
            let result = self.cursor.get_mut().snapshot(0, vm)?;
            self.cursor.set_position(len as u64);
            Ok(Some(result))
        }
    }

    #[pyattr]
    #[pyclass(name = "BytesIO", base = _BufferedIOBase, traverse = "manual")]
    #[derive(Debug)]
    struct BytesIO {
        _base: _BufferedIOBase,
        buffer: PyRwLock<BytesIOBuffer>,
        closed: AtomicCell<bool>,
        exports: AtomicCell<usize>,
    }

    // SAFETY: Shared storage owns exactly one reference to exact bytes.
    // Use a nonblocking borrow during GC, as for other PyRwLock payloads.
    unsafe impl Traverse for BytesIO {
        fn traverse(&self, tracer: &mut TraverseFn<'_>) {
            if let Some(buffer) = self.buffer.try_read_recursive()
                && let BytesIOStorage::Shared { bytes, .. } = buffer.cursor.get_ref()
            {
                bytes.traverse(tracer);
            }
        }
    }

    impl Constructor for BytesIO {
        type Args = FuncArgs;

        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            Self::py_new(&cls, args, vm)?
                .into_ref_with_type_lazy_dict(vm, cls)
                .map(Into::into)
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            Ok(Self {
                _base: Default::default(),
                buffer: PyRwLock::new(BytesIOBuffer::new(Cursor::new(BytesIOStorage::default()))),
                closed: AtomicCell::new(false),
                exports: AtomicCell::new(0),
            })
        }
    }

    impl BytesIO {
        fn check_closed(&self, vm: &VirtualMachine) -> PyResult<()> {
            if self.closed.load() {
                Err(vm.new_value_error("I/O operation on closed file."))
            } else {
                Ok(())
            }
        }

        fn buffer(&self, vm: &VirtualMachine) -> PyResult<PyRwLockWriteGuard<'_, BytesIOBuffer>> {
            let buffer = self.buffer.write();
            if !self.closed.load() {
                Ok(buffer)
            } else {
                drop(buffer);
                Err(vm.new_value_error("I/O operation on closed file."))
            }
        }
    }

    impl SelfIter for BytesIO {}

    #[pyclass(
        flags(BASETYPE, HAS_DICT, HAS_WEAKREF),
        with(PyRef, Constructor, Iterable)
    )]
    impl Py<BytesIO> {
        #[pymethod]
        fn __init__(zelf: &Self, args: BytesIOArgs, vm: &VirtualMachine) -> PyResult<()> {
            {
                let mut buffer = zelf.try_resizable(vm)?;
                buffer.cursor.set_position(0);
                let storage = buffer.cursor.get_mut();
                storage.clear();
                if let Some(bytes) = args
                    .initial_bytes
                    .as_ref()
                    .and_then(|obj| obj.downcast_ref_if_exact::<PyBytes>(vm))
                {
                    *storage = BytesIOStorage::from_bytes(bytes.to_owned());
                    zelf.closed.store(false);
                    return Ok(());
                }
            }
            // Match the native write path for non-exact bytes, without holding a
            // buffer guard across __buffer__ or reopening an already closed stream.
            if let Some(value) = args.initial_bytes.as_deref() {
                let content = ArgContiguousBytesLike::try_from_borrowed_object(vm, value)?;
                zelf.write(content, vm)?;
                zelf.buffer.write().cursor.set_position(0);
            }
            Ok(())
        }

        #[pyslot]
        fn slot_iternext(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let stream = zelf.downcast_ref::<BytesIO>().unwrap();
            let line = stream.readline(OptionalSize { size: None }, vm)?;
            Ok(if line.as_bytes().is_empty() {
                PyIterReturn::StopIteration(None)
            } else {
                PyIterReturn::Return(line.into())
            })
        }

        #[pymethod]
        fn readable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.check_closed(vm)?;
            Ok(true)
        }

        #[pymethod]
        fn writable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.readable(vm)
        }

        #[pymethod]
        fn seekable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            self.readable(vm)
        }

        #[pymethod]
        fn flush(&self, vm: &VirtualMachine) -> PyResult<()> {
            if self.closed.load() {
                Err(vm.new_value_error("I/O operation on closed file."))
            } else {
                Ok(())
            }
        }

        #[pymethod]
        fn write(&self, b: ArgContiguousBytesLike, vm: &VirtualMachine) -> PyResult<u64> {
            let mut buffer = self.try_resizable(vm)?;
            // Acquiring the buffer can run `__buffer__`, which may have closed us.
            if self.closed.load() {
                drop(buffer);
                return Err(vm.new_value_error("I/O operation on closed file."));
            }
            if b.is_empty() {
                return Ok(0);
            }
            let pos = buffer.tell();
            let end = pos
                .checked_add(b.len() as u64)
                .filter(|&position| isize::try_from(position).is_ok())
                .ok_or_else(|| vm.new_overflow_error("new buffer size too large"))?;
            let data = buffer.cursor.get_mut().prepare_write(end as usize, vm)?;
            let mut writer = Cursor::new(data);
            writer.set_position(pos);
            b.with_ref(|bytes| writer.write_all(bytes))
                .map_err(|err| os_err(vm, err))?;
            buffer.cursor.set_position(end);
            Ok(b.len() as u64)
        }

        #[pymethod]
        fn writelines(&self, lines: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
            self.check_closed(vm)?;
            for line in lines.get_iter(vm)?.into_iter::<PyObjectRef>(vm) {
                let line = line?;
                let content = ArgContiguousBytesLike::try_from_borrowed_object(vm, &line)?;
                self.write(content, vm)?;
            }
            Ok(())
        }

        // Retrieves the entire bytes object value from the underlying buffer
        #[pymethod]
        fn getvalue(&self, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
            self.buffer(vm)?
                .cursor
                .get_mut()
                .snapshot(self.exports.load(), vm)
        }

        // Takes an integer k (bytes) and returns them from the underlying buffer
        // If k is undefined || k == -1, then we read all bytes until the end of the file.
        // This also increments the stream position by the value of k
        #[pymethod]
        #[pymethod(name = "read1")]
        fn read(&self, size: OptionalSize, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
            let mut buffer = self.buffer(vm)?;
            let size = size.to_usize();
            if let Some(shared) = buffer.consume_shared(size, false, self.exports.load(), vm)? {
                return Ok(shared);
            }
            Ok(vm
                .ctx
                .new_bytes(buffer.read(size).map_err(|_| vm.no_memory_error())?))
        }

        #[pymethod]
        fn readinto(zelf: &Self, buffer: ArgMemoryBuffer, vm: &VirtualMachine) -> PyResult<usize> {
            // A writable export of this stream addresses its owned storage.
            // Forwarding buffers preserve the backing object's byte range, so
            // like CPython's memmove, copy within that storage under one lock.
            if buffer.source_object().is(zelf.as_object()) {
                let buffer: PyBuffer = buffer.into();
                let destination = buffer.desc.contiguous_range();
                let mut buf = zelf.buffer(vm)?;
                let position = buf.cursor.position();
                let start = usize::try_from(position).unwrap_or(usize::MAX);
                let data = buf.cursor.get_mut().exported_bytes_mut();
                let count = destination.len().min(data.len().saturating_sub(start));
                if count != 0 {
                    data.copy_within(start..start + count, destination.start);
                    buf.cursor.set_position(position + count as u64);
                }
                return Ok(count);
            }
            let mut buf = zelf.buffer(vm)?;
            let ret = buf
                .cursor
                .read(&mut buffer.borrow_buf_mut())
                .map_err(|_| vm.new_value_error("Error readinto from Take"))?;

            Ok(ret)
        }

        //skip to the jth position
        #[pymethod]
        fn seek(&self, pos: PySsize, whence: HowArg, vm: &VirtualMachine) -> PyResult<u64> {
            let mut buffer = self.buffer(vm)?;
            let base = match whence.whence.into_primitive() {
                0 if pos < 0 => {
                    return Err(vm.new_value_error(format!("negative seek value {pos}")));
                }
                0 => 0,
                1 => buffer.tell(),
                2 => buffer.cursor.get_ref().as_ref().len() as u64,
                how => {
                    return Err(
                        vm.new_value_error(format!("invalid whence ({how}, should be 0, 1 or 2)"))
                    );
                }
            };
            let position = if pos < 0 {
                base.saturating_sub(pos.unsigned_abs() as u64)
            } else {
                base.checked_add(pos as u64)
                    .filter(|&position| isize::try_from(position).is_ok())
                    .ok_or_else(|| vm.new_overflow_error("new position too large"))?
            };
            buffer
                .seek(SeekFrom::Start(position))
                .map_err(|err| os_err(vm, err))
        }

        #[pymethod]
        fn tell(&self, vm: &VirtualMachine) -> PyResult<u64> {
            Ok(self.buffer(vm)?.tell())
        }

        #[pymethod]
        fn readline(&self, size: OptionalSize, vm: &VirtualMachine) -> PyResult<PyBytesRef> {
            let mut buffer = self.buffer(vm)?;
            let size = size.to_usize();
            if let Some(shared) = buffer.consume_shared(size, true, self.exports.load(), vm)? {
                return Ok(shared);
            }
            Ok(vm.ctx.new_bytes(buffer.readline(size, vm)?))
        }

        #[pymethod]
        fn readlines(&self, size: OptionalPos, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
            // Unlike IOBase.readlines, BytesIO checks closed before accepting
            // only int/None (not __index__), and reads its storage directly.
            let mut buffer = self.buffer.write();
            self.check_closed(vm)?;
            let maxsize = match size.size.as_deref() {
                None => -1,
                Some(obj) => {
                    let integer =
                        obj.downcast_ref::<crate::builtins::PyInt>()
                            .ok_or_else(|| {
                                vm.new_type_error(format!(
                                    "integer argument expected, got '{}'",
                                    obj.class().slot_name(),
                                ))
                            })?;
                    integer.as_bigint().to_isize().ok_or_else(|| {
                        vm.new_overflow_error("Python int too large to convert to C ssize_t")
                    })?
                }
            };
            let mut lines = Vec::new();
            let mut total = 0;
            loop {
                let line = buffer.readline(None, vm)?;
                if line.is_empty() {
                    break;
                }
                total += line.len();
                lines.try_reserve(1).map_err(|_| vm.no_memory_error())?;
                lines.push(vm.ctx.new_bytes(line).into());
                if maxsize > 0 && total >= maxsize as usize {
                    break;
                }
            }
            Ok(lines)
        }

        #[pymethod]
        fn truncate(&self, pos: OptionalPos, vm: &VirtualMachine) -> PyResult<usize> {
            self.check_closed(vm)?;
            drop(self.try_resizable(vm)?);
            let pos = memory_truncate_pos(pos.size, "size", vm)?;
            // __index__ may close the stream or create a view of its storage.
            self.check_closed(vm)?;
            let mut buffer = self.try_resizable(vm)?;
            if self.closed.load() {
                drop(buffer);
                return Err(vm.new_value_error("I/O operation on closed file."));
            }
            let pos = pos.unwrap_or_else(|| buffer.tell() as usize);
            buffer.cursor.get_mut().truncate(pos, vm)?;
            Ok(pos)
        }

        #[pygetset]
        fn closed(&self) -> bool {
            self.closed.load()
        }

        #[pymethod]
        fn close(&self, vm: &VirtualMachine) -> PyResult<()> {
            let mut buffer = self.try_resizable(vm)?;
            self.closed.store(true);
            *buffer = BytesIOBuffer::new(Cursor::new(BytesIOStorage::default()));
            Ok(())
        }

        #[pymethod]
        fn __getstate__(zelf: PyRef<BytesIO>, vm: &VirtualMachine) -> PyResult<PyTupleRef> {
            let mut buffer = zelf.buffer(vm)?;
            let content = buffer.cursor.get_mut().snapshot(zelf.exports.load(), vm)?;
            let pos = buffer.tell();
            drop(buffer);

            let dict_obj = memory_state_dict(zelf.as_object(), vm);

            // Return (content, position, dict)
            Ok(vm
                .ctx
                .new_tuple(vec![content.into(), vm.ctx.new_int(pos).into(), dict_obj]))
        }

        #[pymethod]
        fn __setstate__(
            zelf: PyRef<BytesIO>,
            object: PyObjectRef,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let state = object
                .downcast_ref::<PyTuple>()
                .filter(|state| state.len() >= 3)
                .ok_or_else(|| {
                    vm.new_type_error(format!(
                        "{}.__setstate__ argument should be 3-tuple, got {}",
                        memory_state_type_name(zelf.class()),
                        memory_state_type_name(object.class()),
                    ))
                })?;

            // CPython resets the stream before writing the new buffer, even if
            // validating the content or position subsequently fails.
            {
                let mut buffer = zelf.try_resizable(vm)?;
                buffer.cursor.set_position(0);
                buffer.cursor.get_mut().clear();
            }
            let content = ArgContiguousBytesLike::try_from_object(vm, state.as_slice()[0].clone())?;
            zelf.write(content, vm)?;

            let position = &state.as_slice()[1];
            let position = position
                .downcast_ref::<crate::builtins::PyInt>()
                .ok_or_else(|| {
                    vm.new_type_error(format!(
                        "second item of state must be an integer, not {}",
                        memory_state_type_name(position.class()),
                    ))
                })?;
            let position = position.as_bigint().to_isize().ok_or_else(|| {
                vm.new_overflow_error("Python int too large to convert to C ssize_t")
            })?;
            if position < 0 {
                return Err(vm.new_value_error("position value cannot be negative"));
            }
            zelf.buffer.write().cursor.set_position(position as u64);

            restore_memory_state_dict(zelf.as_object(), &state.as_slice()[2], "third", vm)
        }

        #[pymethod]
        fn isatty(&self, vm: &VirtualMachine) -> PyResult<bool> {
            if self.closed() {
                return Err(vm.new_value_error("I/O operation on closed file."));
            }

            Ok(false)
        }
    }

    #[pyclass]
    impl PyRef<BytesIO> {
        #[pymethod]
        fn getbuffer(
            self,
            _args: UnpackKeywords<()>,
            vm: &VirtualMachine,
        ) -> PyResult<PyMemoryView> {
            // CPython exposes a distinct buffer exporter for each call.
            let exporter = BytesIOExport { source: self }.into_ref(&vm.ctx);
            let buffer = BytesIOExport::as_buffer(&exporter, vm)?;
            PyMemoryView::from_buffer(buffer, vm)
        }
    }

    #[pyattr]
    #[pyclass(name = "_BytesIOBuffer", traverse)]
    #[derive(Debug, PyPayload)]
    struct BytesIOExport {
        source: PyRef<BytesIO>,
    }

    #[pyclass(with(AsBuffer), flags(IMMUTABLETYPE, DISALLOW_INSTANTIATION))]
    impl BytesIOExport {}

    impl AsBuffer for BytesIOExport {
        const RELEASE_BUFFER: bool = true;

        // bytesiobuf_getbuffer: acquire a new export from the source each
        // time, as the exporter itself may outlive earlier views.
        fn as_buffer(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyBuffer> {
            let mut storage = zelf.source.buffer(vm)?;
            let len = storage.cursor.get_mut().prepare_export(vm)?;
            Ok(PyBuffer::new(
                zelf.to_owned().into(),
                BufferDescriptor::simple(len, false),
                &BYTES_IO_BUFFER_METHODS,
            ))
        }
    }

    // Resolve the storage owner without another export or Python callback.
    pub(crate) fn bytesio_buffer_owner(obj: &PyObject) -> Option<&PyObject> {
        obj.downcast_ref::<BytesIOExport>()
            .map(|exporter| exporter.source.as_object())
    }

    static BYTES_IO_BUFFER_METHODS: BufferMethods = BufferMethods {
        obj_bytes: |buffer| {
            let zelf = &buffer.obj_as::<BytesIOExport>().source;
            PyRwLockReadGuard::map(zelf.buffer.read(), |x| x.cursor.get_ref().as_ref()).into()
        },
        obj_bytes_mut: |buffer| {
            let zelf = &buffer.obj_as::<BytesIOExport>().source;
            PyRwLockWriteGuard::map(zelf.buffer.write(), |x| {
                x.cursor.get_mut().exported_bytes_mut()
            })
            .into()
        },

        release: |buffer| {
            buffer.obj_as::<BytesIOExport>().source.exports.fetch_sub(1);
        },

        retain: |buffer| {
            buffer.obj_as::<BytesIOExport>().source.exports.fetch_add(1);
        },
    };

    impl BufferResizeGuard for BytesIO {
        type Resizable<'a> = PyRwLockWriteGuard<'a, BytesIOBuffer>;

        fn try_resizable_opt(&self) -> Option<Self::Resizable<'_>> {
            let w = self.buffer.write();
            (self.exports.load() == 0).then_some(w)
        }
    }

    #[repr(u8)]
    #[derive(Debug)]
    enum FileMode {
        Read = b'r',
        Write = b'w',
        Exclusive = b'x',
        Append = b'a',
    }

    #[repr(u8)]
    #[derive(Debug)]
    enum EncodeMode {
        Text = b't',
        Bytes = b'b',
    }

    #[derive(Debug)]
    struct Mode {
        file: Option<FileMode>,
        encode: EncodeMode,
        plus: bool,
    }

    impl core::str::FromStr for Mode {
        type Err = ParseModeError;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            let mut creating = false;
            let mut reading = false;
            let mut writing = false;
            let mut appending = false;
            let mut plus = false;
            let mut text = false;
            let mut binary = false;

            // _io_open_impl first scans the complete mode for unknown or
            // duplicate characters, then validates combinations.
            for ch in s.bytes() {
                let flag = match ch {
                    b'x' => &mut creating,
                    b'r' => &mut reading,
                    b'w' => &mut writing,
                    b'a' => &mut appending,
                    b'+' => &mut plus,
                    b't' => &mut text,
                    b'b' => &mut binary,
                    _ => return Err(ParseModeError::InvalidMode),
                };
                if core::mem::replace(flag, true) {
                    return Err(ParseModeError::InvalidMode);
                }
            }

            if text && binary {
                return Err(ParseModeError::MultipleEncode);
            }
            let file = match (creating, reading, writing, appending) {
                (true, false, false, false) => Some(FileMode::Exclusive),
                (false, true, false, false) => Some(FileMode::Read),
                (false, false, true, false) => Some(FileMode::Write),
                (false, false, false, true) => Some(FileMode::Append),
                // The raw FileIO constructor rejects a missing access mode,
                // after open() has checked binary arguments and warnings.
                (false, false, false, false) => None,
                _ => return Err(ParseModeError::MultipleFile),
            };
            let encode = if binary {
                EncodeMode::Bytes
            } else {
                EncodeMode::Text
            };

            Ok(Self { file, encode, plus })
        }
    }

    impl Mode {
        const fn rawmode(&self) -> &'static str {
            match (&self.file, self.plus) {
                (Some(FileMode::Read), true) => "r+",
                (Some(FileMode::Read), false) => "r",
                (Some(FileMode::Write), true) => "w+",
                (Some(FileMode::Write), false) => "w",
                (Some(FileMode::Exclusive), true) => "x+",
                (Some(FileMode::Exclusive), false) => "x",
                (Some(FileMode::Append), true) => "a+",
                (Some(FileMode::Append), false) => "a",
                (None, true) => "+",
                (None, false) => "",
            }
        }
    }

    enum ParseModeError {
        InvalidMode,
        MultipleFile,
        MultipleEncode,
    }

    impl ParseModeError {
        fn error_msg(&self, mode_string: &str) -> String {
            match self {
                Self::InvalidMode => format!("invalid mode: '{mode_string}'"),
                Self::MultipleFile => {
                    "must have exactly one of create/read/write/append mode".to_owned()
                }
                Self::MultipleEncode => "can't have text and binary mode at once".to_owned(),
            }
        }
    }

    #[derive(FromArgs)]
    struct IoOpenArgs {
        file: PyObjectRef,
        #[pyarg(any, optional, py_default = "'r'")]
        mode: OptionalArg<ArgNulFreeStr>,
        #[pyarg(any, default = ArgCInt::from(-1), py_default = "-1")]
        buffering: ArgCInt,
        #[pyarg(any, optional)]
        encoding: Option<ArgNulFreeStr>,
        #[pyarg(any, optional)]
        errors: Option<ArgNulFreeStr>,
        #[pyarg(any, optional)]
        newline: Option<ArgNulFreeStr>,
        #[pyarg(any, default = true)]
        closefd: ArgIntoBool,
        #[pyarg(any, optional)]
        opener: Option<PyObjectRef>,
    }

    #[pyfunction]
    fn open(args: IoOpenArgs, vm: &VirtualMachine) -> PyResult {
        let mode = args.mode.into_option();
        io_open(
            args.file,
            mode.as_ref().map(|s| s.as_str()),
            OpenArgs {
                buffering: args.buffering.value as isize,
                encoding: args.encoding.map(ArgNulFreeStr::into_utf8_ref),
                errors: args.errors.map(ArgNulFreeStr::into_utf8_ref),
                newline: args.newline.map(ArgNulFreeStr::into_utf8_ref),
                closefd: args.closefd.into(),
                opener: args.opener,
            },
            vm,
        )
    }

    #[derive(FromArgs)]
    struct OpenCodeArgs {
        #[pyarg(any)]
        path: PyStrRef,
    }

    #[pyfunction]
    fn open_code(args: OpenCodeArgs, vm: &VirtualMachine) -> PyResult {
        // PyFile_OpenCodeObject delegates to _io.open in the absence of a hook.
        crate::import::import_module(vm, vm.ctx.intern_str("_io"))?
            .get_attr("open", vm)?
            .call((args.path, vm.ctx.new_str("rb")), vm)
    }

    #[derive(FromArgs)]
    pub struct OpenArgs {
        #[pyarg(any, default = -1)]
        pub buffering: isize,
        #[pyarg(any, optional)]
        pub encoding: Option<PyUtf8StrRef>,
        #[pyarg(any, optional)]
        pub errors: Option<PyUtf8StrRef>,
        #[pyarg(any, optional)]
        pub newline: Option<PyUtf8StrRef>,
        #[pyarg(any, default = true)]
        pub closefd: bool,
        #[pyarg(any, optional)]
        pub opener: Option<PyObjectRef>,
    }

    impl Default for OpenArgs {
        fn default() -> Self {
            Self {
                buffering: -1,
                encoding: None,
                errors: None,
                newline: None,
                closefd: true,
                opener: None,
            }
        }
    }

    /// Reinit per-object IO buffer locks on std streams after `fork()`.
    ///
    /// # Safety
    ///
    /// Must only be called from the single-threaded child process immediately
    /// after `fork()`, before any other thread is created.
    #[cfg(all(unix, feature = "threading", feature = "host_env", feature = "fork"))]
    pub(crate) unsafe fn reinit_std_streams_after_fork(vm: &VirtualMachine) {
        for name in ["stdin", "stdout", "stderr"] {
            let Ok(stream) = vm.sys_module.get_attr(name, vm) else {
                continue;
            };
            reinit_io_locks(&stream);
        }
    }

    #[cfg(all(unix, feature = "threading", feature = "host_env", feature = "fork"))]
    fn reinit_io_locks(obj: &PyObject) {
        use crate::common::lock::reinit_thread_mutex_after_fork;

        if let Some(tio) = obj.downcast_ref::<TextIOWrapper>() {
            unsafe { reinit_thread_mutex_after_fork(&tio.data) };
            if let Some(state) = tio.data.lock() {
                if let Some(data) = state.data()
                    && let Some(decoder) = &data.decoder
                {
                    reinit_io_locks(decoder);
                }
                let buffer = match &*state {
                    TextIOState::Partial { buffer, .. } => buffer.clone(),
                    TextIOState::Cleared { .. } => None,
                    TextIOState::Ready(_) => tio.buffer.load_owned(),
                };
                if let Some(buffer) = buffer {
                    reinit_io_locks(&buffer);
                }
            }
            return;
        }
        if let Some(nl) = obj.downcast_ref::<IncrementalNewlineDecoder>() {
            unsafe { reinit_thread_mutex_after_fork(&nl.data) };
            return;
        }
        if let Some(br) = obj.downcast_ref::<BufferedReader>() {
            unsafe { reinit_thread_mutex_after_fork(&br.data) };
            return;
        }
        if let Some(bw) = obj.downcast_ref::<BufferedWriter>() {
            unsafe { reinit_thread_mutex_after_fork(&bw.data) };
            return;
        }
        if let Some(brw) = obj.downcast_ref::<BufferedRandom>() {
            unsafe { reinit_thread_mutex_after_fork(&brw.data) };
            return;
        }
        if let Some(brw) = obj.downcast_ref::<BufferedRWPair>() {
            if let Some(reader) = brw.read.load_owned() {
                reinit_io_locks(reader.as_object());
            }
            if let Some(writer) = brw.write.load_owned() {
                reinit_io_locks(writer.as_object());
            }
        }
    }

    pub fn io_open(
        file: PyObjectRef,
        mode: Option<&str>,
        opts: OpenArgs,
        vm: &VirtualMachine,
    ) -> PyResult {
        // Match _io.open: numeric objects go to FileIO unchanged; other
        // arguments are resolved through the path protocol before mode parsing.
        let file = if crate::protocol::PyNumber::check(&file) {
            file
        } else {
            // Keep the original argument alive through opening and wrapper setup.
            FsPath::try_from_path_like(file.as_object().to_owned(), false, vm)?.to_pyobject(vm)
        };

        // mode is optional: 'rt' is the default mode (open from reading text)
        let mode_string = mode.unwrap_or("r");
        let mode = mode_string
            .parse::<Mode>()
            .map_err(|e| vm.new_value_error(e.error_msg(mode_string)))?;

        if let EncodeMode::Bytes = mode.encode {
            let msg = if opts.encoding.is_some() {
                Some("binary mode doesn't take an encoding argument")
            } else if opts.errors.is_some() {
                Some("binary mode doesn't take an errors argument")
            } else if opts.newline.is_some() {
                Some("binary mode doesn't take a newline argument")
            } else {
                None
            };
            if let Some(msg) = msg {
                return Err(vm.new_value_error(msg));
            }
        }

        // Warn if line buffering is requested in binary mode
        if opts.buffering == 1 && matches!(mode.encode, EncodeMode::Bytes) {
            crate::stdlib::_warnings::warn(
                vm.ctx.exceptions.runtime_warning,
                "line buffering (buffering=1) isn't supported in binary mode, the default buffer size will be used".to_owned(),
                1,
                vm,
            )?;
        }

        // Construct a RawIO (subclass of RawIOBase)
        // On Windows, use _WindowsConsoleIO for console handles.
        // This is subsequently consumed by a Buffered Class.
        let is_console = cfg_select! {
            all(feature = "host_env", windows) => {
                !vm.state.config.settings.legacy_windows_stdio
                    && super::winconsoleio::pyio_get_console_type(&file, vm) != '\0'
            }
            _ => false,
        };

        let file_io_class: &Py<PyType> = cfg_select! {
            all(feature = "host_env", windows) => {
                if is_console {
                    Some(super::winconsoleio::WindowsConsoleIO::static_type())
                } else {
                    Some(super::fileio::FileIO::static_type())
                }
            }
            feature = "host_io" => Some(super::fileio::FileIO::static_type()),
            _ => None,
        }
        .ok_or_else(|| {
            if mode.file.is_none() {
                vm.new_value_error(
                    "Must have exactly one of create/read/write/append mode and at most one plus",
                )
            } else {
                new_unsupported_operation(
                    "Couldn't get FileIO, io.open likely isn't supported on your platform",
                    vm,
                )
            }
        })?;
        let raw = PyType::call(
            file_io_class,
            (file, mode.rawmode(), opts.closefd, opts.opener).into_args(vm),
            vm,
        )?;

        let isatty = opts.buffering < 0 && {
            let raw = &raw;
            let isatty = || {
                let result = vm.call_method(raw, "isatty", ())?;
                bool::try_from_object(vm, result)
            };
            cfg_select! {
                feature = "host_io" => match raw.downcast_ref::<super::fileio::FileIO>() {
                    Some(raw) => raw._isatty_open_only(vm)?,
                    None => isatty()?,
                },
                _ => isatty()?,
            }
        };

        let line_buffering = opts.buffering == 1 || isatty;

        let buffering = if opts.buffering < 0 || opts.buffering == 1 {
            DEFAULT_BUFFER_SIZE
        } else {
            opts.buffering as usize
        };

        if buffering == 0 {
            let ret = match mode.encode {
                EncodeMode::Text => {
                    let _ = vm.call_method(&raw, "close", ());
                    Err(vm.new_value_error("can't have unbuffered text I/O"))
                }
                EncodeMode::Bytes => Ok(raw),
            };
            return ret;
        }

        let cls = if mode.plus {
            BufferedRandom::static_type()
        } else {
            match mode.file {
                Some(FileMode::Read) => BufferedReader::static_type(),
                Some(_) => BufferedWriter::static_type(),
                None => {
                    return Err(vm.new_value_error(format!("unknown mode: '{mode_string}'")));
                }
            }
        };
        let buffered = PyType::call(cls, (raw, buffering).into_args(vm), vm)?;

        match mode.encode {
            EncodeMode::Text => {
                let encoding = if is_console {
                    // Console IO always uses utf-8
                    Some(PyUtf8Str::from("utf-8").into_ref(&vm.ctx))
                } else {
                    match opts.encoding {
                        Some(enc) => Some(enc),
                        None => {
                            let encoding =
                                text_encoding(vm.ctx.none(), StackLevelArg { stacklevel: 2 }, vm)?;
                            Some(PyUtf8StrRef::try_from_object(vm, encoding.into())?)
                        }
                    }
                };
                let tio = TextIOWrapper::static_type();
                let wrapper = PyType::call(
                    tio,
                    (
                        buffered.clone(),
                        encoding,
                        opts.errors,
                        opts.newline,
                        line_buffering,
                    )
                        .into_args(vm),
                    vm,
                )
                .inspect_err(|_err| {
                    let _ = vm.call_method(&buffered, "close", ());
                })?;
                wrapper.set_attr("mode", vm.new_pyobj(mode_string), vm)?;
                Ok(wrapper)
            }
            EncodeMode::Bytes => Ok(buffered),
        }
    }

    fn create_unsupported_operation(ctx: &Context) -> PyTypeRef {
        use crate::builtins::type_::PyAttributes;
        use crate::types::PyTypeSlots;

        let mut attrs = PyAttributes::default();
        attrs.insert(identifier!(ctx, __module__), ctx.new_str("io").into());

        PyType::new_heap(
            "UnsupportedOperation",
            vec![
                ctx.exceptions.os_error.to_owned(),
                ctx.exceptions.value_error.to_owned(),
            ],
            attrs,
            PyTypeSlots::heap_default(),
            ctx.types.type_type.to_owned(),
            ctx,
        )
        .unwrap()
    }

    pub(super) fn unsupported_operation(vm: &VirtualMachine) -> PyTypeRef {
        static CELL: InterpreterCell<PyTypeRef> = InterpreterCell::new();
        CELL.get_or_init(vm, || create_unsupported_operation(&vm.ctx))
    }

    #[cfg(all(feature = "host_env", feature = "stdio"))]
    pub(crate) fn default_text_encoding(vm: &VirtualMachine) -> PyResult<PyUtf8StrRef> {
        TextIOWrapper::resolve_encoding(None, vm)
    }

    fn warn_missing_encoding(stacklevel: usize, vm: &VirtualMachine) -> PyResult<()> {
        crate::stdlib::_warnings::warn(
            vm.ctx.exceptions.encoding_warning,
            "'encoding' argument not specified".to_owned(),
            stacklevel,
            vm,
        )
    }

    #[pyfunction]
    fn text_encoding(
        encoding: PyObjectRef,
        stacklevel: StackLevelArg,
        vm: &VirtualMachine,
    ) -> PyResult<PyStrRef> {
        if vm.is_none(&encoding) {
            let encoding = if vm.state.config.settings.utf8_mode > 0 {
                "utf-8"
            } else {
                "locale"
            };
            if vm.state.config.settings.warn_default_encoding {
                let mut stacklevel = stacklevel.stacklevel;
                if stacklevel > 1
                    && let Some(code) = crate::frame::current_code()
                    && let Some(stdlib_dir) = vm.state.config.paths.stdlib_dir.as_deref()
                {
                    let path = code.source_path().as_bytes();
                    if !path.starts_with(stdlib_dir.as_bytes()) {
                        stacklevel = stacklevel.saturating_sub(1);
                    }
                }
                let stacklevel = usize::try_from(stacklevel).unwrap_or(0);
                warn_missing_encoding(stacklevel, vm)?;
            }
            return Ok(vm.ctx.new_str(encoding));
        }
        encoding.try_into_value(vm)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn memory_text_translation_borrows_unchanged_text() {
            crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
                let source = Wtf8Buf::from_bytes(b"a\xed\xa0\x80\r\n\xc3\xa9\rb\n".to_vec()).unwrap();
                for (newline, expected) in [
                    (Newlines::Universal, &b"a\xed\xa0\x80\n\xc3\xa9\nb\n"[..]),
                    (Newlines::Cr, &b"a\xed\xa0\x80\r\r\xc3\xa9\rb\r"[..]),
                    (Newlines::Crlf, &b"a\xed\xa0\x80\r\r\n\xc3\xa9\rb\r\n"[..]),
                ] {
                    let result = StringIO::translate_newlines(&source, newline, vm).unwrap();
                    assert!(matches!(result, Cow::Owned(_)));
                    assert_eq!(result.as_bytes(), expected);
                }
                for newline in [Newlines::Passthrough, Newlines::Lf] {
                    let result = StringIO::translate_newlines(&source, newline, vm).unwrap();
                    assert!(matches!(result, Cow::Borrowed(text) if core::ptr::eq(text, source.as_slice())));
                }
                let source = Wtf8::new("é🙂");
                for newline in [Newlines::Universal, Newlines::Cr, Newlines::Crlf] {
                    let result = StringIO::translate_newlines(source, newline, vm).unwrap();
                    assert!(matches!(result, Cow::Borrowed(text) if core::ptr::eq(text, source)));
                }
            });
        }

        #[test]
        fn closed_memory_streams_release_storage() {
            crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
                let text = StringIO {
                    _base: Default::default(),
                    buffer: PyRwLock::new(StringIOBuffer::new(vec![b'x'; 1024])),
                    newline: AtomicCell::new(Newlines::Lf),
                    seennl: AtomicCell::new(SeenNewline::empty()),
                    state: AtomicCell::new(StringIOState::Open),
                };
                let text = text.into_ref(&vm.ctx);
                text.close();
                assert_eq!(text.buffer.read().bytes.cursor.get_ref().capacity(), 0);

                let storage = BytesIOStorage::Owned {
                    data: vec![0; 1024],
                    allocated: 1024,
                };
                let bytes = BytesIO {
                    _base: Default::default(),
                    buffer: PyRwLock::new(BytesIOBuffer::new(Cursor::new(storage))),
                    closed: AtomicCell::new(false),
                    exports: AtomicCell::new(0),
                };
                let bytes = bytes.into_ref(&vm.ctx);
                bytes.close(vm).unwrap();
                assert!(matches!(
                    bytes.buffer.read().cursor.get_ref(),
                    BytesIOStorage::Owned { data, .. } if data.capacity() == 0
                ));
            });
        }

        #[test]
        fn buffered_read() {
            let data = vec![1, 2, 3, 4];
            let bytes = None;
            let mut buffered = BufferedIO {
                cursor: Cursor::new(data.clone()),
            };

            assert_eq!(buffered.read(bytes).unwrap(), data);
            assert_eq!(buffered.tell(), 4);
            buffered.seek(SeekFrom::Start(u64::MAX)).unwrap();
            assert!(buffered.read(None).unwrap().is_empty());
            assert_eq!(buffered.tell(), u64::MAX);
        }

        #[test]
        fn buffered_seek() {
            let data = vec![1, 2, 3, 4];
            let count: u64 = 2;
            let mut buffered = BufferedIO {
                cursor: Cursor::new(data),
            };

            assert_eq!(buffered.seek(SeekFrom::Start(count)).unwrap(), count);
            assert_eq!(buffered.read(Some(count as usize)).unwrap(), vec![3, 4]);
        }

        #[test]
        fn buffered_value() {
            let data = vec![1, 2, 3, 4];
            let buffered = BufferedIO {
                cursor: Cursor::new(data.clone()),
            };

            assert_eq!(buffered.getvalue().unwrap(), data);
        }
    }

    pub(crate) fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        // Call auto-generated initialization first
        __module_exec(vm, module);

        // The FileIO type is part of the io API even when the embedding
        // configuration denies host descriptor access.
        super::fileio::module_exec(vm, module)?;

        // Initialize WindowsConsoleIO type (Windows only)
        #[cfg(all(feature = "host_env", windows))]
        super::winconsoleio::module_exec(vm, module)?;

        let unsupported_operation = unsupported_operation(vm);
        extend_module!(vm, module, {
            "UnsupportedOperation" => unsupported_operation,
            "BlockingIOError" => vm.ctx.exceptions.blocking_io_error.to_owned(),
        });
        Ok(())
    }
}
#[cfg(not(native_host_io))]
mod fileio_host {
    pub(super) use rustpython_host_env::crt_fd::ftruncate as truncate;
    pub(super) use rustpython_host_env::io::{
        FileMode, is_interrupted_error, is_seekable, is_would_block_error, read_once,
        reads_without_waiting, seek, tell, write_once,
    };
    #[cfg(feature = "host_io")]
    pub(super) use rustpython_host_env::io::{
        inspect_file_target, parse_fileio_mode, seek_to_end, should_forget_fd_after_inspect_error,
    };
}

// FileIO construction requires host descriptor access, not the full Python
// OS module. Its type and closed-object behavior do not require that capability.
#[pymodule]
mod fileio {
    use super::{_io::*, Offset, iobase_finalize};
    #[cfg(not(native_host_io))]
    use crate::host_env::crt_fd;
    #[cfg(feature = "host_io")]
    use crate::host_env::errno::errors::{EBADF, EINTR, EISDIR, ESPIPE};
    use crate::host_env::os::ErrorExt;
    use crate::{
        AsObject, Py, PyObject, PyObjectRef, PyResult, VirtualMachine,
        common::wtf8::Wtf8Buf,
        convert::{IntoPyException, ToPyException},
        function::{
            ArgBytesLike, ArgIntoBool, ArgMemoryBuffer, ArgNulFreeStr, OptionalArg, UnpackKeywords,
        },
        types::{Constructor, DefaultConstructor},
    };
    #[cfg(feature = "host_io")]
    use crate::{
        TryFromObject, builtins::PyBaseExceptionRef, exceptions::ToOSErrorBuilder, ospath::OsPath,
    };

    #[cfg(not(native_host_io))]
    use super::fileio_host as host_io;
    #[cfg(native_host_io)]
    use crate::native_host_io::file_ops as host_io;
    use core::sync::atomic::{AtomicBool, Ordering};
    use crossbeam_utils::atomic::AtomicCell;
    #[cfg(native_host_io)]
    type FileHandle<'a> = rustpython_wasi_host::Handle;
    #[cfg(not(native_host_io))]
    type FileHandle<'a> = crt_fd::Borrowed<'a>;
    #[cfg(native_host_io)]
    type BorrowedFileHandle<'a> = &'a rustpython_wasi_host::Handle;
    #[cfg(not(native_host_io))]
    type BorrowedFileHandle<'a> = crt_fd::Borrowed<'a>;

    // CPython checks once that the platform honors the atomic open flag,
    // but always checks descriptors returned by a custom opener.
    #[cfg(all(
        feature = "host_io",
        not(native_host_io),
        any(unix, target_os = "wasi")
    ))]
    fn ensure_open_noninheritable(fd: i32, custom_opener: bool) -> std::io::Result<()> {
        use rustpython_host_env::fcntl::{get_inheritable_raw, set_inheritable_raw};

        static OPEN_CLOEXEC_WORKS: AtomicCell<Option<bool>> = AtomicCell::new(None);
        if !custom_opener {
            let works = match OPEN_CLOEXEC_WORKS.load() {
                Some(works) => works,
                None => {
                    let works = !get_inheritable_raw(fd)?;
                    OPEN_CLOEXEC_WORKS.store(Some(works));
                    works
                }
            };
            if works {
                return Ok(());
            }
        }
        set_inheritable_raw(fd, false)
    }

    #[pyattr]
    #[pyclass(module = "_io", name, base = _RawIOBase)]
    #[derive(Debug)]
    pub(super) struct FileIO {
        _base: _RawIOBase,
        #[cfg(not(native_host_io))]
        fd: AtomicCell<i32>,
        #[cfg(native_host_io)]
        fd: crate::native_host_io::Descriptor,
        #[cfg(not(native_host_io))]
        closefd: AtomicCell<bool>,
        mode: AtomicCell<host_io::FileMode>,
        seekable: AtomicCell<Option<bool>>,
        blksize: AtomicCell<i64>,
        size_at_open: AtomicCell<usize>,
        known_non_character_device_at_open: AtomicBool,
        #[pymember(name = "_finalizing", writable)]
        finalizing: AtomicBool,
    }

    #[derive(FromArgs)]
    pub(super) struct FileIOArgs {
        #[pyarg(any)]
        file: PyObjectRef,
        // The input default is r; the mode property normalizes it to rb.
        #[pyarg(any, optional, py_default = "'r'")]
        mode: OptionalArg<ArgNulFreeStr>,
        #[pyarg(any, default = ArgIntoBool::TRUE)]
        closefd: ArgIntoBool,
        #[pyarg(any, optional)]
        opener: Option<PyObjectRef>,
    }

    impl Default for FileIO {
        fn default() -> Self {
            Self {
                _base: Default::default(),
                #[cfg(not(native_host_io))]
                fd: AtomicCell::new(-1),
                #[cfg(native_host_io)]
                fd: Default::default(),
                #[cfg(not(native_host_io))]
                closefd: AtomicCell::new(true),
                mode: AtomicCell::new(host_io::FileMode::empty()),
                seekable: AtomicCell::new(None),
                blksize: AtomicCell::new(super::DEFAULT_BUFFER_SIZE as _),
                size_at_open: AtomicCell::new(0),
                known_non_character_device_at_open: AtomicBool::new(false),
                finalizing: AtomicBool::new(false),
            }
        }
    }

    impl DefaultConstructor for FileIO {}

    impl FileIO {
        #[inline]
        fn repr_str(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            // CPython uses %.100s for the native type name, without splitting
            // a UTF-8 character. Own it before the attribute or repr callback.
            let type_name = {
                let name = zelf.class().slot_name();
                name[..name.floor_char_boundary(name.len().min(100))].to_owned()
            };
            if zelf.fd.load() < 0 {
                return Ok(Wtf8Buf::from(format!("<{type_name} [closed]>")));
            }
            let name = vm.get_attribute_opt(zelf.as_object(), "name")?;
            let mode = zelf.mode();
            let closefd = if zelf.closefd_value() {
                "True"
            } else {
                "False"
            };
            let mut repr = Wtf8Buf::from(format!("<{type_name}"));
            if let Some(name) = name {
                let name_repr = repr_file_obj_name(zelf.as_object(), &name, &type_name, vm)?;
                repr.push_wtf8(" name=".as_ref());
                repr.push_wtf8(name_repr.as_wtf8());
            } else {
                let fd = zelf.fd.load();
                repr.push_wtf8(format!(" fd={fd}").as_str().as_ref());
            }
            repr.push_wtf8(
                format!(" mode='{mode}' closefd={closefd}>")
                    .as_str()
                    .as_ref(),
            );
            Ok(repr)
        }
    }

    impl FileIO {
        #[cfg(feature = "host_io")]
        fn cleanup_init_error(
            &self,
            error: PyBaseExceptionRef,
            fd_is_own: bool,
            vm: &VirtualMachine,
        ) -> PyBaseExceptionRef {
            // CPython uses ownership of the original argument, even if assigning
            // name reinitialized the stream with a different descriptor.
            if fd_is_own {
                if let Err(err) = self.internal_close() {
                    let close_error = err.to_pyexception(vm);
                    close_error.chain_native_cleanup_error(error);
                    return close_error;
                }
            } else {
                // Forget a descriptor supplied by the caller without closing it.
                self.forget_fd();
                self.clear_stat_at_open();
            }
            error
        }

        fn closefd_value(&self) -> bool {
            #[cfg(native_host_io)]
            {
                self.fd.closefd()
            }
            #[cfg(not(native_host_io))]
            {
                self.closefd.load()
            }
        }
        fn forget_fd(&self) {
            #[cfg(native_host_io)]
            self.fd.forget();
            #[cfg(not(native_host_io))]
            self.fd.store(-1);
        }
        fn clear_stat_at_open(&self) {
            self.blksize.store(super::DEFAULT_BUFFER_SIZE as _);
            self.size_at_open.store(0);
            self.known_non_character_device_at_open
                .store(false, Ordering::Relaxed);
        }

        #[cfg(native_host_io)]
        fn internal_close(&self) -> std::io::Result<()> {
            let result = self.fd.close();
            self.clear_stat_at_open();
            result
        }
        #[cfg(not(native_host_io))]
        fn internal_close(&self) -> std::io::Result<()> {
            let fd = self.fd.swap(-1);
            let result = if fd >= 0 {
                rustpython_host_env::io::close_owned_fd(unsafe { crt_fd::Owned::from_raw(fd) })
            } else {
                Ok(())
            };
            self.clear_stat_at_open();
            result
        }

        fn fileno(&self, vm: &VirtualMachine) -> PyResult<i32> {
            let fd = self.fd.load();
            if fd >= 0 {
                Ok(fd)
            } else {
                Err(io_closed_error(vm))
            }
        }

        #[cfg(native_host_io)]
        fn get_fd(&self, vm: &VirtualMachine) -> PyResult<FileHandle<'_>> {
            self.fileno(vm)?;
            self.fd.pin().map_err(|e| e.to_pyexception(vm))
        }
        #[cfg(not(native_host_io))]
        fn get_fd(&self, vm: &VirtualMachine) -> PyResult<FileHandle<'_>> {
            self.fileno(vm)
                .map(|fd| unsafe { crt_fd::Borrowed::borrow_raw(fd) })
        }

        fn check_mode(&self, required: host_io::FileMode, vm: &VirtualMachine) -> PyResult<()> {
            if self.mode.load().is_superset(&required) {
                return Ok(());
            }
            let message = if required == host_io::FileMode::READABLE {
                "File not open for reading"
            } else {
                "File not open for writing"
            };
            Err(new_unsupported_operation(message, vm))
        }

        /// One `read()` into `buf`, retried on EINTR (PEP 475). `None` on EAGAIN.
        fn read_once_into(
            handle: BorrowedFileHandle<'_>,
            buf: &mut [u8],
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            loop {
                match vm.allow_threads(|| host_io::read_once(handle, buf)) {
                    Ok(n) => return Ok(Some(n)),
                    Err(e) if host_io::is_interrupted_error(&e) => {
                        vm.check_signals()?;
                    }
                    // Non-blocking mode: return None if EAGAIN
                    Err(e) if host_io::is_would_block_error(&e) => return Ok(None),
                    Err(e) => return Err(e.to_pyexception(vm)),
                }
            }
        }
    }

    #[pyclass(with(Constructor), flags(BASETYPE, HAS_DICT, HAS_WEAKREF))]
    impl Py<FileIO> {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if let Some(fileio) = zelf.downcast_ref::<FileIO>() {
                fileio.finalizing.store(true, Ordering::Relaxed);
            }
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pymethod]
        fn __init__(zelf: &Self, args: FileIOArgs, vm: &VirtualMachine) -> PyResult<()> {
            #[cfg(feature = "host_io")]
            {
                Self::init_host(zelf, args, vm)
            }
            #[cfg(not(feature = "host_io"))]
            {
                // The API type is available without host descriptor access.
                // Do not compile the host constructor into this configuration.
                debug_assert!(zelf.closed());
                let FileIOArgs {
                    file: _file,
                    mode: _mode,
                    closefd: _closefd,
                    opener: _opener,
                } = args;
                Err(new_unsupported_operation(
                    "FileIO requires host descriptor access",
                    vm,
                ))
            }
        }

        #[cfg(feature = "host_io")]
        fn init_host(zelf: &Self, args: FileIOArgs, vm: &VirtualMachine) -> PyResult<()> {
            // Reinitialization detaches the old descriptor before validation or audit.
            #[cfg(native_host_io)]
            zelf.internal_close().map_err(|e| e.to_pyexception(vm))?;
            #[cfg(not(native_host_io))]
            if zelf.closefd_value() {
                zelf.internal_close()
                    .map_err(|err| err.to_pyexception(vm))?;
            } else {
                zelf.forget_fd();
            }
            #[cfg(all(not(native_host_io), any(unix, target_os = "wasi")))]
            let custom_opener = args.opener.is_some();
            #[cfg(native_host_io)]
            let owner = vm.state.host_io.clone();
            let name = args.file;
            let arg_fd = super::open_file_descriptor(&name, vm)?;
            // Resolve the path before mode validation, even with a custom opener.
            let mut path = if arg_fd.is_none() {
                Some(OsPath::try_from_fspath(name.clone(), vm)?)
            } else {
                None
            };

            // CPython retains the old stat until a new stat has been obtained
            // or initialization reaches its error exit. Path-conversion
            // failures above return before that exit.
            let stat_on_error = scopeguard::guard((), |()| zelf.clear_stat_at_open());

            let mode_str = match &args.mode {
                OptionalArg::Present(mode) => mode.as_str(),
                OptionalArg::Missing => "r",
            };
            let parsed = host_io::parse_fileio_mode(mode_str, zelf.mode.load())
                .map_err(|e| vm.new_value_error(e.error_msg(mode_str)))?;
            let mode = parsed.mode;
            let flags = parsed.flags;
            zelf.mode.store(mode);
            vm.audit("open", || (name.clone(), mode_str, flags))?;

            let fd = if let Some(fd) = arg_fd {
                #[cfg(not(native_host_io))]
                {
                    zelf.closefd.store(args.closefd.into_bool());
                    fd
                }
                #[cfg(native_host_io)]
                owner.descriptor_key(fd).map_err(|e| e.to_pyexception(vm))?
            } else {
                #[cfg(not(native_host_io))]
                zelf.closefd.store(true);
                if !args.closefd.into_bool() {
                    return Err(vm.new_value_error("Cannot use closefd=False with file name"));
                }

                if let Some(opener) = args.opener {
                    let fd = opener.call((name.clone(), flags), vm)?;
                    if !fd.fast_isinstance(vm.ctx.types.int_type) {
                        return Err(vm.new_type_error("expected integer from opener"));
                    }
                    let fd = i32::try_from_object(vm, fd)?;
                    if fd < 0 {
                        return Err(vm.new_value_error(format!("opener returned {fd}")));
                    }
                    #[cfg(not(native_host_io))]
                    let result = fd;
                    #[cfg(native_host_io)]
                    let result = owner.descriptor_key(fd).map_err(|e| e.to_pyexception(vm))?;
                    result
                } else {
                    let path = path.take().expect("a filename was resolved above");
                    #[cfg(any(not(windows), native_host_io))]
                    let raw_path = path.into_cstring(vm)?;
                    #[cfg(all(windows, not(native_host_io)))]
                    let raw_path = path.to_wide_cstring(vm)?;
                    loop {
                        #[cfg(not(native_host_io))]
                        let opened = vm.allow_threads(|| {
                            rustpython_host_env::io::open_path(&raw_path, flags, 0o666)
                                .map(|fd| fd.into_raw())
                        });
                        #[cfg(native_host_io)]
                        let opened = vm.allow_threads(|| owner.open_path(&raw_path, flags));
                        match opened {
                            Ok(fd) => break fd,
                            Err(e) if e.posix_errno() == EINTR => vm.check_signals()?,
                            Err(e) => {
                                return Err(e
                                    .to_os_error_builder(vm)
                                    .filename(name)
                                    .into_pyexception(vm));
                            }
                        }
                    }
                }
            };
            let fd_is_own = arg_fd.is_none();
            #[cfg(not(native_host_io))]
            zelf.fd.store(fd);
            #[cfg(native_host_io)]
            zelf.fd
                .bind(owner, fd, args.closefd.into_bool())
                .map_err(|e| e.to_pyexception(vm))?;
            #[cfg(all(not(native_host_io), any(unix, target_os = "wasi")))]
            if fd_is_own && let Err(err) = ensure_open_noninheritable(fd, custom_opener) {
                // A custom opener may return an already closed descriptor.
                // Do not construct an owning or borrowed Rust fd from it.
                if err.posix_errno() == EBADF {
                    zelf.forget_fd();
                    return Err(err.to_pyexception(vm));
                }
                return Err(zelf.cleanup_init_error(err.to_pyexception(vm), fd_is_own, vm));
            }
            let fd = match zelf.get_fd(vm) {
                Ok(fd) => fd,
                Err(error) => {
                    zelf.forget_fd();
                    return Err(error);
                }
            };

            #[cfg(native_host_io)]
            let fd = &fd;
            match host_io::inspect_file_target(fd) {
                Ok(info) => {
                    zelf.known_non_character_device_at_open
                        .store(info.known_non_character_device, Ordering::Relaxed);
                    zelf.blksize
                        .store(info.blksize.unwrap_or(super::DEFAULT_BUFFER_SIZE as _));
                    zelf.size_at_open.store(info.size);
                }
                Err(err) => {
                    if host_io::should_forget_fd_after_inspect_error(&err, fd_is_own) {
                        zelf.forget_fd();
                    }
                    let errno = err.posix_errno();
                    if errno == EBADF {
                        return Err(err.to_pyexception(vm));
                    }
                    // Keep the original name alive through error construction and local cleanup.
                    let error = err
                        .to_os_error_builder(vm)
                        .filename(name.as_object().to_owned())
                        .into_pyexception(vm);
                    if errno == EISDIR && fd_is_own {
                        return Err(zelf.cleanup_init_error(error, fd_is_own, vm));
                    }
                    return Err(error);
                }
            }

            #[cfg(all(windows, not(native_host_io)))]
            crate::host_env::msvcrt::setmode_binary(fd);
            // The pathname can run a finalizer that reinitializes this stream.
            // Keep it alive through descriptor cleanup, as the Clinic args do.
            if let Err(name_error) = zelf.as_object().set_attr("name", name.clone(), vm) {
                let error = zelf.cleanup_init_error(name_error, fd_is_own, vm);
                scopeguard::ScopeGuard::into_inner(stat_on_error);
                drop(name);
                return Err(error);
            }

            if mode.is_superset(&host_io::FileMode::APPENDING) {
                // CPython's portable_lseek establishes seekability during append
                // initialization and suppresses only the non-seekable pipe error.
                let result = host_io::seek_to_end(fd);
                let _ = zelf.seekable.compare_exchange(None, Some(result.is_ok()));
                if let Err(err) = result
                    && err.posix_errno() != ESPIPE
                {
                    return Err(zelf.cleanup_init_error(err.to_pyexception(vm), fd_is_own, vm));
                }
            }

            scopeguard::ScopeGuard::into_inner(stat_on_error);
            Ok(())
        }

        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &PyObject,
            vm: &VirtualMachine,
        ) -> PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<FileIO>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(FileIO::repr_str(zelf, vm)?))
        }

        #[pygetset]
        pub(super) fn closed(&self) -> bool {
            self.fd.load() < 0
        }

        #[pygetset]
        fn closefd(&self) -> bool {
            self.closefd_value()
        }

        #[pygetset]
        fn _blksize(&self) -> i64 {
            self.blksize.load()
        }

        #[pymethod]
        fn fileno(&self, vm: &VirtualMachine) -> PyResult<i32> {
            self.payload.fileno(vm)
        }

        #[pymethod]
        fn readable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            Ok(self.mode.load().is_superset(&host_io::FileMode::READABLE))
        }

        #[pymethod]
        fn writable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            Ok(self.mode.load().is_superset(&host_io::FileMode::WRITABLE))
        }

        #[pygetset]
        fn mode(&self) -> &'static str {
            self.mode.load().raw_mode()
        }

        /// CPython's FileIO.readall starts with the size sampled at open,
        /// plus one byte to detect EOF without another allocation. For large
        /// files, account for reads or seeks since the descriptor was opened.
        fn readall_initial_size(
            &self,
            handle: BorrowedFileHandle<'_>,
            vm: &VirtualMachine,
        ) -> usize {
            const LARGE_BUFFER_CUTOFF_SIZE: usize = 65_536;
            const SMALLCHUNK: usize = 8192;
            let read_max = if cfg!(any(windows, target_vendor = "apple")) {
                i32::MAX as usize
            } else {
                isize::MAX as usize
            };
            let end = self.size_at_open.load();
            if end == 0 || end >= read_max {
                return SMALLCHUNK;
            }
            let size = end + 1;
            if size > LARGE_BUFFER_CUTOFF_SIZE
                && let Ok(pos) = vm.allow_threads(|| host_io::tell(handle))
                && let Ok(pos) = usize::try_from(pos)
                && pos <= end
                && end - pos < read_max - 1
            {
                return end - pos + 1;
            }
            size
        }

        fn read_impl(
            &self,
            read_byte: Option<usize>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<Vec<u8>>> {
            let handle = self.get_fd(vm)?;
            self.check_mode(host_io::FileMode::READABLE, vm)?;
            #[cfg(native_host_io)]
            let handle = &handle;
            let bytes = if let Some(read_byte) = read_byte {
                let mut bytes = vm.new_zeroed_bytes(read_byte)?;
                // Loop on EINTR (PEP 475)
                let n = loop {
                    match vm.allow_threads(|| host_io::read_once(handle, &mut bytes)) {
                        Ok(n) => break n,
                        Err(e) if host_io::is_interrupted_error(&e) => {
                            vm.check_signals()?;
                            continue;
                        }
                        // Non-blocking mode: return None if EAGAIN
                        Err(e) if host_io::is_would_block_error(&e) => {
                            return Ok(None);
                        }
                        Err(e) => return Err(e.to_pyexception(vm)),
                    }
                };
                bytes.truncate(n);
                bytes.shrink_to_fit();
                bytes
            } else {
                let mut bytes = vm.new_zeroed_bytes(self.readall_initial_size(handle, vm))?;
                let mut used = 0;
                // Read one syscall at a time so EINTR reaches the Python
                // signal handler instead of being retried inside read_to_end.
                loop {
                    if used == bytes.len() {
                        // Match FileIO's amortized growth while leaving at least
                        // one byte for the read that detects EOF.
                        let growth = if used > 65_536 { used >> 3 } else { used + 256 }.max(8192);
                        let size = used.checked_add(growth).filter(|&n| isize::try_from(n).is_ok())
                            .ok_or_else(|| vm.new_overflow_error(
                                "unbounded read returned more bytes than a Python bytes object can hold"
                            ))?;
                        bytes
                            .try_reserve_exact(growth)
                            .map_err(|_| vm.no_memory_error())?;
                        bytes.resize(size, 0);
                    }
                    match FileIO::read_once_into(handle, &mut bytes[used..], vm)? {
                        Some(0) => break,
                        Some(n) => used += n,
                        None if used == 0 => return Ok(None),
                        None => break,
                    }
                }
                bytes.truncate(used);
                bytes.shrink_to_fit();
                bytes
            };

            Ok(Some(bytes))
        }

        #[pymethod]
        fn read(
            zelf: &Self,
            UnpackKeywords(read_byte): UnpackKeywords<OptionalSize>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<Vec<u8>>> {
            zelf.read_impl(read_byte.to_usize(), vm)
        }

        #[pymethod]
        fn readall(
            zelf: &Self,
            _args: UnpackKeywords<()>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<Vec<u8>>> {
            zelf.read_impl(None, vm)
        }

        #[pymethod]
        fn readinto(
            zelf: &Self,
            UnpackKeywords(buffer): UnpackKeywords<ArgMemoryBuffer>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let handle = zelf.get_fd(vm)?;
            zelf.check_mode(host_io::FileMode::READABLE, vm)?;
            #[cfg(native_host_io)]
            let handle = &handle;

            if host_io::reads_without_waiting(handle) {
                // The read answers from the file itself, so it returns without
                // waiting on anyone; write where the caller asked directly.
                // Seekability is not the question -- a pipe on Windows seeks.
                let mut buf = buffer.borrow_buf_mut();
                return FileIO::read_once_into(handle, &mut buf, vm);
            }

            // A pipe, socket or terminal answers only when the other end
            // writes, which may be never. Holding the export for the whole
            // call is what keeps the target from being resized meanwhile, as a
            // Py_buffer does; but reaching its bytes takes a lock that every
            // other thread touching the same object waits on, and a thread
            // waiting on a lock never reaches a safepoint, so holding that one
            // across the wait stops the world from being stopped at all. Read
            // aside and take the lock for the copy.
            let mut scratch = vm.new_zeroed_bytes(buffer.len())?;
            let ret = FileIO::read_once_into(handle, &mut scratch, vm)?;
            if let Some(n) = ret {
                buffer.borrow_buf_mut()[..n].copy_from_slice(&scratch[..n]);
            }
            Ok(ret)
        }

        #[pymethod]
        fn write(
            zelf: &Self,
            UnpackKeywords(b): UnpackKeywords<ArgBytesLike>,
            vm: &VirtualMachine,
        ) -> PyResult<Option<usize>> {
            let handle = zelf.get_fd(vm)?;
            zelf.check_mode(host_io::FileMode::WRITABLE, vm)?;
            #[cfg(native_host_io)]
            let handle = &handle;

            // A pipe, socket or terminal takes the bytes only when the other
            // end makes room, which may be never; see readinto above for what
            // holding the source's lock across that wait costs.
            let buf = b.borrow_buf_unlocked(vm)?;

            // Loop on EINTR (PEP 475)
            let len = loop {
                match vm.allow_threads(|| host_io::write_once(handle, &buf)) {
                    Ok(n) => break n,
                    Err(e) if host_io::is_interrupted_error(&e) => {
                        vm.check_signals()?;
                        continue;
                    }
                    // Non-blocking mode: return None if EAGAIN
                    Err(e) if host_io::is_would_block_error(&e) => {
                        crate::host_env::os::set_errno(e.posix_errno());
                        return Ok(None);
                    }
                    Err(e) => return Err(e.to_pyexception(vm)),
                }
            };

            //return number of bytes written
            Ok(Some(len))
        }

        #[pymethod]
        fn close(zelf: &Self, _args: UnpackKeywords<()>, vm: &VirtualMachine) -> PyResult<()> {
            let res = iobase_close(zelf.as_object(), vm);
            #[cfg(not(native_host_io))]
            if !zelf.closefd_value() {
                zelf.forget_fd();
                return res;
            }
            let flush_exc = res.err();
            if zelf.finalizing.load(Ordering::Relaxed) {
                FileIO::dealloc_warn(zelf, zelf.as_object(), vm);
            }
            let close_err = zelf
                .internal_close()
                .map_err(|err| err.to_pyexception(vm))
                .err();
            match (flush_exc, close_err) {
                (Some(fe), Some(ce)) => {
                    ce.set_context(Some(fe));
                    Err(ce)
                }
                (Some(e), None) | (None, Some(e)) => Err(e),
                (None, None) => Ok(()),
            }
        }

        #[pymethod]
        fn seekable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            let fd = self.get_fd(vm)?;
            #[cfg(native_host_io)]
            let fd = &fd;
            Ok(self.seekable.load().unwrap_or_else(|| {
                let seekable = host_io::is_seekable(fd);
                self.seekable
                    .compare_exchange(None, Some(seekable))
                    .err()
                    .flatten()
                    .unwrap_or(seekable)
            }))
        }

        #[pymethod]
        fn seek(&self, pos: PyObjectRef, whence: HowArg, vm: &VirtualMachine) -> PyResult<Offset> {
            let how = whence.whence.into_primitive();
            let fd = self.get_fd(vm)?;
            #[cfg(native_host_io)]
            let fd = &fd;
            // FileIO's portable_lseek uses PyLong_AsLong or PyLong_AsLongLong,
            // unlike the buffered stream offset conversion.
            let offset = {
                let index = pos.try_index(vm)?;
                Offset::try_from(index.as_bigint()).map_err(|_| {
                    let message = if size_of::<core::ffi::c_long>() < size_of::<Offset>() {
                        "int too big to convert"
                    } else {
                        "Python int too large to convert to C long"
                    };
                    vm.new_overflow_error(message)
                })?
            };

            let result = host_io::seek(fd, offset, how);
            // Like portable_lseek(), let the first position probe establish
            // seekability so a following seekable() need not repeat it.
            let _ = self.seekable.compare_exchange(None, Some(result.is_ok()));
            result.map_err(|e| e.into_pyexception(vm))
        }

        #[pymethod]
        fn tell(&self, vm: &VirtualMachine) -> PyResult<Offset> {
            let fd = self.get_fd(vm)?;
            #[cfg(native_host_io)]
            let fd = &fd;
            let result = host_io::tell(fd);
            let _ = self.seekable.compare_exchange(None, Some(result.is_ok()));
            result.map_err(|e| e.into_pyexception(vm))
        }

        #[pymethod]
        fn truncate(
            &self,
            UnpackKeywords(len): UnpackKeywords<ObjLen>,
            vm: &VirtualMachine,
        ) -> PyResult {
            let fd = self.get_fd(vm)?;
            #[cfg(native_host_io)]
            let fd = &fd;
            if !self.mode.load().is_superset(&host_io::FileMode::WRITABLE) {
                return Err(new_unsupported_operation("File not open for writing", vm));
            }
            let (offset, result) = match len.size {
                Some(size) => {
                    let index = size.try_index(vm)?;
                    let offset = Offset::try_from(index.as_bigint()).map_err(|_| {
                        let message = if size_of::<core::ffi::c_long>() < size_of::<Offset>() {
                            "int too big to convert"
                        } else {
                            "Python int too large to convert to C long"
                        };
                        vm.new_overflow_error(message)
                    })?;
                    (offset, size)
                }
                None => {
                    let offset = host_io::tell(fd);
                    let _ = self.seekable.compare_exchange(None, Some(offset.is_ok()));
                    let offset = offset.map_err(|e| e.into_pyexception(vm))?;
                    (offset, vm.ctx.new_int(offset).into())
                }
            };
            host_io::truncate(fd, offset).map_err(|e| e.into_pyexception(vm))?;
            // The stat taken at open no longer describes this file.
            self.clear_stat_at_open();
            Ok(result)
        }

        #[pymethod]
        fn isatty(&self, vm: &VirtualMachine) -> PyResult<bool> {
            let fd = self.fileno(vm)?;
            #[cfg(native_host_io)]
            {
                let _ = fd;
                self.fd.pin().map_err(|e| e.to_pyexception(vm))?;
                Ok(false)
            }
            #[cfg(not(native_host_io))]
            {
                Ok(rustpython_host_env::io::isatty(fd))
            }
        }

        // Only open() can rely on the stat taken during initialization.
        // The public isatty() must still query the current descriptor.
        #[pymethod]
        pub(super) fn _isatty_open_only(&self, vm: &VirtualMachine) -> PyResult<bool> {
            #[cfg(native_host_io)]
            {
                self.isatty(vm)
            }
            #[cfg(not(native_host_io))]
            {
                let fd = self.fileno(vm)?;
                if self
                    .known_non_character_device_at_open
                    .load(Ordering::Relaxed)
                {
                    Ok(false)
                } else {
                    Ok(rustpython_host_env::io::isatty(fd))
                }
            }
        }

        #[pymethod]
        fn __getstate__(zelf: PyObjectRef, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error(format!("cannot pickle '{}' instances", zelf.class().name())))
        }

        // fileio_dealloc_warn in Modules/_io/fileio.c
        #[pymethod]
        fn _dealloc_warn(zelf: &Self, object: PyObjectRef, vm: &VirtualMachine) {
            FileIO::dealloc_warn(zelf, &object, vm);
        }
    }

    impl FileIO {
        /// Issue ResourceWarning if fd is still open and closefd is true.
        fn dealloc_warn(zelf: &Py<Self>, source: &PyObject, vm: &VirtualMachine) {
            if zelf.fd.load() >= 0 && zelf.closefd_value() {
                crate::warn::warn_unclosed_resource("file", source, zelf.as_object(), vm);
            }
        }
    }
}

// WindowsConsoleIO requires host environment and Windows
#[cfg(all(feature = "host_env", windows))]
#[pymodule]
mod winconsoleio {
    use super::{_io::*, iobase_finalize};
    use crate::{
        AsObject, Py, PyObject, PyObjectRef, PyResult, TryFromObject, VirtualMachine,
        builtins::PyBaseExceptionRef,
        common::{lock::PyMutex, wtf8::Wtf8Buf},
        convert::{IntoPyException, ToPyException},
        function::{
            ArgBytesLike, ArgMemoryBuffer, ArgNulFreeStr, FsPath, OptionalArg, UnpackKeywords,
        },
        types::{Constructor, DefaultConstructor},
    };
    use crossbeam_utils::atomic::AtomicCell;
    use rustpython_host_env::io as host_io;
    use rustpython_host_env::nt as host_nt;
    use rustpython_host_env::windows::ToWideString;
    type HANDLE = host_nt::Handle;

    const SMALLBUF: usize = 4;
    const BUFMAX: usize = 32 * 1024 * 1024;

    pub(super) fn raw_console_fd(obj: &PyObject) -> Option<i32> {
        obj.downcast_ref::<WindowsConsoleIO>()
            .map(|stream| stream.fd.load())
    }

    fn handle_from_fd(fd: i32) -> HANDLE {
        host_nt::handle_from_fd(fd)
    }

    fn is_invalid_handle(handle: HANDLE) -> bool {
        host_nt::is_invalid_handle(handle)
    }

    /// Check if a Python object (fd or path string) refers to a console.
    /// Returns 'r' (input), 'w' (output), 'x' (generic CON), or '\0' (not a console).
    pub(super) fn pyio_get_console_type(path_or_fd: &PyObject, vm: &VirtualMachine) -> char {
        // Try as integer fd first
        if let Ok(fd) = i32::try_from_object(vm, path_or_fd.to_owned())
            && fd >= 0
        {
            return host_nt::console_type_from_fd(fd);
        }

        // Try as string path
        let Ok(path) = FsPath::try_from_path_like(path_or_fd.to_owned(), true, vm) else {
            return '\0';
        };
        let name = match &path {
            FsPath::Str(name) => name.to_owned(),
            FsPath::Bytes(_) => {
                let Ok(path) = path.as_os_str(vm) else {
                    return '\0';
                };
                let Ok(name) = vm.fsdecode(path.into_owned()) else {
                    return '\0';
                };
                name
            }
        };
        let Some(name_str) = name.to_str() else {
            // Surrogate strings can't be console device names
            return '\0';
        };
        host_nt::console_type_from_name(name_str)
    }

    #[pyattr]
    #[pyclass(module = "_io", name = "_WindowsConsoleIO", base = _RawIOBase)]
    #[derive(Debug)]
    pub(super) struct WindowsConsoleIO {
        _base: _RawIOBase,
        fd: AtomicCell<i32>,
        readable: AtomicCell<bool>,
        writable: AtomicCell<bool>,
        closefd: AtomicCell<bool>,
        finalizing: AtomicCell<bool>,
        blksize: AtomicCell<i64>,
        buf: PyMutex<[u8; SMALLBUF]>,
    }

    impl Default for WindowsConsoleIO {
        fn default() -> Self {
            Self {
                _base: Default::default(),
                fd: AtomicCell::new(-1),
                readable: AtomicCell::new(false),
                writable: AtomicCell::new(false),
                closefd: AtomicCell::new(false),
                finalizing: AtomicCell::new(false),
                blksize: AtomicCell::new(super::DEFAULT_BUFFER_SIZE as _),
                buf: PyMutex::new([0u8; SMALLBUF]),
            }
        }
    }

    impl DefaultConstructor for WindowsConsoleIO {}

    #[derive(FromArgs)]
    pub(super) struct WindowsConsoleIOArgs {
        #[pyarg(any)]
        file: PyObjectRef,
        #[pyarg(any, optional, py_default = "'r'")]
        mode: OptionalArg<ArgNulFreeStr>,
        #[pyarg(any, default = true)]
        closefd: bool,
        #[allow(dead_code)]
        #[pyarg(any, default = None)]
        opener: Option<PyObjectRef>,
    }

    fn internal_close(zelf: &WindowsConsoleIO) {
        let fd = zelf.fd.swap(-1);
        if fd >= 0 && zelf.closefd.load() {
            let _ =
                host_io::close_owned_fd(unsafe { crate::host_env::crt_fd::Owned::from_raw(fd) });
        }
    }

    impl WindowsConsoleIO {
        #[inline]
        fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> String {
            let type_name = zelf.class().slot_name();
            let fd = zelf.fd.load();
            if fd < 0 {
                return format!("<{type_name} [closed]>");
            }
            let mode = if zelf.readable.load() { "rb" } else { "wb" };
            let closefd = if zelf.closefd.load() { "True" } else { "False" };
            format!("<{type_name} mode='{mode}' closefd={closefd}>")
        }
    }

    impl WindowsConsoleIO {
        #[allow(dead_code)]
        fn io_error(
            zelf: &Py<Self>,
            error: std::io::Error,
            vm: &VirtualMachine,
        ) -> PyBaseExceptionRef {
            let exc = error.to_pyexception(vm);
            if let Ok(name) = zelf.as_object().get_attr("name", vm) {
                exc.as_object()
                    .set_attr("filename", name, vm)
                    .expect("OSError.filename set must succeed");
            }
            exc
        }

        fn fileno(&self, vm: &VirtualMachine) -> PyResult<i32> {
            let fd = self.fd.load();
            if fd >= 0 {
                Ok(fd)
            } else {
                Err(io_closed_error(vm))
            }
        }

        fn get_fd(&self, vm: &VirtualMachine) -> PyResult<i32> {
            self.fileno(vm)
        }

        fn dealloc_warn(zelf: &Py<Self>, source: PyObjectRef, vm: &VirtualMachine) {
            if zelf.fd.load() >= 0 && zelf.closefd.load() {
                let repr = source
                    .repr(vm)
                    .map_or_else(|_| Wtf8Buf::from("<file>"), |s| s.as_wtf8().to_owned());

                if let Err(e) = crate::stdlib::_warnings::warn(
                    vm.ctx.exceptions.resource_warning,
                    format!("unclosed file {repr}"),
                    1,
                    vm,
                ) {
                    vm.run_unraisable(e, None, zelf.as_object().to_owned());
                }
            }
        }

        fn copy_from_buf(buf: &mut [u8; SMALLBUF], dest: &mut [u8]) -> usize {
            let mut n = 0;
            while buf[0] != 0 && n < dest.len() {
                dest[n] = buf[0];
                n += 1;
                for i in 1..SMALLBUF {
                    buf[i - 1] = buf[i];
                }
                buf[SMALLBUF - 1] = 0;
            }
            n
        }
    }

    #[pyclass(with(Constructor), flags(BASETYPE, HAS_DICT, HAS_WEAKREF))]
    impl Py<WindowsConsoleIO> {
        #[pymethod]
        #[expect(clippy::unnecessary_wraps, reason = "Needs to comply with a signature")]
        fn __del__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<()> {
            if let Some(cio) = zelf.downcast_ref::<WindowsConsoleIO>() {
                cio.finalizing.store(true);
            }
            iobase_finalize(zelf, vm);
            Ok(())
        }

        #[pymethod]
        fn __init__(zelf: &Self, args: WindowsConsoleIOArgs, vm: &VirtualMachine) -> PyResult<()> {
            let mode_str = match &args.mode {
                OptionalArg::Present(mode) => mode.as_str(),
                OptionalArg::Missing => "r",
            };

            let nameobj = args.file;

            if zelf.fd.load() >= 0 {
                if zelf.closefd.load() {
                    internal_close(zelf);
                } else {
                    zelf.fd.store(-1);
                }
            }

            let mut fd = super::open_file_descriptor(&nameobj, vm)?.unwrap_or(-1);
            let path = if fd < 0 {
                let path = FsPath::try_from_path_like(nameobj.clone(), true, vm)?;
                let decoded = match &path {
                    FsPath::Str(s) => s.to_owned(),
                    FsPath::Bytes(_) => vm.fsdecode(path.as_os_str(vm)?.into_owned())?,
                };
                let wide = decoded
                    .as_wtf8()
                    .to_wide_cstring()
                    .map_err(|e| e.to_pyexception(vm))?;
                let console_type = pyio_get_console_type(decoded.as_object(), vm);
                Some((wide, console_type))
            } else {
                None
            };

            // Parse mode
            let mut rwa = false;
            let mut readable = false;
            let mut writable = false;
            let mut console_type = '\0';
            for c in mode_str.bytes() {
                match c {
                    b'+' | b'a' | b'b' | b'x' => {}
                    b'r' => {
                        if rwa {
                            return Err(
                                vm.new_value_error("Must have exactly one of read or write mode")
                            );
                        }
                        rwa = true;
                        readable = true;
                    }
                    b'w' => {
                        if rwa {
                            return Err(
                                vm.new_value_error("Must have exactly one of read or write mode")
                            );
                        }
                        rwa = true;
                        writable = true;
                    }
                    _ => {
                        return Err(vm.new_value_error(format!("invalid mode: {mode_str}")));
                    }
                }
            }
            if !rwa {
                return Err(vm.new_value_error("Must have exactly one of read or write mode"));
            }

            zelf.readable.store(readable);
            zelf.writable.store(writable);

            if fd < 0 {
                // The decoded name was resolved before mode validation.
                let (wide, detected_type) = path.expect("a filename was resolved above");
                console_type = detected_type;
                if console_type == 'x' {
                    if writable {
                        console_type = 'w';
                    } else {
                        console_type = 'r';
                    }
                }

                // Opening by name
                zelf.closefd.store(true);
                if !args.closefd {
                    return Err(vm.new_value_error("Cannot use closefd=False with file name"));
                }

                fd = host_nt::open_console_path_fd(&wide, writable)
                    .map_err(|err| err.to_pyexception(vm))?;
            } else {
                // When opened by fd, never close the fd (user owns it)
                zelf.closefd.store(false);
            }

            zelf.fd.store(fd);

            // Validate console type
            if console_type == '\0' {
                let handle = handle_from_fd(fd);
                console_type = host_nt::console_type(handle);
            }

            if console_type == '\0' {
                // Not a console at all
                internal_close(zelf);
                return Err(vm.new_value_error("Cannot open non-console file"));
            }

            if writable && console_type != 'w' {
                internal_close(zelf);
                return Err(vm.new_value_error("Cannot open console input buffer for writing"));
            }
            if readable && console_type != 'r' {
                internal_close(zelf);
                return Err(vm.new_value_error("Cannot open console output buffer for reading"));
            }

            zelf.blksize.store(super::DEFAULT_BUFFER_SIZE as _);
            *zelf.buf.lock() = [0u8; SMALLBUF];

            zelf.as_object().set_attr("name", nameobj, vm)?;

            Ok(())
        }

        #[pymethod]
        #[inline]
        fn __repr__(
            zelf: &PyObject,
            vm: &VirtualMachine,
        ) -> PyResult<::rustpython_vm::builtins::PyStrRef> {
            let zelf = zelf
                .downcast_ref::<WindowsConsoleIO>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(WindowsConsoleIO::repr_str(zelf, vm)))
        }

        #[pygetset]
        fn closed(&self) -> bool {
            self.fd.load() < 0
        }

        #[pygetset]
        fn closefd(&self) -> bool {
            self.closefd.load()
        }

        #[pygetset]
        fn _blksize(&self) -> i64 {
            self.blksize.load()
        }

        #[pygetset]
        fn mode(&self) -> &'static str {
            if self.readable.load() { "rb" } else { "wb" }
        }

        #[pymethod]
        fn fileno(&self, vm: &VirtualMachine) -> PyResult<i32> {
            self.payload.fileno(vm)
        }

        #[pymethod]
        fn readable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            Ok(self.readable.load())
        }

        #[pymethod]
        fn writable(&self, vm: &VirtualMachine) -> PyResult<bool> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            Ok(self.writable.load())
        }

        #[pymethod]
        fn isatty(&self, vm: &VirtualMachine) -> PyResult<bool> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            Ok(true)
        }

        #[pymethod]
        fn close(zelf: &Self, vm: &VirtualMachine) -> PyResult<()> {
            let res = iobase_close(zelf.as_object(), vm);
            if !zelf.closefd.load() {
                zelf.fd.store(-1);
                return res;
            }
            let flush_exc = res.err();
            if zelf.finalizing.load() {
                WindowsConsoleIO::dealloc_warn(zelf, zelf.as_object().to_owned(), vm);
            }
            let fd = zelf.fd.swap(-1);
            let close_err: Option<PyBaseExceptionRef> = if fd >= 0 {
                host_io::close_owned_fd(unsafe { crate::host_env::crt_fd::Owned::from_raw(fd) })
                    .err()
                    .map(|e| e.into_pyexception(vm))
            } else {
                None
            };
            match (flush_exc, close_err) {
                (Some(fe), Some(ce)) => {
                    ce.set_context(Some(fe));
                    Err(ce)
                }
                (Some(e), None) | (None, Some(e)) => Err(e),
                (None, None) => Ok(()),
            }
        }

        #[pymethod]
        fn readinto(
            &self,
            UnpackKeywords(buffer): UnpackKeywords<ArgMemoryBuffer>,
            vm: &VirtualMachine,
        ) -> PyResult<usize> {
            let fd = self.get_fd(vm)?;
            if !self.readable.load() {
                return Err(new_unsupported_operation(
                    "Console buffer does not support reading",
                    vm,
                ));
            }
            let mut buf_ref = buffer.borrow_buf_mut();
            let len = buf_ref.len();
            if len == 0 {
                return Ok(0);
            }
            if len > BUFMAX {
                return Err(vm.new_value_error(format!("cannot read more than {BUFMAX} bytes")));
            }

            let handle = handle_from_fd(fd);
            if is_invalid_handle(handle) {
                return Err(std::io::Error::last_os_error().to_pyexception(vm));
            }

            let dest = &mut *buf_ref;
            let mut smallbuf = self.buf.lock();
            host_nt::read_console_into(handle, dest, &mut smallbuf)
                .map_err(|err| err.to_pyexception(vm))
        }

        #[pymethod]
        fn readall(&self, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }

            let handle = handle_from_fd(self.fd.load());
            if is_invalid_handle(handle) {
                return Err(std::io::Error::last_os_error().to_pyexception(vm));
            }

            let mut smallbuf = self.buf.lock();
            let result = host_nt::read_console_all(handle, &mut smallbuf)
                .map_err(|err| err.into_pyexception(vm))?;
            Ok(vm.ctx.new_bytes(result).into())
        }

        #[pymethod]
        fn read(&self, size: SignedSize, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            if !self.readable.load() {
                return Err(new_unsupported_operation(
                    "Console buffer does not support reading",
                    vm,
                ));
            }
            let size = size.size;
            if size < 0 {
                return self.readall(vm);
            }
            if size as usize > BUFMAX {
                return Err(vm.new_value_error(format!("cannot read more than {BUFMAX} bytes")));
            }
            let mut buf = vec![0u8; size as usize];
            let handle = handle_from_fd(self.fd.load());
            if is_invalid_handle(handle) {
                return Err(std::io::Error::last_os_error().to_pyexception(vm));
            }

            let mut read_len = {
                let mut ibuf = self.buf.lock();
                WindowsConsoleIO::copy_from_buf(&mut ibuf, &mut buf)
            };
            if read_len >= size as usize {
                buf.truncate(read_len);
                return Ok(vm.ctx.new_bytes(buf).into());
            }
            {
                let mut ibuf = self.buf.lock();
                let n = host_nt::read_console_into(handle, &mut buf[read_len..], &mut ibuf)
                    .map_err(|err| err.to_pyexception(vm))?;
                read_len += n;
            }

            buf.truncate(read_len);
            buf.shrink_to_fit();
            Ok(vm.ctx.new_bytes(buf).into())
        }

        #[pymethod]
        fn write(&self, b: ArgBytesLike, vm: &VirtualMachine) -> PyResult<usize> {
            if self.fd.load() < 0 {
                return Err(io_closed_error(vm));
            }
            if !self.writable.load() {
                return Err(new_unsupported_operation(
                    "Console buffer does not support writing",
                    vm,
                ));
            }

            let handle = handle_from_fd(self.fd.load());
            if is_invalid_handle(handle) {
                return Err(std::io::Error::last_os_error().to_pyexception(vm));
            }

            let data = b.borrow_buf();
            let data = &*data;
            if data.is_empty() {
                return Ok(0);
            }

            host_nt::write_console_utf8(handle, data, BUFMAX)
                .map_err(|err| err.into_pyexception(vm))
        }

        #[pymethod]
        fn __reduce__(_zelf: &Self, vm: &VirtualMachine) -> PyResult {
            Err(vm.new_type_error("cannot pickle '_WindowsConsoleIO' instances"))
        }
    }
}
