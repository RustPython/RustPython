// spell-checker:disable

use crate::object::{Traverse, TraverseFn};

use super::{
    _ctypes::CArgObject,
    PyCData, PyCPointer, StgInfo,
    base::{CArgValue, CDATA_BUFFER_METHODS, ParamFunc, StgInfoFlags},
    simple::PyCSimple,
};
use crate::{
    AsObject, Py, PyObject, PyObjectRef, PyPayload, PyRef, PyResult, VirtualMachine,
    builtins::{
        PyBaseExceptionRef, PyBytes, PyDict, PyInt, PyStr, PyTuple, PyType, PyTypeRef,
        builtin_func::PyNativeFunction, descriptor::PyMethodDescriptor,
    },
    class::StaticType,
    function::{FuncArgs, PySetterValue},
    protocol::{BufferDescriptor, PyBuffer, PyNumberMethods, PySequenceMethods},
    types::{AsBuffer, AsNumber, AsSequence, Callable, Constructor, Initializer},
    vm::thread::{PyOperation, with_current_vm},
};
#[cfg(windows)]
use crate::{TryFromObject, function::ArgBytesLike};
use alloc::borrow::Cow;
use core::ffi::{c_int, c_long, c_ulong, c_void};
use core::fmt::Debug;
use core::ptr::NonNull;
use num_traits::{Signed, ToPrimitive};
use rustpython_common::lock::PyRwLock;
#[cfg(windows)]
use rustpython_host_env::ctypes::ComMethodError;
#[cfg(windows)]
use rustpython_host_env::ctypes::has_pointer_width;
use rustpython_host_env::ctypes::{
    CTYPES_MAX_ARGCOUNT, CTypeLayout, CallError, CallOptions, CallRet, CallValue, FfiCif,
    FfiCodePtr, FfiType, RawMemoryView, RawMemoryViewError, StringAtError, call, ffi_byte_struct,
    ffi_i32_type, ffi_pointer_type, ffi_repeat_type, ffi_type_from_code, ffi_void_type,
    pointer_bytes, pointer_format, pointer_size, simple_type_is_pointer,
    write_pointer_to_buffer_at, write_prefix_limited,
};

// Internal function addresses for special ctypes functions
pub(super) const INTERNAL_CAST_ADDR: usize = 1;
pub(super) const INTERNAL_STRING_AT_ADDR: usize = 2;
pub(super) const INTERNAL_WSTRING_AT_ADDR: usize = 3;
pub(super) const INTERNAL_MEMORYVIEW_AT_ADDR: usize = 4;

// PyCFuncPtr - Function pointer implementation

fn argument_from_carg(carg: CArgObject, vm: &VirtualMachine) -> Argument {
    let value = carg.value.clone();
    Argument {
        keep: Some(carg.into_ref(&vm.ctx).into()),
        value,
    }
}

/// ConvParam: convert one Python object into a foreign-call argument.
/// `index` is 0-based; the "Don't know how to convert" message is 1-based.
fn conv_param(value: &PyObject, index: usize, vm: &VirtualMachine) -> PyResult<Argument> {
    // 1. CArgObject (from byref() or paramfunc) -> use stored value
    if let Some(carg) = value.downcast_ref::<CArgObject>() {
        return Ok(Argument {
            // Keep the wrapper, which owns both the source and any auxiliary
            // pointer storage. `_as_parameter_` may have created it on demand.
            keep: Some(value.to_owned()),
            value: carg.value.clone(),
        });
    }

    // 2. None -> NULL pointer
    if value.is(&vm.ctx.none) {
        return Ok(Argument {
            keep: None,
            value: CArgValue::pointer(0),
        });
    }

    // 3. ctypes objects -> use paramfunc
    if value.class().stg_info_opt().is_some() {
        let carg = super::base::call_paramfunc(value, vm)?;
        return Ok(argument_from_carg(carg, vm));
    }

    // 4. Python str -> wide string pointer (like PyUnicode_AsWideCharString)
    if let Some(s) = value.downcast_ref::<PyStr>() {
        let wide_bytes: Vec<u8> = rustpython_host_env::ctypes::utf16z_bytes(s.as_wtf8());
        let keep = vm.ctx.new_bytes(wide_bytes);
        let addr = keep.as_bytes().as_ptr() as usize;
        return Ok(Argument {
            keep: Some(keep.into()),
            value: CArgValue::pointer(addr),
        });
    }

    // 9. Python bytes -> null-terminated buffer pointer
    // Need to ensure null termination like c_char_p
    if let Some(bytes) = value.downcast_ref::<PyBytes>() {
        let buffer = rustpython_host_env::ctypes::clone_as_null_terminated(bytes.as_bytes());
        let keep = vm.ctx.new_bytes(buffer);
        let addr = keep.as_bytes().as_ptr() as usize;
        return Ok(Argument {
            keep: Some(keep.into()),
            value: CArgValue::pointer(addr),
        });
    }

    // 10. Python int -> i32 (default integer type)
    // PyLong_Check: only an int (or a subclass) converts. Going through
    // `__int__` would accept a float and pass its truncated value where the
    // callee expects a pointer.
    if let Some(int_val) = value.downcast_ref::<PyInt>() {
        // CPython first accepts the platform's unsigned long / signed long
        // range, then stores the low C-int bits in the argument carrier.
        let bigint = int_val.as_bigint();
        #[allow(
            clippy::useless_conversion,
            clippy::unnecessary_cast,
            reason = "C long is 32 bits on Windows and 64 bits on LP64 targets"
        )]
        let val = if bigint.is_negative() {
            bigint
                .to_i64()
                .and_then(|value| c_long::try_from(value).ok())
                .map(|value| value as c_int)
        } else {
            bigint
                .to_u64()
                .and_then(|value| c_ulong::try_from(value).ok())
                .map(|value| value as c_int)
        }
        .ok_or_else(|| vm.new_overflow_error("int too long to convert"))?;
        return Ok(Argument {
            keep: None,
            value: CArgValue::Int(val),
        });
    }

    // 11. Check _as_parameter_ attribute
    match vm.get_attribute_opt(value, "_as_parameter_") {
        Ok(Some(as_param)) => {
            return vm.with_recursion(" while processing _as_parameter_", || {
                conv_param(&as_param, index, vm)
            });
        }
        Ok(None) => {}
        Err(error) => return Err(error),
    }

    Err(vm.new_type_error(format!("Don't know how to convert parameter {}", index + 1)))
}

fn argument_error_type(vm: &VirtualMachine) -> Option<PyTypeRef> {
    let module = vm.import("_ctypes", 0).ok()?;
    module
        .get_attr("ArgumentError", vm)
        .ok()?
        .downcast::<PyType>()
        .ok()
}

fn new_argument_error(msg: String, vm: &VirtualMachine) -> PyBaseExceptionRef {
    match argument_error_type(vm) {
        Some(error_type) => vm.new_exception_msg(error_type, msg.into()),
        None => vm.new_type_error(msg),
    }
}

fn wrap_arg_error(
    error: PyBaseExceptionRef,
    index: usize,
    vm: &VirtualMachine,
) -> PyBaseExceptionRef {
    let Some(error_type) = argument_error_type(vm) else {
        return error;
    };
    let msg_str = error
        .as_object()
        .str(vm)
        .map_or_else(|_| "???".to_string(), |s| s.to_string());
    let msg = format!(
        "argument {}: {}: {msg_str}",
        index + 1,
        error.class().name()
    );
    vm.new_exception_msg(error_type, msg.into())
}

fn conv_param_for_call(value: &PyObject, index: usize, vm: &VirtualMachine) -> PyResult<Argument> {
    match conv_param(value, index, vm) {
        Ok(argument) => Ok(argument),
        Err(error) => Err(wrap_arg_error(error, index, vm)),
    }
}

fn standard_aggregate_argtype<'a>(
    converter: &'a PyObject,
    vm: &VirtualMachine,
) -> Option<&'a Py<PyType>> {
    let native = converter.downcast_ref::<PyNativeFunction>()?;
    let declared_ty = native.get_self()?.downcast_ref::<PyType>()?;
    let from_param_name = vm.ctx.intern_str("from_param");
    let is_standard = [
        super::structure::PyCStructType::static_type(),
        super::union::PyCUnionType::static_type(),
    ]
    .into_iter()
    .any(|meta| {
        meta.get_direct_attr(from_param_name, vm)
            .and_then(|attr| attr.downcast::<PyMethodDescriptor>().ok())
            .is_some_and(|descr| core::ptr::eq(native.value, descr.method))
    });
    if !is_standard {
        return None;
    }
    declared_ty
        .stg_info_opt()
        .is_some_and(|info| matches!(info.paramfunc, ParamFunc::Structure | ParamFunc::Union))
        .then_some(declared_ty)
}

fn convert_arg_for_call(
    converter: &PyObject,
    arg: PyObjectRef,
    index: usize,
    vm: &VirtualMachine,
) -> PyResult<Argument> {
    let converted = match converter.call((arg,), vm) {
        Ok(converted) => converted,
        Err(error) => return Err(wrap_arg_error(error, index, vm)),
    };
    let argument_res = if let Some(declared_ty) = standard_aggregate_argtype(converter, vm)
        && converted.class().fast_issubclass(declared_ty)
        && converted.downcast_ref::<PyCData>().is_some()
    {
        super::base::call_aggregate_paramfunc(&converted, declared_ty, vm)
            .map(|carg| argument_from_carg(carg, vm))
    } else {
        conv_param(&converted, index, vm)
    };
    let mut argument = match argument_res {
        Ok(argument) => argument,
        Err(error) => return Err(wrap_arg_error(error, index, vm)),
    };
    argument.keep = Some(match argument.keep {
        Some(inner) => vm.ctx.new_tuple(vec![converted, inner]).into(),
        None => converted,
    });
    Ok(argument)
}

// PyCFuncPtrType - Metaclass for function pointer types
// PyCFuncPtrType_init

#[pyclass(name = "PyCFuncPtrType", base = PyType, module = "_ctypes")]
#[derive(Debug)]
#[repr(transparent)]
pub(super) struct PyCFuncPtrType(PyType);

impl Initializer for PyCFuncPtrType {
    type Args = FuncArgs;

    fn init(zelf: &Py<Self>, _args: Self::Args, vm: &VirtualMachine) -> PyResult<()> {
        let obj: PyObjectRef = zelf.to_owned().into();
        let new_type: PyTypeRef = obj
            .downcast()
            .map_err(|_| vm.new_type_error("expected type"))?;

        new_type.check_not_initialized(vm)?;

        let ptr_size = pointer_size();
        let mut stg_info = StgInfo::new(ptr_size, ptr_size);
        stg_info.format = Some("X{}".to_string());
        stg_info.length = 1;
        stg_info.flags |= StgInfoFlags::TYPEFLAG_ISPOINTER;
        stg_info.paramfunc = ParamFunc::Pointer; // CFuncPtr is passed as a pointer
        // Function-type metadata comes from this class's namespace, not its MRO.
        stg_info.argtypes = new_type.attributes.get(vm.ctx.intern_str("_argtypes_"));
        stg_info.restype = new_type.attributes.get(vm.ctx.intern_str("_restype_"));
        stg_info.checker = restype_checker(stg_info.restype.as_deref(), vm)?;

        if let Some(ref argtypes) = stg_info.argtypes {
            let (snapshot, converters) = snapshot_argtypes_and_converters(argtypes, vm)?;
            stg_info.argtypes_snapshot = Some(snapshot);
            stg_info.converters = Some(converters);
        }

        let _ = new_type.init_traced_type_data(stg_info);
        Ok(())
    }
}

#[pyclass(flags(IMMUTABLETYPE), with(AsSequence, Initializer))]
impl PyCFuncPtrType {
    #[pymethod]
    fn from_param(zelf: PyTypeRef, value: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        if value.is_instance(zelf.as_object(), vm)? {
            return Ok(value);
        }

        if let Some(as_parameter) = vm.get_attribute_opt(&value, "_as_parameter_")? {
            return vm.with_recursion(" while processing _as_parameter_", || {
                Self::from_param(zelf, as_parameter, vm)
            });
        }

        Err(vm.new_type_error(format!(
            "expected {} instance instead of {}",
            zelf.name(),
            value.class().name()
        )))
    }

    #[pygetset]
    fn __pointer_type__(zelf: PyTypeRef, vm: &VirtualMachine) -> PyResult {
        super::base::pointer_type_get(&zelf, vm)
    }

    #[pygetset(setter)]
    fn set___pointer_type__(
        zelf: PyTypeRef,
        value: PyObjectRef,
        vm: &VirtualMachine,
    ) -> PyResult<()> {
        super::base::pointer_type_set(&zelf, value, vm)
    }
}

// Saved in _base.buffer
#[pyclass(
    module = "_ctypes",
    name = "CFuncPtr",
    base = PyCData,
    metaclass = "PyCFuncPtrType",
    traverse = "manual"
)]
#[repr(C)]
pub(super) struct PyCFuncPtr {
    pub(super) _base: PyCData,
    /// Thunk for callbacks (keeps thunk alive)
    pub(super) thunk: PyRwLock<Option<PyRef<PyCThunk>>>,
    /// Original Python callable (for callbacks)
    pub(super) callable: PyRwLock<Option<PyObjectRef>>,
    /// Tuple of from_param callables, or None to use the class converters
    pub(super) converters: PyRwLock<Option<PyObjectRef>>,
    /// Instance-level argtypes override
    pub(super) argtypes: PyRwLock<Option<PyObjectRef>>,
    /// Instance-level restype override
    pub(super) restype: PyRwLock<Option<PyObjectRef>>,
    /// Serialize restype updates while allowing Python finalizers to re-enter.
    restype_operation: PyOperation,
    /// Checker function
    pub(super) checker: PyRwLock<Option<PyObjectRef>>,
    /// Error checking function
    pub(super) errcheck: PyRwLock<Option<PyObjectRef>>,
    /// COM method vtable index
    /// When set, the function reads the function pointer from the vtable at call time
    #[cfg(windows)]
    pub(super) index: PyRwLock<Option<usize>>,
    /// COM method IID (interface ID) for error handling
    #[cfg(windows)]
    pub(super) iid: PyRwLock<Option<PyObjectRef>>,
    /// Parameter flags for COM methods (direction: IN=1, OUT=2, IN|OUT=4)
    /// Each element is (direction, name, default) tuple
    pub(super) paramflags: PyRwLock<Option<PyObjectRef>>,
}

// SAFETY: each stored reference is an independent strong edge, including
// thunk when it is also retained by _base.objects.
unsafe impl Traverse for PyCFuncPtr {
    fn traverse(&self, tracer: &mut TraverseFn<'_>) {
        self._base.traverse(tracer);
        self.thunk.traverse(tracer);
        self.callable.traverse(tracer);
        self.converters.traverse(tracer);
        self.argtypes.traverse(tracer);
        self.restype.traverse(tracer);
        self.checker.traverse(tracer);
        self.errcheck.traverse(tracer);
        self.paramflags.traverse(tracer);
        #[cfg(windows)]
        self.iid.traverse(tracer);
    }

    fn clear(&mut self, out: &mut Vec<PyObjectRef>) {
        self._base.clear(out);
        if let Some(mut value) = self.thunk.try_write() {
            out.extend(value.take().map(Into::into));
        }
        if let Some(mut value) = self.callable.try_write() {
            out.extend(value.take());
        }
        if let Some(mut value) = self.converters.try_write() {
            out.extend(value.take());
        }
        if let Some(mut value) = self.argtypes.try_write() {
            out.extend(value.take());
        }
        if let Some(mut value) = self.restype.try_write() {
            out.extend(value.take());
        }
        if let Some(mut value) = self.checker.try_write() {
            out.extend(value.take());
        }
        if let Some(mut value) = self.errcheck.try_write() {
            out.extend(value.take());
        }
        if let Some(mut value) = self.paramflags.try_write() {
            out.extend(value.take());
        }
        #[cfg(windows)]
        if let Some(mut value) = self.iid.try_write() {
            out.extend(value.take());
        }
    }
}

impl Debug for PyCFuncPtr {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PyCFuncPtr")
            .field("func_ptr", &self.get_func_ptr())
            .finish()
    }
}

// c_void_p accepts only P-tagged argument wrappers.
fn carg_pointer(arg: &PyObject) -> Option<usize> {
    let carg = arg.downcast_ref::<CArgObject>()?;
    if carg.tag != b'P' {
        return None;
    }
    match &carg.value {
        CArgValue::Pointer(address) => Some(*address),
        CArgValue::Typed { code: 'P', bytes } => {
            Some(rustpython_host_env::ctypes::read_pointer_from_buffer(bytes))
        }
        _ => None,
    }
}

/// Extract pointer value from a ctypes argument (c_void_p conversion)
fn extract_ptr_from_arg(arg: &PyObject, vm: &VirtualMachine) -> PyResult<usize> {
    // byref() has already stored the address, including its byte offset.
    if let Some(address) = carg_pointer(arg) {
        return Ok(address);
    }
    // Try to get pointer value from various ctypes types
    if let Some(ptr) = arg.downcast_ref::<PyCPointer>() {
        return Ok(ptr.get_ptr_value());
    }
    if let Some(simple) = arg.downcast_ref::<PyCSimple>() {
        let buffer = simple.0.buffer.read();
        if buffer.first_chunk::<{ size_of::<usize>() }>().is_some() {
            return Ok(rustpython_host_env::ctypes::read_pointer_from_buffer(
                &buffer,
            ));
        }
    }
    if let Some(cdata) = arg.downcast_ref::<PyCData>() {
        // For arrays/structures, return address of buffer
        return Ok(cdata.buffer.read().as_ptr() as usize);
    }
    // PyStr: return internal buffer address
    if let Some(s) = arg.downcast_ref::<PyStr>() {
        return Ok(s.as_bytes().as_ptr() as usize);
    }
    // PyBytes: return internal buffer address
    if let Some(bytes) = arg.downcast_ref::<PyBytes>() {
        return Ok(bytes.as_bytes().as_ptr() as usize);
    }
    // Try as integer
    if let Ok(int_val) = arg.try_int(vm) {
        return Ok(int_val.as_bigint().to_usize().unwrap_or(0));
    }
    Err(vm.new_type_error(format!(
        "cannot convert '{}' to pointer",
        arg.class().name()
    )))
}

/// string_at implementation - read bytes from memory at ptr
fn string_at_impl(ptr: usize, size: isize, vm: &VirtualMachine) -> PyResult {
    match rustpython_host_env::ctypes::string_at(ptr, size) {
        Ok(bytes) => Ok(vm.ctx.new_bytes(bytes).into()),
        Err(StringAtError::NullPointer) => Err(vm.new_value_error("NULL pointer access")),
        Err(StringAtError::TooLong) => Err(vm.new_overflow_error("string too long")),
    }
}

/// wstring_at implementation - read wide string from memory at ptr
fn wstring_at_impl(ptr: usize, size: isize, vm: &VirtualMachine) -> PyResult {
    match rustpython_host_env::ctypes::wstring_at(ptr, size) {
        Ok(text) => Ok(vm.ctx.new_str(text).into()),
        Err(StringAtError::NullPointer) => Err(vm.new_value_error("NULL pointer access")),
        Err(StringAtError::TooLong) => Err(vm.new_overflow_error("string too long")),
    }
}

// A buffer wrapping raw memory at a given pointer, for zero-copy memoryview.
#[pyclass(name = "_RawMemoryBuffer", module = "_ctypes")]
#[derive(Debug, PyPayload)]
pub(super) struct RawMemoryBuffer {
    memory: RawMemoryView,
}

static RAW_MEMORY_BUFFER_METHODS: crate::protocol::BufferMethods = crate::protocol::BufferMethods {
    obj_bytes: |buffer| {
        let raw = buffer.obj_as::<RawMemoryBuffer>();
        let slice = unsafe { raw.memory.bytes() };
        rustpython_common::borrow::BorrowedValue::Ref(slice)
    },
    obj_bytes_mut: |buffer| {
        let raw = buffer.obj_as::<RawMemoryBuffer>();
        let slice = unsafe { raw.memory.bytes_mut() };
        rustpython_common::borrow::BorrowedValueMut::RefMut(slice)
    },
    release: |_| {},
    retain: |_| {},
};

#[pyclass(with(AsBuffer))]
impl RawMemoryBuffer {}

impl AsBuffer for RawMemoryBuffer {
    fn as_buffer(zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<PyBuffer> {
        Ok(PyBuffer::new(
            zelf.to_owned().into(),
            BufferDescriptor::simple(zelf.memory.size(), zelf.memory.readonly()),
            &RAW_MEMORY_BUFFER_METHODS,
        ))
    }
}

/// memoryview_at implementation - create a memoryview from memory at ptr
fn memoryview_at_impl(ptr: usize, size: isize, readonly: bool, vm: &VirtualMachine) -> PyResult {
    use crate::builtins::PyMemoryView;

    let memory = RawMemoryView::new(ptr, size, readonly).map_err(|err| match err {
        RawMemoryViewError::NullPointer => vm.new_value_error("NULL pointer access"),
        RawMemoryViewError::NegativeSize => vm.new_value_error("negative size"),
    })?;
    let raw_buf = RawMemoryBuffer { memory }.into_pyobject(vm);
    let mv = PyMemoryView::from_object(&raw_buf, vm)?;
    Ok(mv.into_pyobject(vm))
}

// cast_check_pointertype
fn cast_check_pointertype(ctype: &PyObject, vm: &VirtualMachine) -> bool {
    use super::pointer::PyCPointerType;

    // PyCPointerTypeObject_Check
    if ctype.class().fast_issubclass(PyCPointerType::static_type()) {
        return true;
    }

    // PyCFuncPtrTypeObject_Check
    if ctype.class().fast_issubclass(PyCFuncPtrType::static_type()) {
        return true;
    }

    // Simple pointer types retain the representation selected at creation,
    // even if the user later changes the Python-visible _type_ attribute.
    if let Some(ty) = ctype.downcast_ref::<PyType>()
        && let Some(code) = ty.type_code(vm)
    {
        return code.len() == 1 && "sPzUZXO".contains(code.as_str());
    }

    false
}

/// cast implementation
/// _ctypes.c cast()
pub(super) fn cast_impl(
    obj: &PyObject,
    src: PyObjectRef,
    ctype: &PyObject,
    vm: &VirtualMachine,
) -> PyResult {
    // 1. cast_check_pointertype
    if !cast_check_pointertype(ctype, vm) {
        return Err(vm.new_type_error(format!(
            "cast() argument 2 must be a pointer type, not {}",
            ctype.class().name()
        )));
    }

    // 2. Extract pointer value - matches c_void_p_from_param_impl order
    let ptr_value: usize = if vm.is_none(obj) {
        // None → NULL pointer
        0
    } else if let Some(address) = carg_pointer(obj) {
        address
    } else if let Ok(int_val) = obj.try_int(vm) {
        // int/long → direct pointer value
        int_val.as_bigint().to_usize().unwrap_or(0)
    } else if let Some(bytes) = obj.downcast_ref::<PyBytes>() {
        // bytes → buffer address (c_void_p_from_param: PyBytes_Check)
        bytes.as_bytes().as_ptr() as usize
    } else if let Some(s) = obj.downcast_ref::<PyStr>() {
        // unicode/str → buffer address (c_void_p_from_param: PyUnicode_Check)
        s.as_bytes().as_ptr() as usize
    } else if let Some(ptr) = obj.downcast_ref::<PyCPointer>() {
        // Pointer instance → contained pointer value
        ptr.get_ptr_value()
    } else if let Some(simple) = obj.downcast_ref::<PyCSimple>() {
        // Simple type (c_void_p, c_char_p, etc.) → value from buffer
        let buffer = simple.0.buffer.read();
        rustpython_host_env::ctypes::read_pointer_from_buffer(&buffer)
    } else if let Some(funcptr) = obj.downcast_ref::<PyCFuncPtr>() {
        // A function pointer stores the executable address in its buffer.
        funcptr.get_func_ptr()
    } else if let Some(cdata) = obj.downcast_ref::<PyCData>() {
        // Array, Structure, Union → buffer address (b_ptr)
        cdata.buffer.read().as_ptr() as usize
    } else {
        return Err(vm.new_type_error(format!(
            "cast() argument 1 must be a ctypes instance, not {}",
            obj.class().name()
        )));
    };

    // 3. Create result instance
    let result = ctype.call((), vm)?;

    // 4. _objects reference tracking
    // Share _objects dict between source and result, add id(src): src
    if src.class().fast_issubclass(PyCData::static_type()) {
        // Get the source's _objects, create dict if needed
        let shared_objects: PyObjectRef = if let Some(src_cdata) = src.downcast_ref::<PyCData>() {
            let mut src_objects = src_cdata.objects.write();
            if src_objects.is_none() {
                // Create new dict
                let dict = vm.ctx.new_dict();
                *src_objects = Some(dict.clone().into());
                dict.into()
            } else if let Some(obj) = src_objects.as_ref() {
                if obj.downcast_ref::<PyDict>().is_none() {
                    // Convert to dict (keep existing reference)
                    let dict = vm.ctx.new_dict();
                    let id_key: PyObjectRef = vm.ctx.new_int(obj.get_id() as i64).into();
                    let _ = dict.set_item(&*id_key, obj.clone(), vm);
                    *src_objects = Some(dict.clone().into());
                    dict.into()
                } else {
                    obj.clone()
                }
            } else {
                vm.ctx.new_dict().into()
            }
        } else {
            vm.ctx.new_dict().into()
        };

        // Add id(src): src to the shared dict
        if let Some(dict) = shared_objects.downcast_ref::<PyDict>() {
            let id_key: PyObjectRef = vm.ctx.new_int(src.get_id() as i64).into();
            let _ = dict.set_item(&*id_key, src, vm);
        }

        // Set result's _objects to the shared dict
        if let Some(result_cdata) = result.downcast_ref::<PyCData>() {
            *result_cdata.objects.write() = Some(shared_objects);
        }
    }

    if obj.downcast_ref::<CArgObject>().is_some()
        && let Some(cdata) = result.downcast_ref::<PyCData>()
    {
        // Preserve provenance privately: byref casts have no public _objects.
        cdata.keep_cast_owner(obj.to_owned());
    }

    // 5. Store pointer value
    if let Some(ptr) = result.downcast_ref::<PyCPointer>() {
        ptr.set_ptr_value(ptr_value);
    } else if let Some(cdata) = result.downcast_ref::<PyCData>() {
        let mut buffer = cdata.buffer.write();
        write_pointer_to_buffer_at(buffer.to_mut(), 0, pointer_size(), ptr_value);
    }

    Ok(result)
}

impl PyCFuncPtr {
    pub(super) fn from_cdata(data: PyCData, vm: &VirtualMachine) -> Self {
        Self {
            _base: data,
            thunk: PyRwLock::new(None),
            callable: PyRwLock::new(None),
            converters: PyRwLock::new(None),
            argtypes: PyRwLock::new(None),
            restype: PyRwLock::new(None),
            restype_operation: PyOperation::new(vm),
            checker: PyRwLock::new(None),
            errcheck: PyRwLock::new(None),
            #[cfg(windows)]
            index: PyRwLock::new(None),
            #[cfg(windows)]
            iid: PyRwLock::new(None),
            paramflags: PyRwLock::new(None),
        }
    }

    /// Get function pointer address from buffer
    pub(super) fn get_func_ptr(&self) -> usize {
        let buffer = self._base.buffer.read();
        rustpython_host_env::ctypes::read_pointer_from_buffer(&buffer)
    }

    /// Create buffer with function pointer address
    fn make_ptr_buffer(addr: usize) -> Vec<u8> {
        pointer_bytes(addr)
    }
}

impl Constructor for PyCFuncPtr {
    type Args = FuncArgs;

    fn slot_new(cls: PyTypeRef, args: FuncArgs, vm: &VirtualMachine) -> PyResult {
        // Handle different argument forms:
        // 1. Empty args: create uninitialized (NULL pointer)
        // 2. One integer argument: function address
        // 3. Tuple argument: (name, dll) form
        // 4. Callable: callback creation

        let ptr_size = pointer_size();

        if args.args.is_empty() {
            return Self::from_cdata(PyCData::from_bytes(vec![0u8; ptr_size], None), vm)
                .into_ref_with_type(vm, cls)
                .map(Into::into);
        }

        let first_arg = &args.args[0];

        // Check for COM method form: (index, name, [paramflags], [iid])
        // First arg is integer (vtable index), second arg is string (method name)
        if args.args.len() >= 2
            && first_arg.try_int(vm).is_ok()
            && args.args[1].downcast_ref::<PyStr>().is_some()
        {
            #[cfg(windows)]
            let index = first_arg.try_int(vm)?.as_bigint().to_usize().unwrap_or(0);

            // Retain the accepted IID owner rather than a borrowed raw pointer.
            // Mutable CData GUIDs remain observable; copy bytes only at call time.
            #[cfg(windows)]
            let iid = if let Some(iid) = args.args.get(3).filter(|arg| !vm.is_none(arg)) {
                let owner: PyObjectRef = if let Some(text) = iid.downcast_ref::<PyStr>() {
                    vm.state
                        .codec_registry
                        .encode_text(text.to_owned(), "utf-8", None, vm)?
                        .into()
                } else if iid.downcast_ref::<PyBytes>().is_some()
                    || iid.downcast_ref::<PyCData>().is_some()
                {
                    iid.clone()
                } else {
                    return Err(vm.new_type_error(
                        "iid must be a read-only bytes-like object, str, or None",
                    ));
                };
                let buffer = ArgBytesLike::try_from_object(vm, owner.clone())?;
                let valid_size = buffer.borrow_buf().len() == 16;
                valid_size.then_some(owner)
            } else {
                None
            };

            // args[2] is paramflags (tuple or None)
            let paramflags = args.args.get(2).filter(|arg| !vm.is_none(arg)).cloned();

            return Self {
                _base: PyCData::from_bytes(vec![0u8; ptr_size], None),
                thunk: PyRwLock::new(None),
                callable: PyRwLock::new(None),
                converters: PyRwLock::new(None),
                argtypes: PyRwLock::new(None),
                restype: PyRwLock::new(None),
                restype_operation: PyOperation::new(vm),
                checker: PyRwLock::new(None),
                errcheck: PyRwLock::new(None),
                #[cfg(windows)]
                index: PyRwLock::new(Some(index)),
                #[cfg(windows)]
                iid: PyRwLock::new(iid),
                paramflags: PyRwLock::new(paramflags),
            }
            .into_ref_with_type(vm, cls)
            .map(Into::into);
        }

        // Check if first argument is an integer (function address)
        if let Ok(addr) = first_arg.try_int(vm) {
            let ptr_val = addr.as_bigint().to_usize().unwrap_or(0);
            return Self {
                _base: PyCData::from_bytes(Self::make_ptr_buffer(ptr_val), None),
                thunk: PyRwLock::new(None),
                callable: PyRwLock::new(None),
                converters: PyRwLock::new(None),
                argtypes: PyRwLock::new(None),
                restype: PyRwLock::new(None),
                restype_operation: PyOperation::new(vm),
                checker: PyRwLock::new(None),
                errcheck: PyRwLock::new(None),
                #[cfg(windows)]
                index: PyRwLock::new(None),
                #[cfg(windows)]
                iid: PyRwLock::new(None),
                paramflags: PyRwLock::new(None),
            }
            .into_ref_with_type(vm, cls)
            .map(Into::into);
        }

        // Check if first argument is a tuple (name, dll) form
        if let Some(tuple) = first_arg.downcast_ref::<PyTuple>() {
            let name = tuple
                .as_slice()
                .first()
                .ok_or_else(|| vm.new_type_error("Expected a tuple with at least 2 elements"))?
                .downcast_ref::<PyStr>()
                .ok_or_else(|| vm.new_type_error("Expected a string"))?
                .to_string();
            let dll = tuple
                .as_slice()
                .get(1)
                .ok_or_else(|| vm.new_type_error("Expected a tuple with at least 2 elements"))?
                .clone();

            // Get library handle and load function
            let handle = dll.try_int(vm);
            let handle = match handle {
                Ok(handle) => handle.as_bigint().clone(),
                Err(_) => dll
                    .get_attr("_handle", vm)?
                    .try_int(vm)?
                    .as_bigint()
                    .clone(),
            };
            let terminated = format!("{name}\0");
            let ptr_val = match rustpython_host_env::ctypes::lookup_function_symbol_addr(
                handle
                    .to_usize()
                    .ok_or_else(|| vm.new_value_error("Invalid handle"))?,
                terminated.as_bytes(),
            ) {
                Ok(addr) => {
                    if addr == 0 {
                        return Err(vm.new_attribute_error(format!("function '{name}' not found")));
                    }
                    addr
                }
                Err(rustpython_host_env::ctypes::LookupSymbolError::LibraryNotFound) => {
                    return Err(vm.new_value_error("Library not found"));
                }
                Err(rustpython_host_env::ctypes::LookupSymbolError::LibraryClosed) => 0,
                Err(rustpython_host_env::ctypes::LookupSymbolError::Load(err)) => {
                    return Err(vm.new_attribute_error(err));
                }
            };

            return Self {
                _base: PyCData::from_bytes(Self::make_ptr_buffer(ptr_val), None),
                thunk: PyRwLock::new(None),
                callable: PyRwLock::new(None),
                converters: PyRwLock::new(None),
                argtypes: PyRwLock::new(None),
                restype: PyRwLock::new(None),
                restype_operation: PyOperation::new(vm),
                checker: PyRwLock::new(None),
                errcheck: PyRwLock::new(None),
                #[cfg(windows)]
                index: PyRwLock::new(None),
                #[cfg(windows)]
                iid: PyRwLock::new(None),
                paramflags: PyRwLock::new(None),
            }
            .into_ref_with_type(vm, cls)
            .map(Into::into);
        }

        // Check if first argument is a Python callable (callback creation)
        if first_arg.is_callable() {
            // Get argument types and result type from the class
            let (class_argtypes, class_argtypes_snapshot, class_restype, class_checker) =
                cls.stg_info_opt().map_or_default(|info| {
                    (
                        info.argtypes.clone(),
                        info.argtypes_snapshot.clone(),
                        info.restype.clone(),
                        info.checker.clone(),
                    )
                });
            if class_argtypes.is_none() {
                return Err(
                    vm.new_type_error("cannot construct instance of this class: no argtypes")
                );
            }
            // Missing metadata is not an explicit void return. CPython 3.15
            // dereferences NULL here; reject it rather than build a void thunk
            // whose caller would interpret an uninitialized C int result.
            if class_restype.is_none() {
                return Err(vm.new_type_error("invalid result type for callback function"));
            }
            let class_flags = cls
                .get_attr(vm.ctx.intern_str("_flags_"))
                .and_then(|f| f.try_to_value::<u32>(vm).ok())
                .unwrap_or(0);

            // Create the thunk (C-callable wrapper for the Python function)
            let thunk = PyCThunk::new(
                first_arg.clone(),
                class_argtypes_snapshot
                    .as_deref()
                    .or(class_argtypes.as_deref()),
                class_restype.as_deref(),
                class_flags,
                vm,
            )?;
            let code_ptr = thunk.code_ptr();
            let ptr_val = code_ptr.0 as usize;

            // Store the thunk as a Python object to keep it alive
            let thunk_ref: PyRef<PyCThunk> = thunk.into_ref(&vm.ctx);
            let base = PyCData::from_bytes(Self::make_ptr_buffer(ptr_val), None);
            let objects = vm.ctx.new_dict();
            objects.set_item("0", thunk_ref.clone().into(), vm)?;
            *base.objects.write() = Some(objects.into());

            return Self {
                _base: base,
                thunk: PyRwLock::new(Some(thunk_ref)),
                callable: PyRwLock::new(Some(first_arg.clone())),
                converters: PyRwLock::new(None),
                argtypes: PyRwLock::new(None),
                restype: PyRwLock::new(class_restype),
                restype_operation: PyOperation::new(vm),
                checker: PyRwLock::new(class_checker),
                errcheck: PyRwLock::new(None),
                #[cfg(windows)]
                index: PyRwLock::new(None),
                #[cfg(windows)]
                iid: PyRwLock::new(None),
                paramflags: PyRwLock::new(None),
            }
            .into_ref_with_type(vm, cls)
            .map(Into::into);
        }

        Err(vm.new_type_error("Expected an integer address or a tuple"))
    }

    fn py_new(_cls: &Py<PyType>, _args: Self::Args, _vm: &VirtualMachine) -> PyResult<Self> {
        unimplemented!("use slot_new")
    }
}

// PyCFuncPtr call helpers (similar to callproc.c flow)

/// Handle internal function addresses (PYFUNCTYPE special cases)
/// Returns Some(result) if handled, None if should continue with normal call
fn handle_internal_func(addr: usize, args: &FuncArgs, vm: &VirtualMachine) -> Option<PyResult> {
    if addr == INTERNAL_CAST_ADDR {
        let result: PyResult<(PyObjectRef, PyObjectRef, PyObjectRef)> = args.clone().bind(vm);
        return Some(result.and_then(|(obj, src, ctype)| cast_impl(&obj, src, &ctype, vm)));
    }

    if addr == INTERNAL_STRING_AT_ADDR {
        let result: PyResult<(PyObjectRef, Option<PyObjectRef>)> = args.clone().bind(vm);
        return Some(result.and_then(|(ptr_arg, size_arg)| {
            let ptr = extract_ptr_from_arg(&ptr_arg, vm)?;
            let size = size_arg
                .and_then(|s| s.try_int(vm).ok())
                .and_then(|i| i.as_bigint().to_isize())
                .unwrap_or(-1);
            string_at_impl(ptr, size, vm)
        }));
    }

    if addr == INTERNAL_WSTRING_AT_ADDR {
        let result: PyResult<(PyObjectRef, Option<PyObjectRef>)> = args.clone().bind(vm);
        return Some(result.and_then(|(ptr_arg, size_arg)| {
            let ptr = extract_ptr_from_arg(&ptr_arg, vm)?;
            let size = size_arg
                .and_then(|s| s.try_int(vm).ok())
                .and_then(|i| i.as_bigint().to_isize())
                .unwrap_or(-1);
            wstring_at_impl(ptr, size, vm)
        }));
    }

    if addr == INTERNAL_MEMORYVIEW_AT_ADDR {
        let result: PyResult<(PyObjectRef, PyObjectRef, Option<PyObjectRef>)> =
            args.clone().bind(vm);
        return Some(result.and_then(|(ptr_arg, size_arg, readonly_arg)| {
            let ptr = extract_ptr_from_arg(&ptr_arg, vm)?;
            let size_int = size_arg.try_int(vm)?;
            let size = size_int
                .as_bigint()
                .to_isize()
                .ok_or_else(|| vm.new_value_error("size too large"))?;
            let readonly = readonly_arg
                .and_then(|r| r.try_int(vm).ok())
                .and_then(|i| i.as_bigint().to_i32())
                .unwrap_or(0)
                != 0;
            memoryview_at_impl(ptr, size, readonly, vm)
        }));
    }

    None
}

/// How the foreign call's return value is retrieved (mirrors `CallRet`).
enum RetSpec {
    /// restype is None: void return.
    Void,
    /// Pointer-valued return (a `TYPEFLAG_ISPOINTER` restype, or an oversized
    /// by-value struct approximated as a pointer-sized register).
    Pointer,
    /// A scalar retrieved as the given ctypes simple-type code.
    Code(char),
    /// A by-value aggregate (struct/union) return with the given call layout.
    Aggregate(CTypeLayout),
}

/// Call information extracted from PyCFuncPtr (argtypes, restype, etc.)
struct CallInfo {
    argtypes: Option<PyObjectRef>,
    converters: Option<PyObjectRef>,
    restype_obj: Option<PyObjectRef>,
    checker: Option<PyObjectRef>,
    #[cfg(windows)]
    check_hresult: bool,
    ret: RetSpec,
}

fn snapshot_argtypes_and_converters(
    argtypes: &PyObject,
    vm: &VirtualMachine,
) -> PyResult<(PyObjectRef, PyObjectRef)> {
    let items: Vec<PyObjectRef> = argtypes
        .try_to_value(vm)
        .map_err(|_| vm.new_type_error("_argtypes_ must be a sequence of types"))?;
    if items.len() > CTYPES_MAX_ARGCOUNT {
        return Err(new_argument_error(
            format!(
                "_argtypes_ has too many arguments ({}), maximum is {CTYPES_MAX_ARGCOUNT}",
                items.len()
            ),
            vm,
        ));
    }

    let mut converters = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match vm.get_attribute_opt(item, "from_param")? {
            Some(from_param) => converters.push(from_param),
            None => {
                return Err(vm.new_type_error(format!(
                    "item {} in _argtypes_ has no from_param method",
                    index + 1
                )));
            }
        }
    }
    Ok((
        vm.ctx.new_tuple(items).into(),
        vm.ctx.new_tuple(converters).into(),
    ))
}

fn converters_from_argtypes(argtypes: &PyObject, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
    snapshot_argtypes_and_converters(argtypes, vm).map(|(_, converters)| converters)
}

/// Determine how to retrieve the return value from restype, reproducing the
/// prior `ffi_return_type` + `is_pointer_return` dispatch.
fn compute_ret_spec(
    restype_is_none: bool,
    restype_obj: Option<&PyObject>,
    vm: &VirtualMachine,
) -> RetSpec {
    if restype_is_none {
        return RetSpec::Void;
    }
    let Some(restype_type) = restype_obj.and_then(|t| t.to_owned().downcast::<PyType>().ok())
    else {
        return RetSpec::Code('i');
    };

    // Pointer return via TYPEFLAG_ISPOINTER (c_void_p, c_char_p, c_wchar_p, POINTER(T))
    if restype_type
        .stg_info_opt()
        .is_some_and(|info| info.flags.contains(StgInfoFlags::TYPEFLAG_ISPOINTER))
    {
        return RetSpec::Pointer;
    }

    // Simple type via its initialized scalar converter.
    if let Some(code) = restype_type
        .type_code(vm)
        .filter(|code| ffi_type_from_code(code).is_some())
    {
        return if simple_type_is_pointer(&code) {
            RetSpec::Pointer
        } else {
            RetSpec::Code(code.chars().next().unwrap_or('i'))
        };
    }

    // Structure/Union (StgInfo, no _type_): returned by value as an aggregate.
    // The layout is built from the held guard to avoid re-locking the type.
    if let Some(stg_info) = restype_type.stg_info_opt() {
        return match stg_info.paramfunc {
            ParamFunc::Structure | ParamFunc::Union => {
                RetSpec::Aggregate(super::base::type_layout(&stg_info))
            }
            // Any other aggregate-ish StgInfo without a code: size-approximated
            // register return, as before.
            _ => {
                let size = stg_info.size;
                if size <= 4 {
                    RetSpec::Code('i')
                } else if size <= 8 {
                    RetSpec::Code('q')
                } else {
                    RetSpec::Pointer
                }
            }
        };
    }

    RetSpec::Code('i')
}

fn restype_checker(
    restype: Option<&PyObject>,
    vm: &VirtualMachine,
) -> PyResult<Option<PyObjectRef>> {
    match restype {
        Some(restype) => vm.get_attribute_opt(restype, "_check_retval_"),
        _ => Ok(None),
    }
}

/// Extract call information (argtypes, converters, restype) from PyCFuncPtr
fn extract_call_info(zelf: &Py<PyCFuncPtr>, vm: &VirtualMachine) -> CallInfo {
    let (instance_argtypes, instance_converters) = {
        let argtypes_guard = zelf.argtypes.read();
        let converters_guard = zelf.converters.read();
        (argtypes_guard.clone(), converters_guard.clone())
    };

    let (class_converters, class_argtypes, class_restype, class_checker) = {
        let class = zelf.class();
        if let Some(info) = class.stg_info_opt() {
            (
                info.converters.clone(),
                info.argtypes.clone(),
                info.restype.clone(),
                info.checker.clone(),
            )
        } else {
            (None, None, None, None)
        }
    };
    let converters = instance_converters.or(class_converters);
    let argtypes = instance_argtypes.or(class_argtypes);

    // Retain both references before argument conversion can re-enter.
    let (restype_obj, checker) = {
        let restype = zelf.restype.read();
        let checker = zelf.checker.read();
        (
            restype.clone().or(class_restype),
            checker.clone().or(class_checker),
        )
    };

    // Check if restype is explicitly None (return void)
    let restype_is_none = restype_obj.as_deref().is_some_and(|t| vm.is_none(t));
    let ret = compute_ret_spec(restype_is_none, restype_obj.as_deref(), vm);

    CallInfo {
        argtypes,
        converters,
        restype_obj,
        checker,
        #[cfg(windows)]
        check_hresult: Py::<PyCFuncPtr>::_flags_(zelf, vm) & StgInfoFlags::FUNCFLAG_HRESULT.bits()
            != 0,
        ret,
    }
}

/// Parsed paramflags: (direction, name, default) tuples
/// direction: 1=IN, 2=OUT, 4=IN|OUT (or 1|2=3)
type ParsedParamFlags = Vec<(u32, Option<String>, Option<PyObjectRef>)>;

/// Parse paramflags from PyCFuncPtr
fn parse_paramflags(
    zelf: &Py<PyCFuncPtr>,
    vm: &VirtualMachine,
) -> PyResult<Option<ParsedParamFlags>> {
    let Some(pf) = zelf.paramflags.read().as_ref().cloned() else {
        return Ok(None);
    };

    let pf_vec = pf.try_to_value::<Vec<PyObjectRef>>(vm)?;
    let parsed = pf_vec
        .into_iter()
        .map(|item| {
            let Some(tuple) = item.downcast_ref::<PyTuple>() else {
                // Single value means just the direction
                let direction = item
                    .try_int(vm)
                    .ok()
                    .and_then(|i| i.as_bigint().to_u32())
                    .unwrap_or(1);
                return (direction, None, None);
            };
            let direction = tuple
                .as_slice()
                .first()
                .and_then(|d| d.try_int(vm).ok())
                .and_then(|i| i.as_bigint().to_u32())
                .unwrap_or(1);
            let name = tuple
                .as_slice()
                .get(1)
                .and_then(|n| n.downcast_ref::<PyStr>().map(|s| s.to_string()));
            let default = tuple.as_slice().get(2).cloned();
            (direction, name, default)
        })
        .collect();
    Ok(Some(parsed))
}

/// Resolve COM method pointer from vtable (Windows only)
/// Returns (Some(CodePtr), true) if this is a COM method call, (None, false) otherwise
#[cfg(windows)]
fn resolve_com_method(
    zelf: &Py<PyCFuncPtr>,
    args: &FuncArgs,
    vm: &VirtualMachine,
) -> PyResult<(Option<FfiCodePtr>, Option<usize>)> {
    let com_index = zelf.index.read();
    let Some(idx) = *com_index else {
        return Ok((None, None));
    };

    // First arg must be the COM object pointer
    if args.args.is_empty() {
        return Err(vm.new_type_error("COM method requires at least one argument (self)"));
    }

    // Extract COM pointer value from first argument
    let self_arg = &args.args[0];
    let com_ptr = if let Some(simple) = self_arg.downcast_ref::<PyCSimple>() {
        let buffer = simple.0.buffer.read();
        if has_pointer_width(&buffer) {
            rustpython_host_env::ctypes::read_pointer_from_buffer(&buffer)
        } else {
            0
        }
    } else if let Ok(int_val) = self_arg.try_int(vm) {
        int_val.as_bigint().to_usize().unwrap_or(0)
    } else {
        return Err(vm.new_type_error("COM method first argument must be a COM pointer"));
    };

    let code_ptr = match rustpython_host_env::ctypes::resolve_com_vtable_entry(com_ptr, idx) {
        Ok(code_ptr) => code_ptr,
        Err(ComMethodError::NullComPointer) => {
            return Err(vm.new_value_error("NULL COM pointer access"));
        }
        Err(ComMethodError::NullVtablePointer) => {
            return Err(vm.new_value_error("NULL vtable pointer"));
        }
        Err(ComMethodError::NullFunctionPointer) => {
            return Err(vm.new_value_error("NULL function pointer in vtable"));
        }
    };

    Ok((Some(code_ptr), Some(com_ptr)))
}

/// Single argument for FFI call
// struct argument
struct Argument {
    value: CArgValue,
    #[allow(dead_code)]
    keep: Option<PyObjectRef>, // Object to keep alive during call
}

/// Values returned for paramflags OUT and IN/OUT parameters.
enum OutValue {
    Out(PyObjectRef),
    InOut(PyObjectRef),
}

type OutBuffers = Vec<OutValue>;

/// Get buffer address from a ctypes object
fn get_buffer_addr(obj: &PyObject) -> Option<usize> {
    obj.downcast_ref::<PyCSimple>()
        .map(|s| s.0.buffer.read().as_ptr() as usize)
        .or_else(|| {
            obj.downcast_ref::<super::structure::PyCStructure>()
                .map(|s| s.0.buffer.read().as_ptr() as usize)
        })
        .or_else(|| {
            obj.downcast_ref::<PyCPointer>()
                .map(|s| s.0.buffer.read().as_ptr() as usize)
        })
}

/// Create OUT buffer for a parameter type
fn create_out_buffer(arg_type: &PyObject, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
    // For POINTER(T) types, create T instance (the pointed-to type)
    if let Some(ty) = arg_type.downcast_ref::<PyType>()
        && ty.fast_issubclass(PyCPointer::static_type())
    {
        // Constructing the pointed-to type can re-enter pointer type setup.
        let proto = ty.stg_info_opt().and_then(|info| info.proto.clone());
        if let Some(proto) = proto {
            return proto.as_object().call((), vm);
        }
    }
    // Not a pointer type or no proto, create instance directly
    arg_type.call((), vm)
}

/// Build callargs when no argtypes specified (use ConvParam)
fn build_callargs_no_argtypes(
    args: &FuncArgs,
    vm: &VirtualMachine,
) -> PyResult<(Vec<Argument>, OutBuffers)> {
    let arguments: Vec<Argument> = args
        .args
        .iter()
        .enumerate()
        .map(|(index, arg)| conv_param_for_call(arg, index, vm))
        .collect::<PyResult<Vec<_>>>()?;
    Ok((arguments, Vec::new()))
}

/// Build callargs for regular function with converters (no paramflags)
fn build_callargs_simple(
    args: &FuncArgs,
    converters: &[PyObjectRef],
    allow_variadic: bool,
    vm: &VirtualMachine,
) -> PyResult<(Vec<Argument>, OutBuffers)> {
    if args.args.len() < converters.len()
        || (!allow_variadic && args.args.len() != converters.len())
    {
        return Err(vm.new_type_error(format!(
            "this function takes {}{} argument{} ({} given)",
            if allow_variadic { "at least " } else { "" },
            converters.len(),
            if converters.len() == 1 { "" } else { "s" },
            args.args.len(),
        )));
    }
    let arguments: Vec<Argument> = args
        .args
        .iter()
        .enumerate()
        .map(|(n, arg)| {
            if let Some(converter) = converters.get(n) {
                convert_arg_for_call(converter, arg.clone(), n, vm)
            } else {
                conv_param_for_call(arg, n, vm)
            }
        })
        .collect::<PyResult<Vec<_>>>()?;
    Ok((arguments, Vec::new()))
}

/// Build callargs with paramflags (handles IN/OUT parameters)
fn build_callargs_with_paramflags(
    args: &FuncArgs,
    arg_types: &[PyObjectRef],
    converters: &[PyObjectRef],
    paramflags: &ParsedParamFlags,
    skip_first_arg: bool, // true for COM methods
    vm: &VirtualMachine,
) -> PyResult<(Vec<Argument>, OutBuffers)> {
    let mut arguments = Vec::new();
    let mut out_buffers = Vec::new();

    // For COM methods, first arg is self (pointer)
    let mut caller_arg_idx = if skip_first_arg {
        if !args.args.is_empty() {
            let arg = conv_param(&args.args[0], 0, vm)?;
            arguments.push(arg);
        }
        1usize
    } else {
        0usize
    };

    // Process parameters based on paramflags
    for (param_idx, (direction, _name, default)) in paramflags.iter().enumerate() {
        let arg_type = arg_types
            .get(param_idx)
            .ok_or_else(|| vm.new_type_error("paramflags/argtypes mismatch"))?;
        let converter = converters
            .get(param_idx)
            .ok_or_else(|| vm.new_type_error("paramflags/argtypes mismatch"))?;

        let is_out = (*direction & 2) != 0; // OUT flag
        let is_in = (*direction & 1) != 0 || *direction == 0; // IN flag or default

        if is_out && !is_in {
            // Pure OUT parameter: create buffer, don't consume caller arg
            let buffer = create_out_buffer(arg_type, vm)?;
            let addr = get_buffer_addr(&buffer)
                .ok_or_else(|| vm.new_type_error("Cannot create OUT buffer for this type"))?;
            arguments.push(Argument {
                keep: None,
                value: CArgValue::pointer(addr),
            });
            out_buffers.push(OutValue::Out(buffer));
        } else {
            // IN or IN|OUT: get from caller args or default
            let arg = if caller_arg_idx < args.args.len() {
                caller_arg_idx += 1;
                args.args[caller_arg_idx - 1].clone()
            } else if let Some(def) = default {
                def.clone()
            } else {
                return Err(vm.new_type_error(format!("required argument {param_idx} missing")));
            };

            if is_out {
                // IN|OUT: track for return
                out_buffers.push(OutValue::InOut(arg.clone()));
            }
            let argument = convert_arg_for_call(converter, arg, param_idx, vm)?;
            arguments.push(argument);
        }
    }

    if !arg_types.is_empty() && args.kwargs.is_empty() && caller_arg_idx < args.args.len() {
        return Err(vm.new_type_error(format!(
            "call takes exactly {} arguments ({} given)",
            caller_arg_idx,
            args.args.len(),
        )));
    }

    Ok((arguments, out_buffers))
}

fn converters_as_slice(converters: &PyObject) -> Option<&[PyObjectRef]> {
    converters
        .downcast_ref::<PyTuple>()
        .map(|tuple| tuple.as_slice())
}

fn argtypes_as_vec(argtypes: &PyObject, vm: &VirtualMachine) -> PyResult<Vec<PyObjectRef>> {
    argtypes
        .try_to_value(vm)
        .map_err(|_| vm.new_type_error("paramflags/argtypes mismatch"))
}

/// Build call arguments (main dispatcher)
fn build_callargs(
    args: &FuncArgs,
    call_info: &CallInfo,
    paramflags: Option<&ParsedParamFlags>,
    is_com_method: bool,
    allow_variadic: bool,
    vm: &VirtualMachine,
) -> PyResult<(Vec<Argument>, OutBuffers)> {
    let Some(converters_obj) = call_info.converters.as_ref() else {
        return build_callargs_no_argtypes(args, vm);
    };
    let converters = converters_as_slice(converters_obj)
        .ok_or_else(|| vm.new_type_error("_argtypes_ must be a sequence of types"))?;

    if let Some(pflags) = paramflags {
        // Has paramflags: handle IN/OUT
        let arg_types = match call_info.argtypes.as_ref() {
            Some(argtypes) => argtypes_as_vec(argtypes, vm)?,
            None => Vec::new(),
        };
        build_callargs_with_paramflags(args, &arg_types, converters, pflags, is_com_method, vm)
    } else if is_com_method {
        // COM method without paramflags
        let mut arguments = Vec::new();
        if !args.args.is_empty() {
            arguments.push(conv_param(&args.args[0], 0, vm)?);
        }
        for (n, arg) in args.args.iter().skip(1).enumerate() {
            let converter = converters
                .get(n)
                .ok_or_else(|| vm.new_type_error("argument amount mismatch"))?;
            let argument = convert_arg_for_call(converter, arg.clone(), n + 1, vm)?;
            arguments.push(argument);
        }
        Ok((arguments, Vec::new()))
    } else {
        // Regular function
        build_callargs_simple(args, converters, allow_variadic, vm)
    }
}

/// Execute the foreign call through the unified `call` entry point.
fn ctypes_callproc(
    addr: usize,
    arguments: &[Argument],
    ret: &RetSpec,
    options: CallOptions,
) -> Result<CallValue, CallError> {
    // Encode each simple-type code into its own buffer so the `&str` borrowed
    // by `CallArg::Typed` outlives the call.
    let mut code_bufs = vec![[0u8; 4]; arguments.len()];
    let call_args: Vec<_> = arguments
        .iter()
        .zip(code_bufs.iter_mut())
        .map(|(arg, code_buf)| arg.value.as_call_arg(code_buf))
        .collect();

    let mut ret_code_buf = [0u8; 4];
    let call_ret = match ret {
        RetSpec::Void => CallRet::Void,
        RetSpec::Pointer => CallRet::Pointer,
        RetSpec::Code(code) => CallRet::Code(code.encode_utf8(&mut ret_code_buf)),
        RetSpec::Aggregate(layout) => CallRet::Aggregate(layout),
    };

    call(addr, &call_args, call_ret, options)
}

/// Check and handle HRESULT errors (Windows)
#[cfg(windows)]
fn check_hresult(
    hresult: i32,
    zelf: &Py<PyCFuncPtr>,
    com_ptr: Option<usize>,
    vm: &VirtualMachine,
) -> PyResult<()> {
    if hresult >= 0 {
        return Ok(());
    }

    let iid = zelf.iid.read().clone();
    if let (Some(com_ptr), Some(iid)) = (com_ptr, iid) {
        let iid: [u8; 16] = {
            let buffer = ArgBytesLike::try_from_object(vm, iid)?;
            let bytes = buffer.borrow_buf();
            bytes
                .get(..16)
                .ok_or_else(|| vm.new_value_error("IID buffer is too small"))?
                .try_into()
                .expect("checked IID size")
        };
        // The call arguments keep the COM pointer owner alive. No Python data
        // guard survives detaching; the native helper owns/releases its COM refs.
        let details = vm.allow_threads(|| unsafe {
            rustpython_host_env::ctypes::com_error_details(com_ptr, &iid)
        });
        let wide = |value: Option<Vec<u16>>| -> PyObjectRef {
            value.map_or_else(
                || vm.ctx.none(),
                |units| {
                    vm.ctx
                        .new_str(rustpython_common::wtf8::Wtf8Buf::from_wide(&units))
                        .into()
                },
            )
        };
        let details: PyObjectRef = vm
            .ctx
            .new_tuple(vec![
                wide(details.description),
                wide(details.source),
                wide(details.helpfile),
                vm.ctx.new_int(details.help_context).into(),
                wide(details.progid),
            ])
            .into();
        let text = rustpython_host_env::ctypes::format_com_error_message(hresult)
            .map_or_else(|| vm.ctx.none(), |text| vm.ctx.new_str(text).into());
        let ctypes_module = vm.import("_ctypes", 0)?;
        let com_error_type = ctypes_module.get_attr("COMError", vm)?;
        let com_error_type = com_error_type
            .downcast::<PyType>()
            .map_err(|_| vm.new_type_error("COMError is not a type"))?;
        Err(vm.invoke_exception(
            &com_error_type,
            vec![vm.ctx.new_int(hresult).into(), text, details],
        )?)
    } else {
        // Use the same native Windows error conversion as _check_HRESULT:
        // errno mapping, signed winerror, and the system's formatted message.
        super::_ctypes::check_hresult(hresult, vm).map(|_| ())
    }
}

/// Convert the foreign-call result to a Python object
// = GetResult
fn convert_raw_result(
    result: &CallValue,
    call_info: &CallInfo,
    vm: &VirtualMachine,
) -> PyResult<Option<PyObjectRef>> {
    // Result register image as bytes + size (None for void): pointer/scalar
    // returns are pointer/register sized.
    let (result_bytes, result_size) = match result {
        CallValue::Void => return Ok(None),
        CallValue::Pointer(ptr) => (ptr.to_ne_bytes().to_vec(), size_of::<usize>()),
        CallValue::Scalar(bytes) | CallValue::Aggregate(bytes) => (bytes.clone(), bytes.len()),
    };

    // Integer view of the return register, for the fallback branches below.
    let result_word: usize = match result {
        CallValue::Pointer(ptr) => *ptr,
        CallValue::Scalar(bytes) | CallValue::Aggregate(bytes) => {
            let mut word = [0u8; size_of::<usize>()];
            let n = bytes.len().min(word.len());
            word[..n].copy_from_slice(&bytes[..n]);
            usize::from_ne_bytes(word)
        }
        CallValue::Void => 0,
    };

    // 1. No restype → return as int
    let restype = match &call_info.restype_obj {
        None => {
            // Default: return as int
            return Ok(Some(vm.ctx.new_int(result_word as isize).into()));
        }
        Some(r) => r,
    };

    // 2. restype is None → return None
    if restype.is(&vm.ctx.none()) {
        return Ok(None);
    }

    // 3. Get restype as PyType
    let restype_type = match restype.clone().downcast::<PyType>() {
        Ok(t) => t,
        Err(_) => {
            // Not a type, call it with int result
            return restype.call((result_word as isize,), vm).map(Some);
        }
    };

    // 4. Get StgInfo
    let stg_info = restype_type.stg_info_opt();

    // No StgInfo → call restype with int
    if stg_info.is_none() {
        return restype_type
            .as_object()
            .call((result_word as isize,), vm)
            .map(Some);
    }

    let info = stg_info.unwrap();
    // Extract what's needed and release the read guard before constructing any
    // instance below: instance construction write-locks the type's StgInfo (to
    // finalize it), which would self-deadlock against a held read guard.
    let is_pointer_type = info.flags.contains(StgInfoFlags::TYPEFLAG_ISPOINTER);
    let has_proto = info.proto.is_some();
    let scalar_code = info.scalar_code;
    let storage_size = info.size;
    drop(info);

    // py_object: interpret return value as PyObject* and materialize it.
    if scalar_code == Some('O') && super::simple::returns_scalar(&restype_type) {
        let ptr = NonNull::new(result_word as *mut PyObject)
            .ok_or_else(|| vm.new_value_error("PyObject is NULL"))?;
        unsafe {
            let obj = PyObjectRef::from_raw(ptr);
            return Ok(Some(obj));
        }
    }

    // 5. Simple type with getfunc → use bytes_to_pyobject (info->getfunc)
    // Only direct simple types return Python scalars; subclasses return instances.
    if super::simple::returns_scalar(&restype_type) {
        return Ok(Some(super::base::bytes_to_pyobject(
            &restype_type,
            &result_bytes,
            vm,
        )));
    }

    if restype_type.fast_issubclass(PyCSimple::static_type()) {
        // Native return values bypass Python __new__ and __init__. A py_object
        // return transfers an owned reference, retained by the wrapper.
        let objects = if scalar_code == Some('O') {
            NonNull::new(result_word as *mut PyObject)
                .map(|ptr| unsafe { PyObjectRef::from_raw(ptr) })
        } else {
            None
        };
        let mut bytes = vec![0; storage_size];
        write_prefix_limited(&mut bytes, &result_bytes, result_size);
        return PyCSimple(PyCData::from_bytes(bytes, objects))
            .into_ref_with_type(vm, restype_type)
            .map(|value| Some(value.into()));
    }

    // 6. Complex type → create ctypes instance (PyCData_FromBaseObj)
    // This handles POINTER(T), Structure, Array, etc.

    // Special handling for POINTER(T) types - set pointer value directly
    if is_pointer_type
        && has_proto
        && let CallValue::Pointer(ptr) = result
    {
        let instance = restype_type.as_object().call((), vm)?;
        if let Some(pointer) = instance.downcast_ref::<PyCPointer>() {
            pointer.set_ptr_value(*ptr);
        }
        return Ok(Some(instance));
    }

    // Create instance and copy result data
    pycdata_from_ffi_result(&restype_type, &result_bytes, result_size, vm).map(Some)
}

/// Create a ctypes instance from FFI result (PyCData_FromBaseObj equivalent)
fn pycdata_from_ffi_result(
    typ: &Py<PyType>,
    result_bytes: &[u8],
    size: usize,
    vm: &VirtualMachine,
) -> PyResult {
    // Create instance
    let instance = PyType::call(typ, ().into(), vm)?;

    // Copy result data into instance buffer
    if let Some(cdata) = instance.downcast_ref::<PyCData>() {
        let mut buffer = cdata.buffer.write();
        write_prefix_limited(buffer.to_mut(), result_bytes, size);
    }

    Ok(instance)
}

/// Extract one OUT parameter without consuming its owner.
fn extract_out_value(value: &OutValue, vm: &VirtualMachine) -> PyResult {
    match value {
        OutValue::Out(buffer) => vm.call_method(buffer, "__ctypes_from_outparam__", ()),
        OutValue::InOut(buffer) => Ok(buffer.clone()),
    }
}

/// Build final result (main function)
fn build_result(
    call_result: CallValue,
    call_info: &CallInfo,
    out_buffers: OutBuffers,
    zelf: &Py<PyCFuncPtr>,
    args: &FuncArgs,
    #[cfg(windows)] com_ptr: Option<usize>,
    vm: &VirtualMachine,
) -> PyResult {
    let convert_result = || -> PyResult<Option<PyObjectRef>> {
        let mut result = convert_raw_result(&call_result, call_info, vm)?;
        if let Some(checker) = &call_info.checker
            && call_info
                .restype_obj
                .as_ref()
                .and_then(|restype| restype.downcast_ref::<PyType>())
                .is_some_and(|restype| restype.stg_info_opt().is_some())
            && let Some(value) = result.as_ref()
        {
            result = Some(checker.call((value.clone(),), vm)?);
        }
        Ok(result)
    };

    // COM functions request HRESULT checking through their calling convention.
    // Ordinary HRESULT restypes use _check_retval_, like other checked types.
    #[cfg(windows)]
    let result = if (call_info.check_hresult || (com_ptr.is_some() && zelf.iid.read().is_some()))
        && let CallValue::Scalar(bytes) = &call_result
    {
        let mut word = [0u8; size_of::<usize>()];
        let n = bytes.len().min(word.len());
        word[..n].copy_from_slice(&bytes[..n]);
        let hresult = usize::from_ne_bytes(word) as i32;
        check_hresult(hresult, zelf, com_ptr, vm)?;
        Some(vm.ctx.new_int(hresult).into())
    } else {
        convert_result()?
    };
    #[cfg(not(windows))]
    let result = convert_result()?;

    // Apply errcheck if set
    // Clone before calling Python so the callback can change errcheck.
    let errcheck = zelf.errcheck.read().clone();
    if let Some(errcheck) = errcheck.as_ref() {
        let args_tuple = PyTuple::new_ref(args.args.clone(), &vm.ctx);
        let func_obj = zelf.as_object().to_owned();
        let result_obj = result.clone().unwrap_or_else(|| vm.ctx.none());
        let checked = errcheck.call((result_obj, func_obj, args_tuple.clone()), vm)?;
        // Returning the original args tuple requests normal result processing.
        if !checked.is(&args_tuple) {
            return Ok(checked);
        }
    }

    // Handle OUT parameter return values
    if out_buffers.is_empty() {
        return result.map_or_else(|| Ok(vm.ctx.none()), Ok);
    }

    // OUT parameters replace the raw result. Release it before conversion,
    // which can invoke user-defined methods.
    drop(result);
    if let [single] = out_buffers.as_slice() {
        return extract_out_value(single, vm);
    }
    let out_values = out_buffers
        .iter()
        .map(|value| extract_out_value(value, vm))
        .collect::<PyResult<Vec<_>>>()?;
    Ok(PyTuple::new_ref(out_values, &vm.ctx).into())
}

impl Callable for PyCFuncPtr {
    type Args = FuncArgs;
    fn call(zelf: &Py<Self>, args: Self::Args, vm: &VirtualMachine) -> PyResult {
        // 1. Check for internal PYFUNCTYPE addresses
        if let Some(result) = handle_internal_func(zelf.get_func_ptr(), &args, vm) {
            return result;
        }

        // 2. Resolve function pointer (COM or direct)
        #[cfg(windows)]
        let (func_ptr, com_ptr) = resolve_com_method(zelf, &args, vm)?;
        #[cfg(windows)]
        let is_com_method = com_ptr.is_some();
        #[cfg(not(windows))]
        let (func_ptr, is_com_method) = (None::<FfiCodePtr>, false);

        // 3. Extract call info (argtypes, restype)
        let call_info = extract_call_info(zelf, vm);

        // 4. Parse paramflags
        let paramflags = parse_paramflags(zelf, vm)?;

        // 5. Build call arguments
        let flags = Py::<Self>::_flags_(zelf, vm);
        let allow_variadic = flags & StgInfoFlags::FUNCFLAG_CDECL.bits() != 0;
        let (arguments, out_buffers) = build_callargs(
            &args,
            &call_info,
            paramflags.as_ref(),
            is_com_method,
            allow_variadic,
            vm,
        )?;

        // 6. Function address (usize); the unified `call` rejects a NULL address.
        let addr = match func_ptr {
            Some(cp) => cp.0 as usize,
            None => zelf.get_func_ptr(),
        };

        // 7. Errno / last-error swap options from flags
        let options = CallOptions {
            fixed_arg_count: call_info
                .converters
                .as_ref()
                .and_then(|converters| converters_as_slice(converters).map(<[PyObjectRef]>::len))
                .filter(|&fixed| allow_variadic && fixed != 0 && arguments.len() > fixed),
            use_errno: flags & super::base::StgInfoFlags::FUNCFLAG_USE_ERRNO.bits() != 0,
            use_last_error: flags & super::base::StgInfoFlags::FUNCFLAG_USE_LASTERROR.bits() != 0,
        };

        // Native calls may block while another thread runs Python. Callbacks
        // reattach before executing Python; PythonAPI calls stay attached.
        let native_call = || ctypes_callproc(addr, &arguments, &call_info.ret, options);
        let call_result = if flags & StgInfoFlags::FUNCFLAG_PYTHONAPI.bits() != 0 {
            native_call()
        } else {
            vm.allow_threads(native_call)
        }
        .map_err(|err| match err {
            CallError::NullFunctionPointer => vm.new_value_error("NULL function pointer"),
            CallError::InvalidCallInterface { variadic } => vm.new_runtime_error(if variadic {
                "ffi_prep_cif_var failed"
            } else {
                "ffi_prep_cif failed"
            }),
            CallError::UnknownTypeCode(code) => {
                vm.new_type_error(format!("Unsupported argument type: {code}"))
            }
            CallError::BufferTooSmall { expected, got } => vm.new_value_error(format!(
                "argument buffer too small: expected {expected}, got {got}"
            )),
        })?;

        // PythonAPI functions report errors through the native raised-error
        // slot. Check it before a NULL PyObject* can be decoded, and consume
        // the exception exactly once without touching handled exceptions.
        if flags & StgInfoFlags::FUNCFLAG_PYTHONAPI.bits() != 0
            && let Some(exception) = vm.take_raised_exception()
        {
            return Err(exception);
        }

        // 9. Build result
        build_result(
            call_result,
            &call_info,
            out_buffers,
            zelf,
            &args,
            #[cfg(windows)]
            com_ptr,
            vm,
        )
    }
}

// PyCFuncPtr_repr
impl PyCFuncPtr {
    fn repr_str(zelf: &Py<Self>, _vm: &VirtualMachine) -> String {
        let type_name = zelf.class().name();
        // Use object id, not function pointer address
        let addr = zelf.get_id();
        format!("<{type_name} object at {addr:#x}>")
    }
}

// PyCData_NewGetBuffer
impl AsBuffer for PyCFuncPtr {
    fn as_buffer(zelf: &Py<Self>, _vm: &VirtualMachine) -> PyResult<PyBuffer> {
        // CFuncPtr types may not have StgInfo if PyCFuncPtrType metaclass is not used
        // Use default values for function pointers: format="X{}", size=sizeof(pointer)
        let (format, itemsize) = if let Some(stg_info) = zelf.class().stg_info_opt() {
            (
                stg_info
                    .format
                    .clone()
                    .map_or(Cow::Borrowed("X{}"), Cow::Owned),
                stg_info.size,
            )
        } else {
            (Cow::Borrowed(pointer_format()), pointer_size())
        };
        let desc = BufferDescriptor::from_dim_desc(itemsize, 0, false, itemsize, format, vec![]);
        let buf = PyBuffer::new(zelf.to_owned().into(), desc, &CDATA_BUFFER_METHODS);
        Ok(buf)
    }
}

#[pyclass(flags(BASETYPE), with(Callable, Constructor, AsNumber, AsBuffer))]
impl Py<PyCFuncPtr> {
    #[pymethod]
    #[inline]
    fn __repr__(
        zelf: &PyObject,
        vm: &VirtualMachine,
    ) -> PyResult<::rustpython_vm::builtins::PyStrRef> {
        let zelf = zelf
            .downcast_ref::<PyCFuncPtr>()
            .ok_or_else(|| vm.new_type_error("unexpected payload for __repr__"))?;
        Ok(vm.ctx.new_str(PyCFuncPtr::repr_str(zelf, vm)))
    }

    // restype getter/setter
    #[pygetset]
    fn restype(zelf: &Self, vm: &VirtualMachine) -> PyResult<Option<PyObjectRef>> {
        zelf.restype_operation.with(vm, || {
            let restype = zelf.restype.read().clone();
            Ok(restype.or_else(|| {
                zelf.class()
                    .stg_info_opt()
                    .and_then(|info| info.restype.clone())
            }))
        })
    }

    #[pygetset(setter)]
    fn set_restype(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        self.restype_operation.with(vm, || {
            let PySetterValue::Assign(value) = value else {
                // Deletion uses the reverse replacement order from assignment.
                // Drop each value with no data guard held, allowing finalizers
                // to observe and re-enter the current state, as in CPython.
                let old_restype = self.restype.write().take();
                drop(old_restype);
                let _old_checker = self.checker.write().take();
                return Ok(());
            };
            // Must be type, callable, or None
            if !vm.is_none(&value)
                && value.downcast_ref::<PyType>().is_none()
                && !value.is_callable()
            {
                return Err(vm.new_type_error("restype must be a type, a callable, or None"));
            }
            let checker = restype_checker(Some(&value), vm)?;
            // An explicit None requests a void result; it is distinct from unset.
            // Match CPython's sequential replacement: the old checker's finalizer
            // can still observe the old restype and can re-enter this setter.
            let old_checker = core::mem::replace(&mut *self.checker.write(), checker);
            drop(old_checker);
            let _old_restype = self.restype.write().replace(value);
            Ok(())
        })
    }

    // argtypes getter/setter
    #[pygetset]
    fn argtypes(zelf: &Self, _vm: &VirtualMachine) -> Option<PyObjectRef> {
        let argtypes = zelf.argtypes.read().clone();
        argtypes.or_else(|| {
            zelf.class()
                .stg_info_opt()
                .and_then(|info| info.argtypes.clone())
        })
    }

    #[pygetset(setter)]
    fn set_argtypes(&self, value: PySetterValue, vm: &VirtualMachine) -> PyResult<()> {
        let (new_argtypes, new_converters) = match value {
            PySetterValue::Delete => (None, None),
            PySetterValue::Assign(value) if vm.is_none(&value) => (None, None),
            PySetterValue::Assign(value) => {
                let converters = converters_from_argtypes(&value, vm)?;
                (Some(value), Some(converters))
            }
        };
        let (old_args, old_conv) = {
            let mut arg_guard = self.argtypes.write();
            let mut conv_guard = self.converters.write();
            let old_args = core::mem::replace(&mut *arg_guard, new_argtypes);
            let old_conv = core::mem::replace(&mut *conv_guard, new_converters);
            (old_args, old_conv)
        };
        // Finalizers on the previous value can re-enter this setter.
        drop(old_args);
        drop(old_conv);
        Ok(())
    }

    // errcheck getter/setter
    #[pygetset]
    fn errcheck(&self) -> Option<PyObjectRef> {
        self.errcheck.read().clone()
    }

    #[pygetset(setter)]
    fn set_errcheck(&self, value: PyObjectRef, vm: &VirtualMachine) -> PyResult<()> {
        let value = if vm.is_none(&value) {
            None
        } else if value.is_callable() {
            Some(value)
        } else {
            return Err(vm.new_type_error("errcheck must be a callable or None"));
        };
        let _old = core::mem::replace(&mut *self.errcheck.write(), value);
        // Finalizers on the previous callable can re-enter this setter.
        Ok(())
    }

    // _flags_ getter (read-only, from type's class attribute or StgInfo)
    #[pygetset]
    fn _flags_(zelf: &Self, vm: &VirtualMachine) -> u32 {
        // First try to get _flags_ from type's class attribute (for dynamically created types)
        // This is how CDLL sets use_errno: class _FuncPtr(_CFuncPtr): _flags_ = flags
        if let Ok(flags_attr) = zelf.class().as_object().get_attr("_flags_", vm)
            && let Ok(flags_int) = flags_attr.try_to_value::<u32>(vm)
        {
            return flags_int;
        }

        // Fallback to StgInfo for native types
        zelf.class()
            .stg_info_opt()
            .map_or(StgInfoFlags::empty().bits(), |stg| stg.flags.bits())
    }
}

impl AsNumber for PyCFuncPtr {
    fn as_number() -> &'static PyNumberMethods {
        static AS_NUMBER: PyNumberMethods = PyNumberMethods {
            boolean: Some(|number, _vm| {
                let zelf = number.obj.downcast_ref::<PyCFuncPtr>().unwrap();
                Ok(zelf.get_func_ptr() != 0)
            }),
            ..PyNumberMethods::NOT_IMPLEMENTED
        };
        &AS_NUMBER
    }
}

// CThunkObject - FFI callback (thunk) implementation

/// Userdata passed to the libffi callback.
struct ThunkUserData {
    /// The Python callable to invoke
    callable: PyObjectRef,
    /// Argument types for conversion (the original argtypes items)
    arg_types: Vec<PyObjectRef>,
    /// Result type for conversion (None means void)
    res_type: Option<PyTypeRef>,
    /// Function flags (FUNCFLAG_USE_ERRNO, etc.)
    flags: u32,
}

fn layout_to_ffi_type(layout: &CTypeLayout) -> Option<FfiType> {
    match layout {
        CTypeLayout::Simple(code) => {
            let mut buf = [0u8; 4];
            ffi_type_from_code(code.encode_utf8(&mut buf))
        }
        CTypeLayout::Pointer => Some(ffi_pointer_type()),
        CTypeLayout::Struct { fields, .. } => {
            let mut ffi_fields = Vec::with_capacity(fields.len());
            for field in fields {
                ffi_fields.push(layout_to_ffi_type(field)?);
            }
            Some(FfiType::structure(ffi_fields))
        }
        CTypeLayout::Array {
            element, length, ..
        } => Some(ffi_repeat_type(layout_to_ffi_type(element)?, *length)),
        CTypeLayout::Union { size, .. } | CTypeLayout::Opaque { size } => {
            Some(ffi_byte_struct(*size))
        }
    }
}

fn ctypes_get_ffi_type(obj: &PyObject) -> FfiType {
    obj.downcast_ref::<PyType>()
        .and_then(|ty| ty.stg_info_opt())
        .and_then(|info| {
            let layout = super::base::type_layout(&info);
            match layout {
                CTypeLayout::Array { .. } => Some(ffi_pointer_type()),
                _ => layout_to_ffi_type(&layout),
            }
        })
        .unwrap_or_else(ffi_i32_type)
}

fn cannot_build_parameter(cnv: &PyObject, vm: &VirtualMachine) -> PyResult {
    let repr = cnv.repr(vm)?;
    Err(vm.new_type_error(format!("cannot build parameter of type {repr}")))
}

fn ffi_simple_getfunc(
    ty: &Py<PyType>,
    args: *const *const c_void,
    index: usize,
    vm: &VirtualMachine,
) -> PyObjectRef {
    let type_code = ty.type_code(vm);
    let raw_value: PyObjectRef = match unsafe {
        rustpython_host_env::ctypes::callback_arg_value_at(type_code.as_deref(), args, index)
    } {
        rustpython_host_env::ctypes::DecodedValue::Bytes(value) => vm.ctx.new_bytes(value).into(),
        rustpython_host_env::ctypes::DecodedValue::Signed(value) => vm.ctx.new_int(value).into(),
        rustpython_host_env::ctypes::DecodedValue::Unsigned(value) => vm.ctx.new_int(value).into(),
        rustpython_host_env::ctypes::DecodedValue::Float(value) => vm.ctx.new_float(value).into(),
        rustpython_host_env::ctypes::DecodedValue::Bool(value) => vm.ctx.new_bool(value).into(),
        rustpython_host_env::ctypes::DecodedValue::Pointer(value) => vm.ctx.new_int(value).into(),
        rustpython_host_env::ctypes::DecodedValue::String(value) => vm.ctx.new_str(value).into(),
        #[cfg(windows)]
        rustpython_host_env::ctypes::DecodedValue::WideString(value) => {
            vm.ctx.new_str(value).into()
        }
        rustpython_host_env::ctypes::DecodedValue::None => vm.ctx.none(),
    };
    raw_value
}

/// Convert a C value to a Python object for a callback argument.
fn ffi_to_python(
    cnv: &PyObject,
    args: *const *const c_void,
    index: usize,
    vm: &VirtualMachine,
) -> PyResult {
    let Some(ty) = cnv.downcast_ref::<PyType>() else {
        return cannot_build_parameter(cnv, vm);
    };
    let Some(info) = ty.stg_info_opt() else {
        return cannot_build_parameter(cnv, vm);
    };
    let size = info.size;
    let paramfunc = info.paramfunc;
    let scalar_code = info.scalar_code;
    drop(info);

    if paramfunc == ParamFunc::Simple && scalar_code.is_some() && super::simple::returns_scalar(ty)
    {
        return Ok(ffi_simple_getfunc(ty, args, index, vm));
    }

    #[cfg(windows)]
    if scalar_code == Some('X') {
        // Non-direct simple subclasses of BSTR: construct without arguments
        // then copy the slot so the caller's pointer identity is preserved.
        let rustpython_host_env::ctypes::DecodedValue::Pointer(address) =
            (unsafe { rustpython_host_env::ctypes::callback_arg_value_at(Some("P"), args, index) })
        else {
            return Err(vm.new_type_error("invalid BSTR callback argument"));
        };
        let instance = ty.as_object().call((), vm)?;
        let cdata = instance
            .downcast_ref::<PyCData>()
            .ok_or_else(|| vm.new_type_error("BSTR constructor returned a non-ctypes object"))?;
        cdata.write_bytes_at_offset(0, &address.to_ne_bytes());
        return Ok(instance);
    }

    let instance = ty.as_object().call((), vm)?;
    let Some(cdata) = instance.downcast_ref::<PyCData>() else {
        return Err(vm.new_type_error(format!(
            "{} returned unexpected result of type {}",
            cnv.repr(vm)?,
            instance.class().name()
        )));
    };
    if size != 0 {
        let src = if paramfunc == ParamFunc::Array {
            let ptr = unsafe { *args.add(index) };
            if ptr.is_null() {
                core::ptr::null()
            } else {
                unsafe { *ptr.cast::<*const c_void>() }
            }
        } else {
            unsafe { *args.add(index) }
        };
        if !src.is_null() {
            let bytes = unsafe { core::slice::from_raw_parts(src.cast::<u8>(), size) };
            cdata.write_bytes_at_offset(0, bytes);
        }
    }
    Ok(instance)
}

fn zero_callback_result(ty: &Py<PyType>, result: *mut c_void, vm: &VirtualMachine) {
    let Some(type_code) = ty.type_code(vm) else {
        return;
    };
    let size = ty.stg_info_opt().map_or(0, |info| info.size);
    if size == 0 {
        return;
    }
    let zeros = vec![0u8; size];
    unsafe {
        rustpython_host_env::ctypes::write_callback_result_bytes(Some(&type_code), result, &zeros);
    }
}

/// Convert a Python object to a C value and store it at the result pointer
fn python_to_ffi(
    obj: PyResult,
    ty: &Py<PyType>,
    callable: &PyObjectRef,
    result: *mut c_void,
    vm: &VirtualMachine,
) {
    let Ok(obj) = obj else { return };

    let report_err = |exc, vm: &VirtualMachine| {
        let repr = callable
            .repr(vm)
            .map_or_else(|_| "<unknown>".to_string(), |s| s.to_string());
        let msg =
            format!("Exception ignored while converting result of ctypes callback function {repr}");
        vm.run_unraisable(exc, Some(msg), vm.ctx.none());
    };

    let Some(type_code) = ty.type_code(vm) else {
        return;
    };

    match super::simple::assignment_value(&type_code, &obj, false, vm) {
        Err(exc) => report_err(exc, vm),
        Ok((mut bytes, keep, hidden)) => {
            unsafe {
                rustpython_host_env::ctypes::write_callback_result_bytes(
                    Some(&type_code),
                    result,
                    &bytes,
                );
            }
            // Fresh libffi result storage is not a previous BSTR slot.
            bytes.commit();

            if type_code == "O" {
                // The result slot holds a borrowed pointer; leak one reference
                // so the object stays alive after this callback returns.
                core::mem::forget(obj);
            } else if keep.is_some() || hidden.is_some() {
                if let Some(keep) = keep {
                    core::mem::forget(keep);
                }
                if let Some(hidden) = hidden {
                    core::mem::forget(hidden);
                }
                if let Err(exc) = crate::stdlib::_warnings::warn(
                    vm.ctx.exceptions.runtime_warning,
                    "memory leak in callback function.",
                    1,
                    vm,
                ) {
                    report_err(exc, vm);
                }
            }
        }
    }
}

/// The callback function that libffi calls when the closure is invoked.
unsafe extern "C" fn thunk_callback(
    _cif: &FfiCif,
    result: &mut c_void,
    args: *const *const c_void,
    userdata: &ThunkUserData,
) {
    with_current_vm(|vm| {
        vm.attach_for_callback(|| {
            let use_errno = userdata.flags & StgInfoFlags::FUNCFLAG_USE_ERRNO.bits() != 0;
            let callable_repr = || {
                userdata
                    .callable
                    .repr(vm)
                    .map_or_else(|_| "<unknown>".to_string(), |s| s.to_string())
            };

            let mut py_args = Vec::with_capacity(userdata.arg_types.len());
            for (i, ty) in userdata.arg_types.iter().enumerate() {
                match ffi_to_python(ty, args, i, vm) {
                    Ok(arg) => py_args.push(arg),
                    Err(exc) => {
                        let msg = format!(
                            "Exception ignored while creating argument {i} for ctypes callback function {}",
                            callable_repr()
                        );
                        vm.run_unraisable(exc, Some(msg), vm.ctx.none());
                        if let Some(ref res_type) = userdata.res_type {
                            zero_callback_result(res_type, result as *mut c_void, vm);
                        }
                        return;
                    }
                }
            }

            let py_result =
                rustpython_host_env::ctypes::with_callback_errno_preserved(use_errno, || {
                    userdata.callable.call(py_args, vm)
                });

            // Call unraisable hook if exception occurred
            if let Err(exc) = &py_result {
                let msg = format!(
                    "Exception ignored while calling ctypes callback function {}",
                    callable_repr()
                );
                vm.run_unraisable(exc.clone(), Some(msg), vm.ctx.none());
            }

            if let Some(ref res_type) = userdata.res_type {
                python_to_ffi(
                    py_result,
                    res_type,
                    &userdata.callable,
                    result as *mut c_void,
                    vm,
                );
            }
        });
    });
}

// CThunkObject wraps a Python callable to make it callable from C code.
#[pyclass(
    name = "CThunkObject",
    module = "_ctypes",
    traverse = "manual",
    clear = false
)]
#[derive(PyPayload)]
pub(super) struct PyCThunk {
    callable: PyObjectRef,
    #[allow(dead_code)]
    thunk_data: PyRwLock<Option<rustpython_host_env::ctypes::CallbackThunk<ThunkUserData>>>,
    code_ptr: FfiCodePtr,
}

// SAFETY: the thunk owns both callable references, and all type references in
// its userdata. No references are inferred from executable or native pointers.
unsafe impl Traverse for PyCThunk {
    fn traverse(&self, tracer: &mut TraverseFn<'_>) {
        self.callable.traverse(tracer);
        if let Some(data) = self.thunk_data.try_read_recursive()
            && let Some(data) = data.as_ref()
        {
            let data = data.userdata();
            data.callable.traverse(tracer);
            data.arg_types.traverse(tracer);
            data.res_type.traverse(tracer);
        }
    }
}

impl Debug for PyCThunk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("PyCThunk")
            .field("callable", &self.callable)
            .finish()
    }
}

impl PyCThunk {
    pub(super) fn new(
        callable: PyObjectRef,
        arg_types: Option<&PyObject>,
        res_type: Option<&PyObject>,
        flags: u32,
        vm: &VirtualMachine,
    ) -> PyResult<Self> {
        let arg_type_vec: Vec<PyObjectRef> = match arg_types {
            Some(args) if !vm.is_none(args) => args
                .try_to_value(vm)
                .map_err(|_| vm.new_type_error("_argtypes_ must be a sequence of types"))?,
            _ => Vec::new(),
        };

        let res_type_ref: Option<PyTypeRef> = match res_type {
            Some(rt) if !vm.is_none(rt) => Some(
                rt.to_owned()
                    .downcast::<PyType>()
                    .map_err(|_| vm.new_type_error("restype must be a ctypes type"))?,
            ),
            _ => None,
        };

        let ffi_arg_types: Vec<FfiType> = arg_type_vec
            .iter()
            .map(|ty| ctypes_get_ffi_type(ty))
            .collect();

        let ffi_res_type = res_type_ref
            .as_ref()
            .and_then(|ty| ty.type_code(vm))
            .and_then(|code| ffi_type_from_code(&code))
            .unwrap_or_else(ffi_void_type);

        let thunk_data = rustpython_host_env::ctypes::CallbackThunk::try_new(
            ffi_arg_types,
            ffi_res_type,
            Box::new(ThunkUserData {
                callable: callable.clone(),
                arg_types: arg_type_vec,
                res_type: res_type_ref,
                flags,
            }),
            thunk_callback,
        )
        .ok_or_else(|| vm.new_runtime_error("ffi_prep_cif failed"))?;
        let code_ptr = thunk_data.code_ptr();

        Ok(Self {
            callable,
            thunk_data: PyRwLock::new(Some(thunk_data)),
            code_ptr,
        })
    }

    pub(super) fn code_ptr(&self) -> FfiCodePtr {
        self.code_ptr
    }
}

unsafe impl Send for PyCThunk {}
unsafe impl Sync for PyCThunk {}

/// `ffi_type`: `size_t` size, two `unsigned short`s, then a pointer.
#[repr(C)]
#[allow(dead_code)]
struct FfiTypeLayout {
    _size: usize,
    _alignment: u16,
    _type_code: u16,
    _elements: *mut *mut u8,
}

#[pyclass(itemsize = core::mem::size_of::<FfiTypeLayout>())]
impl Py<PyCThunk> {
    #[pygetset]
    fn callable(&self) -> PyObjectRef {
        self.callable.clone()
    }
}

impl AsSequence for PyCFuncPtrType {
    fn as_sequence() -> &'static PySequenceMethods {
        &super::array::CTYPE_SEQUENCE_METHODS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TryFromObject, class::PyClassImpl, function::ArgBytesLike};

    #[cfg(all(feature = "compiler", not(target_family = "wasm")))]
    #[test]
    fn native_out_returns_preserve_python_protocol() {
        extern "C" fn fill_one(output: *mut i32) -> i32 {
            // The ctypes pointer argument owns an initialized C-int buffer.
            unsafe { *output = 11 };
            33
        }
        extern "C" fn fill_two(first: *mut i32, second: *mut i32) -> i32 {
            // Both arguments are backed by live ctypes C-int buffers.
            unsafe {
                *first = 11;
                *second = 22;
            }
            33
        }
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let scope = vm.new_scope_with_builtins();
            scope
                .globals
                .set_item(
                    "address_one",
                    vm.ctx.new_int(fill_one as *const () as usize).into(),
                    vm,
                )
                .unwrap();
            scope
                .globals
                .set_item(
                    "address_two",
                    vm.ctx.new_int(fill_two as *const () as usize).into(),
                    vm,
                )
                .unwrap();
            vm.run_string(
                scope.clone(),
                r#"
import _ctypes

class CInt(_ctypes._SimpleCData):
    _type_ = "i"

events = []
fail = False

class Out(CInt):
    def __ctypes_from_outparam__(self):
        events.append(("convert", self.value))
        if fail:
            raise ValueError("output conversion failed")
        return ("converted", self.value)

class Pointer(_ctypes._Pointer):
    _type_ = Out

class Raw(CInt):
    def __del__(self):
        events.append("drop raw result")

class One(_ctypes.CFuncPtr):
    _flags_ = 1
    _argtypes_ = (Pointer,)
    _restype_ = Raw

class Two(_ctypes.CFuncPtr):
    _flags_ = 1
    _argtypes_ = (Pointer, Pointer)
    _restype_ = Raw

out_one = One(address_one)
inout_one = One(address_one)
out_two = Two(address_two)
flags_one = ((2, "first"),)
flags_inout = ((3, "first"),)
flags_two = ((2, "first"), (2, "second"))
"#,
                "<ctypes native output fixture>",
            )
            .unwrap();
            // The ordinary DLL constructor currently discards paramflags.
            // Inject only that metadata, as the COM constructor does, then
            // exercise the real Python -> libffi -> Python call path.
            for (function, flags) in [
                ("out_one", "flags_one"),
                ("inout_one", "flags_inout"),
                ("out_two", "flags_two"),
            ] {
                let function = scope
                    .globals
                    .get_item(function, vm)
                    .unwrap()
                    .downcast::<PyCFuncPtr>()
                    .unwrap();
                *function.paramflags.write() = Some(scope.globals.get_item(flags, vm).unwrap());
            }
            vm.run_string(
                scope,
                r#"
assert out_one() == ("converted", 11)
assert events == ["drop raw result", ("convert", 11)]
events.clear()
value = Out()
assert inout_one(value) is value
assert value.value == 11
assert events == ["drop raw result"]
events.clear()
assert out_two() == (("converted", 11), ("converted", 22))
assert events == ["drop raw result", ("convert", 11), ("convert", 22)]
events.clear()
out_one.errcheck = lambda result, function, args: None
assert out_one() is None
assert events == ["drop raw result"]
events.clear()
out_one.errcheck = lambda result, function, args: args
assert out_one() == ("converted", 11)
assert events == ["drop raw result", ("convert", 11)]
events.clear()
fail = True
try:
    out_one()
except ValueError as error:
    assert str(error) == "output conversion failed"
else:
    raise AssertionError("output conversion failure was swallowed")
assert events == ["drop raw result", ("convert", 11)]
"#,
                "<ctypes native output assertions>",
            )
            .unwrap();
        });
    }

    #[test]
    fn unlocked_raw_buffers_are_copied_even_when_readonly() {
        crate::Interpreter::without_stdlib(Default::default()).enter(|vm| {
            let _class = RawMemoryBuffer::make_static_type();
            for readonly in [false, true] {
                let mut storage = *b"before";
                let view = memoryview_at_impl(
                    storage.as_mut_ptr() as usize,
                    storage.len() as isize,
                    readonly,
                    vm,
                )
                .unwrap();
                let buffer = ArgBytesLike::try_from_object(vm, view).unwrap();
                let snapshot = buffer.borrow_buf_unlocked(vm).unwrap();
                assert_ne!(snapshot.as_ptr(), storage.as_ptr());
                storage.copy_from_slice(b"after!");
                assert_eq!(&*snapshot, b"before");
            }

            let bytes = vm.ctx.new_bytes(b"bytes".to_vec());
            let view = crate::builtins::PyMemoryView::from_object(bytes.as_object(), vm)
                .unwrap()
                .into_pyobject(vm);
            for obj in [bytes.clone().into(), view] {
                let buffer = ArgBytesLike::try_from_object(vm, obj).unwrap();
                let borrowed = buffer.borrow_buf_unlocked(vm).unwrap();
                assert_eq!(borrowed.as_ptr(), bytes.as_bytes().as_ptr());
            }
        });
    }

    #[cfg(all(feature = "compiler", not(target_family = "wasm")))]
    #[test]
    fn custom_converter_argtypes_and_from_param() {
        let builder = crate::Interpreter::builder(Default::default());
        let def = super::super::_ctypes::module_def(&builder.ctx);
        builder.add_native_module(def).build().enter(|vm| {
            vm.import("_ctypes", 0).unwrap();
            let scope = vm.new_scope_with_builtins();
            let code = r#"
import _ctypes

class ValidConverter:
    @classmethod
    def from_param(cls, val):
        return int(val)

class InvalidConverter:
    pass

class c_int(_ctypes._SimpleCData):
    _type_ = "i"

class Point(_ctypes.Structure):
    _fields_ = [("x", c_int), ("y", c_int)]

class PointConverter:
    @classmethod
    def from_param(cls, val):
        return Point(val[0], val[1])

class RaisingConverter:
    def __getattr__(self, name):
        raise ValueError("lookup failed")

valid = ValidConverter
invalid = InvalidConverter
point_conv = PointConverter
raising = RaisingConverter()
"#;
            vm.run_string(scope.clone(), code, "test.py").unwrap();
            let valid = scope.globals.get_item("valid", vm).unwrap();
            let invalid = scope.globals.get_item("invalid", vm).unwrap();
            let point_conv = scope.globals.get_item("point_conv", vm).unwrap();
            let raising = scope.globals.get_item("raising", vm).unwrap();

            let tuple_valid = vm.ctx.new_tuple(vec![valid]);
            let res = converters_from_argtypes(tuple_valid.as_object(), vm);
            assert!(res.is_ok());
            let converters = res.unwrap();
            let converters = converters.downcast_ref::<PyTuple>().unwrap().as_slice();

            let tuple_invalid = vm.ctx.new_tuple(vec![invalid]);
            let err = converters_from_argtypes(tuple_invalid.as_object(), vm).unwrap_err();
            assert!(
                err.as_object()
                    .str(vm)
                    .unwrap()
                    .to_string()
                    .contains("has no from_param method")
            );

            // Non-AttributeError exceptions are propagated directly
            let tuple_raising = vm.ctx.new_tuple(vec![raising]);
            let err_raising = converters_from_argtypes(tuple_raising.as_object(), vm).unwrap_err();
            assert!(err_raising.fast_isinstance(vm.ctx.exceptions.value_error));

            let converted = converters[0]
                .call((PyObjectRef::from(vm.ctx.new_int(42)),), vm)
                .unwrap();
            let argument = conv_param(&converted, 0, vm).unwrap();
            match argument.value {
                CArgValue::Int(i) => assert_eq!(i, 42),
                other => panic!("expected CArgValue::Int, got {other:?}"),
            }

            // Custom converter returning Structure produces aggregate by value
            let point_convs =
                converters_from_argtypes(vm.ctx.new_tuple(vec![point_conv]).as_object(), vm)
                    .unwrap();
            let point_convs = point_convs.downcast_ref::<PyTuple>().unwrap().as_slice();
            let pair = vm.ctx.new_tuple(vec![
                PyObjectRef::from(vm.ctx.new_int(10)),
                PyObjectRef::from(vm.ctx.new_int(20)),
            ]);
            let converted_point = point_convs[0].call((PyObjectRef::from(pair),), vm).unwrap();
            let argument_point = conv_param(&converted_point, 0, vm).unwrap();
            match argument_point.value {
                CArgValue::Aggregate { bytes, .. } => {
                    assert_eq!(bytes.len(), 8);
                }
                other => panic!("expected CArgValue::Aggregate, got {other:?}"),
            }
        });
    }

    #[cfg(all(feature = "compiler", not(target_family = "wasm")))]
    #[test]
    fn aggregate_subclass_preserves_declared_layout() {
        let builder = crate::Interpreter::builder(Default::default());
        let def = super::super::_ctypes::module_def(&builder.ctx);
        builder.add_native_module(def).build().enter(|vm| {
            vm.import("_ctypes", 0).unwrap();
            let scope = vm.new_scope_with_builtins();
            let code = r#"
import _ctypes

class c_int(_ctypes._SimpleCData):
    _type_ = "i"

class c_longlong(_ctypes._SimpleCData):
    _type_ = "q"

class Base(_ctypes.Structure):
    _fields_ = [("a", c_int)]

class Sub(Base):
    _fields_ = [("b", c_longlong), ("c", c_longlong)]

class UBase(_ctypes.Union):
    _fields_ = [("a", c_int)]

class USub(UBase):
    _fields_ = [("b", c_longlong * 4)]

class Wrapper:
    def __init__(self, obj):
        self._as_parameter_ = obj

class PassThroughConverter:
    @classmethod
    def from_param(cls, val):
        return val

class StructCallback(_ctypes.CFuncPtr):
    _flags_ = _ctypes.FUNCFLAG_CDECL
    _restype_ = c_int
    _argtypes_ = (Base, c_int)

class UnionCallback(_ctypes.CFuncPtr):
    _flags_ = _ctypes.FUNCFLAG_CDECL
    _restype_ = c_int
    _argtypes_ = (UBase, c_int)

class c_void_p(_ctypes._SimpleCData):
    _type_ = "P"

class GenericFunc(_ctypes.CFuncPtr):
    _flags_ = _ctypes.FUNCFLAG_CDECL
    _restype_ = c_int

sub = Sub(10, 20, 30)
wrapped = Wrapper(sub)
usub = USub()
usub.a = 7
base_size = _ctypes.sizeof(Base)
sub_size = _ctypes.sizeof(Sub)
ubase_size = _ctypes.sizeof(UBase)

struct_cb = StructCallback(lambda b, x: b.a * 100 + x)
assert struct_cb(sub, 42) == 1042
assert struct_cb(wrapped, 42) == 1042

struct_func = GenericFunc(c_void_p.from_buffer(struct_cb).value)
struct_func.argtypes = [Base, c_int]
assert struct_func(sub, 42) == 1042

union_cb = UnionCallback(lambda u, x: u.a * 100 + x)
assert union_cb(usub, 99) == 799
"#;
            vm.run_string(scope.clone(), code, "test.py").unwrap();
            let base_ty = scope.globals.get_item("Base", vm).unwrap();
            let ubase_ty = scope.globals.get_item("UBase", vm).unwrap();
            let pass_through = scope.globals.get_item("PassThroughConverter", vm).unwrap();
            let sub = scope.globals.get_item("sub", vm).unwrap();
            let wrapped = scope.globals.get_item("wrapped", vm).unwrap();
            let usub = scope.globals.get_item("usub", vm).unwrap();
            let base_size: usize = scope
                .globals
                .get_item("base_size", vm)
                .unwrap()
                .try_into_value(vm)
                .unwrap();
            let sub_size: usize = scope
                .globals
                .get_item("sub_size", vm)
                .unwrap()
                .try_into_value(vm)
                .unwrap();
            let ubase_size: usize = scope
                .globals
                .get_item("ubase_size", vm)
                .unwrap()
                .try_into_value(vm)
                .unwrap();
            assert!(sub_size > base_size);

            let convs = converters_from_argtypes(
                vm.ctx
                    .new_tuple(vec![base_ty, ubase_ty, pass_through])
                    .as_object(),
                vm,
            )
            .unwrap();
            let convs = convs.downcast_ref::<PyTuple>().unwrap().as_slice();

            // Direct Base.from_param(sub) still returns sub unchanged.
            let direct = convs[0].call((sub.clone(),), vm).unwrap();
            assert!(direct.is(&sub));

            // Passing a larger Structure subclass uses the declared Base layout.
            for input in [sub.clone(), wrapped] {
                let arg = convert_arg_for_call(&convs[0], input, 0, vm).unwrap();
                match arg.value {
                    CArgValue::Aggregate {
                        layout: CTypeLayout::Struct { fields, size },
                        bytes,
                    } => {
                        assert_eq!(size, base_size);
                        assert_eq!(fields.len(), 1);
                        assert_eq!(bytes, (10 as c_int).to_ne_bytes());
                    }
                    other => panic!("expected declared Struct aggregate, got {other:?}"),
                }
            }

            // Passing a larger Union subclass uses the declared UBase layout.
            let uarg = convert_arg_for_call(&convs[1], usub, 0, vm).unwrap();
            match uarg.value {
                CArgValue::Aggregate {
                    layout: CTypeLayout::Union { size, .. },
                    bytes,
                } => {
                    assert_eq!(size, ubase_size);
                    assert_eq!(bytes, (7 as c_int).to_ne_bytes());
                }
                other => panic!("expected declared Union aggregate, got {other:?}"),
            }

            // Custom converters returning Sub preserve Sub's full layout.
            let custom_arg = convert_arg_for_call(&convs[2], sub, 0, vm).unwrap();
            match custom_arg.value {
                CArgValue::Aggregate {
                    layout: CTypeLayout::Struct { size, .. },
                    bytes,
                } => {
                    assert_eq!(size, sub_size);
                    assert_eq!(bytes.len(), sub_size);
                }
                other => panic!("expected full Sub aggregate, got {other:?}"),
            }
        });
    }

    #[cfg(all(feature = "compiler", not(target_family = "wasm")))]
    #[test]
    fn class_argtypes_list_mutation_does_not_affect_callback_signature() {
        let builder = crate::Interpreter::builder(Default::default());
        let def = super::super::_ctypes::module_def(&builder.ctx);
        builder.add_native_module(def).build().enter(|vm| {
            vm.import("_ctypes", 0).unwrap();
            let scope = vm.new_scope_with_builtins();
            let code = r#"
import _ctypes

class c_int(_ctypes._SimpleCData):
    _type_ = "i"

class c_double(_ctypes._SimpleCData):
    _type_ = "d"

arg_list = [c_int]

class MutableCallback(_ctypes.CFuncPtr):
    _flags_ = _ctypes.FUNCFLAG_CDECL
    _restype_ = c_int
    _argtypes_ = arg_list

# Mutate the list in-place before constructing the callback.
arg_list[0] = c_double
arg_list.append(c_int)

cb = MutableCallback(lambda x: x + 1)
assert cb(41) == 42
assert cb.argtypes is arg_list
"#;
            vm.run_string(scope, code, "test.py").unwrap();
        });
    }

    #[cfg(all(feature = "compiler", not(target_family = "wasm")))]
    #[test]
    fn cyclic_as_parameter_and_empty_struct_callback_raise_cleanly() {
        let builder = crate::Interpreter::builder(Default::default());
        let def = super::super::_ctypes::module_def(&builder.ctx);
        builder.add_native_module(def).build().enter(|vm| {
            vm.import("_ctypes", 0).unwrap();
            let scope = vm.new_scope_with_builtins();
            let code = r#"
import _ctypes

class c_int(_ctypes._SimpleCData):
    _type_ = "i"

class Cyclic:
    pass

cyclic = Cyclic()
cyclic._as_parameter_ = cyclic

class CyclicConverter:
    @classmethod
    def from_param(cls, val):
        return val

class DummyFunc(_ctypes.CFuncPtr):
    _flags_ = _ctypes.FUNCFLAG_CDECL
    _restype_ = c_int
    _argtypes_ = (c_int,)

cb = DummyFunc(lambda x: x)
cb.argtypes = [CyclicConverter]
try:
    cb(cyclic)
except _ctypes.ArgumentError as e:
    assert "RecursionError" in str(e)
else:
    raise AssertionError("expected ArgumentError wrapping RecursionError")

class EmptyStruct(_ctypes.Structure):
    _fields_ = []

class EmptyStructCallback(_ctypes.CFuncPtr):
    _flags_ = _ctypes.FUNCFLAG_CDECL
    _restype_ = c_int
    _argtypes_ = (EmptyStruct,)

try:
    EmptyStructCallback(lambda s: 0)
except RuntimeError as e:
    assert "ffi_prep_cif failed" in str(e)
else:
    raise AssertionError("expected RuntimeError for empty Structure callback argtype")
"#;
            vm.run_string(scope, code, "test.py").unwrap();
        });
    }
}
