//! Python struct module.
//!
//! Docs: <https://docs.python.org/3/library/struct.html>
//!
//! Use this rust module to do byte packing:
//! <https://docs.rs/byteorder/1.2.6/byteorder/>

pub(crate) use _struct::module_def;

#[pymodule]
pub(crate) mod _struct {
    use crate::vm::{
        AsObject, FromArgs, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult,
        TryFromBorrowedObject, TryFromObject, VirtualMachine,
        buffer::{FormatSpec, new_struct_error, struct_error_type},
        builtins::{
            PyBytes, PyDict, PyDictRef, PyModule, PyStr, PyStrRef, PyTupleRef, PyType, PyTypeRef,
        },
        common::{lock::PyRwLock, rc::PyRc},
        function::{
            ArgBytesLike, ArgBytesOrStr, ArgMemoryBuffer, FuncArgs, NameValues, OptionalArg,
            PosArgs,
        },
        match_class,
        protocol::PyIterReturn,
        stdlib::_warnings,
        types::{Constructor, Initializer, IterNext, Iterable, SelfIter},
    };
    use crossbeam_utils::atomic::AtomicCell;
    use rustpython_common::wtf8::{CodePoint, Wtf8Buf, wtf8_concat};

    #[derive(Traverse)]
    struct IntoStructFormatBytes(PyStrRef);

    impl TryFromObject for IntoStructFormatBytes {
        fn try_from_object(vm: &VirtualMachine, obj: PyObjectRef) -> PyResult<Self> {
            // CPython decodes bytes with ASCII and surrogateescape, then rejects
            // every non-ASCII format before parsing, for both str and bytes.
            let fmt = match_class!(match obj {
                s @ PyStr => {
                    if !s.isascii() {
                        return Err(vm.new_value_error("non-ASCII character in struct format"));
                    }
                    if s.class().is(vm.ctx.types.str_type) {
                        s
                    } else {
                        vm.ctx.new_str(s.as_wtf8())
                    }
                }
                b @ PyBytes => {
                    let ascii_str = ascii::AsciiStr::from_ascii(&b)
                        .map_err(|_| vm.new_value_error("non-ASCII character in struct format"))?;
                    vm.ctx.new_str(ascii_str)
                }
                other =>
                    return Err(vm.new_type_error(format!(
                        "Struct() argument 1 must be a str or bytes object, not {}",
                        other.class().name()
                    ))),
            });
            Ok(Self(fmt))
        }
    }

    impl IntoStructFormatBytes {
        fn format_spec(&self, vm: &VirtualMachine) -> PyResult<FormatSpec> {
            FormatSpec::parse(self.0.as_bytes(), vm)
        }
    }

    const MAX_CACHE: usize = 100;

    #[expect(clippy::unnecessary_wraps, reason = "module exec slot signature")]
    pub(crate) fn module_exec(vm: &VirtualMachine, module: &Py<PyModule>) -> PyResult<()> {
        __module_exec(vm, module);
        module.set_native_state(vm.ctx.new_dict().into());
        Ok(())
    }

    fn struct_cache(module: &Py<PyModule>, vm: &VirtualMachine) -> PyResult<PyDictRef> {
        module
            .native_state()
            .and_then(|state| state.downcast::<PyDict>().ok())
            .ok_or_else(|| vm.new_runtime_error("missing _struct module state"))
    }

    fn cache_struct_converter(
        module: &Py<PyModule>,
        format: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyRef<PyStruct>> {
        // Normalize bytes keys to text (ASCII/surrogateescape), as CPython
        // does to avoid bytes-vs-str comparison warnings. Keep every other
        // object as-is so dict lookup observes its hash and equality methods.
        let key = if let Some(bytes) = format.downcast_ref::<PyBytes>() {
            let bytes = bytes.as_bytes();
            if let Ok(ascii) = ascii::AsciiStr::from_ascii(bytes) {
                vm.ctx.new_str(ascii).into()
            } else {
                let mut text = Wtf8Buf::with_capacity(bytes.len());
                for &byte in bytes {
                    if byte.is_ascii() {
                        text.push_char(char::from(byte));
                    } else {
                        text.push(CodePoint::from_u32(0xdc00 + u32::from(byte)).unwrap());
                    }
                }
                vm.ctx.new_str(text).into()
            }
        } else {
            format
        };
        let cache = struct_cache(module, vm)?;
        // Exact strings can use the dict's string-key path. Keep polymorphic
        // hashing/equality for every other key, including str subclasses.
        let hit = if let Some(text) = key.downcast_ref_if_exact::<PyStr>(vm) {
            cache.get_item_opt(text, vm)?
        } else {
            cache.get_item_opt(&*key, vm)?
        };
        if let Some(value) = hit {
            return value
                .downcast::<PyStruct>()
                .map_err(|_| vm.new_runtime_error("invalid _struct cache entry"));
        }

        let value = PyStruct::class(&vm.ctx)
            .as_object()
            .call((key.clone(),), vm)?
            .downcast::<PyStruct>()
            .map_err(|_| vm.new_runtime_error("Struct constructor returned an invalid object"))?;
        if cache.__len__() >= MAX_CACHE {
            cache.clear();
        }
        // CPython ignores insertion errors after successful construction.
        let _ = cache.set_item(&*key, value.clone().into(), vm);
        Ok(value)
    }

    fn get_buffer_offset(
        buffer_len: usize,
        offset: isize,
        needed: usize,
        is_pack: bool,
        vm: &VirtualMachine,
    ) -> PyResult<usize> {
        let offset_from_start = if offset < 0 {
            if offset.unsigned_abs() > buffer_len {
                return Err(new_struct_error(
                    vm,
                    format!("offset {offset} out of range for {buffer_len}-byte buffer"),
                ));
            }
            buffer_len - offset.unsigned_abs()
        } else {
            let offset = offset as usize;
            let (op, op_action) = if is_pack {
                ("pack_into", "packing")
            } else {
                ("unpack_from", "unpacking")
            };
            if offset > buffer_len || needed > buffer_len - offset {
                let msg = format!(
                    "{op} requires a buffer of at least {required} bytes for {op_action} {needed} \
                    bytes at offset {offset} (actual buffer size is {buffer_len})",
                    op = op,
                    op_action = op_action,
                    required = (needed as u128) + (offset as u128),
                    needed = needed,
                    offset = offset,
                    buffer_len = buffer_len
                );
                return Err(new_struct_error(vm, msg));
            }
            offset
        };

        if (buffer_len - offset_from_start) < needed {
            Err(new_struct_error(
                vm,
                if is_pack {
                    format!("no space to pack {needed} bytes at offset {offset}")
                } else {
                    format!("not enough data to unpack {needed} bytes at offset {offset}")
                },
            ))
        } else {
            Ok(offset_from_start)
        }
    }

    // The converter needs the bound module. Bind raw references first,
    // then do Clinic's conversions in order, keeping acquired buffers
    // alive while later arguments are converted.
    #[pyfunction]
    fn pack(
        module: &Py<PyModule>,
        format: PyObjectRef,
        values: PosArgs<PyObjectRef, NameValues>,
        vm: &VirtualMachine,
    ) -> PyResult<Vec<u8>> {
        let cached = cache_struct_converter(module, format, vm)?;
        PyStruct::pack(&cached, values, vm)
    }

    #[pyfunction]
    fn pack_into(
        module: &Py<PyModule>,
        format: PyObjectRef,
        buffer: PyObjectRef,
        offset: PyObjectRef,
        values: PosArgs<PyObjectRef, NameValues>,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        let cached = cache_struct_converter(module, format, vm)?;
        let buffer = ArgMemoryBuffer::try_from_borrowed_object(vm, &buffer)?;
        let offset = isize::try_from_object(vm, offset)?;
        PyStruct::pack_into(&cached, buffer, offset, values, vm)
    }

    #[pyfunction]
    fn unpack(
        module: &Py<PyModule>,
        format: PyObjectRef,
        buffer: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<PyTupleRef> {
        let cached = cache_struct_converter(module, format, vm)?;
        let buffer = ArgBytesLike::try_from_borrowed_object(vm, &buffer)?;
        PyStruct::unpack(&cached, buffer, vm)
    }

    #[derive(FromArgs)]
    struct UpdateFromArgs {
        buffer: ArgBytesLike,
        #[pyarg(any, default)]
        offset: isize,
    }

    #[derive(FromArgs)]
    struct UnpackFromArgs {
        buffer: PyObjectRef,
        #[pyarg(any, optional, py_default = "0")]
        offset: OptionalArg<PyObjectRef>,
    }

    #[pyfunction]
    fn unpack_from(
        module: &Py<PyModule>,
        format: PyObjectRef,
        args: UnpackFromArgs,
        vm: &VirtualMachine,
    ) -> PyResult<PyTupleRef> {
        let cached = cache_struct_converter(module, format, vm)?;
        let buffer = ArgBytesLike::try_from_borrowed_object(vm, &args.buffer)?;
        let offset = match args.offset {
            OptionalArg::Present(offset) => isize::try_from_object(vm, offset)?,
            OptionalArg::Missing => 0,
        };
        PyStruct::unpack_from(&cached, UpdateFromArgs { buffer, offset }, vm)
    }

    #[pyattr]
    #[pyclass(name = "unpack_iterator", traverse)]
    #[derive(Debug, PyPayload)]
    struct UnpackIterator {
        #[pytraverse(skip)]
        format_spec: PyRc<FormatSpec>,
        buffer: ArgBytesLike,
        #[pytraverse(skip)]
        offset: AtomicCell<usize>,
    }

    impl UnpackIterator {
        fn with_buffer(
            vm: &VirtualMachine,
            format_spec: PyRc<FormatSpec>,
            buffer: ArgBytesLike,
        ) -> PyResult<Self> {
            if format_spec.size == 0 {
                Err(new_struct_error(
                    vm,
                    "cannot iteratively unpack with a struct of length 0",
                ))
            } else if !buffer.len().is_multiple_of(format_spec.size) {
                Err(new_struct_error(
                    vm,
                    format!(
                        "iterative unpacking requires a buffer of a multiple of {} bytes",
                        format_spec.size
                    ),
                ))
            } else {
                Ok(Self {
                    format_spec,
                    buffer,
                    offset: AtomicCell::new(0),
                })
            }
        }
    }

    #[pyclass(with(IterNext, Iterable), flags(DISALLOW_INSTANTIATION))]
    impl UnpackIterator {
        #[pymethod]
        fn __length_hint__(zelf: &Py<Self>) -> usize {
            zelf.buffer.len().saturating_sub(zelf.offset.load()) / zelf.format_spec.size
        }
    }
    impl SelfIter for UnpackIterator {}

    impl IterNext for UnpackIterator {
        fn next(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyIterReturn> {
            let size = zelf.format_spec.size;
            let offset = zelf.offset.fetch_add(size);
            zelf.buffer.with_ref(|buf| {
                if let Some(buf) = buf.get(offset..offset + size) {
                    zelf.format_spec
                        .unpack(buf, vm)
                        .map(|x| PyIterReturn::Return(x.into()))
                } else {
                    Ok(PyIterReturn::StopIteration(None))
                }
            })
        }
    }

    #[pyfunction]
    fn iter_unpack(
        module: &Py<PyModule>,
        format: PyObjectRef,
        buffer: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<UnpackIterator> {
        let cached = cache_struct_converter(module, format, vm)?;
        let buffer = ArgBytesLike::try_from_borrowed_object(vm, &buffer)?;
        PyStruct::iter_unpack(&cached, buffer, vm)
    }

    #[pyfunction]
    fn calcsize(
        module: &Py<PyModule>,
        format: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<isize> {
        let cached = cache_struct_converter(module, format, vm)?;
        Ok(PyStruct::size(&cached))
    }

    /// What a `Struct` is once a format has been read into it. Held apart
    /// because `__new__` can still hand out an uninitialized `Struct`, and
    /// `__init__` may be called again on one that already holds a format.
    #[derive(Debug)]
    struct StructSpec {
        spec: PyRc<FormatSpec>,
        format: PyStrRef,
    }

    #[derive(FromArgs)]
    struct StructArgs {
        #[pyarg(any)]
        format: PyObjectRef,
    }

    impl StructArgs {
        fn bind(args: FuncArgs, vm: &VirtualMachine) -> PyResult<Self> {
            let nargs = args.args.len() + args.kwargs.len();
            if nargs > 1 {
                let keyword = if args.args.is_empty() { "keyword " } else { "" };
                return Err(vm.new_type_error(format!(
                    "Struct() takes at most 1 {keyword}argument ({nargs} given)"
                )));
            }
            args.bind_for(vm, "Struct")
        }
    }

    #[pyattr]
    #[pyclass(name = "Struct", traverse)]
    #[derive(Debug, PyPayload)]
    struct PyStruct {
        #[pytraverse(skip)]
        inner: PyRwLock<Option<StructSpec>>,
        #[pytraverse(skip)]
        init_called: AtomicCell<bool>,
    }

    impl PyStruct {
        fn uses_struct_init(cls: &Py<PyType>, vm: &VirtualMachine) -> bool {
            cls.slots()
                .init
                .load()
                .zip(Self::class(&vm.ctx).slots().init.load())
                .is_some_and(|(init, struct_init)| core::ptr::fn_addr_eq(init, struct_init))
        }

        fn parse_format(format: PyObjectRef, vm: &VirtualMachine) -> PyResult<StructSpec> {
            let format = IntoStructFormatBytes::try_from_object(vm, format)?;
            Ok(StructSpec {
                spec: PyRc::new(format.format_spec(vm)?),
                format: format.0,
            })
        }

        fn same_format(format: &PyStr, candidate: &PyObject) -> bool {
            ArgBytesOrStr::with_object_ref(candidate, |bytes| bytes == format.as_bytes())
                .unwrap_or(false)
        }
    }

    impl Constructor for PyStruct {
        type Args = FuncArgs;

        fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
            let uses_struct_new = cls
                .slots()
                .new
                .load()
                .zip(Self::class(&vm.ctx).slots().new.load())
                .is_some_and(|(new, struct_new)| core::ptr::fn_addr_eq(new, struct_new));
            let uses_struct_init = Self::uses_struct_init(&cls, vm);
            let format = if !uses_struct_new {
                // A subclass explicitly called Struct.__new__ from its own __new__.
                let args = StructArgs::bind(args, vm)?;
                Some(args.format)
            } else {
                let format = match args.args.as_slice() {
                    [format] if args.kwargs.is_empty() => Some(format.clone()),
                    [] if args.kwargs.len() == 1 => args.kwargs.get("format").cloned(),
                    _ => None,
                };
                if format.is_none() && !uses_struct_init {
                    let nargs = args.args.len() + args.kwargs.len();
                    let message = if nargs > 1 {
                        format!("Struct() takes at most 1 argument ({nargs} given)")
                    } else {
                        "Struct() missing required argument 'format' (pos 1)".to_owned()
                    };
                    _warnings::warn(vm.ctx.exceptions.deprecation_warning, message, 1, vm)?;
                }
                format
            };
            // Allocate before parsing so a failing subclass constructor still
            // finalizes its half-initialized instance.
            let zelf = Self::py_new(&cls, FuncArgs::default(), vm)?.into_ref_with_type(vm, cls)?;
            if let Some(format) = format {
                match Self::parse_format(format, vm) {
                    Ok(inner) => {
                        let _old = zelf.inner.write().replace(inner);
                    }
                    Err(err) if uses_struct_new && !uses_struct_init => {
                        _warnings::warn(
                            vm.ctx.exceptions.deprecation_warning,
                            format!(
                                "Invalid 'format' argument for Struct.__new__(): {}",
                                err.as_object().str(vm)?
                            ),
                            1,
                            vm,
                        )?;
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(zelf.into())
        }

        fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
            Ok(Self {
                inner: PyRwLock::new(None),
                init_called: AtomicCell::new(false),
            })
        }
    }

    impl Initializer for PyStruct {
        type Args = StructArgs;

        fn slot_init(zelf: &PyObject, args: FuncArgs, vm: &VirtualMachine) -> PyResult<()> {
            let zelf = zelf.try_to_ref::<Self>(vm)?;
            if !zelf.init_called.load()
                && Self::uses_struct_init(zelf.class(), vm)
                && zelf.inner.read().is_some()
            {
                // The implicit __init__ must not reinterpret a custom __new__'s arguments.
                zelf.init_called.store(true);
                return Ok(());
            }
            let args = StructArgs::bind(args, vm)?;
            Self::init(zelf, args, vm)
        }

        fn init(zelf: &Py<Self>, args: Self::Args, vm: &VirtualMachine) -> PyResult<()> {
            let format = zelf.inner.read().as_ref().map(|inner| inner.format.clone());
            if let Some(format) = format {
                if Self::same_format(&format, &args.format) {
                    zelf.init_called.store(true);
                    return Ok(());
                }
                let message = if zelf.init_called.load() {
                    "Re-initialization of Struct by calling the __init__() method \
                     will not work in future Python versions"
                } else {
                    "Different format arguments for __new__() and __init__() \
                     methods of Struct"
                };
                _warnings::warn(vm.ctx.exceptions.future_warning, message.to_owned(), 1, vm)?;
            }
            // Warn and parse before replacing the format. Warning hooks may reenter,
            // and either a warning or a conversion error must preserve the old state.
            let inner = Self::parse_format(args.format, vm)?;
            let old = zelf.inner.write().replace(inner);
            drop(old);
            zelf.init_called.store(true);
            Ok(())
        }
    }

    #[pyclass(with(Constructor, Initializer), flags(BASETYPE))]
    impl PyStruct {
        #[pymethod]
        #[inline]
        fn __repr__(zelf: &PyObject, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            let zelf = zelf
                .downcast_ref::<Self>()
                .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
            Ok(vm.ctx.new_str(Self::repr_wtf8(zelf, vm)?))
        }

        // Take only the owned part the caller needs; conversions and warning
        // hooks can reenter after the read guard has been released.
        fn snapshot<T>(
            &self,
            extract: impl FnOnce(&StructSpec) -> T,
            vm: &VirtualMachine,
        ) -> PyResult<T> {
            let item = self.inner.read().as_ref().map(extract);
            item.ok_or_else(|| vm.new_runtime_error("Struct object is not initialized"))
        }

        fn format_spec(&self, vm: &VirtualMachine) -> PyResult<PyRc<FormatSpec>> {
            self.snapshot(|inner| inner.spec.clone(), vm)
        }

        #[pygetset]
        fn format(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<PyStrRef> {
            let format = zelf.inner.read().as_ref().map(|inner| inner.format.clone());
            format.ok_or_else(|| {
                vm.new_no_attribute_error(zelf.as_object().to_owned(), vm.ctx.new_str("format"))
            })
        }

        // The size an uninitialized `Struct` reports, which no format has
        // yet given a value.
        #[pygetset]
        fn size(zelf: &Py<Self>) -> isize {
            zelf.inner
                .read()
                .as_ref()
                .map_or(-1, |inner| inner.spec.size as isize)
        }

        #[pymethod]
        fn pack(
            zelf: &Py<Self>,
            values: PosArgs<PyObjectRef, NameValues>,
            vm: &VirtualMachine,
        ) -> PyResult<Vec<u8>> {
            zelf.format_spec(vm)?.pack(values.into_vec(), vm)
        }

        #[pymethod]
        fn pack_into(
            zelf: &Py<Self>,
            buffer: ArgMemoryBuffer,
            offset: isize,
            values: PosArgs<PyObjectRef, NameValues>,
            vm: &VirtualMachine,
        ) -> PyResult<()> {
            let spec = zelf.format_spec(vm)?;
            let offset = get_buffer_offset(buffer.len(), offset, spec.size, true, vm)?;
            spec.pack_into_buffer(&buffer, offset, values.into_vec(), vm)
        }

        #[pymethod]
        fn unpack(
            zelf: &Py<Self>,
            buffer: ArgBytesLike,
            vm: &VirtualMachine,
        ) -> PyResult<PyTupleRef> {
            let spec = zelf.format_spec(vm)?;
            buffer.with_ref(|buf| spec.unpack(buf, vm))
        }

        #[pymethod]
        fn unpack_from(
            zelf: &Py<Self>,
            args: UpdateFromArgs,
            vm: &VirtualMachine,
        ) -> PyResult<PyTupleRef> {
            let spec = zelf.format_spec(vm)?;
            let size = spec.size;
            let offset = get_buffer_offset(args.buffer.len(), args.offset, size, false, vm)?;
            args.buffer
                .with_ref(|buf| spec.unpack(&buf[offset..][..size], vm))
        }

        #[pymethod]
        fn iter_unpack(
            zelf: &Py<Self>,
            buffer: ArgBytesLike,
            vm: &VirtualMachine,
        ) -> PyResult<UnpackIterator> {
            let spec = zelf.format_spec(vm)?;
            UnpackIterator::with_buffer(vm, spec, buffer)
        }

        #[pymethod]
        fn __sizeof__(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<usize> {
            let spec = zelf.format_spec(vm)?;
            Ok(core::mem::size_of::<Self>() + spec.codes_sizeof())
        }
    }

    impl PyStruct {
        #[inline]
        fn repr_wtf8(zelf: &Py<Self>, vm: &VirtualMachine) -> PyResult<Wtf8Buf> {
            let format = zelf.snapshot(|inner| inner.format.clone(), vm)?;
            Ok(wtf8_concat!("Struct('", format.as_wtf8(), "')"))
        }
    }

    // seems weird that this is part of the "public" API, but whatever
    #[pyfunction]
    fn _clearcache(module: &Py<PyModule>, vm: &VirtualMachine) -> PyResult<()> {
        struct_cache(module, vm)?.clear();
        Ok(())
    }

    #[pyattr(name = "error")]
    fn error_type(vm: &VirtualMachine) -> PyTypeRef {
        struct_error_type(vm).to_owned()
    }
}
